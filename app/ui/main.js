"use strict";

// Names and messages come from archives and servers: they are only ever set as text.
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
const views = ["empty", "looking", "problem", "found", "running", "result"];

// Links added to run one after another (queue.js). Every change is saved, so the list is still
// there after closing the program; a password is not saved.
const queue = createQueue(saveQueue);
function saveQueue() {
  invoke("queue_save", { items: queue.snapshot() }).catch(() => {});
}
let found = null;    // what the last look returned
let input = "";      // what it was asked about
let asked = 0;       // to drop answers to older questions
let busy = false;
const dests = {};    // the "Save to" text for each action

function show(view) {
  for (const v of views) $(v).hidden = v !== view;
}

// The options under "More options": remembered between runs, sent with every run.
const OPTION_FIELDS = { extra: 2, connections: 0, speed: 0 };
function number(id) {
  const v = Number.parseFloat($(id).value);
  return Number.isFinite(v) && v >= 0 ? v : OPTION_FIELDS[id];
}
function options() {
  const gb = number("extra");
  const connections = Math.min(64, Math.round(number("connections")));
  const mb = number("speed");
  try {
    localStorage.setItem("options", JSON.stringify({ extra: gb, connections, speed: mb }));
  } catch { /* optional */ }
  return {
    extra_space: Math.round(gb * 1024 * 1024 * 1024),
    connections: connections > 0 ? connections : null,
    max_rate: mb > 0 ? Math.round(mb * 1024 * 1024) : null,
  };
}
try {
  const saved = JSON.parse(localStorage.getItem("options") || "{}");
  for (const id of Object.keys(OPTION_FIELDS)) {
    if (Number.isFinite(saved[id]) && saved[id] >= 0) $(id).value = String(saved[id]);
  }
} catch { /* optional */ }

const baseName = (path) => path.replace(/[\\/]+$/, "").split(/[\\/]/).pop();
const isLink = (text) => /^https?:\/\//i.test(text);

function lock(on) {
  busy = on;
  for (const id of ["source", "pick-file", "pick-folder"]) $(id).disabled = on;
}

function bytes(n) {
  const units = ["bytes", "KB", "MB", "GB", "TB"];
  let u = 0;
  while (n >= 1000 && u < units.length - 1) { n /= 1024; u += 1; }
  return `${u === 0 || n >= 100 ? Math.round(n) : n.toFixed(1)} ${units[u]}`;
}

function plural(n, one, many) {
  return `${n.toLocaleString()} ${n === 1 ? one : many}`;
}

function duration(seconds) {
  if (seconds < 60) return `${Math.max(1, Math.round(seconds))} s`;
  if (seconds < 3600) return `${Math.round(seconds / 60)} min`;
  return `${(seconds / 3600).toFixed(1)} h`;
}

function fill(list, items) {
  list.replaceChildren(...items.map((text) => {
    const li = document.createElement("li");
    li.textContent = text;
    li.title = text;
    return li;
  }));
  list.hidden = items.length === 0;
}

function problem(failure) {
  $("problem-text").textContent = failure.message || String(failure);
  const detail = failure.detail && !failure.message.includes(failure.detail) ? failure.detail : "";
  $("problem-detail").textContent = detail;
  show("problem");
}

// ---- choosing what to open ----

// The password of the run, in memory only: it is never stored anywhere.
let secret = "";

async function look(text) {
  if (busy) return;
  const mine = ++asked;
  input = text.trim();
  $("source").value = input;
  found = null;
  secret = "";
  $("password").value = "";
  if (!input) { home(); return; }
  show("looking");
  try {
    const answer = await invoke("look", { input });
    if (mine !== asked || busy) return;
    found = answer;
    present();
  } catch (failure) {
    if (mine === asked && !busy) problem(failure);
  }
}

