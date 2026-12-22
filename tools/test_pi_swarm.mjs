import linkStream from "../assets/harness/agents/cuttle-stream.ts";
import guardWorker from "../assets/harness/agents/cuttle-guard.ts";
// Run after cargo build --bin cuttle. Use a disposable HOME and the real queue.
import { test } from "node:test";
import assert from "node:assert/strict";
import { writeFileSync, existsSync, mkdtempSync, realpathSync, rmSync, mkdirSync, readFileSync, statSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { EventEmitter } from "node:events";
import install from "../assets/harness/pi_swarm.ts";

process.env.PATH = resolve(process.env.CARGO_TARGET_DIR || "target", "debug") + ":" + process.env.PATH;
function fixture(t,readiness,force=true) {
  const home=process.env.HOME;
  const cwd = process.env.HOME = mkdtempSync(join(tmpdir(), "swarm-"));
  const live=join(cwd,".cuttle","swarm","example.live.json");
  const ctx = {cwd, sessionManager:{getSessionId:()=>"example"},model:{provider:"cloud",id:"primary"},
    getContextUsage:()=>({tokens:400,contextWindow:8192})};
  const bus = new EventEmitter(), hooks = {}, jobs = [];
  t.after(()=>{
    hooks.session_shutdown();
    rmSync(cwd, {recursive:true,force:true});
    if (home===undefined) delete process.env.HOME;
    else process.env.HOME=home;
  });
  let tool;
  const mock = {runs:[], down:false, messages:[], capacity:{"pool/local-worker-speed":8,"pool/local-worker":8}};
  mock.journal=[];
  install({getCommands:()=>mock.commands,appendEntry:(type,data)=>mock.journal.push({type,data}),sendMessage:m=>mock.messages.push(m),registerTool:def=>{tool=def},on:(k,f)=>{hooks[k]=f},
    events:{on:(k,f)=>{bus.on(k,f);return ()=>bus.off(k,f)},emit:bus.emit.bind(bus)}},()=>mock.capacity,readiness ?? (()=>JSON.stringify({cached:true})));
  bus.on("subagents:rpc:v1:request", ({method,params,requestId})=>{
    if (method==="spawn") jobs.push(params);
    bus.emit("subagents:rpc:v1:reply:"+requestId, mock.down ? {success:false,error:{message:"gateway unavailable"}} :
      {success:true,data:{details:{runId:String(jobs.length)},asyncSnapshot:{runs:mock.runs}}});
  });
  // Queue lifecycle tests use an explicit operator trial. Decision tests opt out.
  if(force) hooks.input?.({source:"interactive",text:"/skill:cuttle-swarm force-delegate trial"},ctx);
  const execute=(action,data)=>tool.execute("id",{action,data},undefined,undefined,ctx);
  const call=async(action,data)=>(await execute(action,data)).details;
  const start=()=>call("start",{pool:"pool/local-worker-speed",slots:1,tasks:["a","b","c"].map(id=>{
    mkdirSync(join(cwd,id));return {id,cwd:join(cwd,id),task:"edit "+id};
  })});
  return {jobs,hooks,ctx,call,execute,start,mock,bus,live,tool,readLive:()=>JSON.parse(readFileSync(live,"utf8")),
    done:(id,success,summary,output)=>bus.emit("subagent:async-complete",{id,success,summary,results:[{output}]})};
}
test("private live snapshot follows the coordinator across model changes, reload and resume",async t=>{
  const {hooks,ctx,start,call,live,readLive}=fixture(t);
  const q=await start();
  assert.ok(existsSync(live));
  assert.equal(statSync(live).mode & 0o777,0o600);
  assert.equal(readLive().run,"example");
  assert.equal(readLive().brain,"cloud/primary");
  assert.equal(readLive().context_used,400);
  assert.equal(readLive().context_limit,8192);
  ctx.getContextUsage=()=>({tokens:null,contextWindow:4096});
  hooks.model_select({model:{provider:"local",id:"other",apiKey:"secret"}},ctx);
  assert.equal(readLive().brain,"local/other");
  assert.equal(readLive().context_used,undefined);
  assert.equal(readLive().context_limit,4096);
  assert.equal((await call("status")).revision,q.revision);
  hooks.session_shutdown();
  assert.ok(!existsSync(live));
  ctx.model={provider:"local",id:"new"};
  await call("resume");
  assert.equal(readLive().brain,"local/new");
});
test("native activity is bounded to owned workers and safe fields, with an independent heartbeat",async t=>{
  t.mock.timers.enable({apis:["setInterval","Date"],now:100000});
  const {start,call,mock,bus,readLive,done}=fixture(t);
  const q=await start();
  const step={kind:"step",state:"running",model:"gateway/pool/example",progressText:"secret",
    activity:{currentTool:"read",currentToolArgs:"secret",lastActivityAt:99000,toolCount:2}};
  mock.runs=[{id:"1",state:"running",startedAt:97000,children:[step]}, {id:"other",state:"running"}];
  bus.emit("subagent:jobs-changed",{version:1});
  await Promise.resolve();
  const live=readLive();
  assert.deepEqual(Object.keys(live.workers),["1"]);
  assert.match(live.workers["1"].activity,/read/);
  assert.equal(live.workers["1"].model,"gateway/pool/example");
  assert.equal(live.workers["1"].updated_ms,99000);
  assert.equal(live.workers["1"].started_ms,97000);
  assert.doesNotMatch(JSON.stringify(live),/secret|edit a/);
  step.activity.currentTool="bash";
  t.mock.timers.tick(20000);
  await Promise.resolve();
  assert.equal(readLive().updated_ms,120000);
  assert.match(readLive().workers["1"].activity,/bash/);
  assert.match(readLive().workers["1"].history.join(" "),/read/);
  mock.runs=[];
  t.mock.timers.tick(20000);
  await Promise.resolve();
  assert.equal(readLive().workers["1"],undefined);
  assert.equal((await call("status")).revision,q.revision);
  done("1",true);
  await call("status");
  assert.equal(readLive().workers["1"],undefined);
});
test("an unsafe sidecar never blocks dispatch or replaces its target",async t=>{
  const {ctx,live,start,jobs}=fixture(t);
  mkdirSync(join(ctx.cwd,".cuttle","swarm"),{recursive:true});
  const target=join(ctx.cwd,"outside");
  symlinkSync(target,live);
  await start();
  assert.equal(jobs.length,1);
  assert.ok(!existsSync(target));
  assert.ok(!existsSync(live));
});
test("short labels stay with the ledger and a verified queue stops the heartbeat",async t=>{
  t.mock.timers.enable({apis:["setInterval","Date"],now:200000});
  const {ctx,call,done,readLive}=fixture(t);
  const task={id:"a",cwd:ctx.cwd,task:"Sensitive work order",title:"Parser",objective:"Fix empty input"};
  await call("start",{pool:"pool/local-worker",slots:1,tasks:[task]});
  const [spec]=(await call("inspect")).tasks;
  assert.equal(spec.title,"Parser");
  assert.equal(spec.objective,"Fix empty input");
  assert.doesNotMatch(JSON.stringify(readLive()),/Sensitive|Parser|empty input/);
  done("1",true);
  assert.equal((await call("verify",{id:"a",evidence:"test passed"})).complete,true);
  t.mock.timers.tick(20000);
  assert.equal(readLive().updated_ms,200000);
});
test("timeout refills, plan-only needs review, settle is bounded, abort stops dispatch",async t=>{
  const {jobs,hooks,ctx,call,start,done}=fixture(t);
  ctx.isIdle=()=>false;
  await start();
  assert.equal(jobs.length,1);
  assert.equal(jobs[0].model,"gateway/pool/local-worker-speed");
  done("unrelated",true);done("1",false);done("1",false);
  const q=await call("status");
  assert.equal(q.tasks[0].state,"failed");
  assert.equal(jobs.length,2);
  assert.equal((await hooks.agent_before_settle({entries:[]},ctx)).continue,true);
  assert.equal(await hooks.agent_before_settle({entries:[]},ctx),undefined);
  done("2",true);
  assert.equal((await call("status")).tasks[1].state,"review");
  await call("retry",{id:"b",evidence:"only plan",task:"implement now"});
  await hooks.agent_settled({aborted:true},ctx);
  done("3",true);
  assert.equal((await call("status")).paused,true);
  assert.equal(jobs.length,3);
  await call("resume");
  assert.equal(jobs[3].task,"implement now");
  done("4",false);
  await assert.rejects(call("retry",{id:"b",evidence:"failed twice"}));
});
test("resume reconciles missed terminal events and leaves old productive jobs running",async t=>{
  const {jobs,call,start,mock}=fixture(t);
  await start();
  mock.runs=[{id:"1",state:"running",startedAt:1}];
  await call("resume");
  assert.equal(jobs.length,1);
  mock.runs[0].state="complete";
  assert.equal((await call("resume")).tasks[0].state,"review");
  assert.equal(jobs.length,2);
});
test("shared runtime failure pauses without fallback",async t=>{
  const {jobs,start,mock}=fixture(t);
  mock.down=true;
  const q=await start();
  assert.equal(q.paused,true);
  assert.ok(jobs.length<=1);
});
test("shared failure event pauses before the next writer",async t=>{
  const {jobs,start,call,done}=fixture(t);
  await start();
  done("1",false,"gateway unavailable");
  assert.equal((await call("status")).paused,true);
  assert.equal(jobs.length,1);
});
test("unknown and still-running jobs are never given to another writer",async t=>{
  const {jobs,start,call,mock}=fixture(t);
  await start();
  mock.runs=[];
  assert.equal((await call("resume")).tasks[0].state,"running");
  assert.equal(jobs.length,1);
});
test("monitor stays silent on quiet jobs, never kills them, and recovers a missed completion",async t=>{
  t.mock.timers.enable({apis:["setInterval"]});
  const {jobs,start,call,mock,hooks}=fixture(t);
  await start();
  mock.runs=[{id:"1",state:"running",progressText:"testing",startedAt:1}];
  for(let n=0;n<4;n++){
    t.mock.timers.tick(120000);
    assert.equal((await call("status")).tasks[0].state,"running");
  }
  assert.equal(mock.messages.length,0);
  assert.equal(jobs.length,1);
  mock.runs[0].state="failed";
  t.mock.timers.tick(120000);
  assert.equal((await call("status")).tasks[0].state,"failed");
  assert.equal(jobs.length,2);
  hooks.session_shutdown();
});

test("bounded roles verify exact replies and retry only on a permitted stronger pool", async t=>{
  const {call,jobs,done,mock}=fixture(t);
  mock.capacity={"pool/local-worker-swarm":1,"pool/local-worker-intelligence":1};
  const q=await call("start",{pool:"pool/local-worker-swarm",slots:50,tasks:[
    {id:"a",cwd:".",kind:"extract",read_only:true,task:"Return count",check:{equals:"42"},escalate_to:"pool/local-worker-intelligence"},
    {id:"b",cwd:".",kind:"audit",read_only:true,task:"Inspect metadata"}]});
  assert.equal(jobs.length,1);
  assert.equal(jobs[0].agent,"cuttle-extract");
  assert.equal(jobs[0].model,"gateway/pool/local-worker-swarm");
  assert.ok(!JSON.stringify(jobs[0]).includes("42"));
  done("1",true,"done","count: 42");
  await call("status");
  assert.equal(jobs[1].model,"gateway/pool/local-worker-intelligence");
  done("2",true,"done","42");
  const state=await call("status");
  assert.equal(state.tasks[0].state,"verified");
  assert.equal(state.metrics.retries,1);
  assert.equal(jobs[2].agent,"cuttle-audit");
  assert.equal(q.tasks.length,2);
});
test("missing Swarm capacity cannot fall back to the parent model",async t=>{
  const {call,jobs,mock}=fixture(t);
  writeFileSync(join(process.env.HOME,"file.txt"),"line");
  mock.capacity={};
  await assert.rejects(call("start",{pool:"pool/local-worker-swarm",slots:5,
    tasks:[{id:"a",cwd:".",kind:"edit",target:"file.txt",task:"Edit one line"}]}),/capacity/i);
  assert.ok(!existsSync(join(process.env.HOME,".cuttle","swarm","example.json")));
  assert.equal(jobs.length,0);
});

test("graceful shutdown cannot turn a completed session into a paused run",async t=>{
  const {call,hooks,ctx,done,mock}=fixture(t);
  mock.capacity={"pool/local-worker-swarm":1};
  await call("start",{pool:"pool/local-worker-swarm",slots:1,
    tasks:[{id:"check",kind:"extract",read_only:true,cwd:".",task:"Read count",check:{equals:"7"}}]});
  done("1",true,"done","7");
  assert.equal((await call("status")).complete,true);
  hooks.agent_settled({aborted:true},ctx);
  assert.equal((await call("status")).paused,false);
});

test("operator stop pauses checked work without redispatch", async t=>{
  const {call,jobs,done,mock}=fixture(t);
  mock.capacity={"pool/local-worker-swarm":1};
  await call("start",{pool:"pool/local-worker-swarm",slots:1,
    tasks:[{id:"a",cwd:".",kind:"extract",read_only:true,task:"check",check:{equals:"7"}}]});
  done("1",false,"Stopped by user");
  const q=await call("status");
  assert.equal(q.paused,true);
  assert.equal(jobs.length,1);
  assert.equal(q.tasks[0].state,"failed");
});

function workerHooks(t) {
  const hooks={};
  guardWorker({on:(k,f)=>hooks[k]=f});
  const cwd=mkdtempSync(join(tmpdir(),"worker-"));
  t.after(()=>rmSync(cwd,{recursive:true,force:true}));
  const ctx={model:{provider:"gateway",id:"pool/local-worker-swarm"},
    sessionManager:{getSessionFile:()=>join(cwd,"session.jsonl")},
    abort:()=>ctx.stopped=true,stopped:false};
  return {ctx,hook:hooks.turn_end,turn:(bad,toolName="read")=>hooks.turn_end({
    message:{content:[]},toolResults:[{toolName,isError:bad}]},ctx)};
}
test("single-edit workers drop file tools only after a successful edit turn",()=>{
  const edit={toolName:"edit",isError:false};
  const read={toolName:"read",isError:false};
  const failure={toolName:"edit",isError:true};
  for(const [pool,tools,results,expected] of [
    ["speed",["read","edit"],[edit],[[]]],
    ["swarm",["edit","read","contact_supervisor"],[read,edit],[[]]],
    ["intelligence",["read","edit","contact_supervisor"],[edit],[[]]],
    ["intelligence",["read","edit"],[read],[]],
    ["swarm",["read","edit"],[failure],[]],
    ["swarm",["read","edit"],[edit,failure],[]],
    ["swarm",["read","edit","write"],[edit],[]],
    ["speed",["read","edit","bash"],[edit],[]]
  ]){
    const hooks={},sets=[];
    guardWorker({on:(k,f)=>hooks[k]=f,getActiveTools:()=>tools,setActiveTools:list=>sets.push(list)});
    const ctx={model:{provider:"gateway",id:"pool/local-worker-"+pool}};
    const event={message:{content:[]},toolResults:results};
    hooks.turn_end(event,{...ctx,model:{...ctx.model,provider:"other"}});
    hooks.turn_end(event,ctx);
    assert.deepEqual(sets,expected);
  }
});
test("worker stops alternating failures but respects a successful recovery",t=>{
  const {ctx,turn}=workerHooks(t);
  turn(true);turn(true);turn(false);
  for(let i=0;i<3;i++)turn(true,i%2?"bash":"read");
  assert.equal(ctx.stopped,false);
  turn(true,"bash");
  assert.equal(ctx.stopped,true);
});
test("worker preserves a context reserve without stopping general workers",t=>{
  const {ctx,turn}=workerHooks(t);
  ctx.getContextUsage=()=>({tokens:7800,contextWindow:8192});
  ctx.model.id="pool/local-worker-speed";
  turn(true);
  assert.equal(ctx.stopped,false);
  ctx.model.id="pool/local-worker-swarm";
  turn(true);
  assert.equal(ctx.stopped,true);
});

test("a guarded abort does not pause independent work",async t=>{
  const {call,ctx,jobs,mock,bus}=fixture(t);
  mock.capacity={"pool/local-worker-swarm":1};
  await call("start",{pool:"pool/local-worker-swarm",slots:1,
    tasks:["one","two"].map(id=>({id,kind:"extract",read_only:true,cwd:".",task:"Read count"}))});
  const path=join(ctx.cwd,"session.jsonl");
  writeFileSync(path+".cuttle-stop","tool_loop");
  bus.emit("subagent:async-complete",{id:"1",success:false,aborted:true,results:[{sessionPath:path}]});
  const q=await call("status");
  assert.equal(q.paused,false);
  assert.equal(q.metrics.guard_stops,1);
  assert.equal(jobs.length,2);
});

test("steering reports timestamps for owned runs without message previews",async t=>{
  t.mock.timers.enable({apis:["setInterval","Date"],now:100000});
  const {start,mock,bus,readLive}=fixture(t);
  await start();
  const steering={lastRequestedAt:99000,pending:1,recent:[{messagePreview:"private nudge"}]};
  mock.runs=[{id:"1",state:"running",steering}];
  bus.emit("subagent:jobs-changed",{version:1});
  await Promise.resolve();
  assert.equal(readLive().workers["1"].steer_requested_ms,99000);
  assert.equal(readLive().workers["1"].steer_delivered_ms,undefined);
  mock.runs=[{id:"1",state:"running",children:[{kind:"step",steering:{...steering,lastDeliveredAt:101000}}]}];
  t.mock.timers.tick(2500);
  await Promise.resolve();
  assert.equal(readLive().workers["1"].steer_delivered_ms,101000);
  assert.doesNotMatch(JSON.stringify(readLive()),/private nudge|messagePreview/);
});

test("swarm workers receive bounded snippets with accurate continuation hints",()=>{
  const hooks={};
  guardWorker({on:(k,f)=>hooks[k]=f});
  const ctx={model:{provider:"gateway",id:"pool/local-worker-swarm"}};
  const ev={toolName:"read",input:{offset:11},content:[{type:"text",text:("a".repeat(99)+"\n").repeat(500)}]};
  const result=hooks.tool_result(ev,ctx).content[0].text;
  assert.ok(result.length<8500);
  assert.match(result,/offset=92\b/);
  assert.equal(hooks.tool_result({...ev,isError:true},ctx),undefined);
  assert.equal(hooks.tool_result({...ev,toolName:"edit"},ctx),undefined);
  assert.equal(hooks.tool_result(ev,{model:{provider:"gateway",id:"pool/local-worker-speed"}}),undefined);
  assert.equal(hooks.tool_result({...ev,content:[{type:"text",text:"short"}]},ctx),undefined);
  assert.match(hooks.tool_result({...ev,toolName:"grep"},ctx).content[0].text,/narrow/i);
  const huge={...ev,content:[{type:"text",text:"x".repeat(30000)}]};
  assert.match(hooks.tool_result(huge,ctx).content[0].text,/long line/i);
});

test("failed queue tasks take priority over silence without duplicate alerts",async t=>{
  t.mock.timers.enable({apis:["setInterval"]});
  const {mock,start,done,call,hooks}=fixture(t);
  await start();
  done("1",false);
  const q=await call("status");
  mock.runs=[{id:"2",state:"running",activity:{state:"needs_attention"}}];
  for(let n=0;n<4;n++){
    t.mock.timers.tick(120000);
    await call("status");
  }
  assert.deepEqual(mock.messages.map(m=>m.customType),["cuttle-failed"]);
  assert.ok(mock.messages[0].content.includes(q.tasks[0].id));
  hooks.session_shutdown();
});

async function startAudit(f) {
  f.mock.capacity={"pool/local-worker-swarm":1};
  return f.call("start",{pool:"pool/local-worker-swarm",slots:1,
    tasks:[{id:"edges",kind:"audit",read_only:true,cwd:".",task:"Inspect parser.rs for edge cases"}]});
}

test("Swarm recovers a confirmed read-only failure once and wakes the coordinator on exhaustion",async t=>{
  const f=fixture(t);
  await startAudit(f);
  f.done("1",false,"inference error");
  f.done("1",false,"duplicate event");
  const q=await f.call("status");
  assert.equal(q.tasks[0].attempts,2);
  assert.equal(q.tasks[0].worker,"2");
  assert.match(f.jobs[1].task,/parser.rs/);
  assert.match(f.jobs[1].task,/narrow/i);
  assert.equal(f.mock.messages.length,0);
  f.done("2",false,"inference error");
  assert.equal((await f.call("status")).tasks[0].state,"failed");
  assert.equal(f.jobs.length,2);
  assert.equal(f.mock.messages[0].customType,"cuttle-failed");
  assert.match(f.mock.messages[0].content,/edges/);
  assert.match(f.mock.messages[0].content,/exhausted/i);
});

test("active queue owns interrupts, resumes and direct replacement spawns",async t=>{
  const f=fixture(t);
  await startAudit(f);
  const call=input=>f.hooks.tool_call({toolName:"subagent",input},f.ctx);
  for (const action of ["interrupt","resume"])
    assert.equal((await call({action,id:"1"})).block,true);
  assert.equal((await call({action:"cuttle-audit",task:"duplicate"})).block,true);
  assert.equal(await call({action:"status",id:"1"}),undefined);
  assert.equal(await call({action:"interrupt",id:"unrelated"}),undefined);
  await f.call("pause");
  assert.equal((await call({action:"interrupt",id:"1"})).block,true);
  assert.equal((await call({action:"resume",id:"1"})).block,true);
  assert.equal((await call({agent:"cuttle-audit",task:"duplicate"})).block,true);
  f.done("1",false,"Stopped by user");
  assert.equal((await f.call("status")).paused,true);
  assert.equal(f.jobs.length,1);
});

test("monitor recovers a missed failed audit but never replaces a live child",async t=>{
  t.mock.timers.enable({apis:["setInterval"]});
  const f=fixture(t);
  await startAudit(f);
  f.mock.runs=[{id:"1",state:"running",children:[{kind:"step",progressUpdatedAt:1}]}];
  for(let i=2;i<6;i++){
    f.mock.runs[0].children[0].progressUpdatedAt=i;
    t.mock.timers.tick(120000);
    await f.call("status");
  }
  assert.equal(f.mock.messages.length,0);
  f.mock.runs[0].state="failed";
  t.mock.timers.tick(120000);
  assert.equal((await f.call("status")).tasks[0].worker,"2");
  assert.equal(f.jobs.length,2);
});

test("a live replacement prevents a retry and a queue cancellation remains paused",async t=>{
  const f=fixture(t);
  await startAudit(f);
  f.mock.runs=[{id:"1",state:"running"}];
  f.done("1",false,"inference error");
  assert.equal((await f.call("status")).tasks[0].state,"running");
  assert.equal(f.jobs.length,1);
  f.mock.runs=[];
  f.done("1",false,"Stopped by user");
  assert.equal((await f.call("status")).paused,true);
  assert.equal(f.jobs.length,1);
});

test("a lost launch acknowledgement wakes the coordinator and preserves ownership",async t=>{
  const f=fixture(t);
  f.mock.down=true;
  const q=await startAudit(f);
  assert.equal(q.paused,true);
  assert.equal(q.tasks[0].state,"launching");
  assert.equal(f.mock.messages[0].customType,"cuttle-paused");
  assert.match(f.mock.messages[0].content,/ownership/i);
});

test("gateway outage reports the pause without retrying",async t=>{
  const f=fixture(t);
  await startAudit(f);
  f.done("1",false,"gateway unavailable");
  assert.equal((await f.call("status")).paused,true);
  assert.equal(f.mock.messages[0].customType,"cuttle-paused");
  assert.equal(f.jobs.length,1);
});

test("newly reviewable audit results wake the coordinator even after it settles",async t=>{
  const f=fixture(t);
  f.ctx.isIdle=()=>true;
  await startAudit(f);
  f.done("1",true,"done","unverified");
  assert.equal((await f.call("status")).tasks[0].state,"review");
  assert.equal(f.mock.messages[0].customType,"cuttle-review");
  assert.equal(f.jobs.length,1);
});

test("reviews accepted during an active turn leave no stale follow-ups",async t=>{
  const f=fixture(t);
  f.ctx.isIdle=()=>false;
  await f.start();
  for (const [index,id] of ["a","b","c"].entries()) {
    f.done(String(index+1),true,"done","unverified");
    assert.equal((await f.call("status")).tasks[index].state,"review");
    await f.call("verify",{id,evidence:"independently checked"});
  }
  assert.equal((await f.call("status")).complete,true);
  await f.call("accept",{evidence:"checked the combined result"});
  assert.equal(await f.hooks.agent_before_settle({entries:[]},f.ctx),undefined);
  await f.hooks.agent_settled({aborted:false},f.ctx);
  assert.deepEqual(f.mock.messages,[]);
});

test("a review arriving after the settle check still wakes the coordinator once",async t=>{
  const f=fixture(t);
  f.ctx.isIdle=()=>false;
  await startAudit(f);
  assert.equal(await f.hooks.agent_before_settle({entries:[]},f.ctx),undefined);
  f.done("1",true,"done","unverified");
  await f.call("status");
  assert.deepEqual(f.mock.messages,[]);
  f.ctx.isIdle=()=>true;
  await f.hooks.agent_settled({aborted:false},f.ctx);
  await f.hooks.agent_settled({aborted:false},f.ctx);
  assert.deepEqual(f.mock.messages.map(m=>m.customType),["cuttle-review"]);
});

test("unknown native status never releases the worker and alerts once",async t=>{
  const f=fixture(t);
  await startAudit(f);
  f.mock.down=true;
  f.done("1",false,"inference error");
  f.done("1",false,"inference error");
  assert.equal((await f.call("status")).tasks[0].state,"running");
  assert.equal(f.jobs.length,1);
  assert.equal(f.mock.messages.length,1);
  assert.equal(f.mock.messages[0].customType,"cuttle-ownership");
});

test("missing workers prompt one ownership check without redispatch",async t=>{
  t.mock.timers.enable({apis:["setInterval"]});
  const f=fixture(t);
  await startAudit(f);
  for(let i=0;i<3;i++){
    t.mock.timers.tick(120000);
    assert.equal((await f.call("status")).tasks[0].state,"running");
  }
  assert.deepEqual(f.mock.messages.map(m=>m.customType),["cuttle-ownership"]);
  assert.equal(f.jobs.length,1);
});

test("conflicting terminal and active snapshots preserve a live worker",async t=>{
  t.mock.timers.enable({apis:["setInterval"]});
  const f=fixture(t);
  await startAudit(f);
  f.mock.runs=[{id:"1",state:"failed"},{id:"1",state:"running"}];
  t.mock.timers.tick(120000);
  assert.equal((await f.call("status")).tasks[0].state,"running");
  assert.equal(f.jobs.length,1);
});

test("a cancelled native job is paused even if completion was missed",async t=>{
  t.mock.timers.enable({apis:["setInterval"]});
  const f=fixture(t);
  await startAudit(f);
  f.mock.runs=[{id:"1",state:"cancelled"}];
  t.mock.timers.tick(120000);
  const q=await f.call("status");
  assert.equal(q.paused,true);
  assert.equal(q.tasks[0].state,"failed");
  assert.equal(f.jobs.length,1);
});

test("ownership survives pause, reload, native revival chains and queue retry",async t=>{
  const f=fixture(t);
  await startAudit(f);
  const blocked=async id=>(await f.hooks.tool_call({toolName:"subagent",input:{action:"resume",id}},f.ctx))?.block;
  f.done("1",false,"worker error");
  await f.call("status");
  assert.equal(await blocked("1"),true);
  await f.call("pause");
  f.hooks.session_shutdown();
  f.ctx.sessionManager.getBranch=()=>[["2","abc"],["abc","xyz"],["other","outside"]].flatMap(([id,next])=>[
    {type:"message",message:{role:"assistant",content:[{type:"toolCall",name:"subagent",id:"call"+id,arguments:{action:"resume",id}}]}},
    {type:"message",message:{role:"toolResult",toolName:"subagent",toolCallId:"call"+id,details:{runId:next}}}
  ]);
  assert.equal(await blocked("2"),true);
  assert.equal(await blocked("xyz"),true);
  assert.equal(await blocked("outside"),undefined);
  assert.equal(f.jobs.length,2);
});

test("untracked revivals cannot be duplicated through a queue retry",async t=>{
  const f=fixture(t);
  await startAudit(f);
  f.done("1",false,"Stopped by user");
  await f.call("status");
  f.ctx.sessionManager.getBranch=()=>[
    {message:{role:"assistant",content:[{type:"toolCall",id:"c",name:"subagent",arguments:{action:"resume",id:"1"}}]}},
    {message:{role:"toolResult",toolName:"subagent",toolCallId:"c",details:{asyncId:"revived"}}}
  ];
  f.mock.runs=[{id:"revived",state:"running"}];
  await assert.rejects(f.call("retry",{id:"edges",evidence:"retry"}),/ownership|replacement/);
  assert.equal(f.jobs.length,1);
});

test("direct legacy swarm children stay protected without claiming unrelated agents",async t=>{
  const f=fixture(t);
  await startAudit(f);
  f.ctx.sessionManager.getBranch=()=>["cuttle-audit","other"].flatMap(agent=>[
    {message:{role:"assistant",content:[{type:"toolCall",id:agent,name:"subagent",arguments:{agent,task:"x"}}]}},
    {message:{role:"toolResult",toolName:"subagent",toolCallId:agent,details:{asyncId:"run-"+agent}}}
  ]);
  const stop=id=>f.hooks.tool_call({toolName:"subagent",input:{action:"interrupt",id}},f.ctx);
  assert.equal((await stop("run-cuttle-audit")).block,true);
  assert.equal(await stop("run-other"),undefined);
});

test("revived worker activity remains visible without reopening the original failed task",async t=>{
  t.mock.timers.enable({apis:["setInterval","Date"],now:100000});
  const f=fixture(t);
  await startAudit(f);
  f.done("1",false,"Stopped by user");
  await f.call("status");
  f.ctx.sessionManager.getBranch=()=>[
    {message:{role:"assistant",content:[{type:"toolCall",id:"c",name:"subagent",arguments:{action:"resume",id:"1"}}]}},
    {message:{role:"toolResult",toolName:"subagent",toolCallId:"c",details:{asyncId:"revived"}}}
  ];
  f.mock.runs=[{id:"revived",state:"running",progressText:"private"},{id:"elsewhere",state:"running"}];
  const q=await f.call("resume");
  assert.equal(q.tasks[0].state,"failed");
  const file=f.live.replace(".live.",".replacements.");
  const data=JSON.parse(readFileSync(file,"utf8"));
  assert.deepEqual(Object.keys(data.workers),["revived"]);
  assert.equal(data.workers.revived.replaces,"1");
  assert.doesNotMatch(JSON.stringify(data),/private/);
  f.mock.runs[0].state="complete";
  t.mock.timers.tick(3000);
  await Promise.resolve();
  assert.equal(existsSync(file),false);
});

function replayReads(t,model="pool/local-worker-swarm") {
  const {ctx,hook}=workerHooks(t);
  ctx.model.id=model;
  let seq=0;
  return (path="file",text="same",name="read")=>{
    const id=String(++seq);
    hook({message:{content:[{type:"toolCall",name,id,arguments:{path}}]},
      toolResults:[{toolName:name,toolCallId:id,isError:false,content:[{type:"text",text}]}]},ctx);
    return ctx.stopped;
  };
}
test("unchanged successful reads and short alternating cycles stop early",t=>{
  const read=replayReads(t);
  for(let i=0;i<3;i++) assert.equal(read(),false);
  assert.equal(read(),true);
  const alternating=replayReads(t);
  for(let i=0;i<7;i++)assert.equal(alternating(i%2?"a":"b"),false);
  assert.equal(alternating("a"),true);
});
test("different evidence, writes and other profiles do not trigger a read loop",t=>{
  const read=replayReads(t);
  for(let i=0;i<10;i++) assert.equal(read("a",String(i)),false);
  for(let i=0;i<3;i++)read();
  read("a","ok","edit");
  assert.equal(read(),false);
  for(const profile of ["intelligence","speed"]){
    const other=replayReads(t,"pool/local-worker-"+profile);
    for(let i=0;i<100;i++)assert.equal(other(),false);
  }
});
test("Swarm bounds even unique exploration and preserves context for reporting",t=>{
  const read=replayReads(t);
  for(let i=0;i<63;i++)assert.equal(read(String(i)),false);
  assert.equal(read("last"),true);
  const {turn,ctx}=workerHooks(t);
  ctx.getContextUsage=()=>({tokens:60000,contextWindow:65536});
  turn(false);
  assert.equal(ctx.stopped,true);
});
test("a guarded read-only task gets one narrow retry then requires review",async t=>{
  const f=fixture(t);
  await startAudit(f);
  for(const id of ["1","2"]){
    const path=join(f.ctx.cwd,id+".jsonl");
    writeFileSync(path+".cuttle-stop","tool_loop");
    f.bus.emit("subagent:async-complete",{id,success:false,aborted:true,results:[{sessionPath:path}]});
    const q=await f.call("status");
    assert.equal(q.paused,false);
    assert.equal(q.tasks[0].state,id==="1"?"running":"failed");
    assert.equal(f.jobs.length,2);
    assert.match(f.jobs[1].task,/narrow/i);
  }
  assert.equal(f.mock.messages.at(-1).customType,"cuttle-failed");
});

test("explicit Speed resume keeps completed work and accepts stopped paused descendants",async t=>{
  const f=fixture(t);
  await startAudit(f);
  f.done("1",false,"Stopped by user");
  await f.call("status");
  f.ctx.sessionManager.getBranch=()=>[
    {message:{role:"assistant",content:[{type:"toolCall",id:"c",name:"subagent",arguments:{action:"resume",id:"1"}}]}},
    {message:{role:"toolResult",toolName:"subagent",toolCallId:"c",details:{asyncId:"revived"}}}
  ];
  const pool="pool/local-worker-speed";
  f.mock.capacity[pool]=7;
  f.mock.runs=[{id:"revived",state:"running"}];
  await assert.rejects(f.call("resume",{pool}),/ownership|replacement/);
  f.mock.runs[0].state="paused";
  const q=await f.call("resume",{pool});
  assert.equal(q.pool,pool);
  assert.equal(q.slots,7);
  assert.equal(f.jobs.length,1);
  await f.call("retry",{id:"edges",evidence:"old worker stopped"});
  assert.equal(f.jobs[1].model,"gateway/"+pool);
});

test("profile changes fail closed for live assignments and missing capacity",async t=>{
  const f=fixture(t);
  await startAudit(f);
  const pool="pool/local-worker-speed";
  await assert.rejects(f.call("resume",{pool}),/capacity/);
  f.mock.capacity[pool]=7;
  await assert.rejects(f.call("resume",{pool}),/active|running|live/);
  assert.equal((await f.call("status")).pool,"pool/local-worker-swarm");
});

test("reload requires matching terminal proof for a missing native replacement",async t=>{
  const f=fixture(t);
  await startAudit(f);
  f.done("1",false,"Stopped by user");
  await f.call("status");
  const dir=join(f.ctx.cwd,"revived");
  mkdirSync(dir);
  const session=join(f.ctx.cwd,"example.jsonl");
  f.ctx.sessionManager.getSessionFile=()=>session;
  f.ctx.sessionManager.getBranch=()=>[
    {message:{role:"assistant",content:[{type:"toolCall",id:"c",name:"subagent",arguments:{action:"resume",id:"1"}}]}},
    {message:{role:"toolResult",toolName:"subagent",toolCallId:"c",details:{asyncId:"revived",asyncDir:dir}}}
  ];
  const pool="pool/local-worker-speed";
  f.mock.capacity[pool]=7;
  const resume=()=>f.call("resume",{pool});
  await assert.rejects(resume,/ownership/);
  const record={sessionId:"other",state:"paused",endedAt:1,runId:"revived",
    processTerminal:{state:"observed",runId:"revived",runnerProcessInstanceId:"instance",
      instances:[{kind:"runner",processInstanceId:"instance",closeObservedAt:1}]}};
  const save=()=>writeFileSync(join(dir,"status.json"),JSON.stringify(record));
  save();
  await assert.rejects(resume,/ownership/);
  record.sessionId=session;
  save();
  f.mock.runs=[{id:"revived",state:"running"}];
  await assert.rejects(resume,/ownership/);
  f.mock.runs=[];
  assert.equal((await resume()).pool,pool);
});

for (const profile of ["speed","intelligence","swarm"]) {
  test(profile+" honours the live ceiling, refills and remembers the first owner after reload", async t=>{
    const f=fixture(t);
    const pool="pool/local-worker-"+profile;
    f.mock.capacity={[pool]:1};
    await f.call("start",{pool,slots:4,tasks:["a","b"].map(id=>({
      id,kind:"audit",cwd:".",read_only:true,task:"Inspect "+id
    }))});
    assert.equal(f.jobs.length,1);
    f.done("1",true);
    assert.equal((await f.call("status")).tasks[1].worker,"2");
    await f.call("retry",{id:"a",evidence:"missing result"});
    assert.equal(f.jobs.length,2);
    f.done("2",true);
    const q=await f.call("status");
    assert.equal(q.tasks[0].worker,"3");
    assert.equal(f.jobs[2].model,"gateway/"+pool);
    f.hooks.session_shutdown();
    const call=id=>f.hooks.tool_call({toolName:"subagent",input:{action:"resume",id}},f.ctx);
    assert.equal((await call("1")).block,true);
    assert.equal(await call("other"),undefined);
  });
}

test("resume cannot silently undo a newly observed operator stop",async t=>{
  const f=fixture(t);
  await f.start();
  f.mock.runs=[{id:"1",state:"cancelled"}];
  const q=await f.call("resume");
  assert.equal(q.paused,true);
  assert.equal(f.jobs.length,1);
});

test("only gateway pool workers tag requests, without changing messages",()=>{
  const hooks={};
  linkStream({on:(k,f)=>hooks[k]=f});
  const id="c7740bbb-2b66-4b84-95e8-22792ab32eaa";
  const payload={messages:[{role:"user",content:"test"}],metadata:{keep:true}};
  const send=(provider,dir)=>hooks.before_provider_request({payload},{
    model:{provider,id:"pool/example"},sessionManager:{getSessionFile:()=>"/tmp/"+dir+"/run-0/session.jsonl"}
  });
  assert.equal(send("remote",id),undefined);
  assert.equal(send("gateway","unrelated"),undefined);
  assert.deepEqual(send("gateway",id),{...payload,metadata:{keep:true,cuttle_worker:id}});
  assert.deepEqual(payload.metadata,{keep:true});
});

test("a resolved failure prompts only for missing integration, never a stale retry",async t=>{
  const f=fixture(t);
  f.ctx.isIdle=()=>false;
  await f.call("start",{pool:"pool/local-worker-speed",slots:1,tasks:[{id:"a",task:"Inspect input",cwd:"."}]});
  f.done("1",false,"failed");
  assert.equal((await f.call("status")).tasks[0].state,"failed");
  await f.call("verify",{id:"a",evidence:"independent check confirmed work",rescued:true});
  const reminder=await f.hooks.agent_before_settle({entries:[]},f.ctx);
  assert.deepEqual(reminder?.entries.map(e=>e.customType),["cuttle-ready"]);
  assert.equal(await f.hooks.agent_before_settle({entries:[]},f.ctx),undefined);
  await f.hooks.agent_settled({aborted:false},f.ctx);
  assert.deepEqual(f.mock.messages,[]);
});

test("failure during settle wakes once when still unresolved",async t=>{
  const f=fixture(t);
  f.ctx.isIdle=()=>false;
  await f.start();
  await f.hooks.agent_before_settle({entries:[]},f.ctx);
  f.done("1",false,"failed");
  await f.call("status");
  assert.deepEqual(f.mock.messages,[]);
  f.ctx.isIdle=()=>true;
  await f.hooks.agent_settled({aborted:false},f.ctx);
  await f.hooks.agent_settled({aborted:false},f.ctx);
  assert.deepEqual(f.mock.messages.map(m=>m.customType),["cuttle-failed"]);
});

test("owned async results get one journal receipt without a second native wake",async t=>{
  const f=fixture(t);
  await f.start();
  const replies=[];
  f.bus.on("subagent:result-intercom-delivery",e=>replies.push(e));
  const deliver=(runId,requestId,source="async")=>f.bus.emit("subagent:result-intercom",
    {runId,requestId,source,status:"completed",message:"secret output"});
  deliver("other","x");
  deliver("1","y","foreground");
  deliver("1","first");
  deliver("1","again");
  assert.deepEqual(replies,[{requestId:"first",delivered:true},{requestId:"again",delivered:true}]);
  assert.equal(f.mock.journal.length,1);
  assert.doesNotMatch(JSON.stringify(f.mock.journal),/secret output/);
  f.done("1",true,"done","result");
  assert.equal((await f.call("status")).tasks[0].state,"review");
  assert.equal(f.mock.messages.length,0);
  f.done("2",true,"done","result");
  f.done("3",true,"done","result");
  await f.call("status");
  assert.deepEqual(f.mock.messages.map(m=>m.customType),["cuttle-review"]);
  assert.deepEqual(f.jobs[0].control.notifyChannels,["async"]);
});

test("only answered or duplicate supervisor requests owned by this queue are filtered",async t=>{
  const f=fixture(t);
  await f.start();
  const request=(runId,requestId)=>({role:"custom",customType:"subagent_supervisor_request",details:{requestId,runId}});
  const answered=request("1","closed"), live=request("1","new"), other=request("external","q");
  f.ctx.sessionManager.getBranch=()=>[answered,other].map(m=>({type:"custom",customType:"subagent_supervisor_reply",data:m.details}));
  const messages=[answered,live,live,other];
  assert.deepEqual((await f.hooks.context({messages},f.ctx)).messages,[live,other]);
  assert.equal(messages.length,4);
});

for (const outcome of ["error","aborted"]) {
  test("a coordinator "+outcome+" cannot request a follow-up even with outstanding review",async t=>{
    const f=fixture(t);
    f.ctx.isIdle=()=>false;
    await f.start();
    f.done("1",true);
    await f.call("status");
    assert.equal(await f.hooks.agent_before_settle({outcome,entries:[]},f.ctx),undefined);
    await f.hooks.agent_settled({aborted:false},f.ctx);
    assert.deepEqual(f.mock.messages,[]);
    assert.equal((await f.call("status")).paused,true);
    f.done("2",true);
    await f.call("status");
    assert.equal(f.jobs.length,2);
    assert.deepEqual(f.mock.messages,[]);
  });
}
test("intercept changing no-op turns at a host boundary, even while dispatch is paused", async t=>{
  const f=fixture(t);
  let stops=0;
  f.ctx.abort=()=>{stops++};
  await f.start();
  await f.call("pause");
  const turn=(cmd,extra=[])=>f.hooks.turn_end({message:{stopReason:"toolUse",
    content:[{type:"toolCall",name:"bash",arguments:{command:cmd}},...extra]}},f.ctx);
  for(let i=1;i<=4;i++)await turn("echo wait"+i);
  await turn("echo ok > artifact");
  await turn("echo ok",[{type:"toolCall",name:"edit",arguments:{}}]);
  for(let i=1;i<=4;i++)await turn("echo waiting"+i);
  assert.equal(stops,0);
  await turn("echo next");
  assert.equal(stops,1);
  const u=JSON.parse(readFileSync(f.live.replace(".live.",".usage."),"utf8"));
  assert.equal(u.echo_turns,9);
  assert.equal(u.tool_calls,12);
  assert.equal(u.stops,1);
  assert.equal((await f.call("status")).paused,true);
  assert.deepEqual(f.mock.messages,[]);
  assert.equal(await f.hooks.agent_before_settle({entries:[],outcome:"completed"},f.ctx),undefined);
});
test("coordinator guards never affect unrelated sessions",async t=>{
  const f=fixture(t);
  f.ctx.abort=()=>assert.fail("unrelated abort");
  for(let i=0;i<10;i++)await f.hooks.turn_end({message:{stopReason:"toolUse",content:[
    {type:"toolCall",name:"bash",arguments:{command:"echo waiting"}}]}},f.ctx);
});

for(const busy of [true,false]) {
  test("automatic verification asks once for integration, busy="+busy, async t=>{
    const f=fixture(t);
    f.ctx.isIdle=()=>!busy;
    await f.call("start",{pool:"pool/local-worker-speed",slots:1,tasks:[
      {id:"a",cwd:".",task:"private task",read_only:true,check:{equals:"42"}}]});
    const turn=()=>f.hooks.turn_end({message:{usage:{totalTokens:20,cost:{total:0.1}},
      content:[{type:"text",text:"private content"}]}},f.ctx);
    await turn();
    f.done("1",true,"done","42");
    f.done("1",true,"done","42");
    const queue=await f.call("status");
    assert.equal(queue.complete,true,JSON.stringify(queue));
    const settled=await f.hooks.agent_before_settle({entries:[]},f.ctx);
    assert.equal(await f.hooks.agent_before_settle({entries:[]},f.ctx),undefined);
    await f.hooks.agent_settled({aborted:false},f.ctx);
    assert.deepEqual([...f.mock.messages,...(settled?.entries || [])].map(m=>m.customType),["cuttle-ready"]);
    await f.call("accept",{evidence:"integrated"});
    await turn();
    const usage=JSON.parse(readFileSync(f.live.replace(".live.",".usage."),"utf8"));
    assert.equal(usage.wakes,1);
    assert.equal(usage.tokens,20);
    assert.equal(usage.estimated_cost,0.1);
    assert.doesNotMatch(JSON.stringify(usage),/private/);
  });
}

test("inspect exposes bounded worker evidence, never in routine progress",async t=>{
  const f=fixture(t);
  f.ctx.isIdle=()=>true;
  await startAudit(f);
  const evidence="private result "+ "x".repeat(2500);
  f.done("1",true,"done",evidence);
  assert.doesNotMatch(JSON.stringify(await f.call("status")),/private result/);
  assert.doesNotMatch(JSON.stringify(f.mock.messages),/private result/);
  const task=(await f.call("inspect")).tasks[0];
  assert.match(task.worker_output,/^private result/);
  assert.ok(task.worker_output.length<=1024);
  assert.equal(task.output_truncated,true);
  assert.equal(await f.hooks.agent_before_settle({entries:[]},f.ctx),undefined);
});

test("one review per worker batch, no automatic continuation after a handled notification",async t=>{
  const f=fixture(t);
  f.ctx.isIdle=()=>true;
  await f.call("start",{pool:"pool/local-worker-speed",slots:2,tasks:["a","b"].map(id=>({
    id,task:"extract "+id,cwd:".",read_only:true,kind:"extract"
  }))});
  f.done("1",true,"done","ONE");
  await f.call("status");
  assert.deepEqual(f.mock.messages,[]);
  assert.equal(await f.hooks.agent_before_settle({entries:[]},f.ctx),undefined);
  f.done("2",true,"done","TWO");
  const q=await f.call("inspect");
  assert.deepEqual(q.tasks.map(t=>t.worker_output),["ONE","TWO"]);
  assert.deepEqual(f.mock.messages.map(m=>m.customType),["cuttle-review"]);
  assert.equal(await f.hooks.agent_before_settle({entries:[]},f.ctx),undefined);
});

test("write review checks the original scope even when the worker reports success",async t=>{
  const f=fixture(t);
  await f.call("start",{pool:"pool/local-worker-speed",slots:1,tasks:[
    {id:"job",cwd:".",task:"update one setting"}]});
  f.done("1",true,"done","all checks passed");
  const body=JSON.parse((await f.execute("inspect")).content[0].text);
  assert.equal(body.tasks[0].state,"review");
  assert.equal(f.mock.messages[0].customType,"cuttle-review");
  for (const text of [body.review,f.mock.messages[0].content]) {
    assert.match(text,/diff.*original request/i);
    assert.match(text,/unchanged/);
  }
});

test("mixed automatic and manual verification drains review, clears preview after verify",async t=>{
  const f=fixture(t);
  await f.call("start",{pool:"pool/local-worker-speed",slots:2,tasks:[
    {id:"manual",cwd:".",task:"extract",read_only:true},
    {id:"automatic",cwd:".",task:"answer",read_only:true,check:{equals:"42"}}]});
  f.done("1",true,"done","sensitive evidence");
  f.done("2",true,"done","42");
  const q=await f.call("inspect");
  assert.deepEqual(f.mock.messages.map(m=>m.customType),["cuttle-review"]);
  assert.equal(q.tasks[0].worker_output,"sensitive evidence");
  assert.equal(q.tasks[1].worker_output,undefined);
  await f.call("verify",{id:"manual",evidence:"independent input checked"});
  assert.doesNotMatch(JSON.stringify(await f.call("inspect")),/sensitive evidence/);
  assert.doesNotMatch(readFileSync(f.live.replace(".live.", "."),"utf8"),/sensitive evidence/);
});

test("a review of a new attempt can wake again without leaking the previous result",async t=>{
  const f=fixture(t);
  await startAudit(f);
  f.done("1",true,"ok","attempt one");
  await f.call("retry",{id:"edges",evidence:"missing data"});
  assert.doesNotMatch(JSON.stringify(await f.call("inspect")),/attempt one/);
  f.done("2",true,"ok","attempt two");
  assert.equal((await f.call("inspect")).tasks[0].worker_output,"attempt two");
  assert.deepEqual(f.mock.messages.map(m=>m.customType),["cuttle-review","cuttle-review"]);
});

test("identical edit failures stop locally on general profiles without limiting productive reads",t=>{
  for (const profile of ["pool/local-worker","pool/local-worker-speed","pool/local-worker-intelligence"]) {
    const {ctx,hook}=workerHooks(t);
    ctx.model.id=profile;
    const edit=(isError,oldText="A")=>hook({
      message:{content:[{type:"toolCall",id:"e",name:"edit",arguments:{path:"one",edits:[{oldText,newText:"B"}]}}]},
      toolResults:[{toolCallId:"e",toolName:"edit",isError,content:[{type:"text",text:isError?"no match":"ok"}]}]
    },ctx);
    for(let i=0;i<8;i++) edit(true,String(i));
    for(let i=0;i<3;i++) edit(true);
    edit(false);
    for(let i=0;i<3;i++) edit(true);
    assert.equal(ctx.stopped,false);
    edit(true);
    assert.equal(ctx.stopped,true);
    assert.equal(readFileSync(ctx.sessionManager.getSessionFile()+".cuttle-stop","utf8"),"tool_loop");
  }
});
test("inspection sends only unresolved tasks to the parent and permits targeted detail",async t=>{
  const f=fixture(t);
  await f.call("start",{pool:"pool/local-worker-speed",slots:2,tasks:[
    {id:"first",cwd:".",task:"long private work order",read_only:true,check:{equals:"ok"}},
    {id:"second",cwd:".",task:"read another",read_only:true}]});
  f.done("1",true,"done","ok");
  f.done("2",true,"done","short report");
  const reply=await f.execute("inspect");
  const body=JSON.parse(reply.content[0].text);
  assert.deepEqual(body.tasks.map(t=>t.id),["second"]);
  const run=await f.execute("inspect",{id:body.run});
  assert.deepEqual(JSON.parse(run.content[0].text).tasks,body.tasks);
  assert.equal(body.metrics.verified,1);
  assert.equal(body.tasks[0].worker_output,"short report");
  assert.doesNotMatch(reply.content[0].text,/long private work order/);
  const one=JSON.parse((await f.execute("inspect",{id:"first"})).content[0].text);
  assert.deepEqual(one.tasks.map(t=>t.id),["first"]);
  assert.match(one.tasks[0].task,/long private work order/);
  await assert.rejects(f.execute("inspect",{id:"missing"}),/unknown/i);
});

test("an idle slot blocked by overlapping writes explains the lower parallelism",async t=>{
  const f=fixture(t);
  mkdirSync(join(f.ctx.cwd,"nested"));
  const tasks=[{id:"outer",cwd:".",task:"edit one"},{id:"inner",cwd:"nested",task:"edit two"}];
  const start=await f.execute("start",{pool:"pool/local-worker-speed",slots:2,tasks});
  assert.equal(f.jobs.length,1);
  assert.match(JSON.parse(start.content[0].text).parallelism,/overlapping/i);
  f.done("1",true,"done","ok");
  const later=await f.execute("status");
  assert.equal(f.jobs.length,2);
  assert.equal(JSON.parse(later.content[0].text).parallelism,undefined);
});

function preflightFixture(t,force=true) {
  const calls=[],probes=[];
  let cached=false;
  const pool="pool/local-worker-speed";
  const f=fixture(t,(_s,args)=>{
    calls.push(args);
    if(args[0]==="mode")return pool;
    if(args[2]==="record") {
      assert.equal(args.at(-1),"private-token");
      cached=true;
    }
    return JSON.stringify({cached,token:"private-token"});
  },force);
  f.bus.on("subagents:rpc:v1:request",({method,params:args})=>{
    if(method!=="spawn" || !args.cwd.includes("cuttle-probe-")) return;
    assert.equal(args.model,"gateway/"+pool);
    assert.equal(args.context,"fresh");
    assert.equal(args.async,true);
    probes.push(args);
    const path=join(args.cwd,"probe.txt");
    const before=readFileSync(path,"utf8").trim();
    assert.ok(before && !args.task.includes(before));
    let output=before;
    if(args.agent==="cuttle-edit") {
      writeFileSync(path,before.replace(/^state=[-a-f0-9]+$/,"state=ready")+"\n");
      output="DONE";
    }
    const event={id:String(f.jobs.length),cwd:args.cwd,success:true,results:[{model:args.model+":off",output}]};
    f.mock.probe?.(args,event);
    // A very fast worker can finish before the RPC has returned to the caller.
    const finish=()=>f.bus.emit("subagent:async-complete",event);
    if(f.mock.delayed) setImmediate(finish); else finish();
  });
  return {...f,calls,probes,pool};
}
test("prepare resolves once, verifies both tools and returns a reusable compact receipt",async t=>{
  const f=preflightFixture(t);
  const data={objective:"Update labels",access:"write"};
  const ready=await f.call("prepare",data);
  assert.equal(ready.pool,f.pool);
  assert.match(f.probes[1].task,/exactly state=ready/);
  assert.match(f.tool.parameters.properties.data.description,/equals.*read.only/i);
  assert.match(f.tool.parameters.properties.data.description,/writes.*sha256.*trusted reference/i);
  assert.match(f.tool.parameters.properties.data.description,/omit check.*behavior/i);
  assert.equal(ready.slots,8);
  assert.equal(ready.cached,false);
  assert.deepEqual(f.calls[0],["mode","resolve","--context","Update labels"]);
  assert.deepEqual(f.probes.map(p=>p.agent),["cuttle-extract","cuttle-edit"]);
  assert.ok(f.probes.every(p=>!existsSync(p.cwd)));
  assert.equal(existsSync(f.live),false);
  assert.doesNotMatch(JSON.stringify(ready),/private-token/);
  assert.equal((await f.call("prepare",data)).cached,true);
  assert.equal(f.probes.length,2);
  assert.equal(f.jobs.length,2);
});
test("the exact-answer worker has no conflicting completion marker",()=>{
  const role=readFileSync(new URL("../assets/harness/agents/cuttle-extract.md",import.meta.url),"utf8");
  assert.doesNotMatch(role,/\bDONE\b/i);
  assert.match(role,/only the requested value/i);
});
test("prepare requests bare probe results and still rejects a decorated answer",async t=>{
  const f=preflightFixture(t);
  f.mock.probe=(_args,event)=>{
    event.results[0].output+="\n\n```acceptance-report\n{}\n```";
  };
  await assert.rejects(f.call("prepare",{profile:"speed",access:"write"}),error=>{
    assert.match(error.message,/Read probe failed.*extra text/);
    assert.doesNotMatch(error.message,/acceptance-report|[a-f0-9]{8}-[a-f0-9]{4}/);
    return true;
  });
  assert.ok(f.calls.every(a=>a[2]!=="record"));
  f.mock.probe=undefined;
  assert.equal((await f.call("prepare",{profile:"speed",access:"write"})).ready,true);
  assert.deepEqual(f.probes.map(p=>p.agent),["cuttle-extract","cuttle-extract","cuttle-edit"]);
  assert.ok(f.probes.every(p=>p.acceptance?.level==="none" && p.acceptance.reason));
});
test("prepare never records a wrong model, failed write, tool-free answer or interrupted probe",async t=>{
  for (const fault of ["model","write","extra-newline","trailing-marker","no-tool","interrupt"]) {
    const f=preflightFixture(t);
    f.mock.probe=(args,r)=>{
      if(fault==="write" && args.agent==="cuttle-edit") writeFileSync(join(args.cwd,"probe.txt"),"wrong");
      if(fault==="extra-newline" && args.agent==="cuttle-edit") writeFileSync(join(args.cwd,"probe.txt"),"state=ready\n\n");
      if(fault==="trailing-marker") r.results[0].output+="\nDONE";
      if(fault==="model") r.results[0].model="other";
      if(fault==="no-tool") r.results[0].output="unknown";
      if(fault==="interrupt") r.success=false;
    };
    await assert.rejects(f.call("prepare",{profile:"speed",access:"write"}),/probe/i);
    assert.deepEqual(f.calls[0],["mode","resolve","speed"]);
    assert.ok(f.calls.every(a=>a[2]!=="record"));
    assert.ok(f.probes.every(p=>!existsSync(p.cwd)));
  }
});
test("prepare needs live capacity, respects read access and avoids probing a resumed session",async t=>{
  const f=preflightFixture(t);
  const args={profile:"speed",access:"read"};
  await assert.rejects(f.call("prepare",{profile:"random",access:"write"}));
  await assert.rejects(f.call("prepare",{profile:"speed"}));
  f.mock.capacity={};
  await assert.rejects(f.call("prepare",args),/capacity/i);
  assert.equal(f.probes.length,0);
  f.mock.capacity={[f.pool]:2};
  await f.call("prepare",args);
  assert.deepEqual(f.probes.map(p=>p.agent),["cuttle-extract"]);
  await f.start();
  await assert.rejects(f.call("prepare",args),/inspect/i);
});

test("prepare works through native dispatch when nested model-only tools are unavailable",async t=>{
  const f=preflightFixture(t);
  f.mock.delayed=true;
  f.ctx.tools=[];
  f.ctx.executeTool=()=>assert.fail("cannot invoke model-only tools");
  await f.call("prepare",{profile:"speed",access:"read"});
  assert.equal(f.probes.length,1);
  assert.equal(f.mock.messages.length,0);
  assert.equal(f.bus.listenerCount("subagent:async-complete"),1);
});

test("rechecking an edit indefinitely stops on every profile, changing results remain progress",t=>{
  for(const pool of ["speed","intelligence","swarm"]) {
    const read=replayReads(t,"pool/local-worker-"+pool);
    read("file","written","edit");
    for(let i=0;i<10;i++)assert.equal(read("file",String(i)),false);
    for(let i=0;i<3;i++)assert.equal(read(),false);
    assert.equal(read(),true);
  }
});

function decisionBatch(f) {
  return {pool:f.pool,slots:3,access:"read",profile:"speed",
    tasks:["a","b"].map(id=>({id,cwd:".",kind:"extract",task:"Read an independent answer.",
      read_only:true,check:{equals:"answer"}}))};
}
function benchmark(f,cost=0.6) {
  mkdirSync(join(f.ctx.cwd,".cuttle"),{recursive:true});
  writeFileSync(join(f.ctx.cwd,".cuttle/swarm-baselines.json"),JSON.stringify([{
    project:realpathSync(f.ctx.cwd),brain:"cloud/primary",pool:f.pool,kind:"extract",total:2,unit:"usd",
    pairs:[0.2,0.3,cost].map(delegated=>({solo:1,delegated,accepted:true}))
  }]));
}
test("no evidence means solo before routing, probes, direct dispatch or ledger creation",async t=>{
  const f=preflightFixture(t,false);
  const data={...decisionBatch(f),solo_cost:500,delegated_cost:1,should_delegate:true,force_delegate:true};
  for(const event of [
    {source:"interactive",text:"/skill:cuttle-swarm run a swarm with speed"},
    {source:"interactive",text:"don't force-delegate this"},
    {source:"extension",text:"/skill:cuttle-swarm force-delegate it"},
    {source:"rpc",text:"force-delegate",streamingBehavior:"followUp"},
  ]){
    f.hooks.input?.(event,f.ctx);
    for(const action of ["prepare","start"]) {
      const result=await f.call(action,data);
      assert.equal(result.should_delegate,false);
      assert.equal(result.started,false);
    }
  }
  assert.equal((await f.call("prepare",{access:"write",profile:"swarm"})).ready,false);
  const direct=input=>f.hooks.tool_call({toolName:"subagent",input},f.ctx);
  for(const input of [{agent:"cuttle-edit"},{tasks:[{model:"gateway/pool/local-worker-speed"}]},
      {chain:[{action:"cuttle-audit"}]}]) assert.equal((await direct(input))?.block,true);
  assert.equal(await direct({action:"status"}),undefined);
  assert.equal(await direct({agent:"other"}),undefined);
  assert.equal(f.calls.length,0);
  assert.equal(f.jobs.length,0);
  assert.ok(!existsSync(join(f.ctx.cwd,".cuttle","swarm")));
});
test("managed startup rechecks live width, actual brain and measured margin before any probe",async t=>{
  const f=preflightFixture(t,false);
  const data=decisionBatch(f);
  benchmark(f,0.78);
  assert.equal((await f.call("prepare",data)).ready,false);
  benchmark(f);
  assert.equal((await f.call("advise",data)).should_delegate,true);
  f.mock.capacity[f.pool]=1;
  assert.equal((await f.call("start",data)).started,false);
  f.mock.capacity[f.pool]=8;
  f.ctx.model.id="other";
  assert.equal((await f.call("start",{...data,brain:"cloud/primary"})).started,false);
  f.ctx.model.id="primary";
  assert.equal(f.jobs.length,0);
  const ready=await f.call("prepare",data);
  assert.equal(ready.ready,true);
  assert.equal(f.probes.length,1);
  benchmark(f,0.9);
  assert.equal((await f.call("start",data)).started,false);
  assert.ok(!existsSync(f.live));
  benchmark(f);
  const result=await f.call("start",data);
  assert.equal(result.tasks.filter(t=>t.state==="running").length,2);
  assert.equal(f.jobs.length,3);
});
test("only a fresh explicit trial can bypass the value test, never task validation",async t=>{
  const f=preflightFixture(t,false);
  const data=decisionBatch(f);
  const input=text=>f.hooks.input({source:"rpc",text},f.ctx);
  input("/skill:cuttle-swarm force-delegate trial");
  input("check this other thing");
  assert.equal((await f.call("start",data)).started,false);
  input("force-delegate trial");
  await assert.rejects(f.call("start",{...data,tasks:[]}),/empty swarm/);
  assert.equal(f.jobs.length,0);
  assert.equal((await f.call("start",data)).tasks.length,2);
});

test("forced advice previews a trial without probing, and expires on settle",async t=>{
  const f=preflightFixture(t,true);
  const plan=decisionBatch(f);
  const advice=await f.call("advise",plan);
  assert.equal(advice.forced,true);
  assert.equal(advice.should_delegate,true);
  assert.equal(advice.started,false);
  assert.equal(advice.ready,false);
  assert.equal(advice.estimated_savings_fraction,null);
  assert.equal(f.probes.length,0);
  assert.ok(!existsSync(f.live));
  f.hooks.agent_settled({},f.ctx);
  assert.equal((await f.call("start",plan)).started,false);
  assert.equal(f.jobs.length,0);
});
test("actual writes require a write probe, even when a forced caller claims read access",async t=>{
  const f=preflightFixture(t,true);
  const plan=decisionBatch(f);
  plan.tasks=[{id:"writer",cwd:".",task:"update the example"}];
  f.mock.probe=(_args,event)=>{
    if(_args.agent==="cuttle-edit") event.success=false;
  };
  await assert.rejects(f.call("start",plan),/Write probe failed/);
  assert.deepEqual(f.probes.map(p=>p.agent),["cuttle-extract","cuttle-edit"]);
  assert.equal(f.jobs.length,2);
  assert.ok(!existsSync(f.live));
});

test("an unmeasured new request skips skill expansion without changing the assignment",async t=>{
  const f=preflightFixture(t,false);
  const dir=join(f.ctx.cwd,"skills","cuttle-swarm");
  const assignment="Use Speed if appropriate.\nKeep  two spaces and x = 2.";
  const ask=(text="/skill:cuttle-swarm "+assignment,source="interactive")=>
    f.hooks.input({source,text},f.ctx);
  assert.equal(ask(),undefined);
  f.mock.commands=[{name:"skill:cuttle-swarm",source:"skill",sourceInfo:{scope:"user",path:join(dir,"SKILL.md")}}];
  mkdirSync(dir,{recursive:true});
  assert.equal(ask(),undefined);
  writeFileSync(join(dir,".cuttle-installed"),"managed");
  for(const source of ["interactive","rpc"]){
    const result=ask(undefined,source);
    assert.equal(result.action,"transform");
    assert.ok(result.text.endsWith(assignment));
    assert.doesNotMatch(result.text,/^\/skill:|force-delegate/);
    assert.match(result.text,/directly/i);
  }
  for(const other of ["/skill:cuttle-swarm force-delegate trial","/skill:cuttle-swarm","/skill:cuttle-swarm-extra hi","hello"])
    assert.equal(ask(other),undefined);
  assert.equal(ask(undefined,"extension"),undefined);
  f.mock.commands[0].sourceInfo.scope="project";
  assert.equal(ask(),undefined);
  f.mock.commands[0].sourceInfo.scope="user";
  benchmark(f);
  assert.equal(ask(),undefined);
  rmSync(join(f.ctx.cwd,".cuttle/swarm-baselines.json"));
  mkdirSync(join(f.ctx.cwd,".cuttle/swarm"));
  writeFileSync(join(f.ctx.cwd,".cuttle/swarm/example.json"),"{}");
  assert.equal(ask(),undefined);
  assert.equal(f.jobs.length,0);
  assert.equal(f.calls.length,0);
});

test("shared briefs and grouped evidence retain per-task review and integration",async t=>{
  const f=fixture(t);
  for(const id of ["one","two"]) {
    mkdirSync(join(f.ctx.cwd,id));
    writeFileSync(join(f.ctx.cwd,id,"item"),"old");
  }
  await f.call("start",{profile:"speed",pool:"pool/local-worker-speed",slots:2,
    defaults:{kind:"edit",target:"item",task:"Apply the requested edit once"},
    tasks:[{id:"one",cwd:"one"},{id:"two",cwd:"two"}]});
  assert.deepEqual(f.jobs.map(j=>j.task),Array(2).fill('Only writable file: "item". Apply the requested edit once'));
  for(const [n,id] of ["one","two"].entries()) {
    writeFileSync(join(f.ctx.cwd,id,"item"),"updated");
    f.done(String(n+1),true,"done","completed");
  }
  const all=JSON.parse((await f.execute("inspect")).content[0].text);
  assert.equal(all.tasks.length,2);
  assert.equal(all.tasks[0].target,"item");
  assert.equal(all.tasks[0].worker_output,"completed");
  assert.doesNotMatch(JSON.stringify(all),/Apply the requested edit once|baseline|handoff|attempt_id/);
  const detail=JSON.parse((await f.execute("inspect",{id:"one"})).content[0].text);
  assert.equal(detail.tasks[0].task,"Apply the requested edit once");
  const proof=["one","two"].map(id=>({id,evidence:id+" independently checked"}));
  await assert.rejects(f.call("verify",{results:[proof[0],proof[0]]}));
  await assert.rejects(f.call("verify",{run:"different",results:proof}));
  await assert.rejects(f.call("verify",{run:"example",id:"one",results:proof}));
  assert.equal((await f.call("status")).metrics.verified,0);
  const receipt=await f.execute("verify",{run:"example",results:proof});
  const q=receipt.details;
  assert.equal(q.metrics.verified,2);
  assert.equal(q.integrated,false);
  assert.match(JSON.parse(receipt.content[0].text).next,/accept/);
  assert.equal((await f.call("accept",{evidence:"combined tests passed"})).integrated,true);
  assert.equal(await f.hooks.agent_before_settle({entries:[]},f.ctx),undefined);
});

test("the last manual verification prompts once for missing integration, never auto-accepts",async t=>{
  const f=fixture(t);
  f.ctx.isIdle=()=>false;
  await f.start();
  for (const [index,id] of ["a","b","c"].entries()) {
    f.done(String(index+1),true,"done","unverified");
    await f.call("verify",{id,evidence:"independent check"});
  }
  const reminder=await f.hooks.agent_before_settle({entries:[]},f.ctx);
  assert.equal(reminder?.entries[0].customType,"cuttle-ready");
  assert.match(reminder.entries[0].content,/accept/);
  assert.equal(await f.hooks.agent_before_settle({entries:[]},f.ctx),undefined);
  await f.hooks.agent_settled({aborted:false},f.ctx);
  assert.deepEqual(f.mock.messages,[]);
  assert.equal((await f.call("status")).integrated,false);
});

for (const stop of ["pause","aborted","error"]) {
  test("integration reminder respects "+stop+" after a grouped review",async t=>{
    const f=fixture(t);
    f.ctx.isIdle=()=>false;
    await f.start();
    for (const id of ["1","2","3"]) {
      f.done(id,true,"done","unverified");
      await f.call("status");
    }
    const results=["a","b","c"].map(id=>({id,evidence:"checked "+id}));
    assert.equal((await f.call("verify",{results})).complete,true);
    if (stop==="pause") await f.call("pause");
    const outcome=stop==="pause"?"completed":stop;
    assert.equal(await f.hooks.agent_before_settle({outcome,entries:[]},f.ctx),undefined);
    await f.hooks.agent_settled({outcome},f.ctx);
    assert.deepEqual(f.mock.messages,[]);
    assert.equal((await f.call("status")).integrated,false);
  });
}
