/* chronos web UI client.
 *
 * Hand-written vanilla JS, no dependencies, no build step (ui/dist is the
 * source). Talks to the chronos-server JSON API described in docs/UI_API.md:
 * REST for reads and commands, a WebSocket for state pushes.
 *
 * Three rules keep the display in step with the engine:
 *
 * 1. Every state the server acknowledges carries a sequence number (`seq`).
 *    A state is applied only if its seq is higher than the one on screen, so
 *    a late answer to an old request can never replace newer state.
 * 2. Panel data (stack, variables, registers) is stamped with the seq it was
 *    read at and is thrown away unless it matches the state on screen.
 * 3. While the timeline is being dragged the thumb follows the pointer; as
 *    soon as the drag settles it shows the position the engine acknowledged.
 *
 * The session token comes from the page URL (`?token=...`) and is sent as a
 * header on every API call. It is never stored in a cookie.
 */
"use strict";

const $ = (id) => document.getElementById(id);

const TOKEN = new URLSearchParams(location.search).get("token") || "";

// ---------------------------------------------------------------- state

const S = {
  seq: -1,              // seq of the state on screen; -1 = nothing yet
  state: null,          // SessionState
  timeline: null,       // Timeline
  caps: null,           // Capabilities { backend, verbs }
  sourceCache: new Map(), // source id -> SourceFile | null (null = unavailable)
  shown: null,          // { id, file } of the source being displayed
  frames: [],
  curFrame: 0,
  expanded: new Set(),  // variable paths expanded by the user
  prevVarValues: new Map(),
  prevRegValues: new Map(),
  scrubbing: false,     // pointer is down on the timeline
  scrubTarget: null,    // step the user dragged to, while not yet settled
};

// ------------------------------------------------------------- fetching

class ApiError extends Error {
  constructor(status, code, message) {
    super(message);
    this.status = status;
    this.code = code;
  }
}

async function api(path, init = {}) {
  const headers = Object.assign({ "X-Chronos-Token": TOKEN }, init.headers || {});
  let r;
  try {
    r = await fetch(path, Object.assign({}, init, { headers }));
  } catch {
    throw new ApiError(0, "network", "cannot reach the chronos server");
  }
  const body = await r.json().catch(() => null);
  if (!r.ok) {
    const err = body && body.error ? body.error : {};
    throw new ApiError(r.status, err.code || "http", err.message || `${path}: HTTP ${r.status}`);
  }
  return body;
}

let requestCounter = 0;

/* Run one command. Resolves to the acknowledged StateUpdate, or null when
 * the command failed (the reason is shown, except for `superseded`, which
 * only means a newer scrub replaced this one). */
async function sendCommand(cmd, arg = null) {
  const request_id = `ui-${++requestCounter}`;
  try {
    const update = await api("/api/command", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ cmd, arg, request_id }),
    });
    applyUpdate(update);
    return update;
  } catch (e) {
    if (e.code !== "superseded") toast(e.message);
    if (e.code === "unauthorized") showTokenProblem();
    return null;
  }
}

let toastTimer = null;
function toast(msg) {
  const el = $("toast");
  el.textContent = msg;
  el.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { el.hidden = true; }, 3500);
}

// ------------------------------------------------------------ websocket

let stopReconnecting = false;

function connectWs() {
  if (stopReconnecting) return;
  const ws = new WebSocket(
    `ws://${location.host}/api/ws?token=${encodeURIComponent(TOKEN)}`
  );
  ws.onopen = () => {
    if (!S.caps) loadCapabilities();
  };
  ws.onmessage = (ev) => {
    let msg;
    try { msg = JSON.parse(ev.data); } catch { return; }
    if (msg.type === "state") applyUpdate(msg);
  };
  ws.onclose = async () => {
    setPill("disconnected", "");
    // A refused handshake looks like any other close; ask the API why.
    try {
      await api("/api/capabilities");
    } catch (e) {
      if (e.code === "unauthorized" || e.code === "forbidden") {
        showTokenProblem();
        return;
      }
    }
    setTimeout(connectWs, 1000);
  };
}

/* Apply an acknowledged state, unless something at least as new is already
 * on screen. Returns whether it was applied. */
