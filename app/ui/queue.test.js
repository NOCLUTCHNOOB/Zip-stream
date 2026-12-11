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

console.log("queue ok");
