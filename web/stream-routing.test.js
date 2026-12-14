"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");

function functionSource(file, name) {
  const source = fs.readFileSync(require.resolve(file), "utf8");
  const start = source.indexOf("function " + name + "(");
  const ending = file === "./app.js" ? "\n}" : "\n    }";
  const end = source.indexOf(ending, start);
  return source.slice(start, end + ending.length);
}
function connection() {
  const sockets = [];
  const context = vm.createContext({
    currentSessionId: null, currentProvider: "claude", ws: null, reconnectAttempt: 0,
    transcriptOnly: false,
    token: "", location: { protocol: "http:", host: "localhost" }, URLSearchParams,
    closeSocket() { context.ws = null; }, clear() {}, beginReplay() {}, finishReplay() {},
    setStatus() {}, modelLabel: {}, addNotice() {},
    WebSocket: class {
      static OPEN = 1;
      constructor(url) { sockets.push(url); this.readyState = 1; }
      addEventListener() {}
    },
  });
  vm.runInContext(functionSource("./stream-view.js", "connect") + "\n" +
    functionSource("./stream-view.js", "isConnected"), context);
  return { context, sockets };
}

test("footer quota summary shows Nimbus-style remaining bars and handles unavailable data", () => {
  const document = {createElement() { return {children:[],style:{setProperty(key,value){this[key]=value;}},textContent:"",appendChild(node){this.children.push(node);}}; }};
  const context = vm.createContext({document,quotaTone:()=>"bad",providerLabel:name=>name==="claude"?"Claude":"Codex",
    quotaStatusLabel:()=>"未知",t:()=>"資料過期",
    resetHint:()=>"2d",formatUsageWindow:(label,window)=>({text:label+" "+Math.round(window.utilization)+"% 2d",tone:"bad"}),
  });
  vm.runInContext(["quotaWindowsOf","quotaWindowTone","quotaSummaryNode"].map(name=>functionSource("./app.js",name)).join("\n"),context);
  const group = context.quotaSummaryNode({provider:"claude",windows:[{key:"7d",utilization:100,resetsAt:"2030-01-01T00:00:00Z"}]});
  assert.deepEqual(group.children.map(child=>child.textContent),["Claude","0%"]);
  assert.equal(group.children[1].style["--quota-left"],"0%");
  const zero = context.quotaSummaryNode({provider:"codex",windows:[{key:"5h",utilization:0}]});
  assert.deepEqual(zero.children.map(child=>child.textContent),["Codex","100%"]);
  assert.equal(zero.children[1].style["--quota-left"],"100%");
  const partial = context.quotaSummaryNode({provider:"codex",stale:true,windows:[{key:"7d",utilization:43}]});
  assert.equal(partial.children[1].textContent,"57%");
  assert.equal(partial.children[1].style["--quota-left"],"57%");
  assert.equal(partial.children[2].textContent,"資料過期");
  const unknown = context.quotaSummaryNode({provider:"claude",windows:[{key:"7d",utilization:NaN}]});
  assert.deepEqual(unknown.children.map(child=>child.textContent),["Claude","未知"]);
});

test("checkbox fields put their control before the label while text fields keep stacked order", () => {
  const context = vm.createContext({document:{createElement:tag=>({tag,children:[],append(...nodes){this.children.push(...nodes);}})}});
  vm.runInContext(functionSource("./app.js", "makeField"),context);
  const checkbox = {type:"checkbox",checked:true};
  const checkField = context.makeField("背景任務執行",checkbox);
  assert.equal(checkField.children[0],checkbox);
  assert.equal(checkField.children[1].textContent,"背景任務執行");
  assert.equal(checkField.tag,"label");
  assert.equal(checkbox.checked,true);
  const number = {type:"number"};
  const numberField = context.makeField("秒數",number);
  assert.equal(numberField.children[0].textContent,"秒數");
  assert.equal(numberField.children[1],number);
});

