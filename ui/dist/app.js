/* chronos web UI client.
 *
 * Hand-written vanilla JS, no dependencies, no build step (ui/dist is the
 * source). Talks to the chronos-server JSON API described in docs/UI_API.md:
 * REST for reads and commands, a WebSocket for authoritative state pushes.
 *
 * The timeline scrubber is optimistic: dragging moves the thumb and step
 * readout immediately and issues throttled `seek` commands (latest-wins, one
 * in flight); the panels then catch up from the WebSocket pushes.
 */
"use strict";

const $ = (id) => document.getElementById(id);

// ---------------------------------------------------------------- state

const S = {
  state: null,          // SessionState
  timeline: null,       // Timeline
  sourceCache: new Map(), // file -> SourceFile
  sourceFile: null,     // file currently rendered
  frames: [],
  curFrame: 0,
  expanded: new Set(),  // variable paths expanded by the user
  prevVarValues: new Map(),
  prevRegValues: new Map(),
  scrubbing: false,
};

// ------------------------------------------------------------- fetching

async function apiGet(path) {
  const r = await fetch(path);
  if (!r.ok) throw new Error(`${path}: HTTP ${r.status}`);
  return r.json();
}

async function sendCommand(cmd, arg = null) {
  const r = await fetch("/api/command", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ cmd, arg }),
  });
  const body = await r.json().catch(() => ({}));
  if (!r.ok) {
    toast(body.error || `${cmd}: HTTP ${r.status}`);
    return null;
  }
  return body; // SessionState; the WS push drives rendering.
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

function connectWs() {
  const ws = new WebSocket(`ws://${location.host}/api/ws`);
  ws.onmessage = (ev) => {
    let msg;
    try { msg = JSON.parse(ev.data); } catch { return; }
    if (msg.type === "state") applyPush(msg.state, msg.timeline);
  };
  ws.onopen = () => refreshAll();
  ws.onclose = () => {
    setPill("disconnected", "");
    setTimeout(connectWs, 1000);
  };
}

function applyPush(state, timeline) {
  S.state = state;
  S.timeline = timeline;
  S.curFrame = 0; // a stop invalidates the frame selection
  renderStatus();
  renderTimeline();
  renderSourceForState();
  refreshPanels();
}

async function refreshAll() {
  try {
    const [state, timeline] = await Promise.all([
      apiGet("/api/state"),
      apiGet("/api/timeline"),
    ]);
    applyPush(state, timeline);
  } catch (e) {
    toast(String(e));
  }
}

async function refreshPanels() {
  try {
    const [stack, locals, regs] = await Promise.all([
      apiGet("/api/stack"),
      apiGet(`/api/locals?frame=${S.curFrame}`),
      apiGet("/api/registers"),
    ]);
    S.frames = stack.frames;
    renderStack();
    renderVars(locals);
    renderRegs(regs);
  } catch (e) {
    toast(String(e));
  }
}

// --------------------------------------------------------------- status

function setPill(text, cls) {
  const pill = $("status-pill");
  pill.textContent = text;
  pill.className = "pill " + cls;
}

function renderStatus() {
  const st = S.state;
  if (!st) return;
  setPill(st.status, st.status);
  $("stop-reason").textContent = st.stop_reason ? `· ${st.stop_reason}` : "";
  $("cur-pc").textContent = st.pc || "";
  $("cur-loc").textContent = st.location
    ? `${st.location.file}:${st.location.line}`
    : (st.status === "exited" ? `exit ${st.exit_code}` : "");
  // Forward execution is impossible past the end of the recording.
  const exited = st.status === "exited";
  for (const b of document.querySelectorAll("#ctl-forward button")) {
    b.disabled = exited;
  }
}

// --------------------------------------------------------------- source

function renderSourceForState() {
  const st = S.state;
  const frame = S.frames[S.curFrame];
  // Prefer the selected frame's file; fall back to the stop location.
  const file = (S.curFrame > 0 && frame) ? frame.file
    : (st && st.location ? st.location.file : S.sourceFile);
  if (!file) return;
  loadSource(file).then(() => paintSourceDecorations());
}

async function loadSource(file) {
  if (S.sourceCache.has(file)) {
    buildSourceDom(file);
    return;
  }
  try {
    const src = await apiGet(`/api/source?file=${encodeURIComponent(file)}`);
    S.sourceCache.set(file, src);
    buildSourceDom(file);
  } catch {
    S.sourceCache.set(file, null); // remember the miss
    buildSourceDom(file);
  }
}

