#!/usr/bin/env node
/* Take the screenshots in docs/img from a running chronos UI server.
 *
 * Optional: not part of any test. See docs/img/README.md for how the
 * committed images were made.
 *
 *   node ui/tests/capture.js session <url> <out-dir> <prefix> [--video]
 *   node ui/tests/capture.js failed  <url> <out-file.png>
 *
 * <url> is the address the server printed, token included. "session" drives
 * a session of examples/loop_counter.c with real pointer and keyboard input:
 * it waits for the session to be ready, clicks on the timeline to go back,
 * sets a breakpoint by clicking the gutter of line 7 and runs backward to
 * it. "failed" takes one picture of a session that could not start.
 */
"use strict";

const fs = require("fs");
const path = require("path");
const { chromium } = require("playwright");

const VIEWPORT = { width: 1400, height: 900 };
const text = async (page, sel) => ((await page.locator(sel).textContent()) || "").trim();

async function waitText(page, sel, test, what, timeout = 180000) {
  const start = Date.now();
  for (;;) {
    const t = await text(page, sel);
    if (test(t)) return t;
    if (Date.now() - start > timeout) throw new Error(`timed out waiting for ${what} (${sel} is "${t}")`);
    await page.waitForTimeout(100);
  }
}

/* Panels are grey ("stale") until they show the state on screen. */
async function settled(page) {
  await page.waitForFunction(
    () => !document.getElementById("sidebar").classList.contains("stale"),
    null,
    { timeout: 60000 }
  );
  await page.waitForTimeout(300);
}

async function open(browser, url, video) {
  const context = await browser.newContext({
    viewport: VIEWPORT,
    deviceScaleFactor: 2,
    recordVideo: video ? { dir: video, size: { width: 1120, height: 720 } } : undefined,
  });
  const page = await context.newPage();
  await page.goto(url);
  return { context, page };
}

async function session(url, outDir, prefix, wantVideo) {
  fs.mkdirSync(outDir, { recursive: true });
  const videoDir = wantVideo ? fs.mkdtempSync(path.join(outDir, ".video-")) : null;
  const browser = await chromium.launch();
  const { context, page } = await open(browser, url, videoDir);
  const shot = (name) => page.screenshot({ path: path.join(outDir, `${prefix}-${name}.png`) });
  const report = async (what) =>
    console.log(
      `${what}: ${await text(page, "#status-pill")} ${await text(page, "#stop-reason")} | ` +
        `${await text(page, "#cur-loc")} ${await text(page, "#cur-pc")} | ${await text(page, "#tl-step")} | ` +
        `badge ${(await page.locator("#mock-badge").isVisible()) ? "MOCK DATA" : "none"}`
    );

  // 1. Ready: a new session is at the end of the recording.
  await waitText(page, "#status-pill", (t) => t === "stopped" || t === "exited", "the session to start");
  await settled(page);
  await report("start");
  await shot("end-of-recording");

  // 2. Go back in time: click on the timeline at one ninth of its length.
  const track = await page.locator("#tl-track").boundingBox();
  await page.mouse.click(track.x + track.width / 9, track.y + track.height / 2);
  await waitText(page, "#stop-reason", (t) => t.includes("seek"), "the seek to land");
  await settled(page);
  await report("reverse seek");
  await shot("reverse-seek");

  // 3. Breakpoint on line 7 by clicking its gutter, then run backward to it.
  await page.locator('#source .src-line[data-line="7"] .src-gutter').click();
  await page.waitForSelector('#source .src-line[data-line="7"].has-bp', { timeout: 60000 });
  await page.keyboard.press("r");
  await waitText(page, "#stop-reason", (t) => t.includes("breakpoint"), "the breakpoint to be hit");
  await settled(page);
  await report("reverse continue");
  await shot("breakpoint-hit");

  // 4. A few more hits backward and forward, for the recording.
  if (wantVideo) {
    for (const key of ["r", "r", "r", "c", "c"]) {
      const before = await text(page, "#tl-step");
      await page.keyboard.press(key);
      await waitText(page, "#tl-step", (t) => t !== before, "the next hit");
      await settled(page);
      await page.waitForTimeout(400);
    }
    await report("end of video");
  }

  const video = page.video();
  await context.close();
  if (video && videoDir) {
    const file = path.join(outDir, `${prefix}-reverse-demo.webm`);
    fs.renameSync(await video.path(), file);
    fs.rmSync(videoDir, { recursive: true, force: true });
    console.log(`video: ${file} (${fs.statSync(file).size} bytes)`);
  }
  await browser.close();
}

async function failed(url, outFile) {
  fs.mkdirSync(path.dirname(outFile), { recursive: true });
  const browser = await chromium.launch();
  const { context, page } = await open(browser, url, null);
  await waitText(page, "#status-pill", (t) => t === "failed", "the failed session");
  await page.waitForTimeout(300);
  console.log(
    `failed: ${await text(page, "#banner")} | badge ` +
      `${(await page.locator("#mock-badge").isVisible()) ? "MOCK DATA" : "none"}`
  );
  await page.screenshot({ path: outFile });
  await context.close();
  await browser.close();
}

const [mode, url, ...rest] = process.argv.slice(2);
const run =
  mode === "session" && rest.length >= 2
    ? session(url, rest[0], rest[1], rest.includes("--video"))
    : mode === "failed" && rest.length === 1
      ? failed(url, rest[0])
      : Promise.reject(new Error("usage: see the comment at the top of this file"));
run.catch((e) => {
  console.error(e.message || e);
  process.exit(1);
});
