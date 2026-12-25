#!/usr/bin/env node
/* Browser check of the chronos web UI against the mock backend.
 *
 * Optional: not part of `cargo test`. See ui/tests/README.md.
 *
 *   cargo build -p chronos-server --example mock_ui
 *   node ui/tests/ui_check.js [--screenshots <dir>]
 */
"use strict";

const { spawn } = require("child_process");
const path = require("path");
const { chromium } = require("playwright");

const BIN =
  process.env.CHRONOS_MOCK_UI ||
  path.resolve(__dirname, "../../target/debug/examples/mock_ui");
const shotDirArg = process.argv.indexOf("--screenshots");
const SHOT_DIR = shotDirArg > 0 ? process.argv[shotDirArg + 1] : null;

let failures = 0;
function check(cond, what) {
  if (cond) {
    console.log(`  ok    ${what}`);
  } else {
    failures += 1;
    console.log(`  FAIL  ${what}`);
  }
}

/* Start a mock server; resolves to { url, origin, token, stop }. */
function startServer(args = []) {
  return new Promise((resolve, reject) => {
    const child = spawn(BIN, args, { stdio: ["ignore", "pipe", "inherit"] });
    let out = "";
    const timer = setTimeout(() => reject(new Error("mock_ui did not start")), 15000);
    child.on("error", reject);
    child.stdout.on("data", (chunk) => {
      out += chunk;
      const m = out.match(/listening on (http:\/\/127\.0\.0\.1:\d+)\/\?token=([0-9a-f]+)/);
      if (m) {
        clearTimeout(timer);
        resolve({
          url: `${m[1]}/?token=${m[2]}`,
          origin: m[1],
          token: m[2],
          stop: () => child.kill(),
        });
      }
    });
  });
}

/* Talk to the API directly (as a second, well-behaved client). */
async function apiGet(server, p) {
  const r = await fetch(server.origin + p, { headers: { "X-Chronos-Token": server.token } });
  return r.json();
}
async function apiCommand(server, cmd, arg = null) {
  const r = await fetch(server.origin + "/api/command", {
    method: "POST",
    headers: { "X-Chronos-Token": server.token, "content-type": "application/json" },
    body: JSON.stringify({ cmd, arg }),
  });
  return { status: r.status, body: await r.json() };
}

// textContent, so CSS text-transform does not change what is compared.
const text = async (page, sel) => ((await page.locator(sel).textContent()) || "").trim();
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function waitFor(fn, what, timeout = 5000) {
  const start = Date.now();
  for (;;) {
    try {
      if (await fn()) return true;
    } catch { /* keep polling */ }
    if (Date.now() - start > timeout) {
      failures += 1;
      console.log(`  FAIL  timed out waiting for: ${what}`);
      return false;
    }
    await sleep(50);
  }
}

async function shot(page, name) {
  if (!SHOT_DIR) return;
  const file = path.join(SHOT_DIR, name);
  await page.screenshot({ path: file });
  console.log(`  shot  ${file}`);
}

/* Thumb position as a step number, read back from the DOM. */
async function thumbStep(page) {
  return page.evaluate(() => {
    const total = S.timeline.total_steps;
    const pct = parseFloat(document.getElementById("tl-thumb").style.left);
    return Math.round((pct / 100) * total);
  });
}

async function newPage(browser, errors) {
  const page = await browser.newPage({ viewport: { width: 1400, height: 900 } });
  page.on("console", (m) => {
    // The refused-scrub check answers 409 on purpose; Chromium logs that.
    if (m.type() === "error" && !/status of 409/.test(m.text())) errors.push(m.text());
  });
  page.on("pageerror", (e) => errors.push(String(e)));
  return page;
}

