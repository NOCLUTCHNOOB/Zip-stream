"use strict";

// Run with: node app/ui/queue.test.js
const assert = require("node:assert/strict");
const { createQueue } = require("./queue.js");

const names = (q) => q.items().map((i) => i.label).join(",");

{
  const q = createQueue();
  assert.equal(q.has(), false);
  const a = q.add({ input: "a" }, "A", "pw");
  const b = q.add({ input: "b" }, "B");
  const c = q.add({ input: "c" }, "C");
  assert.deepEqual([a, b, c], [1, 2, 3]);
  assert.equal(q.waiting(), 3);
  assert.equal(q.get(b).password, "", "no password means empty");
  assert.equal(q.nextWaiting().label, "A", "the first one added runs first");

  // Moving swaps neighbours and stops at the ends.
  assert.equal(q.move(c, -1), true);
  assert.equal(names(q), "A,C,B");
  assert.equal(q.move(a, -1), false);
  assert.equal(q.move(b, 1), false);
  assert.equal(names(q), "A,C,B");
}

{
  const q = createQueue();
  const a = q.add({ input: "a" }, "A", "secret");
  const b = q.add({ input: "b" }, "B");
  q.setState(a, "running");
  assert.equal(q.running(), true);
  assert.equal(q.nextWaiting().label, "B", "a running item is not picked twice");
  assert.equal(q.remove(a), false, "the running item cannot be removed");
  assert.equal(q.move(b, -1), false, "or moved past");
  q.setState(a, "done", "Extracted 3 files");
  assert.equal(q.get(a).password, "", "a finished item forgets its password");
  assert.equal(q.get(a).message, "Extracted 3 files");
  assert.equal(q.running(), false);
  q.setState(b, "failed", "Link expired");
  assert.equal(q.nextWaiting(), null);
  assert.equal(q.waiting(), 0);
}

{
  const q = createQueue();
  const a = q.add({ input: "a", dest: "/x" }, "A", "keep");
  const b = q.add({ input: "b" }, "B");
  const c = q.add({ input: "c" }, "C");
  q.setState(a, "failed", "boom");
  q.setState(b, "done", "ok");
  q.setState(c, "stopped", "Stopped");
  // A failed or stopped item can run again and then carries on from what it saved.
  assert.equal(q.retry(b), false, "a finished item is not retried");
  assert.equal(q.retry(a), true);
  assert.equal(q.get(a).state, "waiting");
  assert.equal(q.get(a).message, "");
  assert.equal(q.get(a).job.resume, true);
  assert.equal(q.get(a).job.dest, "/x");
  assert.equal(q.get(a).password, "keep", "a failed item keeps its password for the retry");
  assert.equal(q.retry(c), true);
  q.setState(a, "failed", "again");
  q.clearFinished();
  assert.equal(names(q), "C", "done and failed go, the waiting one stays");
  assert.equal(q.remove(c), true);
  assert.equal(q.has(), false);
  assert.equal(q.remove(99), false);
}

{
  // Every change is reported, and what is reported has no password and nothing done.
  let calls = 0;
  const q = createQueue(() => { calls += 1; });
  const a = q.add({ input: "a", dest: "/x" }, "A", "hunter2", true);
  const b = q.add({ input: "b" }, "B");
  assert.equal(calls, 2);
  q.move(b, -1); q.setState(a, "running"); q.setState(a, "stopped", "x"); q.retry(a);
  q.setState(a, "running"); q.setState(b, "done", "ok"); q.remove(99); q.clearFinished();
  assert.equal(calls, 9, "each real change is reported, a refused one is not");
  q.setPassword(a, "other");
  assert.equal(calls, 9, "a password is not something to remember");
  const snap = q.snapshot();
  assert.equal(JSON.stringify(snap).includes("hunter2"), false);
  assert.equal(JSON.stringify(snap).includes("other"), false);
  assert.equal(JSON.stringify(snap).includes('"password"'), false, "no password field at all");
  assert.equal(snap.length, 1, "done is not kept");
  assert.equal(snap[0].state, "stopped", "an item that was running counts as stopped");
  assert.equal(snap[0].needs_password, true);
  assert.equal(snap[0].job.resume, true);
}

{
  // Coming back after a restart.
  const q = createQueue();
  q.restore([
    { job: { input: "a" }, label: "A", state: "waiting", message: "", needs_password: true },
    { job: { input: "b" }, label: "B", state: "failed", message: "Link expired" },
    { job: { input: "c" }, label: "C", state: "running" },
    { job: { input: "d" }, label: "D", state: "done" },
    { label: "no job", state: "waiting" },
    null,
  ]);
  assert.equal(names(q), "A,B", "only what can still run or retry comes back");
  const [a, b] = q.items();
  assert.equal(a.password, "");
  assert.equal(q.lacksPassword(a.id), true, "a restored item that needs a password asks again");
  assert.equal(q.lacksPassword(b.id), false);
  assert.equal(b.message, "Link expired");
  q.setPassword(a.id, "pw");
  assert.equal(q.lacksPassword(a.id), false);
  assert.equal(q.nextWaiting().label, "A");
  const c = q.add({ input: "e" }, "E");
  assert.ok(c > b.id, "new ids never repeat restored ones");
  q.restore(undefined);
  assert.equal(q.has(), false);
}

console.log("queue ok");
