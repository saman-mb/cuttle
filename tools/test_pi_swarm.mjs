// Run after cargo build --bin cuttle. Use a disposable HOME and the real queue.
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, rmSync, mkdirSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { EventEmitter } from "node:events";
import install from "../assets/harness/pi_swarm.ts";

process.env.PATH = resolve(process.env.CARGO_TARGET_DIR || "target", "debug") + ":" + process.env.PATH;
function fixture(t) {
  const cwd = process.env.HOME = mkdtempSync(join(tmpdir(), "swarm-"));
  t.after(() => rmSync(cwd, {recursive:true,force:true}));
  const ctx = {cwd, sessionManager:{getSessionId:()=>"example"}};
  const bus = new EventEmitter(), hooks = {}, jobs = [];
  let tool;
  const mock = {runs:[], down:false, messages:[]};
  install({sendMessage:m=>mock.messages.push(m),registerTool:def=>{tool=def},on:(k,f)=>{hooks[k]=f},
    events:{on:(k,f)=>{bus.on(k,f);return ()=>bus.off(k,f)},emit:bus.emit.bind(bus)}});
  bus.on("subagents:rpc:v1:request", ({method,params,requestId})=>{
    if (method==="spawn") jobs.push(params);
    bus.emit("subagents:rpc:v1:reply:"+requestId, mock.down ? {success:false,error:{message:"gateway unavailable"}} :
      {success:true,data:{details:{runId:String(jobs.length)},asyncSnapshot:{runs:mock.runs}}});
  });
  const call=async(action,data)=> (await tool.execute("id",{action,data},undefined,undefined,ctx)).details;
  const start=()=>call("start",{pool:"pool/local-worker-speed",slots:1,tasks:["a","b","c"].map(id=>{
    mkdirSync(join(cwd,id));return {id,cwd:join(cwd,id),task:"edit "+id};
  })});
  return {jobs,hooks,ctx,call,start,mock,done:(id,success,summary)=>bus.emit("subagent:async-complete",{id,success,summary})};
}
test("timeout refills, plan-only needs review, settle is bounded, abort stops dispatch",async t=>{
  const {jobs,hooks,ctx,call,start,done}=fixture(t);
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
test("monitor asks once about quiet jobs, never kills them, and recovers a missed completion",async t=>{
  t.mock.timers.enable({apis:["setInterval"]});
  const {jobs,start,call,mock,hooks}=fixture(t);
  await start();
  mock.runs=[{id:"1",state:"running",progressText:"testing",startedAt:1}];
  for(let n=0;n<4;n++){
    t.mock.timers.tick(120000);
    assert.equal((await call("status")).tasks[0].state,"running");
  }
  assert.equal(mock.messages.length,1);
  assert.equal(jobs.length,1);
  mock.runs[0].state="failed";
  t.mock.timers.tick(120000);
  assert.equal((await call("status")).tasks[0].state,"failed");
  assert.equal(jobs.length,2);
  hooks.session_shutdown();
});
