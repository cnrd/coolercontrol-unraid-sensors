// SPDX-License-Identifier: GPL-3.0-or-later
//
// Full-stack integration test for the unraid-sensors plugin UI in a real
// browser (Playwright), against the harness server (server.mjs) that
// reproduces CoolerControl's sandboxed-iframe serving + session auth, and the
// real plugin binary's data proxy.
//
// Verifies the deployed page: initializes, retrieves telemetry, renders the
// effective configuration, and saves validated settings (the independent
// review's requirement). See README.md for how to run it.
//
// This module exports runIntegration(); run.mjs is the standalone runner.

import { chromium, firefox } from "playwright";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";

const ENGINE = process.env.ENGINE ?? "chromium";

async function runIntegration({ baseURL, stateDir }) {
  const results = [];
  const record = (name, fn) =>
    fn().then(
      () => {
        results.push({ name, ok: true });
      },
      (err) => {
        results.push({ name, ok: false, error: String(err?.message ?? err) });
      },
    );

  const browser = await (ENGINE === "firefox" ? firefox : chromium).launch();
  const context = await browser.newContext();
  const page = await context.newPage();

  const iframeConsole = [];
  const pageConsole = [];
  page.on("console", (msg) => {
    if (msg.type() === "error" || msg.type() === "warning")
      pageConsole.push(`[${msg.type()}] ${msg.text()}`);
  });
  page.on("pageerror", (err) => pageConsole.push(`[pageerror] ${err}`));

  await page.goto(`${baseURL}/`, { waitUntil: "load" });
  const frame = page.frames().find((f) => f.url().includes("/ui/index.html"));
  if (frame) {
    frame.on("console", (msg) => iframeConsole.push(`[${msg.type()}] ${msg.text()}`));
    frame.on("pageerror", (err) => iframeConsole.push(`[pageerror] ${err}`));
  }
  const frameLocator = page.frameLocator("#plugin-iframe");

  // 1. The page initializes (not frozen on the initial "loading…").
  await record("page initializes: telemetry header renders", async () => {
    await frameLocator.locator("#subtitle").filter({ hasNotText: "loading" }).waitFor({ timeout: 20_000 });
    const subtitle = await frameLocator.locator("#subtitle").textContent();
    assert.match(subtitle, /unraid-sensors v\d/, `subtitle must name the plugin, got: ${subtitle}`);
    const badge = await frameLocator.locator("#health-badge").textContent();
    assert.ok(["ok", "warning", "error"].includes(badge.trim()), `health badge, got: ${badge}`);
  });

  // 2. Telemetry retrieved from the real plugin's data proxy.
  await record("telemetry: disk table renders from the live plugin", async () => {
    const table = await frameLocator.locator("#disk-table").textContent();
    assert.match(table, /disk1/, `disk table must list fixture disks, got: ${table.slice(0, 200)}`);
    assert.match(table, /°C|—/, "temperature column must render");
  });

  await record("telemetry: synthetic state sensors render", async () => {
    const synthetic = await frameLocator.locator("#synthetic-state").textContent();
    assert.match(synthetic, /parity-state/);
    assert.match(synthetic, /array-state/);
  });

  await record("telemetry: no unhandled errors in the plugin iframe", async () => {
    const fatal = iframeConsole.filter((l) => l.startsWith("[pageerror]") || l.includes("Uncaught"));
    assert.deepEqual(fatal, [], `iframe console errors: ${iframeConsole.join(" | ")}`);
  });

  // 3. Effective configuration renders (values filled, never blank).
  await record("config: effective values render in every numeric field", async () => {
    for (const key of [
      "refresh_interval_seconds",
      "stale_after_seconds",
      "standby_temp",
      "wake_grace_margin_seconds",
    ]) {
      const input = frameLocator.locator(`#cfg-${key}`);
      await input.waitFor({ timeout: 5_000 });
      const value = await input.inputValue();
      assert.notEqual(value, "", `${key} must not be blank`);
      assert.ok(Number.isFinite(Number(value)), `${key} must be numeric, got: ${value}`);
    }
    const status = await frameLocator.locator("#config-status").textContent();
    assert.doesNotMatch(status, /could not be loaded/i);
  });

  // 4. Save flow: validation blocks bad input; a valid save persists and the
  //    plugin applies it (verified through the real plugin's /config).
  await record("save: out-of-range input is blocked with a visible error", async () => {
    const input = frameLocator.locator("#cfg-refresh_interval_seconds");
    await input.fill("0");
    await frameLocator.locator("#save-btn").click();
    const status = await frameLocator.locator("#save-status").textContent();
    assert.match(status, /Not saved/i, `expected validation message, got: ${status}`);
    await input.fill("5");
  });

  await record("save: valid save persists through the daemon API and is applied", async () => {
    const input = frameLocator.locator("#cfg-standby_temp");
    await input.fill("7.5");
    await frameLocator.locator("#save-btn").click();
    await frameLocator
      .locator("#save-status")
      .filter({ hasText: /applied|Saved to config/i })
      .waitFor({ timeout: 30_000 });
    const status = await frameLocator.locator("#save-status").textContent();
    assert.match(status, /applied|Saved to config/i);

    // The daemon-side config file must carry the new value (the real data
    // path: iframe -> postMessage relay -> PUT /plugins/{id}/config).
    const saved = JSON.parse(readFileSync(path.join(stateDir, "config.json"), "utf8"));
    assert.equal(saved.standby_temp, 7.5, "config.json on disk must carry the saved value");
  });

  await record("save: applied config is reflected in a fresh page load", async () => {
    await page.reload({ waitUntil: "load" });
    const fl2 = page.frameLocator("#plugin-iframe");
    await fl2.locator("#cfg-standby_temp").waitFor({ timeout: 20_000 });
    const value = await fl2.locator("#cfg-standby_temp").inputValue();
    assert.equal(Number(value), 7.5, `reloaded page must show the applied value, got: ${value}`);
  });

  await browser.close();
  return { results, pageConsole, iframeConsole };
}

export { runIntegration };

// Standalone: `node integration.mjs` (BASE must point at a running harness).
if (process.argv[1] && import.meta.url === `file://${path.resolve(process.argv[1])}`) {
  const { results, pageConsole, iframeConsole } = await runIntegration({
    baseURL: process.env.BASE ?? "http://127.0.0.1:8099",
    stateDir: process.env.STATE_DIR ?? "/tmp",
  });
  let failed = 0;
  console.log(`\n=== Integration test results (${ENGINE}) ===`);
  for (const r of results) {
    console.log(`${r.ok ? "PASS" : "FAIL"}  ${r.name}${r.ok ? "" : `\n      ${r.error}`}`);
    if (!r.ok) failed++;
  }
  console.log(`\n${results.length - failed}/${results.length} passed`);
  if (iframeConsole.length) console.log("\nIframe console:\n" + iframeConsole.slice(0, 15).map((l) => "  " + l).join("\n"));
  if (pageConsole.length) console.log("\nParent console:\n" + pageConsole.slice(0, 10).map((l) => "  " + l).join("\n"));
  process.exit(failed > 0 ? 1 : 0);
}