function buildSourceDom(file) {
  if (S.sourceFile === file && $("source").childElementCount > 0) return;
  S.sourceFile = file;
  const container = $("source");
  container.textContent = "";
  const src = S.sourceCache.get(file);
  $("source-title").textContent = file;
  if (!src) {
    const d = document.createElement("div");
    d.className = "no-source";
    d.textContent = `no source available for ${file}`;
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
    gutter.title = `toggle breakpoint at ${file}:${line}`;
    const dot = document.createElement("span");
    dot.className = "bp-dot";
    const num = document.createElement("span");
    num.textContent = line;
    gutter.append(dot, num);
    gutter.addEventListener("click", () => toggleBreakpoint(file, line));

    const code = document.createElement("span");
    code.className = "src-code";
    code.textContent = text.length ? text : " ";

    row.append(gutter, code);
    container.appendChild(row);
  });
  paintSourceDecorations();
}

function paintSourceDecorations() {
  const st = S.state;
  if (!st) return;
  const bpLines = new Set(
    st.breakpoints.filter((b) => b.file === S.sourceFile).map((b) => b.line)
  );
  const curLine =
    st.location && st.location.file === S.sourceFile && S.curFrame === 0
      ? st.location.line : -1;
  const frame = S.frames[S.curFrame];
  const frameLine =
    S.curFrame > 0 && frame && frame.file === S.sourceFile ? frame.line : -1;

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

function toggleBreakpoint(file, line) {
  const existing = (S.state ? S.state.breakpoints : []).find(
    (b) => b.file === file && b.line === line
  );
  if (existing) sendCommand("delete", String(existing.id));
  else sendCommand("break", `${file}:${line}`);
}

// ---------------------------------------------------------------- stack

function renderStack() {
  const ol = $("stack");
  ol.textContent = "";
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
  S.curFrame = index;
  renderStack();
  renderSourceForState();
  try {
    renderVars(await apiGet(`/api/locals?frame=${index}`));
  } catch (e) {
    toast(String(e));
  }
}

// ------------------------------------------------------------ variables

function renderVars(locals) {
  $("vars-frame").textContent =
    S.frames[S.curFrame] ? `frame #${S.curFrame} ${S.frames[S.curFrame].function}` : "";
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

function renderTimeline() {
  const tl = S.timeline;
  if (!tl) return;
  if (!S.scrubbing) positionThumb(tl.current_step, tl.total_steps);
  $("tl-step").textContent = `step ${tl.current_step} / ${tl.total_steps}`;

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
  for (const h of tl.hits) {
    const m = document.createElement("div");
    m.className = "tl-hit";
    m.style.left = pct(h.step) + "%";
    m.title = `breakpoint ${h.breakpoint_id} hit @ step ${h.step}`;
    markers.appendChild(m);
  }
}

function positionThumb(step, total) {
  const pct = total ? (step / total) * 100 : 0;
  $("tl-thumb").style.left = pct + "%";
  $("tl-fill").style.width = pct + "%";
}

// Latest-wins seek throttle: at most one POST in flight; while it runs the
// newest requested step is remembered and issued on completion.
let seekInFlight = false;
let pendingSeek = null;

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
    const tl = S.timeline;
    if (!tl) return;
    const step = stepFromEvent(ev);
    // Optimistic: thumb + readout move immediately, before the server replies.
    positionThumb(step, tl.total_steps);
    $("tl-step").textContent = `step ${step} / ${tl.total_steps}`;
    requestSeek(step);
  };

  track.addEventListener("pointerdown", (ev) => {
    S.scrubbing = true;
    track.classList.add("scrubbing");
    track.setPointerCapture(ev.pointerId);
    scrubTo(ev);
  });
  track.addEventListener("pointermove", (ev) => {
    if (S.scrubbing) scrubTo(ev);
  });
  const end = (ev) => {
    if (!S.scrubbing) return;
    S.scrubbing = false;
    track.classList.remove("scrubbing");
    scrubTo(ev);
  };
  track.addEventListener("pointerup", end);
  track.addEventListener("pointercancel", () => {
    S.scrubbing = false;
    track.classList.remove("scrubbing");
    renderTimeline();
  });
}

// ------------------------------------------------------------- controls

function initControls() {
  for (const b of document.querySelectorAll("#controls button")) {
    b.addEventListener("click", () => sendCommand(b.dataset.cmd));
  }
  document.addEventListener("keydown", (ev) => {
    if (ev.target instanceof HTMLInputElement) return;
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
    if (cmd) {
      ev.preventDefault();
      sendCommand(cmd);
    }
  });
}

// ----------------------------------------------------------------- init

initControls();
initTimeline();
connectWs();