function applyUpdate(update) {
  if (!update || typeof update.seq !== "number" || update.seq <= S.seq) return false;
  S.seq = update.seq;
  S.state = update.state;
  S.timeline = update.timeline;
  S.curFrame = 0; // a new stop invalidates the frame selection
  S.frames = [];
  $("sidebar").classList.add("stale"); // panels still show the previous stop
  renderStatus();
  renderTimeline();
  if (inspectable()) {
    renderSourceForState();
    refreshPanels();
  } else {
    clearPanels();
  }
  return true;
}

/* Whether there is an execution point to look at. A session that is still
 * starting, or that failed, has no stack, variables or registers; the
 * panels are emptied rather than left showing something. */
function inspectable() {
  return !!S.state && (S.state.status === "stopped" || S.state.status === "exited");
}

function clearPanels() {
  S.frames = [];
  S.shown = null;
  S.prevVarValues = new Map();
  S.prevRegValues = new Map();
  const source = $("source");
  source.textContent = "";
  delete source.dataset.shown;
  $("source-title").textContent = "source";
  $("stack").textContent = "";
  $("vars-frame").textContent = "";
  $("args-list").textContent = "";
  $("locals-list").textContent = "";
  $("regs").textContent = "";
  $("pstate").textContent = "";
  $("sidebar").classList.remove("stale");
}

async function loadCapabilities() {
  try {
    S.caps = await api("/api/capabilities");
  } catch (e) {
    toast(e.message);
    return;
  }
  $("mock-badge").hidden = S.caps.backend !== "mock";
  renderControls();
}

/* Fetch stack, variables and registers for the state on screen. Anything
 * that comes back for a different state is dropped: either a newer state
 * arrived meanwhile (its own refresh is already running), or the engine has
 * moved on and a push for it is on its way. */
async function refreshPanels(attempt = 0) {
  if (!inspectable()) return;
  const seq = S.seq;
  const frame = S.curFrame;
  let stack, locals, regs;
  try {
    [stack, locals, regs] = await Promise.all([
      api("/api/stack"),
      api(`/api/locals?frame=${frame}`),
      api("/api/registers"),
    ]);
  } catch (e) {
    if (S.seq !== seq) return;
    if (e.code === "busy" && attempt < 5) {
      setTimeout(() => { if (S.seq === seq) refreshPanels(attempt + 1); }, 300);
    } else {
      toast(e.message);
    }
    return;
  }
  if (S.seq !== seq || S.curFrame !== frame) return;
  if (stack.seq !== seq || locals.seq !== seq || regs.seq !== seq) return;
  S.frames = stack.frames;
  renderStack();
  renderVars(locals);
  renderRegs(regs);
  $("sidebar").classList.remove("stale");
}

// --------------------------------------------------------------- status

function setPill(text, cls) {
  const pill = $("status-pill");
  pill.textContent = text;
  pill.className = "pill " + cls;
}

function showBanner(text, kind) {
  const el = $("banner");
  el.textContent = text;
  el.className = kind;
  el.hidden = !text;
}

function showTokenProblem() {
  stopReconnecting = true;
  setPill("locked", "failed");
  showBanner(
    "This page is not connected to a chronos session. Open the full address " +
      "chronos printed when it started (it ends with ?token=...). If chronos " +
      "was restarted, it printed a new one.",
    "error"
  );
  renderControls();
}

function describeStop(reason) {
  if (!reason) return "";
  switch (reason.kind) {
    case "breakpoint": return `breakpoint ${reason.breakpoint_id} hit`;
    case "end_of_recording": return "end of recording";
    case "start_of_history": return "start of history";
    case "entry": return "program entry";
    case "step": return "step";
    case "seek": return "seek";
    default: return String(reason.kind || "");
  }
}

function renderStatus() {
  const st = S.state;
  if (!st) return;
  setPill(st.status, st.status);

  const reason = $("stop-reason");
  const kind = st.stop_reason ? st.stop_reason.kind : "";
  reason.textContent = st.stop_reason ? `· ${describeStop(st.stop_reason)}` : "";
  reason.className = "stop-" + (kind || "none");

  $("cur-pc").textContent = st.pc || "";
  $("cur-loc").textContent = st.location
    ? `${st.location.file}:${st.location.line}`
    : (st.status === "exited" ? `exit code ${st.exit_code}` : "");

  if (st.status === "failed") {
    showBanner(`Session failed: ${st.error || "no reason was given"}`, "error");
  } else if (st.status === "initializing") {
    showBanner("Starting the session: recording the program...", "info");
  } else {
    showBanner("", "");
  }
  renderControls();
}