function present() {
  $("name").textContent = found.name;
  const facts = [found.format];
  if (found.kind === "folder") facts.push(plural(found.archives.length, "archive", "archives"));
  if (found.size !== null) facts.push(bytes(found.size));
  if (found.files !== null) facts.push(plural(found.files, "file", "files"));
  if (found.unpacked !== null) facts.push(`${bytes(found.unpacked)} unpacked`);
  $("facts").textContent = facts.join(", ");
  fill($("archives"), found.archives.slice(0, 8));
  if (found.archives.length > 8) {
    const more = document.createElement("li");
    more.textContent = `and ${found.archives.length - 8} more`;
    $("archives").append(more);
  }
  $("note").textContent = found.note || "";
  $("note").hidden = !found.note;

  dests.extract = found.extract_to;
  dests.download = found.download_to;
  $("replace").checked = false;
  $("form").hidden = found.actions.length === 0;
  $("extract-label").textContent = found.kind === "link" ? "Download and extract" : "Extract";
  for (const radio of $("form").elements.action) {
    radio.parentElement.hidden = !found.actions.includes(radio.value);
    radio.checked = radio.value === found.actions[0];
  }
  $("actions").hidden = found.actions.length < 2;
  show("found");
  if (found.actions.length) {
    chosen();
    $("go").focus();
  }
}

const action = () => $("form").elements.action.value;

function buttonLabel() {
  if (action() === "download") return "Download";
  return found.kind === "link" ? "Download and extract" : "Extract";
}

function chosen() {
  $("dest").value = dests[action()];
  // The end of a long path is the part that matters.
  requestAnimationFrame(() => { $("dest").scrollLeft = $("dest").scrollWidth; });
  $("go").textContent = buttonLabel();
  $("password-box").hidden = !(found.encrypted && action() === "extract");
  $("dest-label").textContent = action() === "download" ? "Save as"
    : found.kind === "folder" ? "Extract into" : "Save to";
}

// ---- the start screen ----

function button(label, onClick) {
  const b = document.createElement("button");
  b.type = "button";
  b.textContent = label;
  b.addEventListener("click", onClick);
  return b;
}

// Resuming never throws progress away; "replace" is as it was chosen.
function resumeJob({ action, dest, replace }, link) {
  return { input: link, action, dest, replace, resume: true };
}

function unfinishedRow(item) {
  const li = document.createElement("li");
  const what = document.createElement("div");
  what.className = "what";
  const text = document.createElement("div");
  text.className = "text";
  const name = document.createElement("div");
  name.textContent = baseName(item.dest);
  const where = document.createElement("div");
  where.className = "muted";
  where.textContent = `${item.action === "download" ? "Download to" : "Extract to"} ${item.dest}`;
  where.title = item.dest;
  text.append(name, where);

  const form = document.createElement("form");
  form.className = "row";
  form.hidden = true;
  const link = document.createElement("input");
  link.type = "text";
  link.placeholder = "Paste the new link";
  link.setAttribute("aria-label", `New link for ${baseName(item.dest)}`);
  const go = document.createElement("button");
  go.textContent = "Resume";
  form.append(link, go);
  form.addEventListener("submit", (e) => {
    e.preventDefault();
    if (link.value.trim()) start(resumeJob(item, link.value.trim()), "");
  });

  what.append(text, button("Resume", () => start(resumeJob(item, item.input), "")));
  if (isLink(item.input)) {
    what.append(button("New link", () => { form.hidden = !form.hidden; link.focus(); }));
  }
  what.append(button("Remove", async () => {
    await invoke("forget", { item });
    home();
  }));
  li.append(what, form);
  return li;
}

async function home() {
  if (busy) return;
  const mine = ++asked;
  input = "";
  found = null;
  $("source").value = "";
  show("empty");
  renderQueue();
  const items = await invoke("unfinished");
  if (mine !== asked) return;
  $("unfinished-list").replaceChildren(...items.map(unfinishedRow));
  $("unfinished").hidden = items.length === 0;
}

// ---- running ----

const zip = { shown: 0, target: 0, unknown: false, frame: 0 };
const still = window.matchMedia("(prefers-reduced-motion: reduce)");

