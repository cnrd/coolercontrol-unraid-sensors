// SPDX-License-Identifier: GPL-3.0-or-later
//
// Harness server that reproduces CoolerControl 5.2.0's plugin serving
// pipeline for full-stack integration testing in a real browser:
//
//   - the plugin iframe with sandbox="allow-scripts" (opaque origin),
//   - the daemon's exact plugin CSP on every plugin file,
//   - ServeFile-style extension MIME types,
//   - the parent relay logic transcribed from coolercontrol-ui's
//     usePluginIframe.ts + DaemonClient (config load/save, pluginFetch),
//   - the session-cookie auth the daemon applies to plugin UI files, data
//     proxy, and config routes (AUTH=1), which is what makes a sandboxed
//     frame's subresource requests fail unless the page is self-contained,
//   - a data-proxy route forwarding to the real plugin's local HTTP proxy.
//
// Run via run.mjs (starts the plugin binary + this server, then the tests).
//
// Environment:
//   PORT        listen port (default 8099)
//   HOST        bind address (default 127.0.0.1)
//   AUTH        "1" to require the session cookie (default "1")
//   REPO        repository root (default: resolved relative to this file)
//   STATE_DIR   directory for the simulated config.json (default <tmp>)
//   PLUGIN_DATA plugin data-proxy base URL (default http://127.0.0.1:8797)

import { createServer } from "node:http";
import { readFileSync, mkdirSync, writeFileSync, existsSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { tmpdir } from "node:os";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const REPO = process.env.REPO ?? path.resolve(HERE, "../..");
const PLUGIN_ID = "unraid-sensors";
const PORT = Number(process.env.PORT ?? 8099);
const HOST = process.env.HOST ?? "127.0.0.1";
const AUTH = (process.env.AUTH ?? "1") === "1";
const SESSION_COOKIE = "cc=harness-session-1";
const SESSION_COOKIE_HEADER =
  "cc=harness-session-1; HttpOnly; SameSite=Strict; Path=/";

// Exact constant from coolercontrold/daemon/src/api/plugins.rs (5.2.0).
const PLUGIN_CSP =
  "default-src 'none'; " +
  "script-src 'self' 'unsafe-inline'; " +
  "style-src 'self' 'unsafe-inline'; " +
  "img-src 'self' data: blob:; " +
  "connect-src 'none'; " +
  "font-src 'self' data:; " +
  "frame-ancestors 'self'; " +
  "object-src 'none'; " +
  "base-uri 'none'; " +
  "form-action 'none'; " +
  "sandbox allow-scripts";

const MIME = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript",
  ".css": "text/css",
  ".json": "application/json",
};

// Realistic CoolerControl themes (values are "r g b" triplets, exactly what
// the parent's customStyle relay sends). dark matches the reviewer's observed
// backgrounds; light is Gruvbox Light. Used to verify the plugin CSS applies
// the theme foreground tokens in both variants.
export const THEMES = {
  dark: {
    "--colors-accent": "77 140 255",
    "--colors-accent-gradient-to": "255 33 255",
    "--colors-bg-one": "27 30 35",
    "--colors-bg-two": "44 49 60",
    "--colors-border-one": "60 65 75",
    "--colors-text-color": "230 230 230",
    "--colors-text-color-secondary": "150 155 165",
    "--colors-success": "61 220 132",
    "--colors-warning": "255 193 77",
    "--colors-error": "255 107 107",
    "--colors-info": "77 163 255",
    "--colors-surface-hover": "52 58 70",
  },
  light: {
    "--colors-accent": "7 102 120",
    "--colors-accent-gradient-to": "143 63 113",
    "--colors-bg-one": "251 241 199",
    "--colors-bg-two": "235 219 178",
    "--colors-border-one": "213 196 161",
    "--colors-text-color": "60 56 54",
    "--colors-text-color-secondary": "124 111 100",
    "--colors-success": "121 116 14",
    "--colors-warning": "143 95 10",
    "--colors-error": "157 0 6",
    "--colors-info": "7 102 120",
    "--colors-surface-hover": "225 210 170",
  },
};

