#!/usr/bin/env node
/* Take the screenshots and the screen recording in docs/img from a running
 * chronos UI server.
 *
 * Optional: not part of any test. See docs/img/README.md for how the
 * committed images were made.
 *
 *   node ui/tests/capture.js session <url> <out-dir> <prefix>
 *   node ui/tests/capture.js video   <url> <out-file.webm>
 *   node ui/tests/capture.js failed  <url> <out-file.png>
 *
 * <url> is the address the server printed, token included. "session" and
 * "video" drive a new session of examples/loop_counter.c with real pointer
 * and keyboard input: wait for the session to be ready, set a breakpoint by
 * clicking the gutter of line 7, run backward to it twice, drag the timeline
 * thumb back to one ninth of its length, and step forward three times.
 * "session" saves three pictures on the way (1400x900, scale factor 2).
 * "video" records the same steps at 1120x720 with pauses between them and a
 * dot drawn at the pointer. "failed" takes one picture of a session that
 * could not start.
 */
"use strict";

const fs = require("fs");
const path = require("path");
const { chromium } = require("playwright");

const VIEWPORT = { width: 1400, height: 900 };
const VIDEO = { width: 1120, height: 720 };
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
    viewport: video ? VIDEO : VIEWPORT,
    deviceScaleFactor: video ? 1 : 2,
    recordVideo: video ? { dir: video, size: VIDEO } : undefined,
  });
  const page = await context.newPage();
  await page.goto(url);
  return { context, page };
}

/* Headless Chromium draws no pointer; show one in the recording. */
async function showPointer(page) {
  await page.evaluate(() => {
    const dot = document.createElement("div");
    dot.style.cssText =
      "position:fixed;z-index:99999;width:16px;height:16px;margin:-8px 0 0 -8px;border-radius:50%;" +
      "background:rgba(255,200,60,.85);border:2px solid #fff;box-shadow:0 0 4px #000;pointer-events:none;left:-50px;top:-50px";
    document.body.appendChild(dot);
    document.addEventListener(
      "pointermove",
      (ev) => {
        dot.style.left = `${ev.clientX}px`;
        dot.style.top = `${ev.clientY}px`;
      },
      true
    );
  });
}

async function drive(page, { shot, pause, report }) {
  const step = () => text(page, "#tl-step");
  const moved = async (action, what) => {
    const before = await step();
    await action();
    await waitText(page, "#tl-step", (t) => t !== before, what);
    await settled(page);
  };

  // 1. Ready: a new session is at the end of the recording.
  await waitText(page, "#status-pill", (t) => t === "stopped" || t === "exited", "the session to start");
  await settled(page);
  await report("start");
  await shot("end-of-recording");
  await pause(2000);

  // 2. Breakpoint on line 7 by clicking its gutter, then run backward to it.
  const gutter = page.locator('#source .src-line[data-line="7"] .src-gutter');
  const g = await gutter.boundingBox();
  await page.mouse.move(g.x + g.width / 2, g.y + g.height / 2, { steps: 12 });
  await pause(400);
  await gutter.click();
  await page.waitForSelector('#source .src-line[data-line="7"].has-bp', { timeout: 60000 });
  await page.mouse.move(g.x + 420, g.y + 150, { steps: 12 });
  await pause(1200);
  await page.keyboard.press("r");
  await waitText(page, "#stop-reason", (t) => t.includes("breakpoint"), "the breakpoint to be hit");
  await settled(page);
  await report("reverse continue");
  await shot("breakpoint-hit");
  await pause(2200);

  // 3. One more hit backward.
  await moved(() => page.keyboard.press("r"), "the second hit");
  await report("second reverse continue");
  await pause(2200);

  // 4. Drag the timeline thumb back to one ninth of the track.
  const track = await page.locator("#tl-track").boundingBox();
  const [cur, total] = (await step()).match(/\d+/g).map(Number);
  const y = track.y + track.height / 2;
  const from = track.x + (track.width * cur) / total;
  const to = track.x + track.width / 9;
  await page.mouse.move(from, y, { steps: 15 });
  await pause(400);
  await page.mouse.down();
  for (let i = 1; i <= 12; i++) {
    await page.mouse.move(from + ((to - from) * i) / 12, y);
    await page.waitForTimeout(90);
  }
  await page.mouse.up();
  await waitText(page, "#stop-reason", (t) => t.includes("seek"), "the seek to land");
  await settled(page);
  await report("reverse seek");
  await shot("reverse-seek");
  await pause(2200);

  // 5. Step forward three source lines.
  for (let i = 0; i < 3; i++) {
    await moved(() => page.keyboard.press("ArrowRight"), "the step");
    await pause(1100);
  }
  await report("after three steps");
  await pause(1500);
}

function reporter(page) {
  return async (what) =>
    console.log(
      `${what}: ${await text(page, "#status-pill")} ${await text(page, "#stop-reason")} | ` +
        `${await text(page, "#cur-loc")} ${await text(page, "#cur-pc")} | ${await text(page, "#tl-step")} | ` +
        `badge ${(await page.locator("#mock-badge").isVisible()) ? "MOCK DATA" : "none"}`
    );
}

async function session(url, outDir, prefix) {
  fs.mkdirSync(outDir, { recursive: true });
  const browser = await chromium.launch();
  const { context, page } = await open(browser, url, null);
  await drive(page, {
    shot: (name) => page.screenshot({ path: path.join(outDir, `${prefix}-${name}.png`) }),
    pause: async () => {},
    report: reporter(page),
  });
  await context.close();
  await browser.close();
}

async function video(url, outFile) {
  fs.mkdirSync(path.dirname(outFile), { recursive: true });
  const videoDir = fs.mkdtempSync(path.join(path.dirname(outFile), ".video-"));
  const browser = await chromium.launch();
  const { context, page } = await open(browser, url, videoDir);
  await showPointer(page);
  await drive(page, {
    shot: async () => {},
    pause: (ms) => page.waitForTimeout(ms),
    report: reporter(page),
  });
  const recording = page.video();
  await context.close();
  fs.renameSync(await recording.path(), outFile);
  fs.rmSync(videoDir, { recursive: true, force: true });
  console.log(`video: ${outFile} (${fs.statSync(outFile).size} bytes)`);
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
  mode === "session" && rest.length === 2
    ? session(url, rest[0], rest[1])
    : mode === "video" && rest.length === 1
      ? video(url, rest[0])
      : mode === "failed" && rest.length === 1
        ? failed(url, rest[0])
        : Promise.reject(new Error("usage: see the comment at the top of this file"));
run.catch((e) => {
  console.error(e.message || e);
  process.exit(1);
});