test("Telegram connection section shows safe status and refreshes without sending credentials", async () => {
  const nodes=[];
  const document={createElement:tag=>{const node={tag,children:[],events:{},append(...items){this.children.push(...items);},
    addEventListener(name,fn){this.events[name]=fn;}};nodes.push(node);return node;}};
  const calls=[];
  const context=vm.createContext({document,t:key=>key,makeField:(title,input)=>({title,input}),
    command:async cmd=>{calls.push(cmd);return {ok:true,data:{configured:false,running:false}};},toast(){},
  });
  vm.runInContext(functionSource("./app.js","buildTelegramSettingsSection"),context);
  const section=context.buildTelegramSettingsSection({configured:true,running:true});
  const fields=section.children.filter(node=>node.input);
  assert.equal(fields[0].input.readOnly,true);
  assert.equal(fields[0].input.value,"settings.telegramConfigured");
  assert.equal(fields[1].input.value,"settings.telegramRunning");
  await nodes.find(node=>node.tag==="button").events.click();
  assert.equal(fields[0].input.value,"settings.telegramNotConfigured");
  assert.equal(calls[0].resource,"telegramStatus");
  assert.equal(Object.hasOwn(calls[0],"payload"),false);
  const unknown=context.buildTelegramSettingsSection(null).children.filter(node=>node.input);
  assert.equal(unknown[0].input.value,"settings.telegramUnknown");
});

test("renderAll no longer needs a footer session counter", () => {
  const calls = [];
  const context = vm.createContext(Object.fromEntries([
    "persistActiveSelection", "renderAgentSessions", "renderTasks", "renderPills",
    "renderQuotaPill", "renderStream", "renderUiRequests", "updateComposerBusy",
  ].map(name => [name, () => calls.push(name)])));
  context.el = () => null;
  context.state = {sessions: []};
  vm.runInContext(functionSource("./app.js", "renderAll"), context);
  assert.doesNotThrow(() => context.renderAll());
  assert.ok(calls.includes("renderAgentSessions"));
  assert.ok(calls.includes("renderQuotaPill"));
});

test("personal session cards disable archive for both Discord and Telegram", () => {
  const context = vm.createContext({isToolAgentSession:()=>false,
    activityPlatformMeta:platform=>({label:platform,title:platform}),renderAgentGroupCard:opts=>opts});
  vm.runInContext(functionSource("./app.js", "renderAgentUserCard"), context);
  for (const platform of ["discord", "telegram"]) {
    const session = {id:platform,name:"User"};
    const opts = context.renderAgentUserCard({platform,userId:"1",key:platform},null,[session]);
    assert.equal(opts.hideArchive,true);
    assert.equal(opts.mainSession,session);
  }
});

test("protected session blocks remove archive controls while retaining reset controls", () => {
  let removed = 0, resets = 0;
  const list = {append(){}};
  const context = vm.createContext({
    document:{createElement:()=>({querySelector:selector=>selector===".butler-sessions-list"?list:{}})},
    isToolAgentSession:()=>false,
    renderSessionRow:()=>({querySelector:()=>({remove:()=>removed++})}),
    appendSessionHeaderReset:()=>resets++,
  });
  vm.runInContext(functionSource("./app.js", "renderAgentSessionBlock"),context);
  context.renderAgentSessionBlock([{id:"one"},{id:"two"}],{hideArchive:true});
  assert.equal(removed,2);
  assert.equal(resets,1);
});

test("tools modal puts available/total in its title without a summary card", () => {
  for (const [tools, title] of [
    [[{available:true},{available:false},{available:true}], "工具（2/3）"],
    [[], "工具（0/0）"],
  ]) {
    let shown;
    const document = {createElement(tag) { return {tag, children:[], innerHTML:"", textContent:"",
      append(...nodes) { this.children.push(...nodes); }, addEventListener() {},
      querySelector() { return {}; },
    }; }};
    const context = vm.createContext({document,state:{tools},TOOL_TABS:[{id:"skill",label:"Skills",match:()=>true}],
      makeToolRow:()=>({tag:"tool-row"}),showModal:(title,body)=>{shown={title,body};},
    });
    vm.runInContext(functionSource("./app.js", "openToolsModal"),context);
    context.openToolsModal();
    assert.equal(shown.title,title);
    assert.equal(shown.body.children.length,2);
    assert.equal(shown.body.children[0].className,"tool-tabs");
    assert.equal(shown.body.children[1].className,"modal-results tools-modal-list");
  }
});

test("CLI switch transcript renders as a system notice", () => {
  const parts = [];
  const context = vm.createContext({turnIndex:{}, nextPartId:()=>"notice-1", upsertPart:(_turn, part)=>parts.push(part)});
  vm.runInContext(functionSource("./stream-view.js", "renderTurnTranscript"), context);
  context.renderTurnTranscript({role:"system",text:"已切換至 Codex"}, 0);
  assert.equal(parts.length, 1);
  assert.equal(parts[0].kind, "notice");
  assert.equal(parts[0].label, "系統");
  assert.equal(parts[0].body, "已切換至 Codex");
});

