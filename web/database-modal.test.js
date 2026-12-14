"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");

class Element {
  constructor(tag) {
    this.tag=tag; this.children=[]; this.events={}; this.dataset={}; this.attributes={};
    this.classList={add(){},remove(){},toggle(){}}; this.scrollLeft=0;
  }
  append(...nodes) { for (const node of nodes) {node.parent=this; this.children.push(node);} }
  insertBefore(node,before) { node.parent=this; const at=this.children.indexOf(before); this.children.splice(at<0?this.children.length:at,0,node); }
  set innerHTML(value) {
    this.children=[];
    for (const match of value.matchAll(/<(strong|time|h3|p)\b/g)) this.append(new Element(match[1]));
  }
  querySelectorAll(selector) { return this.children.flatMap(node=>[
    ...((selector.startsWith(".") ? (node.className||"").split(" ").includes(selector.slice(1)) : node.tag===selector)?[node]:[]),
    ...node.querySelectorAll(selector),
  ]); }
  querySelector(selector) { return this.querySelectorAll(selector)[0]; }
  setAttribute(key,value) { this.attributes[key]=value; }
  addEventListener(name,fn,options) { this.events[name]={fn,options}; }
  setPointerCapture(id) { this.captured=id; }
  hasPointerCapture(id) { return this.captured===id; }
  releasePointerCapture() { this.captured=null; }
}
async function setup(options={}) {
  let body;
  const commands=[];
  const context=vm.createContext({window:{},document:{createElement:tag=>new Element(tag)}});
  vm.runInContext(fs.readFileSync(require.resolve("./database-modal.js"),"utf8"),context);
  await context.window.CLItalkDatabaseModal.open({showModal:(_title,node)=>{body=node;},t:key=>key,
    command:async command=>{commands.push(command); return options.command ? options.command(command) : {data:options.data || {categories:[{label:"Registry",metrics:[{label:"Sessions",count:12}]}],
      tables:[{id:"sessions",label:"Sessions",columns:["name"],rows:[{name:"One"}]}]}};},
  });
  return {body,commands,tabs:body.querySelector(".database-tabs")};
}
test("database removes status summary while retaining scope and real record tabs",async()=>{
  const {body,tabs}=await setup();
  assert.equal(body.children.length,2);
  assert.equal(body.children[0],tabs);
  assert.match(tabs.title,/db.scopeNote/);
  assert.equal(tabs.children.length,2);
  assert.equal(body.querySelectorAll(".database-record").length,1);
  const panel=body.querySelector(".database-table-panel");
  assert.equal(panel.children.length,1);
  assert.equal(panel.children[0].className,"database-record-list");
  tabs.children[1].events.click.fn();
  assert.equal(panel.children.length,1);
  assert.equal(body.querySelector(".database-record-head").querySelector("strong").textContent,"One");
});
test("database capsule wheel scroll is local, bounded, and preserves native zoom/horizontal gestures",async()=>{
  const {tabs}=await setup(); tabs.scrollWidth=500; tabs.clientWidth=200;
  const handler=tabs.events.wheel;
  assert.equal(handler.options.passive,false);
  let prevented=0;
  const event={deltaY:80,deltaX:0,deltaMode:0,preventDefault(){prevented++;}};
  handler.fn(event); assert.equal(tabs.scrollLeft,80); assert.equal(prevented,1);
  handler.fn({...event,ctrlKey:true}); assert.equal(tabs.scrollLeft,80);
  handler.fn({...event,deltaX:20}); assert.equal(tabs.scrollLeft,80);
  tabs.scrollLeft=300; handler.fn(event); assert.equal(tabs.scrollLeft,300); assert.equal(prevented,1);
  handler.fn({...event,deltaY:-30}); assert.equal(tabs.scrollLeft,270);
});

test("holding a capsule and dragging scrolls the strip, clamps edges, and suppresses the drag click",async()=>{
  const {tabs}=await setup(); tabs.scrollWidth=500; tabs.clientWidth=200;
  const event = {pointerId:1,pointerType:"mouse",button:0,clientX:200,preventDefault(){}};
  tabs.events.pointerdown.fn(event);
  tabs.events.pointermove.fn({...event,clientX:140});
  assert.equal(tabs.scrollLeft,60); assert.equal(tabs.captured,1);
  tabs.events.pointermove.fn({...event,clientX:-400}); assert.equal(tabs.scrollLeft,300);
  tabs.events.pointerup.fn(event); assert.equal(tabs.captured,null);
  let blocked=false;
  tabs.events.click.fn({detail:1,preventDefault(){blocked=true;},stopImmediatePropagation(){}});
  assert.equal(blocked,true);
  tabs.events.pointerdown.fn(event);
  tabs.events.pointermove.fn({...event,clientX:1000}); assert.equal(tabs.scrollLeft,0);
  tabs.events.pointercancel.fn(event);
});