function send(res, status, headers, body) {
  res.writeHead(status, headers);
  res.end(body);
}

function unauthorized(res) {
  send(res, 401, { "content-type": "application/json" }, '{"error":"Invalid Credentials"}');
}

function pluginFile(res, filePath, { noCache = false } = {}) {
  let body;
  try {
    body = readFileSync(filePath);
  } catch {
    return send(res, 404, { "content-type": "application/json" }, '{"error":"not found"}');
  }
  const headers = {
    "content-type": MIME[path.extname(filePath)] ?? "application/octet-stream",
    "content-security-policy": PLUGIN_CSP,
  };
  if (noCache) headers["cache-control"] = "no-cache";
  send(res, 200, headers, body);
}

// ---------------------------------------------------------------------------
// Integration parent page: sandboxed iframe + faithful relay
// (transcribed from coolercontrol-ui usePluginIframe.ts + DaemonClient)
// ---------------------------------------------------------------------------

const PARENT_HTML = `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>CoolerControl (harness)</title></head>
<body>
<div id="plugin-page">
  <iframe
    id="plugin-iframe"
    name="iframe-fullpage-${PLUGIN_ID}"
    src="/plugins/${PLUGIN_ID}/ui/index.html"
    style="width:100%;height:90vh;border:0;"
    sandbox="allow-scripts"
  >This browser does not support iframes.</iframe>
</div>
<script>
const pluginId = '${PLUGIN_ID}';
const iframeRef = document.getElementById('plugin-iframe');
const nullOriginTarget = '*';

window.__relay = { received: [], responded: [], errors: [] };
window.__harnessTheme = __HARNESS_THEME_JSON__;

const postToIframe = (type, body) => {
  iframeRef.contentWindow?.postMessage({ type, body }, nullOriginTarget);
  window.__relay.responded.push({ type });
};

const mainStyleLinkEl = () => '/harness-style.css';

// Exact transcriptions from pluginFetchValidation.ts
const PLUGIN_PATH_RE = /^\\/[A-Za-z0-9._~/-]*(\\?[A-Za-z0-9._~=&%\\/-]*)?(#[A-Za-z0-9._~/-]*)?$/;
function validatePluginFetchPath(p) {
  if (typeof p !== 'string' || !PLUGIN_PATH_RE.test(p)) return null;
  if (p.startsWith('//')) return null;
  const pathPart = p.split(/[?#]/, 1)[0];
  for (const segment of pathPart.split('/')) {
    if (segment === '..' || segment === '.') return null;
  }
  return p;
}
const ALLOWED_METHODS = new Set(['GET', 'POST']);
const ALLOWED_HEADER_NAMES = new Set(['content-type', 'authorization']);
function buildSafeOptions(options) {
  const safeOptions = { credentials: 'include' };
  if (options == null || typeof options !== 'object') return safeOptions;
  const opts = options;
  if (typeof opts.method === 'string' && ALLOWED_METHODS.has(opts.method.toUpperCase())) {
    safeOptions.method = opts.method.toUpperCase();
  }
  if (safeOptions.method === 'POST' && typeof opts.body === 'string') safeOptions.body = opts.body;
  if (opts.headers != null && typeof opts.headers === 'object' && !Array.isArray(opts.headers)) {
    const safeHeaders = {};
    for (const [key, value] of Object.entries(opts.headers)) {
      if (typeof value === 'string' && ALLOWED_HEADER_NAMES.has(key.toLowerCase())) {
        safeHeaders[key] = value;
      }
    }
    if (Object.keys(safeHeaders).length > 0) safeOptions.headers = safeHeaders;
  }
  return safeOptions;
}

const doPluginFetch = (safePath, safeOptions, requestId) => {
  const safePluginId = encodeURIComponent(pluginId);
  const url = new URL(window.location.origin);
  url.pathname = \`/plugins/\${safePluginId}/data\${safePath.split(/[?#]/, 1)[0]}\`;
  const queryMatch = safePath.match(/\\?([^#]*)/);
  if (queryMatch) url.search = queryMatch[1];
  const expectedPrefix = \`\${window.location.origin}/plugins/\${safePluginId}/data\`;
  const finalUrl = url.toString();
  if (finalUrl !== expectedPrefix &&
      !finalUrl.startsWith(expectedPrefix + '/') &&
      !finalUrl.startsWith(expectedPrefix + '?')) {
    return;
  }
  fetch(finalUrl, safeOptions)
    .then((r) => (r.ok ? r.json() : null))
    .catch(() => null)
    .then((body) => {
      iframeRef.contentWindow?.postMessage(
        { type: 'pluginFetchResponse', requestId, body },
        nullOriginTarget,
      );
    });
};

window.addEventListener('message', async (event) => {
  window.__relay.received.push({
    origin: event.origin, trusted: event.isTrusted, type: event.data?.type ?? null,
  });
  if (
    !event.isTrusted ||
    event.origin !== 'null' ||
    event.source == null ||
    event.source !== iframeRef.contentWindow ||
    event.data == null ||
    event.data.type == null
  ) {
    return;
  }
  switch (event.data.type) {
    case 'style':
      postToIframe('style', mainStyleLinkEl());
      break;
    case 'customStyle': {
      // The harness embeds the active theme (window.__harnessTheme); the real
      // CoolerControl parent reads THEME_CSS_VAR_NAMES off its own document.
      postToIframe('customStyle', window.__harnessTheme);
      break;
    }
    case 'loadConfig': {
      try {
        // DaemonClient.loadPluginConfig: GET /plugins/{id}/config; an empty
        // string response means no config file exists yet -> {}.
        const response = await fetch(\`/plugins/\${pluginId}/config\`);
        const data = await response.text();
        postToIframe('config', data.length === 0 ? {} : data);
      } catch (err) {
        window.__relay.errors.push(String(err));
      }
      break;
    }
    case 'saveConfig': {
      if (event.data.body == null) break;
      const newPluginConfig = event.data.body;
      try {
        // DaemonClient.savePluginConfig: PUT /plugins/{id}/config with the
        // config object as a JSON body; the daemon stores the raw body.
        const response = await fetch(\`/plugins/\${pluginId}/config\`, {
          method: 'PUT',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify(newPluginConfig),
        });
        postToIframe('configSaved', response.ok ? newPluginConfig : null);
      } catch (err) {
        window.__relay.errors.push(String(err));
        postToIframe('configSaved', null);
      }
      break;
    }
    case 'pluginFetch': {
      const { requestId, path, options } = event.data;
      if (typeof requestId !== 'string' || typeof path !== 'string') break;
      const safePath = validatePluginFetchPath(path);
      if (safePath == null) break;
      doPluginFetch(safePath, buildSafeOptions(options), requestId);
      break;
    }
  }
});
</script>
</body>
</html>`;