test("topbar cleanup removes the terminal entry without removing sidebar or quota", () => {
  const removed = [];
  const context = vm.createContext({el: id => ({remove: () => removed.push(id)})});
  vm.runInContext(functionSource("./app.js", "removeNoisyTopbarButtons"), context);
  context.removeNoisyTopbarButtons();
  assert.ok(removed.includes("terminalButton"));
  assert.ok(!removed.includes("agentbar"));
  assert.ok(!removed.includes("quotaPill"));
});

test("legacy butler and session pills stay hidden after rerender", () => {
  const pills = {innerHTML: "old labels", hidden: false};
  let created = 0;
  const context = vm.createContext({agentPillsEl: pills,
    activeSession: () => ({kind:"butler"}), butlerForSession: () => ({nick:"智能管家"}),
    makePill() { created++; }, t: value => value,
  });
  vm.runInContext(functionSource("./app.js", "renderPills"), context);
  context.renderPills();
  context.renderPills();
  assert.equal(created, 0);
  assert.equal(pills.innerHTML, "");
  assert.equal(pills.hidden, true);
});

test("modal scroll indicators overlay the content without adding children to the scrolling layout", () => {
  const overlays=[];
  const modal={clientLeft:1,clientTop:1,getBoundingClientRect:()=>({left:10,top:20}),append:node=>overlays.push(node)};
  const node={clientLeft:0,clientTop:0,clientWidth:200,clientHeight:100,scrollWidth:400,scrollHeight:400,
    scrollLeft:100,scrollTop:150,closest:()=>modal,getBoundingClientRect:()=>({left:25,top:50})};
  const context=vm.createContext({document:{createElement:()=>({style:{},setAttribute(){},remove(){this.removed=true;}})}});
  vm.runInContext(functionSource("./app.js","createModalScrollOverlay"),context);
  const cleanup=context.createModalScrollOverlay(node);
  assert.equal(overlays.length,2);
  const vertical=overlays.find(item=>item.className.includes("-y"));
  assert.equal(vertical.style.height,"25px");
  assert.equal(vertical.style.top,"66.5px");
  assert.equal(vertical.style.left,"208px");
  const horizontal=overlays.find(item=>item.className.includes("-x"));
  assert.equal(horizontal.style.width,"100px");
  cleanup(); assert.ok(overlays.every(item=>item.removed));
});

test("dynamic modal scrollbar visibility tracks each scrolling element independently", () => {
  let listener;
  const timers = new Map(); let id = 0;
  const root = {addEventListener(name, fn, options) {
    assert.equal(name,"scroll"); assert.equal(options.capture,true); assert.equal(options.passive,true); listener=fn;
  }};
  const context = vm.createContext({setTimeout:fn=>{timers.set(++id,fn);return id;},clearTimeout:key=>timers.delete(key),WeakMap,
    createModalScrollOverlay:()=>()=>{},
  });
  vm.runInContext(functionSource("./app.js","initModalScrollbars"),context);
  context.initModalScrollbars(root);
  const makeTarget = inside => {const classes=new Set(); return {classes,closest:()=>inside?{}:null,
    classList:{add:name=>classes.add(name),remove:name=>classes.delete(name)}};};
  const first=makeTarget(true),second=makeTarget(true),outside=makeTarget(false);
  listener({target:outside}); assert.equal(timers.size,0);
  listener({target:first}); listener({target:second}); listener({target:first});
  assert.equal(timers.size,2); assert.ok(first.classes.has("is-scrolling"));
  for (const fn of timers.values()) fn();
  assert.equal(first.classes.size,0); assert.equal(second.classes.size,0);
});