async function main() {
  const browser = await chromium.launch();
  const server = await startServer();
  const errors = [];

  // ------------------------------------------------------------ first load
  console.log("first load");
  const page = await newPage(browser, errors);
  await page.goto(server.url);
  await waitFor(async () => (await text(page, "#status-pill")) === "stopped", "status pill");
  check(await page.locator("#mock-badge").isVisible(), "MOCK DATA badge is visible");
  check((await text(page, "#mock-badge")) === "MOCK DATA", "badge text");
  check((await text(page, "#stop-reason")).includes("program entry"), "stop reason: program entry");
  check((await text(page, "#cur-loc")) === "loop_counter.c:3", "location loop_counter.c:3");
  await waitFor(async () => (await page.locator(".src-line").count()) === 12, "12 source lines");
  await waitFor(async () => (await page.locator("#stack li").count()) === 2, "2 stack frames");
  check(await page.locator("#banner").isHidden(), "no banner on a healthy session");
  check(!(await page.content()).includes(server.token), "token is not written into the page");
  check((await page.context().cookies()).length === 0, "no cookies are set");
  await shot(page, "01-mock-entry.png");

  // --------------------------------------------- stop reasons and controls
  console.log("stop reasons");
  await page.click('button[data-cmd="step"]');
  await waitFor(async () => (await text(page, "#cur-loc")) === "loop_counter.c:4", "step -> line 4");

  await page.click('button[data-cmd="continue"]');
  await waitFor(
    async () => (await text(page, "#stop-reason")).includes("end of recording"),
    "continue with no breakpoint shows 'end of recording'"
  );
  check((await text(page, "#status-pill")) === "exited", "pill says exited");
  check(!(await text(page, "#stop-reason")).includes("breakpoint"), "not reported as a breakpoint");
  check((await text(page, "#cur-loc")) === "exit code 0", "exit code shown");
  check(await page.locator('button[data-cmd="continue"]').isDisabled(), "forward controls disabled at the end");
  check(await page.locator('button[data-cmd="reverse_step"]').isEnabled(), "reverse controls enabled at the end");
  await shot(page, "02-end-of-recording.png");

  await page.click('button[data-cmd="reverse_continue"]');
  await waitFor(
    async () => (await text(page, "#stop-reason")).includes("start of history"),
    "reverse continue with no breakpoint shows 'start of history'"
  );
  check(await page.locator('button[data-cmd="reverse_step"]').isDisabled(), "reverse controls disabled at step 0");

  // ------------------------------------------------------------ breakpoints
  console.log("breakpoints");
  await page.locator('.src-line[data-line="7"] .src-gutter').click();
  await waitFor(async () => (await page.locator(".src-line.has-bp").count()) === 1, "breakpoint dot on line 7");
  await page.click('button[data-cmd="continue"]');
  await waitFor(
    async () => /breakpoint \d+ hit/.test(await text(page, "#stop-reason")),
    "continue stops with 'breakpoint N hit'"
  );
  check((await text(page, "#cur-loc")) === "loop_counter.c:7", "stopped at line 7");
  await shot(page, "03-breakpoint-hit.png");
  await page.locator('.src-line[data-line="7"] .src-gutter').click();
  await waitFor(async () => (await page.locator(".src-line.has-bp").count()) === 0, "breakpoint removed");
  await page.click('button[data-cmd="continue"]');
  await waitFor(
    async () => (await text(page, "#stop-reason")).includes("end of recording"),
    "after delete, continue runs to the end"
  );

  // -------------------------------------------- stale answers are discarded
  console.log("ordering");
  const before = await page.evaluate(() => ({ seq: S.seq, loc: document.getElementById("cur-loc").textContent.trim() }));
  const applied = await page.evaluate(() =>
    applyUpdate({
      seq: S.seq - 1,
      state: Object.assign({}, S.state, { status: "stopped", pc: "0xdead" }),
      timeline: Object.assign({}, S.timeline, { current_step: 1 }),
    })
  );
  check(applied === false, "an update with an older seq is refused");
  check((await text(page, "#cur-loc")) === before.loc, "display unchanged by the old update");

  // A slow answer to an old command arrives after a newer state was pushed.
  await apiCommand(server, "seek", "10");
  await waitFor(async () => (await text(page, "#tl-step")).startsWith("step 10 "), "page follows another client's seek");
  let release;
  const held = new Promise((r) => { release = r; });
  await page.route("**/api/command", async (route) => {
    const response = await route.fetch(); // the step runs on the server now
    await held;                           // ...but its answer is held back
    await route.fulfill({ response });
  });
  await page.click('button[data-cmd="step"]'); // executes: step 11
  await waitFor(async () => (await apiGet(server, "/api/timeline")).current_step === 11, "held step executed");
  await apiCommand(server, "seek", "60");      // newer state, pushed over the WebSocket
  await waitFor(async () => (await text(page, "#tl-step")).startsWith("step 60 "), "newer state displayed");
  release();
  await sleep(400);
  check((await text(page, "#tl-step")).startsWith("step 60 "), "late answer to the old step did not overwrite step 60");
  check((await thumbStep(page)) === 60, "thumb still at step 60");
  await page.unroute("**/api/command");

  // Panels belong to the state on screen.
  await waitFor(
    async () => {
      const pc = (await text(page, "#cur-pc")).replace(/^0x/, "");
      const regs = await text(page, "#regs");
      return !(await page.locator("#sidebar.stale").count()) && regs.includes(pc.padStart(16, "0"));
    },
    "registers panel matches the displayed state"
  );

  // ------------------------------------------------------------- scrubbing
  console.log("scrubbing");
  const box = await page.locator("#tl-track").boundingBox();
  const y = box.y + box.height / 2;
  const total = await page.evaluate(() => S.timeline.total_steps);
  await page.mouse.move(box.x + box.width * 0.2, y);
  await page.mouse.down();
  for (const f of [0.3, 0.45, 0.6, 0.7, 0.75]) {
    await page.mouse.move(box.x + box.width * f, y, { steps: 4 });
  }
  await page.mouse.up();
  await waitFor(
    async () => !(await page.evaluate(() => scrubUnsettled())),
    "scrub settles"
  );
  const ack = (await apiGet(server, "/api/timeline")).current_step;
  check(Math.abs(ack - Math.round(total * 0.75)) <= 1, `engine ended at the last drag position (step ${ack})`);
  await waitFor(async () => (await thumbStep(page)) === ack, "thumb shows the acknowledged step");
  check((await text(page, "#tl-step")) === `step ${ack} / ${total}`, "readout shows the acknowledged step");
  await shot(page, "04-after-scrub.png");

  // A scrub the engine refuses: the thumb must come back to where the
  // engine really is, not stay where the user let go.
  await page.route("**/api/command", (route) =>
    route.fulfill({
      status: 409,
      contentType: "application/json",
      body: JSON.stringify({ error: { code: "out_of_range", message: "cannot go there" } }),
    })
  );
  await page.mouse.move(box.x + box.width * 0.75, y);
  await page.mouse.down();
  await page.mouse.move(box.x + box.width * 0.1, y, { steps: 5 });
  await page.mouse.up();
  await waitFor(async () => !(await page.evaluate(() => scrubUnsettled())), "refused scrub settles");
  check((await thumbStep(page)) === ack, "after a refused scrub the thumb returns to the acknowledged step");
  check((await text(page, "#tl-step")) === `step ${ack} / ${total}`, "readout returns to the acknowledged step");
  await page.unroute("**/api/command");

  // --------------------------------------------------- missing/wrong token
  console.log("token");
  const bare = await newPage(browser, []);
  await bare.goto(server.origin + "/");
  await waitFor(async () => await bare.locator("#banner").isVisible(), "banner without a token");
  check((await text(bare, "#banner")).includes("?token="), "banner explains the token URL");
  check((await bare.locator(".src-line").count()) === 0, "no session data without a token");
  check(await bare.locator("#controls .ctl-group").first().isHidden(), "no controls without a token");
  await shot(bare, "05-no-token.png");
  await bare.goto(server.origin + "/?token=" + "0".repeat(64));
  await waitFor(async () => await bare.locator("#banner").isVisible(), "banner with a wrong token");
  check((await bare.locator(".src-line").count()) === 0, "no session data with a wrong token");
  await bare.close();

  // ---------------------------------------- another site cannot use the API
  console.log("cross-origin");
  const other = await startServer(); // a different origin (different port)
  const evil = await newPage(browser, []);
  await evil.goto(other.url);
  const stepBefore = (await apiGet(server, "/api/timeline")).current_step;
  const attempts = await evil.evaluate(async ({ origin, token }) => {
    const out = {};
    const tryFetch = async (name, url, init) => {
      try {
        const r = await fetch(url, init);
        out[name] = r.type === "opaque" ? "opaque" : `status ${r.status}`;
      } catch {
        out[name] = "blocked";
      }
    };
    await tryFetch("read with token", `${origin}/api/state`, { headers: { "X-Chronos-Token": token } });
    await tryFetch("read without token", `${origin}/api/state`);
    await tryFetch("blind post", `${origin}/api/command`, {
      method: "POST", mode: "no-cors", body: JSON.stringify({ cmd: "step" }),
    });
    await tryFetch("post with token", `${origin}/api/command`, {
      method: "POST",
      headers: { "X-Chronos-Token": token, "content-type": "application/json" },
      body: JSON.stringify({ cmd: "step" }),
    });
    out.ws = await new Promise((resolve) => {
      const ws = new WebSocket(`${origin.replace("http", "ws")}/api/ws?token=${token}`);
      ws.onmessage = () => resolve("got data");
      ws.onerror = () => resolve("refused");
      ws.onclose = () => resolve("refused");
      setTimeout(() => resolve("timeout"), 3000);
    });
    return out;
  }, { origin: server.origin, token: server.token });
  check(attempts["read with token"] === "blocked", "foreign page cannot read the API even knowing the token");
  check(attempts["read without token"] === "blocked", "foreign page cannot read the API without the token");
  check(attempts["blind post"] !== "status 200", "foreign page's blind POST gets no usable answer");
  check(attempts["post with token"] === "blocked", "foreign page cannot POST with the token header");
  check(attempts.ws === "refused", "foreign page cannot open the WebSocket");
  check((await apiGet(server, "/api/timeline")).current_step === stepBefore, "none of those attempts moved the session");
  await evil.close();
  other.stop();

  check(errors.length === 0, `no console errors on the main page (${errors.join(" | ") || "none"})`);
  await page.close();
  server.stop();

  // -------------------------------------------------- capabilities-driven
  console.log("capabilities");
  const limited = await startServer(["--disable", "finish", "--disable", "reverse_next"]);
  const lp = await newPage(browser, []);
  await lp.goto(limited.url);
  await waitFor(async () => (await text(lp, "#status-pill")) === "stopped", "limited session loads");
  check(await lp.locator('button[data-cmd="finish"]').isHidden(), "no finish control when finish is unsupported");
  check(await lp.locator('button[data-cmd="reverse_next"]').isHidden(), "no reverse-next control when unsupported");
  check(await lp.locator('button[data-cmd="step"]').isVisible(), "supported controls remain");
  await lp.keyboard.press("f");
  await sleep(200);
  check((await apiGet(limited, "/api/timeline")).current_step === 0, "the finish shortcut does nothing");
  check(await lp.locator("#toast").isHidden(), "and raises no error");
  await shot(lp, "06-limited-verbs.png");
  await lp.close();
  limited.stop();

  // ------------------------------------------------------- failed session
  console.log("failed session");
  const message = "recording refused: target is not an AArch64 ELF";
  const failed = await startServer(["--fail", message]);
  const fp = await newPage(browser, []);
  await fp.goto(failed.url);
  await waitFor(async () => (await text(fp, "#status-pill")) === "failed", "pill says failed");
  check((await text(fp, "#banner")).includes(message), "banner shows the engine's message");
  check(!(await text(fp, "#status-pill")).includes("exited"), "failure is not shown as exited");
  const enabled = await fp.locator("#controls button:not([disabled]):visible").count();
  check(enabled === 0, "no control is enabled on a failed session");
  check(await fp.locator("#mock-badge").isVisible(), "mock badge also shown on a failed mock session");
  await sleep(300);
  check((await fp.locator("#regs .reg").count()) === 0, "no registers are shown for a failed session");
  check((await fp.locator("#stack li").count()) === 0, "no stack is shown for a failed session");
  await shot(fp, "07-failed-session.png");
  await fp.close();
  failed.stop();

  await browser.close();
  console.log(failures === 0 ? "\nall checks passed" : `\n${failures} check(s) FAILED`);
  process.exit(failures === 0 ? 0 : 1);
}

main().catch((e) => {
  console.error(e);
  process.exit(2);
});
