// SPDX-License-Identifier: GPL-3.0-or-later
//
// Browser-level (jsdom) tests for the plugin UI config editor and telemetry
// rendering — remediation findings P1-04 (unsafe config editor), P2-04
// (silent data-proxy failures), P2-05 (refresh discards unsaved edits).
//
// Run:  cd tests/ui && npm install && node --test

import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { JSDOM } from "jsdom";

const UI_DIR = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  "../../plugin-files/ui",
);
const APP_JS = readFileSync(path.join(UI_DIR, "app.js"), "utf8");
const INDEX_HTML = readFileSync(path.join(UI_DIR, "index.html"), "utf8");

const CONFIG_FIXTURE = {
  refresh_interval_seconds: 5,
  stale_after_seconds: 900,
  standby_temp: 0.0,
  wake_grace_seconds: null,
  wake_grace_margin_seconds: 15,
  type_policies: {},
  disk_policies: {},
};

const SNAPSHOT_FIXTURE = {
  plugin: "unraid-sensors",
  version: "0.3.0",
  generated_at_unix: 1797700000,
  health: "ok",
  health_detail: null,
  stale_warning: null,
  config_error: null,
  inventory_notice: null,
  inventory_suspicious: null,
  parity_state: "inactive",
  poll_attributes: 30,
  md_state: "STARTED",
  fs_state: "Started",
  data_ok: true,
  inventory_error: null,
  standby_temp: 0.0,
  refresh_interval_seconds: 5,
  counts: { included: 1, unavailable: 0, excluded: 0 },
  disks: [
    {
      id: "SYNTH_A",
      name: "disk1",
      disk_type: "Data",
      device: "sdb",
      source: "array",
      state: "valid",
      temperature: 32.0,
      temperature_kind: "measured",
    },
  ],
  excluded: [],
  sources: [],
  synthetic: { parity: 0.0, array: 100.0 },
};

/**
 * Sets up the UI in jsdom with a simulated CoolerControl parent window.
 *
 * The plugin page talks to CoolerControl through the parent window's
 * postMessage relay (pluginFetch / saveConfig / style). Here we override
 * window.postMessage to capture what the plugin sends and dispatch the
 * replies the real parent would send. In jsdom window.parent === window,
 * and replies are dispatched with source = window so the plugin's
 * source-identity check (event.source === window.parent) accepts them.
 *
 * `options.configResponse` / `options.snapshotResponse` override the bodies
 * returned for /config and /snapshot; `options.saveBehavior` ("fail") makes
 * the save reply with configSaved null, as a refused save would.
 */
function setup(options = {}) {
  // Strip the inlined script block; APP_JS is evaluated separately so the
  // simulated parent is installed before the plugin code runs.
  const html = INDEX_HTML.replace(/<script[\s\S]*?<\/script>/g, "");
  const dom = new JSDOM(html, {
    runScripts: "outside-only",
    url: "http://localhost/",
  });
  const { window } = dom;
  window.structuredClone ??= structuredClone;

  const calls = { saves: [], configFetches: 0, snapshotFetches: 0 };
  let configPayload =
    options.configResponse !== undefined
      ? options.configResponse
      : { config: CONFIG_FIXTURE, error: null };
  const snapshotPayload =
    options.snapshotResponse !== undefined
      ? options.snapshotResponse
      : SNAPSHOT_FIXTURE;

  const respond = (data) =>
    window.dispatchEvent(new window.MessageEvent("message", { data, source: window }));

  window.postMessage = (msg) => {
    if (msg == null || typeof msg !== "object") return;
    if (msg.type === "pluginFetch") {
      let body = null;
      if (msg.path === "/config") {
        calls.configFetches++;
        body = configPayload;
      } else if (msg.path === "/snapshot") {
        calls.snapshotFetches++;
        body = snapshotPayload;
      }
      setTimeout(
        () => respond({ type: "pluginFetchResponse", requestId: msg.requestId, body }),
        0,
      );
    } else if (msg.type === "saveConfig") {
      calls.saves.push(msg.body);
      setTimeout(() => {
        if (options.saveBehavior === "fail") {
          respond({ type: "configSaved", body: null });
        } else {
          if (options.saveBehavior !== "unconfirmed") {
            configPayload = { config: msg.body, error: null };
          }
          respond({ type: "configSaved", body: msg.body });
        }
      }, 0);
    }
    // style / customStyle: the plugin treats these as fire-and-forget, so no
    // reply is required for these tests.
  };

  window.eval(APP_JS);
  return {
    window,
    api: window.unraidSensorsUi,
    calls,
    doc: window.document,
    setConfigPayload: (p) => {
      configPayload = p;
    },
  };
}

async function initUI(options) {
  const harness = setup(options);
  await harness.api.initPromise;
  return harness;
}

// ---------------------------------------------------------------------------
// P1-04: the editor renders effective values, never blanks
// ---------------------------------------------------------------------------

