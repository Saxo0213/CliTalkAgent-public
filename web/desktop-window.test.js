"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");

function setup(desktop = true, reject = false) {
  const calls = [];
  const nodes = new Map();
  for (const id of ["topbar", "windowControls", "windowMinimize", "windowMaximize", "windowClose"]) {
    nodes.set(id, { hidden: true, listeners: {}, attrs: {},
      addEventListener(name, handler) { this.listeners[name] = handler; },
      setAttribute(name, value) { this.attrs[name] = value; },
    });
  }
  const classes = new Set();
  const document = { getElementById: id => nodes.get(id), documentElement: {
    classList: { add: name => classes.add(name) },
  } };
  const window = { document, console: {warn() {}}, __CLITALK_DESKTOP__: desktop,
    __TAURI__: {core: {invoke: async (command, payload) => {
      calls.push([command, payload.action]);
      if (reject) throw Error("test failure");
      return payload.action === "toggleMaximize";
    }}},
  };
  vm.runInNewContext(fs.readFileSync(require.resolve("./desktop-window.js"), "utf8"), {window, document});
  return {calls,nodes,classes};
}
test("ordinary browser keeps window controls hidden", () => {
  const {nodes,classes,calls} = setup(false);
  assert.equal(nodes.get("windowControls").hidden, true);
  assert.equal(classes.size, 0);
  assert.deepEqual(calls, []);
});
test("desktop window buttons route only narrow window actions", async () => {
  const {nodes,calls,classes} = setup();
  assert.equal(nodes.get("windowControls").hidden, false);
  assert.equal(classes.has("desktop-shell"), true);
  await nodes.get("windowMinimize").listeners.click();
  await nodes.get("windowMaximize").listeners.click();
  await nodes.get("windowClose").listeners.click();
  assert.deepEqual(calls, [["desktop_window_action","minimize"], ["desktop_window_action","toggleMaximize"], ["desktop_window_action","hide"]]);
  assert.equal(nodes.get("windowMaximize").attrs["aria-label"], "還原視窗");
});
test("drag and double click ignore interactive toolbar children", async () => {
  const {nodes,calls} = setup();
  const bar = nodes.get("topbar");
  const blank = {target:{closest:()=>null},button:0,detail:1,preventDefault(){}};
  const button = {...blank,target:{closest:()=>({})}};
  await bar.listeners.mousedown(button);
  await bar.listeners.mousedown({...button,detail:2});
  await bar.listeners.mousedown({...blank,button:2});
  assert.deepEqual(calls, []);
  await bar.listeners.mousedown(blank);
  await bar.listeners.mousedown({...blank,detail:2});
  assert.deepEqual(calls, [["desktop_window_action","drag"],["desktop_window_action","toggleMaximize"]]);
});
test("native invocation errors do not become unhandled rejections", async () => {
  const {nodes} = setup(true,true);
  await nodes.get("windowMinimize").listeners.click();
});