// ------------------------------------------------------------- controls

const FORWARD = new Set(["continue", "step", "next", "stepi", "finish"]);
const REVERSE = new Set(["reverse_continue", "reverse_step", "reverse_next", "reverse_stepi"]);

function supports(verb) {
  return !!S.caps && S.caps.verbs.includes(verb);
}

/* Whether `verb` can be run right now. A verb the backend does not list is
 * never usable; the rest depend on where the session is. */
function usable(verb) {
  const st = S.state;
  const tl = S.timeline;
  if (stopReconnecting || !supports(verb) || !st || !tl) return false;
  if (st.status !== "stopped" && st.status !== "exited") return false;
  if (FORWARD.has(verb)) {
    return st.status !== "exited" && tl.current_step < tl.total_steps;
  }
  if (REVERSE.has(verb)) return tl.current_step > 0;
  return true;
}

function renderControls() {
  for (const group of document.querySelectorAll("#controls .ctl-group")) {
    let visible = 0;
    for (const b of group.querySelectorAll("button")) {
      // No control at all for something the backend cannot do.
      b.hidden = !supports(b.dataset.cmd);
      b.disabled = !usable(b.dataset.cmd);
      if (!b.hidden) visible += 1;
    }
    group.hidden = visible === 0;
  }
  $("tl-track").classList.toggle("disabled", !usable("seek"));
  $("source-hint").hidden = !supports("break");
}

function initControls() {
  for (const b of document.querySelectorAll("#controls button")) {
    b.addEventListener("click", () => {
      if (usable(b.dataset.cmd)) sendCommand(b.dataset.cmd);
    });
  }
  document.addEventListener("keydown", (ev) => {
    if (ev.target instanceof HTMLInputElement) return;
    if (ev.ctrlKey || ev.metaKey || ev.altKey) return;
    const map = ev.shiftKey
      ? { ArrowRight: "next", ArrowLeft: "reverse_next" }
      : {
          ArrowRight: "step",
          ArrowLeft: "reverse_step",
          c: "continue",
          r: "reverse_continue",
          f: "finish",
        };
    const cmd = map[ev.key];
    if (cmd && supports(cmd)) {
      ev.preventDefault();
      if (usable(cmd)) sendCommand(cmd);
    }
  });
}

// --------------------------------------------------------------- source

/* Which source to show: the selected frame's when a caller frame is
 * selected, otherwise the stop location's, otherwise keep what is shown. */
function renderSourceForState() {
  const st = S.state;
  const frame = S.frames[S.curFrame];
  let want = S.shown;
  if (S.curFrame > 0 && frame) {
    want = { id: frame.source_id, file: frame.file };
  } else if (st && st.location) {
    want = { id: st.location.source_id, file: st.location.file };
  }
  if (!want) return;
  showSource(want);
}

async function showSource(want) {
  S.shown = want;
  if (want.id && !S.sourceCache.has(want.id)) {
    let src = null;
    try {
      src = await api(`/api/source?id=${encodeURIComponent(want.id)}`);
    } catch (e) {
      // Busy is temporary: do not remember it as "no source".
      if (e.code === "busy") {
        setTimeout(() => { if (S.shown === want) showSource(want); }, 300);
        return;
      }
    }
    S.sourceCache.set(want.id, src);
  }
  // Something else was selected while this one was loading.
  if (S.shown !== want) return;
  buildSourceDom(want);
  paintSourceDecorations();
}