// The progress bar is a zipper: open behind the pull, closed ahead of it.
function drawZip(time) {
  const canvas = $("zip-canvas");
  const ratio = window.devicePixelRatio || 1;
  const w = canvas.clientWidth;
  const h = canvas.clientHeight;
  if (!w) return;
  if (canvas.width !== Math.round(w * ratio) || canvas.height !== Math.round(h * ratio)) {
    canvas.width = Math.round(w * ratio);
    canvas.height = Math.round(h * ratio);
  }
  const g = canvas.getContext("2d");
  g.setTransform(ratio, 0, 0, ratio, 0, 0);
  g.clearRect(0, 0, w, h);
  const css = getComputedStyle(document.documentElement);
  const brass = css.getPropertyValue("--brass").trim();
  const grey = css.getPropertyValue("--teeth").trim();

  let at = zip.shown;
  if (zip.unknown) at = still.matches ? 0.5 : 0.5 - 0.42 * Math.cos(time / 700);
  const pull = 9 + at * (w - 18);
  const mid = h / 2;
  const pitch = 8;
  for (let i = 0, x = 1; x + 4 <= w; i += 1, x += pitch / 2) {
    const top = i % 2 === 0;
    const behind = pull - x;
    // How far the two halves have come apart here.
    const open = behind <= 0 ? 0 : Math.min(1, behind / 56) * (mid - 8);
    const y = top ? mid - 6 - open : mid - 2 + open;
    g.fillStyle = behind > 0 && !zip.unknown ? brass : grey;
    g.fillRect(x, y, 3.2, 8);
  }
  g.fillStyle = brass;
  g.beginPath();
  g.roundRect(pull - 8, mid - 10, 16, 20, [4, 8, 8, 4]);
  g.fill();
  g.fillStyle = css.getPropertyValue("--bg").trim();
  g.fillRect(pull - 3, mid - 3, 6, 6);
}

function animate(time) {
  const gap = zip.target - zip.shown;
  zip.shown = still.matches || Math.abs(gap) < 0.001 ? zip.target : zip.shown + gap * 0.18;
  drawZip(time);
  zip.frame = busy ? requestAnimationFrame(animate) : 0;
}

let job = null;      // what is running, or ran last
let state = "running";
let stopping = false;

// Pause, an expired link and a lost connection.
function showState(p) {
  state = p.state;
  const name = shownName(job.input);
  const verb = job.action === "download" ? "Downloading" : "Extracting";
  const title = { paused: "Paused", expired: "Link expired", offline: "Connection lost" }[state];
  $("running-title").textContent = name ? `${title || verb}: ${name}` : title || verb;
  const waiting = {
    paused: "Resume carries on from this exact point. Keep ZipStream open until then.",
    expired: "Get a fresh link for the same file and paste it here. Nothing is lost.",
    offline: "Trying again every few seconds. Nothing is lost.",
  }[state];
  $("waiting").textContent = waiting || "";
  $("waiting").hidden = !waiting;
  const wantsLink = state === "paused" || state === "expired";
  if (wantsLink && $("link-panel").hidden) $("link-error").textContent = "";
  $("link-panel").hidden = !wantsLink;
  $("pause").hidden = !p.can_pause || state === "expired" || stopping;
  $("pause").textContent = state === "running" ? "Pause" : state === "offline" ? "Try now" : "Resume";
}

