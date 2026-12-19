// SPDX-License-Identifier: GPL-3.0-or-later
//
// Plugin UI logic for unraid-sensors.
//
// Architecture notes (remediation increments 3/4, findings P1-04, P2-04,
// P2-05, and the v0.3.0 UI-review follow-up):
//
// - The config editor renders the *effective* config from the plugin's own
//   /config endpoint (defaults filled). It never renders raw config.json
//   contents: absent values would show as blanks that a save could turn into
//   zeros. Saving is blocked when the config could not be loaded.
// - Telemetry rendering is strictly separated from config-form rendering:
//   auto-refresh re-renders telemetry only, so unsaved config edits survive
//   every refresh and the disk-ID toggle (the form is synced into the model
//   before any rebuild).
// - Every failure path shows a meaningful message instead of being silently
//   swallowed — including a non-responding CoolerControl parent (timeouts,
//   never indefinite "loading…").
//
// CoolerControl integration (v0.3.0 UI-review follow-up):
//
// The UI runs in the daemon-served plugin page inside the CoolerControl
// web UI's iframe, which is sandboxed with allow-scripts only (opaque
// origin) and served under `connect-src 'none'`; all data access goes
// through the parent window's postMessage relay (pluginFetch / saveConfig).
//
// This file speaks that relay protocol directly instead of going through
// cc-plugin-lib.js's helpers, because those helpers proved fragile in the
// deployed environment:
//
//   - cc-plugin-lib.js's pluginFetch() calls crypto.randomUUID(), which is
//     unavailable in non-secure contexts (plain-HTTP LAN access — the normal
//     way CoolerControl on Unraid is reached), so every fetch rejected with
//     "crypto.randomUUID is not a function".
//   - runPluginScript() waits indefinitely for the parent's style reply;
//     any lost or rejected reply froze the page on its initial "loading…"
//     state with no visible error.
//
// The direct implementation below:
//   - generates request ids without crypto.randomUUID (unique per page via
//     timestamp + counter + Math.random; uniqueness is enough because the
//     security check is the source identity, see below),
//   - accepts a response only when it comes from the real parent window
//     object (event.source === window.parent) — an identity check that does
//     not depend on how a given engine serializes origins for sandboxed
//     frames (Chromium/Firefox report the sandboxed frame's location.origin
//     as the real origin while message events carry 'null'; the identity
//     check behaves identically everywhere),
//   - retries every request a few times with a per-attempt timeout, so a
//     message lost while the parent's listener is still mounting resolves
//     on a later attempt instead of hanging forever,
//   - applies the parent's theme/style replies itself (cosmetic), without
//     gating initialization on them.
//
// CoolerControl's security boundaries are untouched: the page stays in the
// sandboxed iframe, keeps `connect-src 'none'` (no direct network access
// from this page), and the parent's own validation (path allowlist, source
// identity) still governs what the relay does.

