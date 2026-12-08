"use strict";

// Names and messages come from archives and servers: they are only ever set as text.
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
const views = ["empty", "looking", "problem", "found", "running", "result"];

let found = null;    // what the last look returned
let input = "";      // what it was asked about
let asked = 0;       // to drop answers to older questions
let busy = false;
const dests = {};    // the "Save to" text for each action

function show(view) {
  for (const v of views) $(v).hidden = v !== view;
}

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

async function look(text) {
  if (busy) return;
  const mine = ++asked;
  input = text.trim();
  $("source").value = input;
  found = null;
  if (!input) { show("empty"); return; }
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
  $("go").textContent = buttonLabel();
  $("dest-label").textContent = action() === "download" ? "Save as"
    : found.kind === "folder" ? "Extract into" : "Save to";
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

function progress(p) {
  if (!busy) return;
  zip.unknown = !p.total_bytes;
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
  $("files").textContent = action() === "download" ? ""
    : p.files_total ? `${p.files_done.toLocaleString()} of ${plural(p.files_total, "file", "files")}`
      : p.files_done ? plural(p.files_done, "file", "files") : "";
  $("running-archive").textContent = p.archive;
  $("running-archive").hidden = !p.archive;
  fill($("recent"), p.recent);
  $("recent").hidden = false;
}

async function start() {
  const job = { input, action: action(), dest: $("dest").value, replace: $("replace").checked };
  const verb = job.action === "download" ? "Downloading" : "Extracting";
  lock(true);
  $("running-title").textContent = `${verb} ${found.name}`;
  $("stop").disabled = false;
  $("stop").textContent = "Stop";
  zip.shown = 0;
  progress({ done_bytes: 0, total_bytes: 0, files_done: 0, files_total: 0,
    bytes_per_second: 0, recent: [], archive: "" });
  $("amount").textContent = "Starting…";
  show("running");
  if (!zip.frame) zip.frame = requestAnimationFrame(animate);
  $("stop").focus();
  try {
    const done = await invoke("start", { job });
    lock(false);
    $("headline").textContent = done.headline;
    $("result-text").textContent = done.folder;
    fill($("notes"), done.notes);
    $("open").hidden = false;
    $("again").textContent = "Back";
    show("result");
    $("open").focus();
  } catch (failure) {
    lock(false);
    if (failure.stopped) {
      $("headline").textContent = "Stopped";
      $("result-text").textContent = "Start it again with the same folder to carry on. "
        + "7z and RAR archives start from the beginning.";
    } else {
      $("headline").textContent = failure.message || String(failure);
      $("result-text").textContent =
        failure.detail && !failure.message.includes(failure.detail) ? failure.detail : "";
    }
    fill($("notes"), []);
    $("open").hidden = true;
    $("again").textContent = "Back";
    show("result");
    $("again").focus();
  }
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
  if (!busy && found) start();
});
$("stop").addEventListener("click", () => {
  $("stop").disabled = true;
  $("stop").textContent = "Stopping…";
  invoke("stop");
});
$("open").addEventListener("click", () => {
  invoke("open_result").catch((message) => { $("result-text").textContent = message; });
});
// Look again: the suggestion changes now that something is there.
$("again").addEventListener("click", () => look(input));

listen("progress", (e) => progress(e.payload));
listen("tauri://drag-enter", () => { if (!busy) document.body.classList.add("dragging"); });
listen("tauri://drag-leave", () => document.body.classList.remove("dragging"));
listen("tauri://drag-drop", (e) => {
  document.body.classList.remove("dragging");
  if (!busy && e.payload.paths && e.payload.paths.length) look(e.payload.paths[0]);
});

invoke("initial_input").then((path) => { if (path) look(path); });
