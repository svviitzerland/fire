// Every VM of a function wakes up from the same saved memory, also with the same state of the random
// number generators in Node. Without this, two VMs would hand out the same UUIDs and tokens.
// So all of them get fresh bytes from the kernel, which knows that it was copied.
"use strict";
const crypto = require("crypto");
const fs = require("fs");

const source = fs.openSync("/dev/urandom", "r");
function fresh(size) {
  const bytes = Buffer.allocUnsafeSlow(size);
  for (let done = 0; done < size; ) done += fs.readSync(source, bytes, done, size - done, null);
  return bytes;
}
function mix(view, start = 0, size = view.byteLength - start) {
  const bytes = new Uint8Array(view.buffer ?? view, (view.byteOffset ?? 0) + start, size);
  const more = fresh(size);
  for (let i = 0; i < size; i++) bytes[i] ^= more[i];
}

// The originals still run first: they check the arguments.
const { randomBytes, randomFillSync, randomFill, randomUUID, randomInt } = crypto;
crypto.randomBytes = crypto.pseudoRandomBytes = function (size, callback) {
  if (callback === undefined) {
    const bytes = randomBytes(size);
    mix(bytes);
    return bytes;
  }
  return randomBytes(size, (error, bytes) => {
    if (!error) mix(bytes);
    callback(error, bytes);
  });
};
function part(view, offset, size) {
  const unit = view.BYTES_PER_ELEMENT ?? 1;
  const start = (offset ?? 0) * unit;
  return [start, size === undefined ? view.byteLength - start : size * unit];
}
crypto.randomFillSync = function (view, offset, size) {
  randomFillSync(view, offset, size);
  mix(view, ...part(view, offset, size));
  return view;
};
crypto.randomFill = function (view, offset, size, callback) {
  if (typeof offset === "function") [callback, offset, size] = [offset, undefined, undefined];
  else if (typeof size === "function") [callback, size] = [size, undefined];
  const done = (error, filled) => {
    if (!error) mix(view, ...part(view, offset, size));
    callback(error, filled);
  };
  const rest = [offset, size].filter((value) => value !== undefined);
  return randomFill(view, ...rest, typeof callback === "function" ? done : callback);
};
function uuid() {
  const bytes = fresh(16);
  bytes[6] = (bytes[6] & 0x0f) | 0x40;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  return bytes.toString("hex").replace(/^(.{8})(.{4})(.{4})(.{4})/, "$1-$2-$3-$4-");
}
if (randomUUID) {
  crypto.randomUUID = function (options) {
    if (options !== undefined) randomUUID(options);
    return uuid();
  };
}
if (randomInt) {
  crypto.randomInt = function (min, max, callback) {
    if (max === undefined || typeof max === "function") [min, max, callback] = [0, min, max];
    if (callback !== undefined && typeof callback !== "function") return randomInt(min, max, callback);
    randomInt(min, max);
    const range = max - min;
    const limit = 2 ** 48 - (2 ** 48 % range);
    let number;
    do number = fresh(6).readUIntBE(0, 6);
    while (number >= limit);
    const result = min + (number % range);
    if (callback === undefined) return result;
    process.nextTick(callback, undefined, result);
  };
}
const web = crypto.webcrypto && Object.getPrototypeOf(crypto.webcrypto);
if (web) {
  const { getRandomValues } = web;
  web.getRandomValues = function (view) {
    getRandomValues.call(this, view);
    mix(view);
    return view;
  };
  web.randomUUID = uuid;
}

// Math.random is called far more often, so it has a generator of its own (xoshiro128**). It starts
// again from fresh bytes when time has passed, which is always so in a VM that just woke up.
let [a, b, c, d, seeded] = [0, 0, 0, 0, -Infinity];
function next() {
  const product = Math.imul(b, 5);
  const result = Math.imul((product << 7) | (product >>> 25), 9) >>> 0;
  const shifted = b << 9;
  c ^= a;
  d ^= b;
  b ^= c;
  a ^= d;
  c ^= shifted;
  d = (d << 11) | (d >>> 21);
  return result;
}
Math.random = function random() {
  const now = Date.now();
  if (now - seeded > 50 || now < seeded) {
    const seed = fresh(16);
    [a, b, c, d] = [0, 4, 8, 12].map((at) => seed.readInt32LE(at));
    seeded = now;
  }
  return ((next() >>> 5) * 67108864 + (next() >>> 6)) / 9007199254740992;
};

// For `import { randomUUID } from "node:crypto"`.
require("module").syncBuiltinESMExports?.();