test("config form renders effective values (no blank inputs)", async () => {
  const { doc } = await initUI();
  for (const key of [
    "refresh_interval_seconds",
    "stale_after_seconds",
    "standby_temp",
    "wake_grace_margin_seconds",
  ]) {
    const input = doc.getElementById("cfg-" + key);
    assert.ok(input, `input for ${key} exists`);
    assert.notEqual(input.value, "", `${key} must not be blank`);
    assert.ok(
      Number.isFinite(Number(input.value)),
      `${key} must be numeric`,
    );
  }
});

test("incomplete config response disables saving instead of showing blanks", async () => {
  const { doc, api } = await initUI({
    configResponse: { config: { standby_temp: 3.0 }, error: null },
  });
  assert.equal(api.state.configLoadFailed, true);
  assert.equal(doc.getElementById("save-btn").disabled, true);
  const status = doc.getElementById("config-status").textContent;
  assert.match(status, /could not be loaded/i);
});

test("save is blocked on out-of-range values", async () => {
  const { doc, api, calls } = await initUI();
  doc.getElementById("cfg-refresh_interval_seconds").value = "0";
  await api.saveConfig();
  assert.equal(calls.saves.length, 0, "invalid save must not reach the daemon");
  const status = doc.getElementById("save-status").textContent;
  assert.match(status, /Not saved/i);
});

test("valid save persists edits and confirms application", async () => {
  const { doc, api, calls } = await initUI();
  doc.getElementById("cfg-standby_temp").value = "7.5";
  doc.getElementById("cfg-standby_temp").dispatchEvent(
    new doc.defaultView.Event("input", { bubbles: true }),
  );
  await api.saveConfig();
  assert.equal(calls.saves.length, 1);
  assert.equal(calls.saves[0].standby_temp, 7.5);
  // Untouched fields are preserved (the effective config is the base).
  assert.equal(calls.saves[0].refresh_interval_seconds, 5);
  assert.equal(calls.saves[0].stale_after_seconds, 900);
  const status = doc.getElementById("save-status").textContent;
  assert.match(status, /applied/i);
}, { timeout: 20_000 });

test("save failure is reported, not swallowed", async () => {
  const { doc, api, calls } = await initUI({ saveBehavior: "fail" });
  const input = doc.getElementById("cfg-standby_temp");
  input.value = "7.5";
  input.dispatchEvent(new doc.defaultView.Event("input", { bubbles: true }));
  await api.saveConfig();
  assert.equal(calls.saves.length, 1);
  const status = doc.getElementById("save-status").textContent;
  assert.match(status, /Save failed/i);
  // The button is usable again after the failure.
  assert.equal(doc.getElementById("save-btn").disabled, false);
});

test("config load failure disables saving and says why", async () => {
  const { doc, api } = await initUI({ configResponse: null });
  assert.equal(api.state.configLoadFailed, true);
  assert.equal(doc.getElementById("save-btn").disabled, true);
  assert.match(
    doc.getElementById("config-status").textContent,
    /could not be loaded/i,
  );
});

// ---------------------------------------------------------------------------
// P2-05: telemetry refresh and ID toggle never discard unsaved edits
// ---------------------------------------------------------------------------

test("telemetry refresh preserves unsaved config edits", async () => {
  const { doc, api } = await initUI();
  const input = doc.getElementById("cfg-standby_temp");
  input.value = "9";
  input.dispatchEvent(new doc.defaultView.Event("input", { bubbles: true }));
  assert.equal(api.state.dirty, true);

  await api.loadSnapshot(); // telemetry-only refresh
  assert.equal(
    doc.getElementById("cfg-standby_temp").value,
    "9",
    "unsaved edit must survive a telemetry refresh",
  );
  assert.equal(api.state.dirty, true, "dirty state must survive");
});

test("disk-ID toggle preserves unsaved config edits", async () => {
  const { doc, api } = await initUI();
  const input = doc.getElementById("cfg-standby_temp");
  input.value = "11";
  input.dispatchEvent(new doc.defaultView.Event("input", { bubbles: true }));

  const toggle = doc.getElementById("show-ids");
  toggle.checked = true;
  toggle.dispatchEvent(new doc.defaultView.Event("change", { bubbles: true }));

  assert.equal(
    doc.getElementById("cfg-standby_temp").value,
    "11",
    "unsaved edit must survive the ID toggle",
  );
  assert.equal(api.state.dirty, true);
});

// ---------------------------------------------------------------------------
// P2-04: data-proxy failures are meaningful, not silent
// ---------------------------------------------------------------------------

test("snapshot fetch failure shows an actionable error", async () => {
  const { doc } = await initUI({ snapshotResponse: null });
  const notices = doc.getElementById("notices").textContent;
  assert.match(notices, /data endpoint did not respond/i);
  assert.match(notices, /8797|proxy/i);
});

test("telemetry renders from the snapshot", async () => {
  const { doc } = await initUI();
  // Disk table shows the fixture disk with its measured temperature.
  const table = doc.getElementById("disk-table").textContent;
  assert.match(table, /disk1/);
  assert.match(table, /32/);
  // Synthetic state sensors render.
  const synthetic = doc.getElementById("synthetic-state").textContent;
  assert.match(synthetic, /parity-state/);
  assert.match(synthetic, /array-state/);
});