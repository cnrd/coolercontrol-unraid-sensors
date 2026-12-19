// SPDX-License-Identifier: GPL-3.0-or-later
//
// Standalone runner for the full-stack integration test: builds/locates the
// plugin binary, starts it against the test fixtures, starts the harness
// server (CoolerControl serving + auth reproduction), runs the Playwright
// integration test in a real browser, and tears everything down.
//
// Usage: node run.mjs            (ENGINE=chromium|firefox, optional)
// Prereqs: `npm install` and `npx playwright install chromium` (see README).

import { spawn, execFileSync } from "node:child_process";
import { mkdirSync, copyFileSync, rmSync, existsSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { tmpdir } from "node:os";
import { createHarnessServer } from "./server.mjs";
import { runIntegration } from "./integration.mjs";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const REPO = path.resolve(HERE, "../..");
const BINARY = process.env.PLUGIN_BIN ?? path.join(REPO, "target", "release", "unraid-sensors");
const FIXTURES = path.join(REPO, "tests", "fixtures");
const PORT = Number(process.env.PORT ?? 8099);
const PLUGIN_PORT = Number(process.env.PLUGIN_PORT ?? 8797);
const STATE_DIR = path.join(tmpdir(), `unraid-sensors-it-${process.pid}`);
const SOCKET = path.join(STATE_DIR, "plugin.sock");

function log(msg) {
  console.error(`[integration] ${msg}`);
}

// 1. Ensure the plugin binary exists (build the native release if missing).
if (!existsSync(BINARY)) {
  log("plugin binary not found; building with cargo (this may take a moment) ...");
  execFileSync("cargo", ["build", "--release"], { cwd: REPO, stdio: "inherit" });
}

// 2. Prepare the fixture state directory.
rmSync(STATE_DIR, { recursive: true, force: true });
mkdirSync(STATE_DIR, { recursive: true });
copyFileSync(path.join(FIXTURES, "disks_normal.ini"), path.join(STATE_DIR, "disks.ini"));
copyFileSync(path.join(FIXTURES, "var_normal.ini"), path.join(STATE_DIR, "var.ini"));
copyFileSync(path.join(FIXTURES, "devs_unassigned.ini"), path.join(STATE_DIR, "devs.ini"));

// 3. Start the real plugin binary against the fixtures.
const plugin = spawn(
  BINARY,
  [
    "--disks-ini", path.join(STATE_DIR, "disks.ini"),
    "--var-ini", path.join(STATE_DIR, "var.ini"),
    "--devs-ini", path.join(STATE_DIR, "devs.ini"),
    "--socket", SOCKET,
    "--http-port", String(PLUGIN_PORT),
    "--config", path.join(STATE_DIR, "config.json"),
  ],
  { stdio: ["ignore", "pipe", "pipe"] },
);
plugin.stdout.on("data", () => {});
plugin.stderr.on("data", () => {});

// Wait for the plugin's data proxy to come up.
async function waitForPlugin(timeoutMs = 10_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(`http://127.0.0.1:${PLUGIN_PORT}/health`);
      if (res.ok) return true;
    } catch {
      /* not up yet */
    }
    await new Promise((r) => setTimeout(r, 200));
  }
  return false;
}

// 4. Start the harness server (explicit options; not env-timing dependent).
const server = createHarnessServer({
  stateDir: STATE_DIR,
  pluginData: `http://127.0.0.1:${PLUGIN_PORT}`,
  auth: true,
});
await new Promise((resolve) => server.listen(PORT, "127.0.0.1", resolve));
log(`harness server on http://127.0.0.1:${PORT} (AUTH=1)`);

let exitCode = 0;
try {
  if (!(await waitForPlugin())) {
    throw new Error(`plugin did not become healthy on port ${PLUGIN_PORT}`);
  }
  log("plugin healthy; running integration test ...");
  const { results, pageConsole, iframeConsole } = await runIntegration({
    baseURL: `http://127.0.0.1:${PORT}`,
    stateDir: STATE_DIR,
  });

  let failed = 0;
  console.log(`\n=== Integration test results ===`);
  for (const r of results) {
    console.log(`${r.ok ? "PASS" : "FAIL"}  ${r.name}${r.ok ? "" : `\n      ${r.error}`}`);
    if (!r.ok) failed++;
  }
  console.log(`\n${results.length - failed}/${results.length} passed`);
  if (iframeConsole.length) {
    console.log("\nIframe console (first 15):");
    for (const l of iframeConsole.slice(0, 15)) console.log("  " + l);
  }
  if (pageConsole.length) {
    console.log("\nParent-page console (errors/warnings):");
    for (const l of pageConsole.slice(0, 10)) console.log("  " + l);
  }
  exitCode = failed > 0 ? 1 : 0;
} catch (err) {
  console.error(`\nintegration run failed: ${err?.stack ?? err}`);
  exitCode = 1;
} finally {
  server.close();
  plugin.kill("SIGTERM");
  rmSync(STATE_DIR, { recursive: true, force: true });
}

process.exit(exitCode);