// What to call the thing being worked on. A link often ends in an access token or an id, not
// a name: that is long, has no spaces and is meaningless to read, so it is left out.
function shownName(input) {
  const raw = baseName(input.split(/[?#]/)[0]) || "";
  if (!isLink(input)) return raw || input;
  const name = decode(raw);
  const looksLikeToken = name.length > 40 && !/\s/.test(name)
    && !/\.(zip|rar|7z|tar|gz|tgz|xz|zst|bz2|iso|exe|msi|dmg|mp4|mkv|pdf)$/i.test(name);
  const generic = /^(download|file|get|dl|index\.html?)$/i.test(name);
  return looksLikeToken || generic ? "" : name;
}

function decode(name) {
  try { return decodeURIComponent(name); } catch { return name; }
}

function progress(p) {
  if (!busy) return;
  showState(p);
  zip.unknown = !p.total_bytes && state === "running";
  zip.target = p.total_bytes ? p.done_bytes / p.total_bytes : 0;
  // A folder run starts over with each archive.
  if (zip.target < zip.shown - 0.02) zip.shown = zip.target;
  if (p.total_bytes) $("zip").setAttribute("aria-valuenow", Math.floor(zip.target * 100));
  else $("zip").removeAttribute("aria-valuenow");

  let amount = p.total_bytes
    ? `${bytes(p.done_bytes)} of ${bytes(p.total_bytes)}`
    : bytes(p.done_bytes);
  if (p.bytes_per_second) {
    amount += `, ${bytes(p.bytes_per_second)}/s`;
    const left = p.total_bytes - p.done_bytes;
    if (p.total_bytes && left > 0) amount += `, about ${duration(left / p.bytes_per_second)} left`;
  }
  $("amount").textContent = amount;
  $("files").textContent = job.action === "download" ? ""
    : p.files_total ? `${p.files_done.toLocaleString()} of ${plural(p.files_total, "file", "files")}`
      : p.files_done ? plural(p.files_done, "file", "files") : "";
  $("running-archive").textContent = p.archive;
  $("running-archive").hidden = !p.archive;
  fill($("recent"), p.recent);
  $("recent").hidden = false;
}

// Sets the window up for a run.
function begin(next) {
  job = next;
  ++asked;
  $("source").value = job.input;
  input = job.input;
  lock(true);
  stopping = false;
  $("stop").disabled = false;
  $("stop").textContent = "Stop";
  $("new-link").value = "";
  zip.shown = 0;
  progress({ done_bytes: 0, total_bytes: 0, files_done: 0, files_total: 0,
    bytes_per_second: 0, recent: [], archive: "", state: "running", can_pause: false });
  $("amount").textContent = "Starting…";
  show("running");
  if (!zip.frame) zip.frame = requestAnimationFrame(animate);
  $("stop").focus();
}

// Runs it and says how it went: { done } or { failure }.
async function execute(payload) {
  try {
    return { done: await invoke("start", { job: payload }) };
  } catch (failure) {
    return { failure };
  } finally {
    lock(false);
  }
}

async function start(next, password) {
  if (busy) return;
  if (password !== undefined) secret = password;
  // The run keeps its own copy in `secret`; the boxes no longer need to hold it.
  $("password").value = "";
  $("retry-password").value = "";
  begin(next);
  report(await execute({ ...job, ...options(), password: secret || null }));
}

function report({ done, failure }) {
  if (done) {
    finished(done.headline, done.folder, done.notes, null);
    return;
  }
  const message = failure.message || String(failure);
  if (failure.stopped) {
    const text = !failure.can_resume
      ? "Starting it again begins from the start for this kind of file."
      : job.action === "download"
        ? "Resume carries on from where it stopped, also after closing ZipStream."
        : failure.kept && failure.kept.saved
          ? `Finished files are kept. ${failure.kept.name} is saved up to ${bytes(failure.kept.bytes)} and continues from there.`
          : failure.kept
            ? `Finished files are kept. ${failure.kept.name} was only ${bytes(failure.kept.bytes)} in, and a position is saved every 16 MB, so it starts again. Let it run longer before stopping.`
            : "Finished files are kept. The file that was in progress starts again. (A big file inside a zip continues from a position saved every 16 MB; a Zstandard one also needs all its downloaded data to fit in the extra disk space setting. For 7z and RAR only finished files are kept.)";
    finished("Stopped", text, [], failure);
  } else {
    const detail = failure.detail && !message.includes(failure.detail) ? failure.detail : "";
    finished(message, detail, [], failure);
  }
}

// ---- the queue ----

function queueRow(item) {
  const li = document.createElement("li");
  const what = document.createElement("div");
  what.className = "what";
  const text = document.createElement("div");
  text.className = "text";
  const name = document.createElement("div");
  name.textContent = item.label;
  name.title = item.label;
  const state = document.createElement("div");
  state.className = "muted state";
  state.textContent = item.state === "waiting" && queue.lacksPassword(item.id)
    ? "Waiting, needs its password"
    : { waiting: "Waiting", running: "Running", stopped: "Stopped" }[item.state] || item.message;
  state.title = state.textContent;
  text.append(name, state);
  what.append(text);
  if (item.needsPassword && item.state !== "running" && item.state !== "done") {
    const pw = document.createElement("input");
    pw.type = "password";
    pw.className = "queue-password";
    pw.placeholder = "Password";
    pw.autocomplete = "off";
    pw.spellcheck = false;
    pw.value = item.password;
    pw.setAttribute("aria-label", `Password for ${item.label}`);
    pw.addEventListener("input", () => queue.setPassword(item.id, pw.value));
    what.append(pw);
  }
  const act = (label, fn) => {
    const b = button(label, () => { fn(); renderQueue(); });
    b.setAttribute("aria-label", `${label} ${item.label}`);
    return b;
  };
  if (item.state === "waiting") {
    what.append(act("Up", () => queue.move(item.id, -1)), act("Down", () => queue.move(item.id, 1)));
  }
  if (item.state === "failed" || item.state === "stopped") {
    what.append(act("Retry", () => queue.retry(item.id)));
  }
  if (item.state !== "running") what.append(act("Remove", () => queue.remove(item.id)));
  li.append(what);
  return li;
}

function renderQueue() {
  $("queue").hidden = !queue.has();
  $("queue-list").replaceChildren(...queue.items().map(queueRow));
  $("queue-start").hidden = !queue.nextWaiting();
}

async function runQueue() {
  if (busy || !queue.nextWaiting()) return;
  const total = queue.waiting();
  const lines = [];
  let ran = 0;
  let stopped = false;
  for (let item = queue.nextWaiting(); item && !stopped; item = queue.nextWaiting()) {
    // A restored item has lost its password on purpose; it has to be typed again.
    if (queue.lacksPassword(item.id)) {
      const message = "Needs its password: type it in the list, then Retry.";
      queue.setState(item.id, "failed", message);
      lines.push(`${item.label}: ${message}`);
      continue;
    }
    ran += 1;
    queue.setState(item.id, "running");
    begin(item.job);
    $("running-queue").textContent = `Queue: ${ran} of ${total}`;
    $("running-queue").hidden = false;
    const out = await execute({ ...item.job, password: item.password || null });
    if (out.done) {
      queue.setState(item.id, "done", out.done.headline);
      lines.push(`${item.label}: ${out.done.headline}`);
    } else if (out.failure.stopped) {
      queue.setState(item.id, "stopped");
      lines.push(`${item.label}: stopped`);
      stopped = true;
    } else {
      const message = out.failure.message || String(out.failure);
      queue.setState(item.id, "failed", message);
      lines.push(`${item.label}: ${message}`);
    }
  }
  $("running-queue").hidden = true;
  const failed = queue.items().filter((i) => i.state === "failed").length;
  const left = queue.waiting();
  if (stopped) {
    finished("Stopped", left ? `${plural(left, "item is", "items are")} still waiting in the queue.` : "", lines, null);
  } else {
    const done = lines.length - failed;
    finished(failed ? `Queue finished: ${done} done, ${failed} failed`
      : `Queue finished: ${plural(done, "item", "items")} done`, "", lines, null);
  }
  $("open").hidden = true;
  $("again").focus();
}

function finished(headline, text, notes, failure) {
  if (!failure) secret = "";
  $("headline").textContent = headline;
  $("result-text").textContent = text;
  fill($("notes"), notes);
  const again = !!failure && failure.can_resume;
  $("open").hidden = !!failure;
  $("retry").hidden = !again;
  $("retry-form").hidden = !(again && isLink(job.input));
  $("retry-link").value = "";
  const asks = !!failure && failure.password;
  $("password-form").hidden = !asks;
  $("retry-password").value = "";
  show("result");
  (!failure ? $("open") : asks ? $("retry-password") : again ? $("retry") : $("again")).focus();
}

async function useNewLink() {
  const link = $("new-link").value.trim();
  if (!link) return;
  $("use-link").disabled = true;
  $("link-error").textContent = "Checking the link…";
  try {
    await invoke("new_link", { link });
    job = { ...job, input: link };
    $("source").value = link;
    $("new-link").value = "";
    $("link-error").textContent = "";
  } catch (failure) {
    $("link-error").textContent = failure.message || String(failure);
  }
  $("use-link").disabled = false;
}

// ---- wiring ----

$("source").addEventListener("keydown", (e) => {
  if (e.key === "Enter") look($("source").value);
});
$("source").addEventListener("change", () => {
  if ($("source").value.trim() !== input) look($("source").value);
});
$("source").addEventListener("paste", () => setTimeout(() => look($("source").value), 0));

$("pick-file").addEventListener("click", async () => {
  const path = await invoke("choose_file");
  if (path) look(path);
});
$("pick-folder").addEventListener("click", async () => {
  const path = await invoke("choose_folder");
  if (path) look(path);
});

$("actions").addEventListener("change", chosen);
$("dest").addEventListener("input", () => { dests[action()] = $("dest").value; });
$("change").addEventListener("click", async () => {
  const path = await invoke("choose_destination",
    { current: $("dest").value, kind: found.kind, action: action() });
  if (path) {
    dests[action()] = path;
    chosen();
  }
});
$("form").addEventListener("submit", (e) => {
  e.preventDefault();
  if (!busy && found) {
    start({ input, action: action(), dest: $("dest").value, replace: $("replace").checked },
      $("password").value);
  }
});
$("queue-add").addEventListener("click", () => {
  if (busy || !found) return;
  const needsPassword = found.encrypted && action() === "extract";
  queue.add({ input, action: action(), dest: $("dest").value,
    replace: $("replace").checked, ...options() }, found.name,
  needsPassword ? $("password").value : "", needsPassword);
  home();
});
$("queue-start").addEventListener("click", runQueue);
$("queue-clear").addEventListener("click", () => { queue.clearFinished(); renderQueue(); });
$("pause").addEventListener("click", () => {
  invoke(state === "running" ? "pause" : "resume");
});
$("use-link").addEventListener("click", useNewLink);
$("new-link").addEventListener("keydown", (e) => { if (e.key === "Enter") useNewLink(); });
$("password-form").addEventListener("submit", (e) => {
  e.preventDefault();
  start({ ...job, resume: true }, $("retry-password").value);
});
$("retry").addEventListener("click", () => start(resumeJob(job, job.input)));
$("retry-form").addEventListener("submit", (e) => {
  e.preventDefault();
  const link = $("retry-link").value.trim();
  if (link) start(resumeJob(job, link));
});
$("stop").addEventListener("click", () => {
  stopping = true;
  $("stop").disabled = true;
  $("stop").textContent = "Stopping…";
  $("pause").hidden = true;
  invoke("stop");
});
$("open").addEventListener("click", () => {
  invoke("open_result").catch((message) => { $("result-text").textContent = message; });
});
$("again").addEventListener("click", home);

listen("progress", (e) => progress(e.payload));
listen("tauri://drag-enter", () => { if (!busy) document.body.classList.add("dragging"); });
listen("tauri://drag-leave", () => document.body.classList.remove("dragging"));
listen("tauri://drag-drop", (e) => {
  document.body.classList.remove("dragging");
  if (!busy && e.payload.paths && e.payload.paths.length) look(e.payload.paths[0]);
});

// The queue from last time comes back first, so the start screen shows it.
invoke("queue_load")
  .then((saved) => queue.restore(saved))
  .catch(() => {})
  .then(() => invoke("initial_input"))
  .then((path) => (path ? look(path) : home()));