// ---------------------------------------------------------------------------
// Request routing
// ---------------------------------------------------------------------------

async function readBody(req) {
  const chunks = [];
  for await (const chunk of req) chunks.push(chunk);
  return Buffer.concat(chunks);
}

export function createHarnessServer(options = {}) {
  // Resolved per-call (not at import time) so the runner can pass explicit
  // values after this module has been loaded.
  const stateDir = options.stateDir ?? process.env.STATE_DIR ?? path.join(tmpdir(), "unraid-sensors-it");
  const pluginData = options.pluginData ?? process.env.PLUGIN_DATA ?? "http://127.0.0.1:8797";
  const auth = (options.auth ?? process.env.AUTH ?? "1") === "1";
  const theme = options.theme ?? THEMES.dark;
  const parentHtml = PARENT_HTML.replace("__HARNESS_THEME_JSON__", JSON.stringify(theme));
  const hasSession = (req) =>
    !auth ||
    (req.headers.cookie ?? "")
      .split(";")
      .some((c) => c.trim() === SESSION_COOKIE);

  return createServer(async (req, res) => {
    const url = new URL(req.url, `http://${HOST}:${PORT}`);
    const p = url.pathname;
    try {
      if (p === "/") {
        const headers = { "content-type": MIME[".html"] };
        if (auth) headers["set-cookie"] = SESSION_COOKIE_HEADER;
        return send(res, 200, headers, parentHtml);
      }
      if (p === "/harness-style.css") {
        return send(res, 200, { "content-type": MIME[".css"] }, ":root { --colors-accent: 66 135 245; }");
      }

      // Plugin UI files — daemon get_ui_files behaviour (session-gated).
      if (p.startsWith(`/plugins/${PLUGIN_ID}/ui/`)) {
        if (!hasSession(req)) return unauthorized(res);
        const rel = p.slice(`/plugins/${PLUGIN_ID}/ui/`.length);
        if (rel.includes("..") || rel.startsWith("/")) {
          return send(res, 400, { "content-type": "application/json" }, '{"error":"invalid path"}');
        }
        return pluginFile(res, path.join(REPO, "plugin-files/ui", rel), {
          noCache: rel.endsWith(".html"),
        });
      }

      // Daemon config endpoints (get_config / update_config equivalents).
      if (p === `/plugins/${PLUGIN_ID}/config`) {
        if (!hasSession(req)) return unauthorized(res);
        const configFile = path.join(stateDir, "config.json");
        if (req.method === "PUT") {
          const body = await readBody(req);
          JSON.parse(body.toString("utf8"));
          mkdirSync(stateDir, { recursive: true });
          writeFileSync(configFile, body);
          return send(res, 200, { "content-type": "text/plain" }, "");
        }
        if (!existsSync(configFile)) {
          // The daemon returns an empty string when no config file exists.
          return send(res, 200, { "content-type": "text/plain; charset=utf-8" }, "");
        }
        return send(res, 200, { "content-type": "text/plain; charset=utf-8" }, readFileSync(configFile, "utf8"));
      }

      // Data proxy — strips /plugins/{id}/data and forwards the remainder to
      // the real plugin's local proxy (daemon proxy_plugin_data behaviour).
      if (p.startsWith(`/plugins/${PLUGIN_ID}/data/`)) {
        if (!hasSession(req)) return unauthorized(res);
        const target = pluginData + p.slice(`/plugins/${PLUGIN_ID}/data`.length);
        try {
          const upstream = await fetch(target, { method: req.method });
          const body = Buffer.from(await upstream.arrayBuffer());
          return send(res, upstream.status, {
            "content-type": upstream.headers.get("content-type") ?? "application/octet-stream",
            "content-security-policy": PLUGIN_CSP,
          }, body);
        } catch {
          return send(res, 502, { "content-type": "application/json" }, '{"error":"plugin unreachable"}');
        }
      }

      return send(res, 404, { "content-type": "application/json" }, '{"error":"not found"}');
    } catch (err) {
      return send(res, 500, { "content-type": "application/json" }, JSON.stringify({ error: String(err) }));
    }
  });
}

// Direct execution: `node server.mjs` (run.mjs normally starts it instead).
if (process.argv[1] && fileURLToPath(import.meta.url) === path.resolve(process.argv[1])) {
  mkdirSync(process.env.STATE_DIR ?? path.join(tmpdir(), "unraid-sensors-it"), { recursive: true });
  createHarnessServer().listen(PORT, HOST, () => {
    console.log(`harness server on http://${HOST}:${PORT} (AUTH=${AUTH ? 1 : 0})`);
  });
}
