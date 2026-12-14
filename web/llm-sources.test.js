"use strict";

const assert = require("node:assert/strict");
const panel = require("./llm-sources.js").CLItalkLlmSources;
const { moveAvailability, rotationStatus, sortSources } = panel._test;

const sources = [
  { id: "claude", provider: "claude", kind: "system", fallbackEnabled: true, createdAt: 0 },
  { id: "account-a", provider: "claude", kind: "account", fallbackEnabled: true, createdAt: 1 },
  { id: "account-b", provider: "claude", kind: "account", fallbackEnabled: true, createdAt: 2 },
];

assert.deepEqual(
  sortSources(sources, ["account-b", "claude", "account-a"]).map((source) => source.id),
  ["account-b", "claude", "account-a"],
);
assert.deepEqual(moveAvailability(sources[2], sources, ["claude", "account-a", "account-b"]), {
  up: true,
  down: false,
});
assert.deepEqual(moveAvailability(sources[0], sources, ["claude", "account-a", "account-b"]), {
  up: false,
  down: true,
});

assert.equal(rotationStatus({ blocked: true, status: {} }, null).label, "額度封鎖");
assert.equal(rotationStatus({ fallbackEnabled: false, status: {} }, null).label, "輪替暫停");
assert.equal(rotationStatus({ fallbackEnabled: true, status: { loggedIn: false } }, null).label, "未登入");
assert.equal(
  rotationStatus({ fallbackEnabled: true, status: { loggedIn: true } }, { stale: true }).label,
  "資料過期",
);
assert.equal(
  rotationStatus({ fallbackEnabled: true, inUseByAssistants: true, status: { loggedIn: true } }, null).label,
  "使用中",
);
assert.equal(rotationStatus({ fallbackEnabled: true, status: { loggedIn: true } }, null).label, "待命");

console.log("llm-sources helpers: ok");