(function () {
  "use strict";

  // ---------------------------------------------------------------------
  // Parent-window bridge (postMessage relay client)
  // ---------------------------------------------------------------------

  let idCounter = 0;

  function makeRequestId() {
    // Not cryptographic: ids only correlate this page's requests with the
    // parent's replies. The security check is event.source identity below.
    idCounter += 1;
    return `${Date.now().toString(36)}-${idCounter.toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
  }

  const bridge = (() => {
    const listeners = new Set();

    window.addEventListener("message", (event) => {
      // Accept messages only from the real parent window object. Do not
      // compare origins: engines disagree on what document.location.origin
      // reports inside an opaque-origin sandboxed frame, and the source
      // identity is the check the parent itself uses in reverse.
      if (event.source !== window.parent) return;
      const data = event.data;
      if (data == null || typeof data.type !== "string") return;
      for (const listener of [...listeners]) listener(data);
    });

    function post(message) {
      // Target origin "*": the message carries no secrets (paths, config
      // values already visible to the user) and the parent validates the
      // sender itself. A concrete target origin would break in engines that
      // serialize the sandboxed frame's origin differently.
      window.parent.postMessage(message, "*");
    }

    /// One request/response exchange. Resolves with the parent's reply
    /// message; rejects when no reply with the matching requestId arrives
    /// within timeoutMs.
    function once(responseType, message, timeoutMs) {
      const requestId = message.requestId;
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          listeners.delete(listener);
          reject(new Error(`no reply from CoolerControl within ${timeoutMs} ms`));
        }, timeoutMs);
        function listener(data) {
          if (data.type !== responseType) return;
          // configSaved carries no requestId (the relay does not echo it);
          // saves are serialized by the UI, so the next one is unambiguous.
          if (requestId != null && data.requestId != null && data.requestId !== requestId) return;
          clearTimeout(timer);
          listeners.delete(listener);
          resolve(data);
        }
        listeners.add(listener);
        post(message);
      });
    }

    /// Request with retries: the parent's message listener mounts when the
    /// web UI component mounts, which can race the iframe's script startup;
    /// a lost first message must not hang the page forever.
    async function request(responseType, message, { timeoutMs = 2000, attempts = 3 } = {}) {
      let lastError = null;
      for (let attempt = 0; attempt < attempts; attempt++) {
        try {
          return await once(responseType, message, timeoutMs);
        } catch (err) {
          lastError = err;
        }
      }
      throw lastError;
    }

    return { post, request, once, on: (listener) => listeners.add(listener) };
  })();

  /// GET a path from this plugin's data proxy via the parent relay.
  /// Resolves with the parsed JSON body, or null when the relay reports the
  /// request failed (parent-side fetch error / non-2xx).
  async function fetchPluginData(path) {
    const reply = await bridge.request("pluginFetchResponse", {
      type: "pluginFetch",
      requestId: makeRequestId(),
      path,
      options: { method: "GET", credentials: "include" },
    });
    return reply.body ?? null;
  }

  // Theme/style relay: fire-and-forget; applied when the replies arrive.
  // Cosmetic only — initialization never waits for them.
  function requestParentStyles() {
    bridge.post({ type: "style" });
    bridge.post({ type: "customStyle" });
  }

  // --- Theme contrast helpers ------------------------------------------------
  // The parent relays the base --colors-* tokens but NOT the derived
  // foreground tokens (--colors-accent-fg, --colors-error-fg) nor the native
  // color-scheme. Replicate CoolerControl's ThemeColorsStore logic so accent
  // and error fills, and native controls (select dropdowns, scrollbars), match
  // the theme in both light and dark variants.
  function parseTriplet(value, fallback = [230, 230, 230]) {
    const parts = String(value ?? "")
      .split(/[\s,]+/)
      .map((n) => Number.parseInt(n, 10));
    return parts.length === 3 && parts.every(Number.isFinite) ? parts : fallback;
  }
  function relLuminance([r, g, b]) {
    const channel = (c) => {
      const s = c / 255;
      return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
    };
    return 0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b);
  }
  function contrastRatio(a, b) {
    const la = relLuminance(a);
    const lb = relLuminance(b);
    return (Math.max(la, lb) + 0.05) / (Math.min(la, lb) + 0.05);
  }
  /// Whichever of the theme text / bg-one colors reads best on `bg`, falling
  /// back to white/black when neither clears WCAG AA (4.5:1) — the same rule
  /// CoolerControl applies to --colors-accent-fg.
  function bestForeground(bg, tokens) {
    const text = parseTriplet(tokens["--colors-text-color"]);
    const base = parseTriplet(tokens["--colors-bg-one"], [27, 30, 35]);
    if (Math.max(contrastRatio(bg, text), contrastRatio(bg, base)) >= 4.5) {
      return contrastRatio(bg, text) >= contrastRatio(bg, base) ? text : base;
    }
    return contrastRatio(bg, [255, 255, 255]) >= contrastRatio(bg, [0, 0, 0])
      ? [255, 255, 255]
      : [0, 0, 0];
  }

  function applyDerivedThemeTokens(tokens) {
    const setProperty = (name, value) =>
      document.documentElement.style.setProperty(name, value);
    const accent = tokens["--colors-accent"];
    const error = tokens["--colors-error"];
    const bgOne = tokens["--colors-bg-one"];
    if (typeof accent === "string" && accent.length > 0) {
      setProperty("--colors-accent-fg", bestForeground(parseTriplet(accent), tokens).join(" "));
    }
    if (typeof error === "string" && error.length > 0) {
      setProperty("--colors-error-fg", bestForeground(parseTriplet(error), tokens).join(" "));
    }
    if (typeof bgOne === "string" && bgOne.length > 0) {
      // Match native controls to the theme's brightness (CoolerControl's 0.4
      // luminance threshold), so dropdowns/scrollbars are not light-on-dark.
      document.documentElement.style.colorScheme =
        relLuminance(parseTriplet(bgOne)) > 0.4 ? "light" : "dark";
    }
  }

  const styleListener = (data) => {
    if (data.type === "style" && typeof data.body === "string" && data.body.length > 0) {
      const link = document.createElement("link");
      link.rel = "stylesheet";
      link.href = data.body;
      document.head.appendChild(link);
    } else if (data.type === "customStyle" && data.body != null && typeof data.body === "object") {
      const tokens = data.body;
      for (const [name, value] of Object.entries(tokens)) {
        if (typeof value === "string" && value.length > 0) {
          document.documentElement.style.setProperty(name, value);
        }
      }
      applyDerivedThemeTokens(tokens);
    }
  };
  bridge.on(styleListener);

  // ---------------------------------------------------------------------
  // Field definitions (validation bounds mirror the plugin's config
  // normalization; out-of-range values are rejected before saving)
  // ---------------------------------------------------------------------

  const NUMBER_FIELDS = [
    { key: "refresh_interval_seconds", label: "Refresh interval (s)", min: 1, max: 300 },
    { key: "stale_after_seconds", label: "Stale warning after (s)", min: 60, max: 86400 },
    { key: "standby_temp", label: "Standby sentinel (°C)", min: -50, max: 200, step: 0.5 },
    { key: "wake_grace_margin_seconds", label: "Wake grace margin (s)", min: 0, max: 3600 },
  ];
  const TYPES = ["Data", "Parity", "Cache", "Flash", "Unassigned"];

  // ---------------------------------------------------------------------
  // State
  // ---------------------------------------------------------------------

  const state = {
    snapshot: null,
    snapshotError: null,
    model: null, // effective config loaded from /config (single source of truth)
    configError: null, // config-file problem reported by the plugin
    configLoadFailed: false,
    dirty: false,
    autoTimer: null,
    saveInProgress: false,
  };

  // ---------------------------------------------------------------------
  // Helpers
  // ---------------------------------------------------------------------

  function esc(value) {
    return String(value ?? "").replace(/[&<>"']/g, (c) => ({
      "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
    }[c]));
  }

  function badge(text, kind) {
    return `<span class="badge ${kind}">${esc(text)}</span>`;
  }

  function el(id) {
    return document.getElementById(id);
  }

  function defaultTypePolicy(type) {
    return ["Data", "Parity", "Unassigned"].includes(type) ? "include" : "exclude";
  }

  // ---------------------------------------------------------------------
  // Telemetry rendering (never touches the config form)
  // ---------------------------------------------------------------------

  function renderHeader() {
    const healthEl = el("health-badge");
    const subtitle = el("subtitle");
    if (!state.snapshot) {
      healthEl.outerHTML = badge("unknown", "neutral")
        .replace('class="badge', 'id="health-badge" class="badge');
      subtitle.textContent = state.snapshotError ?? "plugin data unavailable";
      return;
    }
    healthEl.outerHTML = badge(state.snapshot.health, healthKind(state.snapshot.health))
      .replace('class="badge', 'id="health-badge" class="badge');
    subtitle.textContent =
      `${state.snapshot.plugin} v${state.snapshot.version} · ` +
      `updated ${new Date(state.snapshot.generated_at_unix * 1000).toLocaleTimeString()}`;
  }

  function healthKind(health) {
    return { ok: "ok", warning: "warn", error: "err" }[health] ?? "neutral";
  }

  function stateBadge(stateName) {
    switch (stateName) {
      case "valid": return badge("active", "ok");
      case "standby": return badge("standby", "info");
      case "waking": return badge("waking", "warn");
      case "unavailable": return badge("unavailable", "err");
      default: return badge(stateName ?? "?", "neutral");
    }
  }

  function renderNotices() {
    const notices = [];
    if (!state.snapshot) {
      notices.push([
        "err",
        state.snapshotError ??
          "No data from the plugin. Check that the plugin is running and that " +
          "the data proxy port in manifest.toml matches the plugin's --http-port (default 8797).",
      ]);
    } else {
      if (state.snapshot.inventory_notice)
        notices.push(["warn", state.snapshot.inventory_notice]);
      if (state.snapshot.stale_warning)
        notices.push(["warn", "Stale data: " + state.snapshot.stale_warning]);
      if (state.snapshot.inventory_suspicious)
        notices.push(["err", "Inventory untrustworthy: " + state.snapshot.inventory_suspicious]);
      if (state.snapshot.config_error)
        notices.push(["err", "Config error (last-good config kept): " + state.snapshot.config_error]);
      if (state.snapshot.inventory_error)
        notices.push(["err", "Inventory invalid: " + state.snapshot.inventory_error]);
      if (state.snapshot.health_detail && state.snapshot.health !== "ok")
        notices.push([state.snapshot.health === "error" ? "err" : "warn", state.snapshot.health_detail]);
    }
    el("notices").innerHTML = notices
      .map(([kind, text]) => `<div class="notice ${kind}" style="margin-bottom:0.5rem;">${esc(text)}</div>`)
      .join("");
  }

  function renderArrayState() {
    const target = el("array-state");
    if (!state.snapshot) { target.innerHTML = ""; return; }
    const s = state.snapshot;
    const cells = [
      ["Parity/md operation", s.parity_state ?? "unknown"],
      ["SMART polling", s.poll_attributes != null
        ? (s.poll_attributes > 0 ? s.poll_attributes + "s" : "disabled")
        : "unknown"],
      ["Array state", `${s.md_state ?? "?"} / ${s.fs_state ?? "?"}`],
      ["Data source", s.data_ok ? "emhttpd files readable" : "state files unreadable"],
      ["Disks", `${s.counts.included} included · ${s.counts.unavailable} unavailable · ${s.counts.excluded} excluded`],
    ];
    target.innerHTML = cells.map(([label, value]) =>
      `<div><div class="label muted">${esc(label)}</div><div>${esc(value)}</div></div>`).join("");
  }

  function renderSynthetic() {
    const target = el("synthetic-state");
    if (!state.snapshot) { target.innerHTML = ""; return; }
    const s = state.snapshot.synthetic ?? {};
    const parityLabel = state.snapshot.parity_state ?? "unknown";
    const arrayLabel = state.snapshot.md_state === "STARTED" ? "running"
      : state.snapshot.md_state === "STOPPED" ? "stopped" : "unknown";
    const parityKind = s.parity == null ? "err" : s.parity > 0 ? "warn" : "neutral";
    const arrayKind = s.array == null ? "err" : s.array > 0 ? "ok" : "neutral";
    target.innerHTML = `
      <div><div class="label muted">parity-state (synthetic)</div>
        <div class="value">${s.parity != null ? esc(s.parity) : "unknown (omitted)"}</div>
        <div>${badge(parityLabel, parityKind)}</div></div>
      <div><div class="label muted">array-state (synthetic)</div>
        <div class="value">${s.array != null ? esc(s.array) : "unknown (omitted)"}</div>
        <div>${badge(arrayLabel, arrayKind)}</div></div>`;
  }

  function renderDisks() {
    const tableEl = el("disk-table");
    const excludedEl = el("excluded-table");
    const excludedSummary = el("excluded-summary");
    if (!state.snapshot) { tableEl.innerHTML = ""; excludedEl.innerHTML = ""; return; }
    const showIds = el("show-ids").checked;

    if (state.snapshot.disks.length === 0) {
      tableEl.innerHTML = `<div class="muted">No disks included (array stopped, files unreadable, or all excluded by policy).</div>`;
    } else {
      const rows = state.snapshot.disks.map((disk) => {
        let temp;
        if (disk.temperature_kind === "measured") temp = esc(disk.temperature) + " °C";
        else if (disk.temperature_kind === "sentinel") temp = esc(disk.temperature) + " °C (sentinel)";
        else temp = "—";
        const idCell = showIds ? `<td class="muted">${esc(disk.id)}</td>` : "";
        return `<tr><td>${esc(disk.name)}</td>${idCell}<td>${esc(disk.disk_type)}</td>` +
          `<td>${esc(disk.device)}</td><td>${esc(disk.source)}</td>` +
          `<td>${stateBadge(disk.state)}</td><td>${temp}</td></tr>`;
      }).join("");
      tableEl.innerHTML = `<table><thead><tr><th>Slot</th>` +
        (showIds ? "<th>Unraid ID</th>" : "") +
        `<th>Type</th><th>Device</th><th>Source</th><th>State</th><th>Temperature</th></tr></thead>` +
        `<tbody>${rows}</tbody></table>`;
    }

    excludedSummary.textContent = `Excluded disks (${state.snapshot.excluded.length})`;
    if (state.snapshot.excluded.length === 0) {
      excludedEl.innerHTML = `<div class="muted">None.</div>`;
    } else {
      const rows = state.snapshot.excluded.map((d) =>
        `<tr><td>${esc(d.name)}</td><td>${esc(d.disk_type)}</td><td class="muted">${esc(d.reason)}</td></tr>`).join("");
      excludedEl.innerHTML = `<table><thead><tr><th>Slot</th><th>Type</th><th>Reason</th></tr></thead><tbody>${rows}</tbody></table>`;
    }
  }

  function renderTelemetry() {
    renderHeader();
    renderNotices();
    renderArrayState();
    renderSynthetic();
    renderDisks();
  }

  // ---------------------------------------------------------------------
  // Config form rendering (explicit only: initial load, save, manual reload,
  // disk-ID toggle — never from telemetry auto-refresh)
  // ---------------------------------------------------------------------

  function numberInput(id, value, field) {
    const step = field.step ?? 1;
    return `<input type="number" id="${id}" value="${esc(value ?? "")}"
      min="${field.min}" max="${field.max}" step="${step}">`;
  }

  function renderConfigForm() {
    const target = el("config-form");
    const statusEl = el("config-status");
    if (state.configLoadFailed) {
      target.innerHTML = "";
      statusEl.innerHTML = `<span class="err">Configuration could not be loaded — saving is disabled. ` +
        `Check the plugin is running and the data proxy works, then reload.</span>`;
      updateSaveButton();
      return;
    }
    if (!state.model) {
      target.innerHTML = `<div class="muted">Loading configuration…</div>`;
      statusEl.innerHTML = "";
      updateSaveButton();
      return;
    }
    const config = state.model;
    const typePolicies = config.type_policies ?? {};
    const diskPolicies = config.disk_policies ?? {};

    const sections = [];
    sections.push(`<div>
      <div class="label muted" style="margin-bottom:0.4rem;">General</div>
      ${NUMBER_FIELDS.map((f) => `<div class="row" style="margin-bottom:0.4rem;">
        <label for="cfg-${f.key}" style="flex:1;">${esc(f.label)}</label>
        ${numberInput("cfg-" + f.key, config[f.key], f)}
        <span class="err" id="err-${f.key}" style="display:none;"></span></div>`).join("")}
    </div>`);

    sections.push(`<div>
      <div class="label muted" style="margin-bottom:0.4rem;">Type policies</div>
      ${TYPES.map((t) => `<div class="row" style="margin-bottom:0.4rem;">
        <label for="cfg-type-${t}" style="flex:1;">${esc(t)}</label>
        <select id="cfg-type-${t}">
          ${["auto", "include", "exclude"].map((p) =>
            `<option value="${p}" ${(typePolicies[t] ?? defaultTypePolicy(t)) === p ? "selected" : ""}>${p}</option>`).join("")}
          </select></div>`).join("")}
    </div>`);

    // Per-disk policies: one row per disk seen in the current snapshot plus
    // any configured overrides for disks not currently present.
    const knownIds = new Set((state.snapshot?.disks ?? []).map((d) => d.id));
    const configuredIds = Object.keys(diskPolicies);
    const allIds = [
      ...(state.snapshot?.disks ?? []).map((d) => ({ id: d.id, name: d.name })),
      ...configuredIds.filter((id) => !knownIds.has(id)).map((id) => ({ id, name: id })),
    ];
    const diskRows = allIds.length === 0
      ? `<div class="muted">No disks detected yet; overrides can still be configured via config.json.</div>`
      : allIds.map(({ id, name }) => `<div class="row" style="margin-bottom:0.4rem;">
          <label for="cfg-disk-${esc(id)}" style="flex:1;" title="${esc(id)}">${esc(name)}
            <span class="muted">${el("show-ids").checked ? esc(id) : ""}</span></label>
          <select id="cfg-disk-${esc(id)}" data-disk-id="${esc(id)}">
            ${["auto", "include", "exclude"].map((p) =>
              `<option value="${p}" ${(diskPolicies[id] ?? "auto") === p ? "selected" : ""}>${p}</option>`).join("")}
          </select></div>`).join("");
    sections.push(`<div>
      <div class="label muted" style="margin-bottom:0.4rem;">Per-disk policies (keyed by stable Unraid ID)</div>
      ${diskRows}
    </div>`);

    target.innerHTML = sections.join("");
    statusEl.innerHTML = state.configError
      ? `<span class="err">Config file problem (last-good config kept): ${esc(state.configError)}</span>`
      : "";
    updateSaveButton();
  }

  // ---------------------------------------------------------------------
  // Model sync + validation
  // ---------------------------------------------------------------------

  /// Read the current form inputs into state.model (preserving unsaved
  /// edits across re-renders). Returns the validation result.
  function syncFormToModel() {
    if (!state.model) return { valid: true, errors: [] };
    const errors = [];
    for (const field of NUMBER_FIELDS) {
      const input = el("cfg-" + field.key);
      const errorEl = el("err-" + field.key);
      if (!input) continue;
      const raw = input.value.trim();
      const value = raw === "" ? NaN : Number(raw);
      let error = null;
      if (!Number.isFinite(value)) error = "enter a number";
      else if (value < field.min || value > field.max)
        error = `must be between ${field.min} and ${field.max}`;
      if (errorEl) {
        errorEl.textContent = error ?? "";
        errorEl.style.display = error ? "inline" : "none";
      }
      if (error) errors.push(`${field.label}: ${error}`);
      else state.model[field.key] = value;
    }
    state.model.type_policies = state.model.type_policies ?? {};
    for (const type of TYPES) {
      const select = el("cfg-type-" + type);
      if (!select) continue;
      if (select.value === defaultTypePolicy(type)) delete state.model.type_policies[type];
      else state.model.type_policies[type] = select.value;
    }
    state.model.disk_policies = state.model.disk_policies ?? {};
    document.querySelectorAll("select[data-disk-id]").forEach((select) => {
      const id = select.dataset.diskId;
      if (select.value === "auto") delete state.model.disk_policies[id];
      else state.model.disk_policies[id] = select.value;
    });
    if (Object.keys(state.model.disk_policies).length === 0) delete state.model.disk_policies;
    if (Object.keys(state.model.type_policies).length === 0) delete state.model.type_policies;
    return { valid: errors.length === 0, errors };
  }

  function updateSaveButton() {
    const button = el("save-btn");
    const dirtyEl = el("dirty-indicator");
    if (!button) return;
    const blocked = state.configLoadFailed || !state.model || state.saveInProgress;
    button.disabled = blocked || !state.dirty;
    if (dirtyEl) {
      dirtyEl.textContent = state.dirty ? "unsaved changes" : "";
      dirtyEl.className = "muted";
    }
  }

  function markDirty() {
    state.dirty = true;
    updateSaveButton();
  }

  // ---------------------------------------------------------------------
  // Loading
  // ---------------------------------------------------------------------

  async function loadConfig() {
    try {
      const result = await fetchPluginData("/config");
      if (result == null || result.config == null) {
        throw new Error("the plugin's /config endpoint did not return a configuration");
      }
      // P1-04 defense: the effective config must carry every managed numeric
      // field. A missing field would render as a blank input that a save
      // could turn into zero — treat it as a load failure instead.
      const missing = NUMBER_FIELDS.filter(
        (f) => typeof result.config[f.key] !== "number",
      );
      if (missing.length > 0) {
        throw new Error(
          `configuration is incomplete (missing: ${missing.map((f) => f.key).join(", ")})`,
        );
      }
      state.model = result.config;
      state.configError = result.error ?? null;
      state.configLoadFailed = false;
      state.dirty = false;
    } catch (err) {
      state.model = null;
      state.configLoadFailed = true;
      state.configError = null;
      state.dirty = false;
      console.error("Failed to load plugin config:", err);
    }
    renderConfigForm();
  }

  async function loadSnapshot() {
    try {
      const result = await fetchPluginData("/snapshot");
      if (result == null) {
        state.snapshot = null;
        state.snapshotError =
          "The plugin's data endpoint did not respond. Check that the plugin " +
          "is running and that the data proxy port in manifest.toml matches " +
          "the plugin's --http-port (default 8797).";
      } else {
        state.snapshot = result;
        state.snapshotError = null;
      }
    } catch (err) {
      state.snapshot = null;
      state.snapshotError =
        "CoolerControl did not relay the plugin's data endpoint. " +
        `(No response from the parent window — ${err}.) Reload this page; if it persists, check the CoolerControl web UI.`;
      console.error("Failed to load snapshot:", err);
    }
    renderTelemetry();
  }

  // ---------------------------------------------------------------------
  // Saving
  // ---------------------------------------------------------------------

  async function saveConfig() {
    if (state.saveInProgress || state.configLoadFailed || !state.model) return;
    const { valid, errors } = syncFormToModel();
    if (!valid) {
      el("save-status").innerHTML =
        `<span class="err">Not saved — fix these first: ${esc(errors.join("; "))}</span>`;
      return;
    }
    state.saveInProgress = true;
    updateSaveButton();
    el("save-status").innerHTML = `<span class="muted">Saving…</span>`;

    const next = structuredClone(state.model);

    // Ask the parent (CoolerControl) to persist the config. The relay does
    // not echo a requestId for configSaved, so match on type only — saves
    // are serialized by saveInProgress, so exactly one is in flight.
    let savedConfirmed = false;
    try {
      const reply = await bridge.request("configSaved", { type: "saveConfig", body: next }, {
        timeoutMs: 5000,
        attempts: 1,
      });
      savedConfirmed = reply.body != null;
      if (!savedConfirmed) {
        throw new Error("CoolerControl reported the save as failed");
      }
    } catch (err) {
      state.saveInProgress = false;
      updateSaveButton();
      el("save-status").innerHTML =
        `<span class="err">Save failed: ${esc(String(err?.message ?? err))}</span>`;
      return;
    }

    // CoolerControl wrote config.json; the plugin applies it on its next
    // refresh tick. Confirm by polling /config until the effective config
    // matches.
    const deadline = Date.now() + 15_000;
    let applied = false;
    while (Date.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, 1000));
      try {
        const result = await fetchPluginData("/config");
        if (result && result.config && configMatches(result.config, next)) {
          applied = true;
          break;
        }
      } catch { /* keep polling */ }
    }

    state.saveInProgress = false;
    if (applied) {
      state.model = next;
      state.dirty = false;
      el("save-status").innerHTML = `<span class="ok-badge">Configuration applied by the plugin.</span>`;
    } else if (savedConfirmed) {
      el("save-status").innerHTML =
        `<span class="muted">Saved to config.json. The plugin will apply it on its ` +
        `next refresh tick — reload this page later to verify.</span>`;
    } else {
      el("save-status").innerHTML =
        `<span class="err">The save was not confirmed. Check CoolerControl for an ` +
        `error, then reload this page.</span>`;
    }
    renderConfigForm();
  }

  /// Shallow comparison of the fields the editor manages.
  function configMatches(a, b) {
    const keys = [
      ...NUMBER_FIELDS.map((f) => f.key),
      "type_policies",
      "disk_policies",
    ];
    return keys.every((key) => JSON.stringify(a[key] ?? null) === JSON.stringify(b[key] ?? null));
  }

  // ---------------------------------------------------------------------
  // Wiring
  // ---------------------------------------------------------------------

  function wireEvents() {
    el("refresh-btn").addEventListener("click", () => { loadSnapshot(); });
    el("reload-config-btn").addEventListener("click", () => { loadConfig(); });
    el("show-ids").addEventListener("change", () => {
      // Sync edits into the model before rebuilding, so toggling never
      // discards unsaved changes (P2-05).
      syncFormToModel();
      renderDisks();
      renderConfigForm();
    });
    el("auto-refresh").addEventListener("change", (event) => {
      if (event.target.checked) {
        // Telemetry only — the config form is never rebuilt here (P2-05).
        state.autoTimer = setInterval(loadSnapshot, 5000);
      } else if (state.autoTimer) {
        clearInterval(state.autoTimer);
        state.autoTimer = null;
      }
    });
    el("save-btn").addEventListener("click", saveConfig);
    el("config-form").addEventListener("input", (event) => {
      if (event.target.matches("input, select")) markDirty();
    });
    el("config-form").addEventListener("change", (event) => {
      if (event.target.matches("input, select")) markDirty();
    });
  }

  async function init() {
    wireEvents();
    // Style/theme requests are cosmetic: fire-and-forget, never gating.
    requestParentStyles();
    await Promise.all([loadConfig(), loadSnapshot()]);
  }

  // ---------------------------------------------------------------------
  // Entry point + testable surface
  // ---------------------------------------------------------------------

  // init() runs as soon as the script loads (the page is self-contained and
  // has no external bootstrapper). The promise is exposed so browser-level
  // tests can await the first load; the browser itself never needs it.
  const initPromise = init();

  const api = {
    state,
    init,
    initPromise,
    loadConfig,
    loadSnapshot,
    saveConfig,
    renderTelemetry,
    renderConfigForm,
    syncFormToModel,
    configMatches,
    bridge,
    fetchPluginData,
    NUMBER_FIELDS,
    TYPES,
  };
  if (typeof window !== "undefined") window.unraidSensorsUi = api;
  if (typeof module !== "undefined" && module.exports) module.exports = api;
})();