function buildSourceDom(want) {
  const container = $("source");
  const key = want.id ? `id:${want.id}` : `none:${want.file}`;
  if (container.dataset.shown === key) return;
  container.dataset.shown = key;
  container.textContent = "";
  const src = want.id ? S.sourceCache.get(want.id) : null;
  $("source-title").textContent = (src && src.file) || want.file || "source";
  if (!src) {
    const d = document.createElement("div");
    d.className = "no-source";
    d.textContent = want.file
      ? `no source available for ${want.file}`
      : "no source available";
    container.appendChild(d);
    return;
  }
  src.lines.forEach((text, idx) => {
    const line = idx + 1;
    const row = document.createElement("div");
    row.className = "src-line";
    row.dataset.line = line;

    const gutter = document.createElement("span");
    gutter.className = "src-gutter";
    gutter.title = `toggle breakpoint at ${src.file}:${line}`;
    const dot = document.createElement("span");
    dot.className = "bp-dot";
    const num = document.createElement("span");
    num.textContent = line;
    gutter.append(dot, num);
    gutter.addEventListener("click", () => toggleBreakpoint(src, line));

    const code = document.createElement("span");
    code.className = "src-code";
    code.textContent = text.length ? text : " ";

    row.append(gutter, code);
    container.appendChild(row);
  });
}

function paintSourceDecorations() {
  const st = S.state;
  if (!st || !S.shown) return;
  const shownId = S.shown.id;
  const bpLines = new Set(
    st.breakpoints
      .filter((b) => shownId && b.source_id === shownId)
      .map((b) => b.line)
  );
  const curLine =
    st.location && shownId && st.location.source_id === shownId && S.curFrame === 0
      ? st.location.line : -1;
  const frame = S.frames[S.curFrame];
  const frameLine =
    S.curFrame > 0 && frame && shownId && frame.source_id === shownId ? frame.line : -1;

  let currentEl = null;
  for (const row of $("source").children) {
    const line = Number(row.dataset.line);
    if (!line) continue;
    row.classList.toggle("has-bp", bpLines.has(line));
    row.classList.toggle("current", line === curLine);
    row.classList.toggle("frame-line", line === frameLine);
    if (line === curLine || line === frameLine) currentEl = row;
  }
  if (currentEl) currentEl.scrollIntoView({ block: "nearest" });
}

function toggleBreakpoint(src, line) {
  const existing = (S.state ? S.state.breakpoints : []).find(
    (b) => b.source_id === src.id && b.line === line
  );
  if (existing) {
    if (usable("delete")) sendCommand("delete", String(existing.id));
  } else if (usable("break")) {
    sendCommand("break", `${src.file}:${line}`);
  }
}

// ---------------------------------------------------------------- stack

function renderStack() {
  const ol = $("stack");
  ol.textContent = "";
  if (!S.frames.length) {
    const li = document.createElement("li");
    li.className = "empty-note unavailable";
    li.textContent = S.state && S.state.status === "exited"
      ? "no frames: the program has exited at this point"
      : "no frames";
    ol.appendChild(li);
    return;
  }
  S.frames.forEach((f) => {
    const li = document.createElement("li");
    if (f.index === S.curFrame) li.classList.add("selected");
    const idx = document.createElement("span");
    idx.className = "frame-idx";
    idx.textContent = `#${f.index}`;
    const fn = document.createElement("span");
    fn.className = "frame-fn";
    fn.textContent = f.function;
    const loc = document.createElement("span");
    loc.className = "frame-loc";
    loc.textContent = f.file ? `${f.file}:${f.line}` : f.pc;
    li.append(idx, fn, loc);
    li.addEventListener("click", () => selectFrame(f.index));
    ol.appendChild(li);
  });
}

async function selectFrame(index) {
  const seq = S.seq;
  S.curFrame = index;
  renderStack();
  renderSourceForState();
  try {
    const locals = await api(`/api/locals?frame=${index}`);
    // Dropped if the session moved or another frame was picked meanwhile.
    if (S.seq !== seq || S.curFrame !== index || locals.seq !== seq) return;
    renderVars(locals);
  } catch (e) {
    if (S.seq === seq) toast(e.message);
  }
}

// ------------------------------------------------------------ variables

/* A panel that has nothing to read says so; it never shows placeholder
 * values. */
function unavailableNote(container, text) {
  container.textContent = "";
  const d = document.createElement("div");
  d.className = "empty-note unavailable";
  d.textContent = text;
  container.appendChild(d);
}

