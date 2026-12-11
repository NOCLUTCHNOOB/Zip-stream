"use strict";

// The list of things waiting to run, one after another. No page code in here, so it can be
// tested on its own (queue.test.js). It lives in memory only: a password in it is never stored.
//
// An item is { id, job, label, password, state, message } where state is one of
// "waiting", "running", "done", "failed" or "stopped".
function createQueue() {
  let items = [];
  let nextId = 1;
  const find = (id) => items.find((item) => item.id === id);

  return {
    add(job, label, password) {
      const item = { id: nextId++, job, label, password: password || "", state: "waiting", message: "" };
      items.push(item);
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
      return true;
    },
    move(id, delta) {
      const from = items.findIndex((item) => item.id === id);
      const to = from + delta;
      if (from < 0 || to < 0 || to >= items.length) return false;
      if (items[from].state === "running" || items[to].state === "running") return false;
      [items[from], items[to]] = [items[to], items[from]];
      return true;
    },
    setState(id, state, message) {
      const item = find(id);
      if (!item) return;
      item.state = state;
      item.message = message || "";
      // A password is only needed while the item can still run.
      if (state === "done") item.password = "";
    },
    // Puts a failed or stopped item back to wait, keeping what it already did.
    retry(id) {
      const item = find(id);
      if (!item || (item.state !== "failed" && item.state !== "stopped")) return false;
      item.state = "waiting";
      item.message = "";
      item.job = { ...item.job, resume: true };
      return true;
    },
    // Takes away what is finished; the rest keeps its order.
    clearFinished() {
      items = items.filter((item) => item.state !== "done" && item.state !== "failed");
    },
  };
}

if (typeof module !== "undefined") module.exports = { createQueue };
else window.createQueue = createQueue;
