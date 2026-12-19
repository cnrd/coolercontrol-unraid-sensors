// SPDX-License-Identifier: GPL-3.0-or-later
//
// Theme verification for the plugin UI (real browser). Loads the deployed
// page through the harness in a real CoolerControl-style dark and light theme
// and asserts the rendered colors come from the theme tokens — not browser
// defaults. This is the regression test for the "black text on dark cards /
// black-on-black dropdowns" defect.
//
// Run via run.mjs (or: node theme.mjs). Prereqs: npm install + playwright.

import { chromium, firefox } from "playwright";
import { spawn, execFileSync } from "node:child_process";
import { mkdirSync, copyFileSync, rmSync, existsSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { tmpdir } from "node:os";
import { createHarnessServer, THEMES } from "./server.mjs";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const REPO = path.resolve(HERE, "../..");
const BINARY = process.env.PLUGIN_BIN ?? path.join(REPO, "target", "release", "unraid-sensors");
const FIXTURES = path.join(REPO, "tests", "fixtures");
const PLUGIN_PORT = Number(process.env.PLUGIN_PORT ?? 8897);
const ENGINE = process.env.ENGINE ?? "chromium";

const log = (m) => console.error(`[theme] ${m}`);
const tripletToRgb = (t) => {
  const [r, g, b] = String(t).trim().split(/\s+/).map(Number);
  return `rgb(${r}, ${g}, ${b})`;
};

if (!existsSync(BINARY)) {
  execFileSync("cargo", ["build", "--release"], { cwd: REPO, stdio: "inherit" });
}

const STATE_DIR = path.join(tmpdir(), `unraid-sensors-theme-${process.pid}`);
rmSync(STATE_DIR, { recursive: true, force: true });
mkdirSync(STATE_DIR, { recursive: true });
copyFileSync(path.join(FIXTURES, "disks_normal.ini"), path.join(STATE_DIR, "disks.ini"));
copyFileSync(path.join(FIXTURES, "var_normal.ini"), path.join(STATE_DIR, "var.ini"));
copyFileSync(path.join(FIXTURES, "devs_unassigned.ini"), path.join(STATE_DIR, "devs.ini"));

const plugin = spawn(
  BINARY,
  [
    "--disks-ini", path.join(STATE_DIR, "disks.ini"),
    "--var-ini", path.join(STATE_DIR, "var.ini"),
    "--devs-ini", path.join(STATE_DIR, "devs.ini"),
    "--socket", path.join(STATE_DIR, "plugin.sock"),
    "--http-port", String(PLUGIN_PORT),
    "--config", path.join(STATE_DIR, "config.json"),
  ],
  { stdio: ["ignore", "pipe", "pipe"] },
);
plugin.stdout.on("data", () => {});
plugin.stderr.on("data", () => {});

async function waitForPlugin(timeoutMs = 10_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(`http://127.0.0.1:${PLUGIN_PORT}/health`);
      if (res.ok) return true;
    } catch { /* not up yet */ }
    await new Promise((r) => setTimeout(r, 200));
  }
  return false;
}

