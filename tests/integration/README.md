# Full-stack plugin UI integration tests

These tests verify the **deployed** plugin UI end to end in a **real browser**
(Playwright Chromium/Firefox), which the jsdom tests in `tests/ui/` cannot:
asset serving, the sandboxed-iframe origin model, the daemon's session auth,
and the parent-window relay that carries all plugin data.

## What it reproduces

CoolerControl loads a plugin's `index.html` in an iframe sandboxed with
`allow-scripts` only (no `allow-same-origin`). The frame therefore has an
opaque origin, and:

- the iframe `src` navigation (index.html) carries the session cookie, but
- **subresource requests from the frame do not** — so the daemon's
  session-gated plugin-file route answers an external `app.js` with **401**,
  and the page would freeze on its initial "loading…" state.

This is exactly why the plugin UI is a **single self-contained `index.html`**
(see `scripts/inline-plugin-ui.mjs`). The harness reproduces this pipeline:

- `server.mjs` — the daemon's plugin serving (exact CSP, MIME types,
  `sandbox="allow-scripts"` iframe, session-cookie auth) **and** the parent
  relay transcribed from CoolerControl's `usePluginIframe.ts` + `DaemonClient`
  (config load/save, `pluginFetch` data proxy).
- `run.mjs` — starts the **real plugin binary** against `tests/fixtures/`,
  starts the harness, runs the test, tears down.
- `integration.mjs` — the assertions: the page initializes, retrieves
  telemetry, renders effective configuration, and saves validated settings.

## Run it

```sh
cd tests/integration
npm install
npx playwright install chromium   # one-time browser download
node run.mjs                      # or: make test-integration
```

Optional environment:

- `ENGINE=firefox` — run in Firefox instead of Chromium
  (`npx playwright install firefox` first).
- `PLUGIN_BIN=/path/to/unraid-sensors` — use a specific binary (default:
  `target/release/unraid-sensors`, built on demand).
- `PORT` / `PLUGIN_PORT` — harness / plugin-data-proxy ports.

## Theme verification (`theme.mjs`)

`node theme.mjs` loads the page through the harness in a real CoolerControl
**dark and light** theme (real theme token values) and asserts the rendered
colors come from the theme tokens — body/title/table text, labels, selects,
`option`s, primary/secondary buttons (enabled + disabled), and `color-scheme`
— in both variants. This is the regression test for the "black text on dark
cards / black-on-black dropdowns" defect. The harness forwards the theme via
the `customStyle` relay and the plugin derives `--colors-accent-fg` /
`--colors-error-fg` and `color-scheme` itself (CoolerControl computes those in
the parent but does not relay them).

A pass looks like:

```
=== Integration test results ===
PASS  page initializes: telemetry header renders
PASS  telemetry: disk table renders from the live plugin
PASS  telemetry: synthetic state sensors render
PASS  telemetry: no unhandled errors in the plugin iframe
PASS  config: effective values render in every numeric field
PASS  save: out-of-range input is blocked with a visible error
PASS  save: valid save persists through the daemon API and is applied
PASS  save: applied config is reflected in a fresh page load

8/8 passed
```

## Note on scope

The harness reproduces CoolerControl 5.2.0's serving behaviour from its
source; it is not the live daemon. The final real-world check is loading the
plugin page in CoolerControl itself after deployment.
