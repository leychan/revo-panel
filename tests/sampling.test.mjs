import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import ts from "typescript";

const source = await readFile(new URL("../src/sampling.ts", import.meta.url), "utf8");
const javascript = ts.transpileModule(source, { compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.ESNext } }).outputText;
const { DisplaySampler } = await import(`data:text/javascript;base64,${Buffer.from(javascript).toString("base64")}`);
const settle = () => new Promise(setImmediate);

function fixture() {
  const reads = [], received = [], errors = [], timers = new Map();
  let resets = 0, sequence = 0;
  const sampler = new DisplaySampler(
    () => new Promise((resolve, reject) => reads.push({ resolve, reject })),
    (value) => received.push(value), (error) => errors.push(error), () => resets++,
    (callback) => { timers.set(++sequence, callback); return sequence; },
    (id) => timers.delete(id),
  );
  return { sampler, reads, received, errors, timers, resets: () => resets };
}

test("initially hidden does not sample; hide drops an in-flight result and stops timers", async () => {
  const f = fixture();
  f.sampler.setActive(false);
  assert.equal(f.reads.length, 0);
  f.sampler.setActive(true);
  f.sampler.setActive(false);
  f.reads[0].resolve("stale");
  await settle();
  assert.deepEqual(f.received, []);
  assert.equal(f.timers.size, 0);
});

test("rapid reopening waits for the previous read and refreshes with a new baseline", async () => {
  const f = fixture();
  f.sampler.setActive(true);
  f.sampler.setActive(false);
  f.sampler.setActive(true);
  assert.equal(f.reads.length, 1);
  assert.equal(f.resets(), 3);
  f.reads[0].reject("old error");
  await settle();
  assert.equal(f.reads.length, 2);
  assert.equal(f.timers.size, 0);
  f.reads[1].resolve("current");
  await settle();
  assert.deepEqual(f.received, ["current"]);
  assert.deepEqual(f.errors, []);
  assert.equal(f.timers.size, 1);
  f.sampler.setActive(false);
  assert.equal(f.timers.size, 0);
});

test("a pending read never overlaps a timer and disposal suppresses late results", async () => {
  const f = fixture();
  f.sampler.setActive(true);
  f.sampler.setActive(true);
  assert.equal(f.reads.length, 1);
  assert.equal(f.timers.size, 0);
  f.reads[0].resolve(1);
  await settle();
  const callback = [...f.timers.values()][0];
  f.timers.clear();
  callback();
  assert.equal(f.reads.length, 2);
  f.sampler.dispose();
  f.reads[1].resolve(2);
  await settle();
  assert.deepEqual(f.received, [1]);
  assert.equal(f.timers.size, 0);
});

test("default timer cancellation does not bind a Window function to the sampler", () => {
  const original = globalThis.clearTimeout;
  globalThis.clearTimeout = function () { assert.equal(this, undefined); };
  try {
    const sampler = new DisplaySampler(() => new Promise(() => {}), () => {}, () => {}, () => {});
    sampler.setActive(true);
    sampler.setActive(false);
    sampler.dispose();
  } finally {
    globalThis.clearTimeout = original;
  }
});