function whyUnavailable() {
  return S.state && S.state.status === "exited"
    ? "unavailable: the program has exited at this point"
    : "unavailable";
}

function renderVars(locals) {
  $("vars-frame").textContent =
    S.frames[S.curFrame] ? `frame #${S.curFrame} ${S.frames[S.curFrame].function}` : "";
  if (!locals.available) {
    unavailableNote($("args-list"), whyUnavailable());
    unavailableNote($("locals-list"), whyUnavailable());
    S.prevVarValues = new Map();
    return;
  }
  const next = new Map();
  renderVarList($("args-list"), locals.args, "a", next);
  renderVarList($("locals-list"), locals.locals, "l", next);
  S.prevVarValues = next;
}

function renderVarList(container, vars, prefix, nextValues) {
  container.textContent = "";
  if (!vars.length) {
    const d = document.createElement("div");
    d.className = "empty-note";
    d.textContent = "none";
    container.appendChild(d);
    return;
  }
  for (const v of vars) container.appendChild(varNode(v, prefix, nextValues));
}

function varNode(v, path, nextValues) {
  const key = `${path}/${v.name}`;
  const wrap = document.createElement("div");

  const row = document.createElement("div");
  row.className = "var-row";

  const toggle = document.createElement("span");
  toggle.className = "var-toggle";
  const hasKids = Array.isArray(v.children) && v.children.length > 0;
  if (hasKids) {
    toggle.textContent = S.expanded.has(key) ? "▾" : "▸";
    toggle.addEventListener("click", () => {
      if (S.expanded.has(key)) S.expanded.delete(key);
      else S.expanded.add(key);
      kids.hidden = !S.expanded.has(key);
      toggle.textContent = S.expanded.has(key) ? "▾" : "▸";
    });
  } else {
    toggle.classList.add("leaf");
    toggle.textContent = "▸";
  }

  const name = document.createElement("span");
  name.className = "var-name";
  name.textContent = v.name;
  const ty = document.createElement("span");
  ty.className = "var-type";
  ty.textContent = v.type;
  const val = document.createElement("span");
  val.className = "var-value";
  val.textContent = v.value;
  const prev = S.prevVarValues.get(key);
  if (prev !== undefined && prev !== v.value) val.classList.add("changed");
  nextValues.set(key, v.value);

  row.append(toggle, name, ty, val);
  wrap.appendChild(row);

  const kids = document.createElement("div");
  kids.className = "var-children";
  kids.hidden = !S.expanded.has(key);
  if (hasKids) {
    for (const c of v.children) kids.appendChild(varNode(c, key, nextValues));
  }
  wrap.appendChild(kids);
  return wrap;
}

// ------------------------------------------------------------ registers

function renderRegs(regs) {
  const el = $("regs");
  el.textContent = "";
  if (!regs.available) {
    unavailableNote(el, whyUnavailable());
    $("pstate").textContent = "";
    S.prevRegValues = new Map();
    return;
  }
  const next = new Map();
  const rows = [...regs.gprs, { name: "sp", value: regs.sp }, { name: "pc", value: regs.pc }];
  for (const r of rows) {
    const row = document.createElement("div");
    row.className = "reg";
    const n = document.createElement("span");
    n.className = "reg-name";
    n.textContent = r.name;
    const v = document.createElement("span");
    v.className = "reg-val";
    v.textContent = r.value;
    if (/^0x0+$/.test(r.value)) v.classList.add("zero");
    const prev = S.prevRegValues.get(r.name);
    if (prev !== undefined && prev !== r.value) v.classList.add("changed");
    next.set(r.name, r.value);
    row.append(n, v);
    el.appendChild(row);
  }
  S.prevRegValues = next;

  const ps = $("pstate");
  ps.textContent = "";
  const label = document.createElement("span");
  label.className = "reg-name";
  label.textContent = `pstate ${regs.pstate.raw}`;
  ps.appendChild(label);
  for (const f of ["n", "z", "c", "v"]) {
    const b = document.createElement("span");
    b.className = "flag" + (regs.pstate.flags[f] ? " set" : "");
    b.textContent = f.toUpperCase();
    b.title = { n: "negative", z: "zero", c: "carry", v: "overflow" }[f];
    ps.appendChild(b);
  }
}

