#!/usr/bin/env node
// SPDX-License-Identifier: GPL-3.0-or-later
//
// Inlines plugin-files/ui/app.js into plugin-files/ui/index.html so the
// plugin UI ships as a single self-contained file.
//
// Why: CoolerControl loads a plugin's index.html in an iframe sandboxed with
// allow-scripts only (no allow-same-origin). The frame therefore has an
// opaque origin, and its subresource requests do not carry the session
// cookie — the daemon's session-gated plugin-file route answers them 401, so
// an external <script src="app.js"> never executes and the page stays on its
// initial "loading…" state. Inlining the script removes the external request
// entirely. (cc-plugin-lib.js is public and would still load, but the plugin
// no longer uses its helpers; see app.js for why.)
//
// Source of truth: plugin-files/ui/app.js. The block between the
// APP_JS:BEGIN / APP_JS:END markers in index.html is generated — do not edit
// it by hand. Run `node scripts/inline-plugin-ui.mjs` after changing app.js,
// or `--check` in CI to verify index.html is in sync.

import { readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const APP_JS = path.join(ROOT, "plugin-files", "ui", "app.js");
const INDEX_HTML = path.join(ROOT, "plugin-files", "ui", "index.html");

const BEGIN = "<!-- APP_JS:BEGIN -->";
const END = "<!-- APP_JS:END -->";

const appJs = readFileSync(APP_JS, "utf8");
const indexHtml = readFileSync(INDEX_HTML, "utf8");

const beginIdx = indexHtml.indexOf(BEGIN);
const endIdx = indexHtml.indexOf(END);
if (beginIdx === -1 || endIdx === -1 || endIdx < beginIdx) {
  console.error(
    `error: ${BEGIN} / ${END} markers not found (or out of order) in index.html`,
  );
  process.exit(1);
}

const generated =
  indexHtml.slice(0, beginIdx + BEGIN.length) +
  "\n<script>\n" +
  appJs.replace(/\s+$/, "") +
  "\n</script>\n" +
  indexHtml.slice(endIdx);

if (process.argv.includes("--check")) {
  if (generated !== indexHtml) {
    console.error(
      "error: index.html is out of sync with app.js — run: node scripts/inline-plugin-ui.mjs",
    );
    process.exit(1);
  }
  console.log("index.html is in sync with app.js");
} else {
  writeFileSync(INDEX_HTML, generated);
  console.log("Inlined app.js into plugin-files/ui/index.html");
}