async function checkTheme(browser, themeName, theme, port) {
  const server = createHarnessServer({
    theme,
    stateDir: STATE_DIR,
    pluginData: `http://127.0.0.1:${PLUGIN_PORT}`,
    auth: true,
  });
  await new Promise((resolve) => server.listen(port, "127.0.0.1", resolve));

  const page = await browser.newPage();

  await page.goto(`http://127.0.0.1:${port}/`, { waitUntil: "load" });
  const frame = page.frames().find((f) => f.url().includes("/ui/index.html"));
  // Wait for data + config to render (disk table + config form present).
  await frame.locator("#disk-table table").waitFor({ timeout: 20_000 });
  await frame.locator("#cfg-standby_temp").waitFor({ timeout: 5_000 });

  // Give the customStyle relay a moment to apply theme tokens.
  await frame.waitForFunction(
    () => getComputedStyle(document.body).color !== "rgb(0, 0, 0)" ||
          getComputedStyle(document.documentElement).getPropertyValue("--colors-text-color").trim() !== "",
    { timeout: 5_000 },
  ).catch(() => {});

  const snapshot = await frame.evaluate(() => {
    const css = (sel) => {
      const el = document.querySelector(sel);
      if (!el) return null;
      const s = getComputedStyle(el);
      return { color: s.color, backgroundColor: s.backgroundColor };
    };
    const root = getComputedStyle(document.documentElement);
    return {
      body: css("body"),
      card: css(".card"),
      title: css("#title"),
      td: css("#disk-table td"),
      label: css(".label"),
      muted: css(".muted"),
      select: css("select"),
      option: css("select option"),
      saveBtn: css("#save-btn"),
      saveBtnOpacity: getComputedStyle(document.querySelector("#save-btn")).opacity,
      secondaryBtn: css("#reload-config-btn"),
      colorScheme: root.colorScheme,
      vars: {
        textColor: root.getPropertyValue("--colors-text-color").trim(),
        textSecondary: root.getPropertyValue("--colors-text-color-secondary").trim(),
        bgOne: root.getPropertyValue("--colors-bg-one").trim(),
        bgTwo: root.getPropertyValue("--colors-bg-two").trim(),
        accent: root.getPropertyValue("--colors-accent").trim(),
        accentFg: root.getPropertyValue("--colors-accent-fg").trim(),
      },
    };
  });

  await page.close();
  await new Promise((resolve) => server.close(resolve));

  // ---- Assertions -------------------------------------------------------
  const T = theme;
  const checks = [
    ["body text = --colors-text-color", snapshot.body.color, tripletToRgb(T["--colors-text-color"])],
    ["body background = --colors-bg-one", snapshot.body.backgroundColor, tripletToRgb(T["--colors-bg-one"])],
    ["card background = --colors-bg-two", snapshot.card.backgroundColor, tripletToRgb(T["--colors-bg-two"])],
    ["title text = --colors-text-color", snapshot.title.color, tripletToRgb(T["--colors-text-color"])],
    ["table cell text = --colors-text-color", snapshot.td.color, tripletToRgb(T["--colors-text-color"])],
    ["label text = --colors-text-color-secondary", snapshot.label.color, tripletToRgb(T["--colors-text-color-secondary"])],
    ["muted text = --colors-text-color-secondary", snapshot.muted.color, tripletToRgb(T["--colors-text-color-secondary"])],
    ["select text = --colors-text-color", snapshot.select.color, tripletToRgb(T["--colors-text-color"])],
    ["select background = --colors-bg-one", snapshot.select.backgroundColor, tripletToRgb(T["--colors-bg-one"])],
    ["option text = --colors-text-color", snapshot.option?.color, tripletToRgb(T["--colors-text-color"])],
    ["option background = --colors-bg-one", snapshot.option?.backgroundColor, tripletToRgb(T["--colors-bg-one"])],
    ["primary button background = --colors-accent", snapshot.saveBtn.backgroundColor, tripletToRgb(T["--colors-accent"])],
    ["primary button text = --colors-accent-fg", snapshot.saveBtn.color, snapshot.vars.accentFg ? tripletToRgb(snapshot.vars.accentFg) : "rgb(255, 255, 255)"],
    ["disabled save button dimmed (opacity 0.5)", snapshot.saveBtnOpacity, "0.5"],
    ["secondary button text = --colors-text-color", snapshot.secondaryBtn.color, tripletToRgb(T["--colors-text-color"])],
    ["secondary button background transparent", snapshot.secondaryBtn.backgroundColor, "rgba(0, 0, 0, 0)"],
    ["color-scheme matches theme", snapshot.colorScheme, relLum(T["--colors-bg-one"]) > 0.4 ? "light" : "dark"],
  ];

  let failed = 0;
  console.log(`\n=== Theme: ${themeName} (${ENGINE}) ===`);
  for (const [name, actual, expected] of checks) {
    const ok = actual === expected;
    if (!ok) failed++;
    console.log(`${ok ? "PASS" : "FAIL"}  ${name}: got ${actual}, expected ${expected}`);
  }
  return failed;
}

function relLum(triplet) {
  const [r, g, b] = String(triplet).trim().split(/\s+/).map(Number);
  const ch = (c) => {
    const s = c / 255;
    return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  };
  return 0.2126 * ch(r) + 0.7152 * ch(g) + 0.0722 * ch(b);
}

let totalFailed = 0;
try {
  if (!(await waitForPlugin())) throw new Error("plugin did not become healthy");
  const browser = await (ENGINE === "firefox" ? firefox : chromium).launch();
  totalFailed += await checkTheme(browser, "dark", THEMES.dark, 8199);
  totalFailed += await checkTheme(browser, "light", THEMES.light, 8198);
  await browser.close();
} catch (err) {
  console.error(`theme run failed: ${err?.stack ?? err}`);
  totalFailed++;
} finally {
  plugin.kill("SIGTERM");
  rmSync(STATE_DIR, { recursive: true, force: true });
}

console.log(`\n${totalFailed === 0 ? "ALL THEME CHECKS PASSED" : `${totalFailed} THEME CHECK(S) FAILED`}`);
process.exit(totalFailed === 0 ? 0 : 1);