test("small pointer motion remains a normal tab click; touch and keyboard retain native behavior",async()=>{
  const {tabs}=await setup(); tabs.scrollWidth=500; tabs.clientWidth=200;
  const event={pointerId:2,pointerType:"mouse",button:0,clientX:100,preventDefault(){throw Error("not a drag");}};
  tabs.events.pointerdown.fn(event);
  tabs.events.pointermove.fn({...event,clientX:103}); tabs.events.pointerup.fn(event);
  const click={detail:1,preventDefault(){throw Error("normal click blocked");},stopImmediatePropagation(){}};
  tabs.events.click.fn(click);
  tabs.children[1].events.click.fn();
  assert.equal(tabs.scrollLeft,0);
  tabs.events.pointerdown.fn({...event,pointerType:"touch"});
  tabs.events.pointermove.fn({...event,pointerType:"touch",clientX:20});
  assert.equal(tabs.scrollLeft,0);
  tabs.events.click.fn({...click,detail:0});
});

test("legacy table rows render in batches of 30 as summaries, never all fields",async()=>{
  const rows=Array.from({length:75},(_,id)=>({id,name:`Row ${id}`,text:"long ".repeat(1000),secret:"do not render"}));
  const {body,tabs,commands}=await setup({data:{tables:[{id:"sessions",label:"Sessions",columns:["id","name","text","secret"],rows}]}});
  assert.equal(commands[0].payload.metadataOnly,true);
  await tabs.children[1].events.click.fn();
  assert.equal(body.querySelectorAll(".database-record").length,30);
  assert.equal(body.querySelectorAll("dl").length,0);
  assert.ok(body.querySelector(".database-record-preview").textContent.length<=161);
  await body.querySelector(".database-load-more").events.click.fn();
  assert.equal(body.querySelectorAll(".database-record").length,60);
});

test("remote tables load on selection, fetch next pages lazily, and ignore stale tab responses",async()=>{
  let release;
  const {body,tabs,commands}=await setup({command:async cmd=>{
    if (!cmd.payload.tableId) return {ok:true,data:{tables:[{id:"events",label:"Events",total:61,paged:true,rows:[]}]}};
    if (cmd.payload.offset===30) await new Promise(resolve=>{release=resolve;});
    const start=cmd.payload.offset;
    return {ok:true,data:{ok:true,rows:Array.from({length:30},(_,n)=>({id:start+n,text:"preview"})),total:61,nextOffset:start+30,nextAfterId:start+29}};
  }});
  assert.equal(commands.length,1);
  await tabs.children[1].events.click.fn();
  assert.equal(commands.length,2); assert.equal(commands[1].payload.limit,30);
  assert.equal(body.querySelectorAll(".database-record").length,30);
  const more=body.querySelector(".database-load-more");
  const pending=more.events.click.fn();
  assert.equal(commands[2].payload.afterId,29);
  await more.events.click.fn(); assert.equal(commands.length,3);
  await tabs.children[0].events.click.fn(); release(); await pending;
  assert.equal(body.querySelectorAll(".database-record").length,0);
});

test("page failures allow retry without duplicating records",async()=>{
  let fail=true;
  const {body,tabs}=await setup({command:async cmd=>{
    if (!cmd.payload.tableId) return {ok:true,data:{tables:[{id:"events",label:"Events",total:1,paged:true,rows:[]}]}};
    if (fail) return {ok:false,error:"temporary"};
    return {ok:true,data:{ok:true,total:1,rows:[{id:1,text:"okay"}],nextOffset:null}};
  }});
  await tabs.children[1].events.click.fn();
  const more=body.querySelector(".database-load-more"); assert.match(more.textContent,/重試/);
  fail=false; await more.events.click.fn();
  assert.equal(body.querySelectorAll(".database-record").length,1);
  assert.equal(more.hidden,true);
});