// ------------------------------------------------------------- timeline

// Latest-wins seek throttle: at most one POST in flight; while it runs the
// newest requested step is remembered and issued on completion. (The server
// applies the same rule to whatever still reaches its queue.)
let seekInFlight = false;
let pendingSeek = null;

/* True while the thumb should follow the user rather than the engine: the
 * pointer is down, or a seek the user asked for has not been answered. */
function scrubUnsettled() {
  return S.scrubbing || seekInFlight || pendingSeek !== null;
}

function renderTimeline() {
  const tl = S.timeline;
  if (!tl) return;
  const unsettled = scrubUnsettled() && S.scrubTarget !== null;
  const shownStep = unsettled ? S.scrubTarget : tl.current_step;
  positionThumb(shownStep, tl.total_steps);
  const label = $("tl-step");
  label.textContent = `step ${shownStep} / ${tl.total_steps}`;
  label.classList.toggle("pending", unsettled);
  $("tl-track").dataset.step = String(tl.current_step); // acknowledged position

  const markers = $("tl-markers");
  markers.textContent = "";
  const pct = (step) => (tl.total_steps ? (step / tl.total_steps) * 100 : 0);
  for (const cp of tl.checkpoints) {
    const m = document.createElement("div");
    m.className = "tl-cp";
    m.style.left = pct(cp.step) + "%";
    m.title = `checkpoint ${cp.id} @ step ${cp.step}`;
    markers.appendChild(m);
  }
  // `hits` is null when the backend does not list them.
  for (const h of tl.hits || []) {
    const m = document.createElement("div");
    m.className = "tl-hit";
    m.style.left = pct(h.step) + "%";
    m.title = `breakpoint ${h.breakpoint_id} hit @ step ${h.step}`;
    markers.appendChild(m);
  }
}

function positionThumb(step, total) {
  const pct = total ? (Math.min(step, total) / total) * 100 : 0;
  $("tl-thumb").style.left = pct + "%";
  $("tl-fill").style.width = pct + "%";
}

function requestSeek(step) {
  if (seekInFlight) {
    pendingSeek = step;
    return;
  }
  seekInFlight = true;
  sendCommand("seek", String(step)).finally(() => {
    seekInFlight = false;
    if (pendingSeek !== null) {
      const s = pendingSeek;
      pendingSeek = null;
      requestSeek(s);
      return;
    }
    // Settled: whatever the user asked for, show what the engine says.
    if (!S.scrubbing) {
      S.scrubTarget = null;
      renderTimeline();
    }
  });
}

function initTimeline() {
  const track = $("tl-track");

  const stepFromEvent = (ev) => {
    const tl = S.timeline;
    if (!tl || !tl.total_steps) return 0;
    const rect = track.getBoundingClientRect();
    const ratio = Math.min(1, Math.max(0, (ev.clientX - rect.left) / rect.width));
    return Math.round(ratio * tl.total_steps);
  };

  const scrubTo = (ev) => {
    if (!S.timeline) return;
    const step = stepFromEvent(ev);
    // While dragging, the thumb and readout follow the pointer at once.
    S.scrubTarget = step;
    renderTimeline();
    requestSeek(step);
  };

  const finish = () => {
    S.scrubbing = false;
    track.classList.remove("scrubbing");
    if (!scrubUnsettled()) S.scrubTarget = null;
    renderTimeline();
  };

  track.addEventListener("pointerdown", (ev) => {
    if (!usable("seek")) return;
    S.scrubbing = true;
    track.classList.add("scrubbing");
    track.setPointerCapture(ev.pointerId);
    scrubTo(ev);
  });
  track.addEventListener("pointermove", (ev) => {
    if (S.scrubbing) scrubTo(ev);
  });
  track.addEventListener("pointerup", (ev) => {
    if (!S.scrubbing) return;
    scrubTo(ev);
    finish();
  });
  track.addEventListener("pointercancel", () => {
    if (S.scrubbing) finish();
  });
}

// ----------------------------------------------------------------- init

initControls();
initTimeline();
renderControls();
if (TOKEN) {
  loadCapabilities();
  connectWs();
} else {
  showTokenProblem();
}
