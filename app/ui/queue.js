"use strict";

// The list of things waiting to run, one after another. No page code in here, so it can be
// tested on its own (queue.test.js).
//
// An item is { id, job, label, password, needsPassword, state, message } where state is one of
// "waiting", "running", "done", "failed" or "stopped".
//
// `onChange` is called after every change that should be remembered. What is remembered is
// `snapshot()`: it has no password, so a password lives in memory only, and a restored item
// that needs one asks for it again.
function createQueue(onChange) {
  let items = [];
  let nextId = 1;
  const find = (id) => items.find((item) => item.id === id);
  const changed = () => { if (onChange) onChange(); };

  return {
    add(job, label, password, needsPassword) {
      const item = {
        id: nextId++, job, label, password: password || "",
        needsPassword: !!needsPassword, state: "waiting", message: "",
      };
      items.push(item);
      changed();
      return item.id;
    },
    items: () => items.slice(),
    get: (id) => find(id) || null,
    has: () => items.length > 0,
    waiting: () => items.filter((item) => item.state === "waiting").length,
    running: () => items.some((item) => item.state === "running"),
    nextWaiting: () => items.find((item) => item.state === "waiting") || null,
    // The one being worked on can neither be removed nor moved.
    remove(id) {
      const item = find(id);
      if (!item || item.state === "running") return false;
      items = items.filter((other) => other !== item);
      changed();
      return true;
    },
    move(id, delta) {
      const from = items.findIndex((item) => item.id === id);
      const to = from + delta;
      if (from < 0 || to < 0 || to >= items.length) return false;
      if (items[from].state === "running" || items[to].state === "running") return false;
      [items[from], items[to]] = [items[to], items[from]];
      changed();
      return true;
    },
    setState(id, state, message) {
      const item = find(id);
      if (!item) return;
      item.state = state;
      item.message = message || "";
      // A password is only needed while the item can still run.
      if (state === "done") item.password = "";
      changed();
    },
    // Typed in the list for an item that came back without its password. Not remembered.
    setPassword(id, password) {
      const item = find(id);
      if (item) item.password = password;
    },
    // Whether it cannot run yet because its password is missing.
    lacksPassword(id) {
      const item = find(id);
      return !!item && item.needsPassword && !item.password;
    },
    // Puts a failed or stopped item back to wait, keeping what it already did.
    retry(id) {
      const item = find(id);
      if (!item || (item.state !== "failed" && item.state !== "stopped")) return false;
      item.state = "waiting";
      item.message = "";
      item.job = { ...item.job, resume: true };
      changed();
      return true;
    },
    // Takes away what is finished; the rest keeps its order.
    clearFinished() {
      items = items.filter((item) => item.state !== "done" && item.state !== "failed");
      changed();
    },
    // What is kept between runs of the program: no password, nothing that is done, and an item
    // that was running when the program closed counts as stopped (its work is under Unfinished).
    snapshot() {
      return items
        .filter((item) => item.state !== "done")
        .map((item) => ({
          job: { ...item.job },
          label: item.label,
          state: item.state === "running" ? "stopped" : item.state,
          message: item.message,
          needs_password: item.needsPassword,
        }));
    },
    // Puts back what snapshot() gave, at the start of the program. Does not call onChange.
    restore(saved) {
      items = [];
      for (const s of saved || []) {
        if (!s || !s.job || typeof s.label !== "string") continue;
        if (!["waiting", "failed", "stopped"].includes(s.state)) continue;
        items.push({
          id: nextId++, job: s.job, label: s.label, password: "",
          needsPassword: !!s.needs_password, state: s.state, message: s.message || "",
        });
      }
    },
  };
}

if (typeof module !== "undefined") module.exports = { createQueue };
else window.createQueue = createQueue;
