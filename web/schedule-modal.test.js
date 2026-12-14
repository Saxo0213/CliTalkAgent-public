"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");

class Node {
  constructor(tag) { this.tag = tag; this.children = []; this.events = {}; this.textContent = ""; this.attributes = {}; this.isConnected = true; }
  append(...nodes) { for (const node of nodes) { node.parent = this; this.children.push(node); } }
  replaceChildren(...nodes) { this.children = []; this.append(...nodes); }
  set innerHTML(value) {
    this.children = [];
    for (const match of value.matchAll(/<(span|p|h3)\b([^>]*)>/g)) {
      const node = new Node(match[1]); node.className = /class="([^"]*)"/.exec(match[2])?.[1] || ""; this.append(node);
    }
  }
  querySelector(selector) { return this.querySelectorAll(selector)[0] || null; }
  querySelectorAll(selector) {
    return this.children.flatMap(node => [
      ...((selector.startsWith(".") ? (node.className || "").split(" ").includes(selector.slice(1)) : node.tag === selector) ? [node] : []),
      ...node.querySelectorAll(selector),
    ]);
  }
  setAttribute(name, value) { this.attributes[name] = value; }
  addEventListener(name, fn) { (this.events[name] ||= []).push(fn); }
  async emit(name, event = {}) { for (const fn of this.events[name] || []) await fn(event); }
  focus() { this.focused = true; }
  showModal() { this.open = true; }
  close() { this.open = false; return this.emit("close"); }
  remove() { this.isConnected = false; this.parent.children = this.parent.children.filter(node => node !== this); }
}
function setup(schedules = [
  {id:"a",title:"Active",status:"active"}, {id:"p",title:"Paused",status:"paused"},
  {id:"r",title:"Review",status:"pending_review"}, {id:"z",title:"Archived",status:"archived"},
]) {
  const root = new Node("body"), shown = [], commands = [];
  const document = {body:root,createElement:tag=>new Node(tag),activeElement:null};
  let data = schedules, title, fail = false, refreshFail = false, commandDelay;
  const context = vm.createContext({window:{},document});
  vm.runInContext(fs.readFileSync(require.resolve("./schedule-modal.js"),"utf8"),context);
  context.window.CLItalkScheduleModal.open({
    getSchedules:()=>data,showModal:(text,body)=>{title=text;shown.push(body);},
    setModalTitle:text=>{title=text;},closeModal:()=>{throw Error("parent should remain open");},
    toast(){},settingsSection:()=>new Node("section"),makeField:(_text,input)=>input,
    command:async cmd=>{
      commands.push(cmd);
      if (commandDelay) await commandDelay;
      if (fail) return {ok:false,error:"failed"};
      if (cmd.kind === "schedule.status") data = data.map(item=>item.id===cmd.id?{...item,status:cmd.payload.status}:item);
      if (cmd.kind === "schedule.create") data = [...data,{id:"new",status:"active",...cmd.payload}];
      return {ok:true};
    },loadAll:async()=>{if (refreshFail) throw Error("refresh failed");},
  });
  const body = shown[0];
  return {root,shown,commands,document,body,get title(){return title;},set fail(value){fail=value;},
    set refreshFail(value){refreshFail=value;},
    delayCommand:promise=>{commandDelay=promise;},
    replaceParent:()=>{body.querySelector(".schedule-modal-list").isConnected=false;title="設定";},
    list:()=>body.querySelector(".schedule-modal-list"),
    filter:()=>body.querySelectorAll("button").find(node=>["封存","全部","執行"].includes(node.textContent)),
    dialog:()=>root.children.find(node=>node.tag==="dialog"),
  };
}
const titles = ui => ui.list().children.filter(node=>node.tag==="article").map(node=>node.querySelector(".task-title").textContent);
test("schedule manager has compact count title and cycles actual status filters", async () => {
  const ui = setup();
  assert.equal(ui.title,"排程（1/4）");
  assert.equal(ui.body.children.length,2);
  assert.deepEqual(titles(ui),["Active"]);
  assert.deepEqual(ui.body.children[0].children.map(node=>node.textContent),["新增排程","執行"]);
  await ui.filter().emit("click");
  assert.equal(ui.filter().textContent,"封存"); assert.deepEqual(titles(ui),["Archived"]);
  await ui.filter().emit("click");
  assert.equal(ui.title,"排程（4/4）");
  assert.deepEqual(titles(ui),["Archived","Review","Paused","Active"]);
  assert.match(ui.list().children[1].querySelector(".task-meta").textContent,/待審查/);
  await ui.filter().emit("click"); assert.deepEqual(titles(ui),["Active"]);
});
test("empty filters keep count and a usable filter control", async () => {
  const ui = setup([]); assert.equal(ui.title,"排程（0/0）");
  assert.match(ui.list().children[0].textContent,/沒有排程/);
  await ui.filter().emit("click"); assert.equal(ui.filter().textContent,"封存");
});
test("detail is a separate dialog; close and keyboard leave the original manager intact", async () => {
  const ui = setup(), list = ui.list(), row = list.children[0];
  ui.document.activeElement = row;
  await row.emit("click");
  const dialog = ui.dialog(); assert.ok(dialog?.open);
  assert.ok(dialog.className.split(" ").includes("schedule-detail-modal"));
  assert.equal(ui.shown.length,1); assert.equal(ui.list(),list);
  let stopped = false;
  await dialog.emit("keydown",{key:"Escape",stopPropagation(){stopped=true;}});
  assert.equal(stopped,true);
  await dialog.querySelector(".schedule-child-close").emit("click");
  assert.equal(ui.dialog(),undefined); assert.equal(row.focused,true);
  assert.equal(ui.list(),list);
});
test("status change updates the filtered list and closes only detail", async () => {
  const ui = setup(), list = ui.list();
  await list.children[0].emit("click");
  const archive = ui.dialog().querySelectorAll("button").find(node=>node.textContent==="封存");
  await archive.emit("click");
  assert.equal(ui.commands[0].payload.status,"archived");
  assert.equal(ui.shown.length,1); assert.equal(ui.dialog(),undefined);
  assert.equal(ui.list(),list); assert.equal(ui.title,"排程（0/4）");
  assert.equal(ui.filter().textContent,"執行"); assert.deepEqual(titles(ui),[]);
});
test("failed mutations preserve detail and list", async () => {
  const ui = setup(); ui.fail = true;
  await ui.list().children[0].emit("click");
  const dialog = ui.dialog();
  await dialog.querySelectorAll("button").find(node=>node.textContent==="封存").emit("click");
  assert.equal(ui.dialog(),dialog); assert.equal(ui.title,"排程（1/4）");
});
test("creating in a separate dialog refreshes the same manager with its filter preserved", async () => {
  const ui = setup();
  await ui.filter().emit("click");
  await ui.body.querySelectorAll("button").find(node=>node.textContent==="新增排程").emit("click");
  const dialog = ui.dialog(); assert.ok(dialog?.open); assert.equal(ui.shown.length,1);
  assert.ok(!dialog.className.split(" ").includes("schedule-detail-modal"));
  const inputs = dialog.querySelectorAll("input"); inputs[0].value="New";
  await dialog.querySelectorAll("button").find(node=>node.textContent==="建立").emit("click");
  assert.equal(ui.dialog(),undefined); assert.equal(ui.filter().textContent,"封存");
  assert.equal(ui.title,"排程（1/5）"); assert.deepEqual(titles(ui),["Archived"]);
});

test("late mutation does not overwrite a different parent modal after the schedule manager closes", async () => {
  const ui = setup(); let release;
  ui.delayCommand(new Promise(resolve=>{release=resolve;}));
  await ui.list().children[0].emit("click");
  const dialog = ui.dialog();
  const pending = dialog.querySelectorAll("button").find(node=>node.textContent==="封存").emit("click");
  await dialog.querySelector(".schedule-child-close").emit("click");
  ui.replaceParent(); release(); await pending;
  assert.equal(ui.title,"設定");
});

test("successful creation closes the submitted form even if refreshing the list fails", async () => {
  const ui = setup(); ui.refreshFail = true;
  await ui.body.querySelectorAll("button").find(node=>node.textContent==="新增排程").emit("click");
  await ui.dialog().querySelectorAll("button").find(node=>node.textContent==="建立").emit("click");
  assert.equal(ui.commands.length,1);
  assert.equal(ui.dialog(),undefined);
  assert.equal(ui.shown.length,1);
});