test("sidebar scrollbar shows only while scrolling and resets the idle deadline", () => {
  const classes = new Set();
  const timers = new Map();
  let handler;
  let timerId = 0;
  const context = vm.createContext({
    setTimeout(fn) { timers.set(++timerId, fn); return timerId; },
    clearTimeout(id) { timers.delete(id); },
  });
  vm.runInContext(functionSource("./app.js", "initAgentbarScrollbar"), context);
  const bar = {
    classList: {add: name => classes.add(name), remove: name => classes.delete(name)},
    addEventListener(name, fn, options) {
      assert.equal(name, "scroll");
      assert.equal(options.passive, true);
      handler = fn;
    },
  };
  context.initAgentbarScrollbar(bar);
  assert.equal(classes.size, 0);
  handler();
  assert.equal(classes.has("is-scrolling"), true);
  handler();
  assert.equal(timers.size, 1);
  [...timers.values()][0]();
  assert.equal(classes.has("is-scrolling"), false);
});
test("Codex view uses persisted transcript without opening Claude stream", () => {
  const { context, sockets } = connection();
  context.connect("codex-session", "codex");
  assert.equal(sockets.length, 0);
  assert.equal(context.currentSessionId, "codex-session");
  assert.equal(context.isConnected(), true);
  context.connect("claude-session", "claude");
  assert.equal(sockets.length, 1);
  assert.match(sockets[0], /\/ws\/stream\?sessionId=claude-session/);
});

test("archived selection follows failover chain rather than an unrelated default", () => {
  const context = vm.createContext({
    state: { activeSessionId: "old", sessions: [
      { id: "default", kind: "butler", status: "active" },
      { id: "old", status: "archived" },
      { id: "middle", status: "archived", failoverPredecessorId: "old" },
      { id: "new", status: "active", failoverPredecessorId: "middle" },
    ] },
  });
  vm.runInContext(functionSource("./app.js", "ensureActiveSession"), context);
  context.ensureActiveSession();
  assert.equal(context.state.activeSessionId, "new");
});

test("restored archived selection follows its successor after page reload", () => {
  const context = vm.createContext({
    state: { activeSessionId: null, sessions: [
      { id: "default", kind: "butler", status: "active" },
      { id: "old", status: "archived" },
      { id: "new", status: "active", failoverPredecessorId: "old" },
    ] },
    ACTIVE_SESSION_KEY: "selected", window: { CLItalkUtils: { loadStoredString: () => "old" } },
    saveStoredString() {}, scrollSessionCardIntoView() {},
  });
  vm.runInContext(functionSource("./app.js", "ensureActiveSession"), context);
  context.ensureActiveSession();
  assert.equal(context.state.activeSessionId, "new");
});

test("equal-length replacement messages change the transcript signature", () => {
  const context = vm.createContext({});
  vm.runInContext(functionSource("./app.js", "transcriptSig"), context);
  assert.notEqual(context.transcriptSig("one", {turns:[{role:"user",text:"aa"}]}),
    context.transcriptSig("one", {turns:[{role:"user",text:"bb"}]}));
});

test("message sender uses its recorded provider, not the current session or hardcoded Claude", () => {
  const context = vm.createContext({
    currentProvider: "codex",
    document: { createElement() { return { children: [], appendChild(child) { this.children.push(child); }, setAttribute() {} }; } },
    updateTextNode() {}, applyMarkdown() {}, renderLiveText() {},
  });
  vm.runInContext(functionSource("./stream-view.js", "createTextNode"), context);
  assert.equal(context.createTextNode({role:"assistant",provider:"codex",state:"done",text:"new"}).children[0].textContent, "Codex");
  assert.equal(context.createTextNode({role:"assistant",provider:"claude",state:"done",text:"old"}).children[0].textContent, "Claude");
  assert.equal(context.createTextNode({role:"user",state:"done",text:"question"}).children[0].textContent, "你");
});

test("transcript mode reconciles a sliding history window even when its count stays full", () => {
  let rendered = [];
  const context = vm.createContext({
    transcriptOnly: true, renderedTurnCount: 0, transcriptSnapshot: [],
    atBottom: () => true, log: {}, updateJumpBtn() {},
    renderTurnTranscript(turn) { rendered.push(turn.text); },
    clear() { rendered = []; context.renderedTurnCount = 0; context.transcriptSnapshot = []; },
  });
  vm.runInContext(functionSource("./stream-view.js", "renderTranscriptNow"), context);
  context.renderTranscriptNow({ turns: [{role:"user", text:"old"}, {role:"assistant", text:"answer"}] });
  context.renderTranscriptNow({ turns: [{role:"assistant", text:"answer"}, {role:"user", text:"new"}] });
  assert.deepEqual(rendered, ["answer", "new"]);
  context.renderTranscriptNow({ turns: [{role:"assistant", text:"answer"}, {role:"user", text:"new"}] });
  assert.deepEqual(rendered, ["answer", "new"]);
});
