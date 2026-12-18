// The existing pi-subagents runtime owns execution. Only the coordinator owns the queue.
import { execFileSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { existsSync, readFileSync, lstatSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { basename, join } from "node:path";

type Session = { id: string, cwd: string };
type Task = { target?: string, id: string, state: string, task: string, cwd: string, worker?: string, read_only?: boolean, pool?: string, kind?: string, check?: unknown, escalate_to?: string };
const actions = ["start","status","inspect","pause","resume","verify","retry","block"];
const session = (ctx: any): Session => ({id:ctx.sessionManager.getSessionId(), cwd:ctx.cwd});

function command(s: Session, action: string, data?: unknown) {
  return JSON.parse(execFileSync("cuttle", ["swarm",action,"--run",s.id], {
    cwd:s.cwd, input:JSON.stringify(data ?? {}), encoding:"utf8", timeout:10000,
    maxBuffer:8*1024*1024, stdio:["pipe","pipe","pipe"]
  }));
}

const count = (n:any): number | undefined => Number.isSafeInteger(n) && n>=0 ? n : undefined;
const identifier = (v:any): string | undefined =>
  typeof v==="string" && /^[A-Za-z0-9_./:@+-]{1,256}$/.test(v) ? v : undefined;

// Native progress text, tool arguments and labels can include prompts or credentials.
// Only use structured counters, known tools and states from the single child step.
function workerActivity(run:any, history:string[]) {
  const step=Array.isArray(run.children) ? run.children.find((c:any)=>c?.kind==="step") : undefined;
  const a=step?.activity ?? run.activity ?? {};
  const tool=a.currentTool;
  const tools=count(a.toolCount);
  const turns=count(a.turnCount);
  const state=a.state==="needs_attention" ? "Needs attention" :
    tool ? (["read","write","bash","edit","grep","find","ls"].includes(tool) ? tool : "Using tool") :
    run.state==="queued" ? "Queued" : "Running";
  const activity=[state,turns===undefined ? "" : "turn "+turns,tools===undefined ? "" : "tools "+tools]
    .filter(Boolean).join(" · ");
  return {
    // Steering previews and targets may contain private instructions.
    steer_requested_ms:count(run.steering?.lastRequestedAt) ?? count(step?.steering?.lastRequestedAt),
    steer_delivered_ms:count(run.steering?.lastDeliveredAt) ?? count(step?.steering?.lastDeliveredAt),
    activity, model:identifier(step?.model ?? run.model),
    started_ms:count(run.startedAt ?? step?.startedAt),
    updated_ms:Math.max(count(a.lastActivityAt) ?? 0,count(step?.progressUpdatedAt) ?? 0,
      count(run.progressUpdatedAt) ?? 0,count(step?.updatedAt) ?? 0) || count(run.updatedAt),
    history:history.at(-1)===activity ? history : [...history,activity].slice(-6)
  };
}

function writeLive(id:string, report?:object, suffix:"live"|"replacements"="live") {
  if (!/^[A-Za-z0-9_-]{1,128}$/.test(id)) return;
  const base=join(homedir(),".cuttle"), dir=join(base,"swarm");
  const path=join(dir,id+"."+suffix+".json");
  // The CLI owns directory creation. Never follow a link, even on shutdown.
  if (!lstatSync(base).isDirectory() || !lstatSync(dir).isDirectory()) return;
  const old=lstatSync(path,{throwIfNoEntry:false});
  if (old && !old.isFile()) return;
  if (!report) {
    if (old) unlinkSync(path);
    return;
  }
  const temp=path+"."+randomUUID();
  try {
    writeFileSync(temp,JSON.stringify(report),{mode:0o600,flag:"wx"});
    renameSync(temp,path);
  } catch (error) {
    try { unlinkSync(temp); } catch {}
    throw error;
  }
}

function capacity(s: Session): Record<string,number> {
  return JSON.parse(execFileSync("cuttle",["mode","capacity"],{
    cwd:s.cwd,encoding:"utf8",timeout:5000,stdio:["ignore","pipe","pipe"]
  }));
}

function workerStop(file:unknown) {
  if (typeof file!=="string") return;
  try {
    const path=file+".cuttle-stop";
    const info=lstatSync(path);
    if (!info.isFile() || info.size>32) return;
    const reason=readFileSync(path,"utf8");
    if (reason==="tool_loop" || reason==="context_limit") return reason;
  } catch { /* Most completions have no guard record. */ }
}

export default function install(pi: any, readCapacity: typeof capacity = capacity) {
  if (Number(process.env.PI_SUBAGENT_DEPTH) > 0) return;
  let active: Session | undefined;
  let reminded = "";
  let monitor: ReturnType<typeof setInterval> | undefined;
  let heartbeat: ReturnType<typeof setInterval> | undefined;
  let coordinator:any;
  let brain:string | undefined;
  let running=new Set<string>();
  const assigned=new Map<string,string>();
  let workers=new Map<string,ReturnType<typeof workerActivity>>();
  let refreshing=false, lastPoll=0;

  function select(ctx:any,model=ctx.model) {
    coordinator=ctx;
    brain=identifier(model?.provider) && identifier(model?.id) ? model.provider+"/"+model.id : undefined;
  }
  function publish() {
    if (!active) return;
    let usage;
    try { usage=coordinator?.getContextUsage?.(); } catch {}
    try {
      writeLive(active.id,brain ? {
        run:active.id, brain, updated_ms:Date.now(), workers:Object.fromEntries(workers),
        context_used:count(usage?.tokens), context_limit:count(usage?.contextWindow)
      } : undefined);
    } catch {} // Reporting must never affect dispatch or recovery.
  }
  // A revived job has its own ID. Keep its activity separate from the
  // coordinator heartbeat so stale or missing snapshots cannot renew it.
  const replacements=new Map<string,string>();
  function reportReplacements(snapshot:any) {
    if (!active || !replacements.size) return;
    const entries=[];
    for (const run of snapshot?.runs ?? []) {
      const replaces=replacements.get(run.id);
      if (replaces && run.state==="running") {
        entries.push([run.id,{...workerActivity(run,[]),replaces}]);
      }
    }
    try {
      writeLive(active.id,entries.length ? {
        run:active.id,updated_ms:Date.now(),workers:Object.fromEntries(entries)
      } : undefined,"replacements");
    } catch { /* A projection must never change dispatch. */ }
  }
  function observe(snapshot:any) {
    reportReplacements(snapshot);
    // A missing run loses its live activity only. The queue still owns the slot.
    const next=new Map<string,ReturnType<typeof workerActivity>>();
    for (const run of Array.isArray(snapshot?.runs) ? snapshot.runs : []) {
      if (!running.has(run?.id) || !["running","queued"].includes(run.state)) continue;
      next.set(run.id,workerActivity(run,workers.get(run.id)?.history ?? []));
    }
    workers=next;
  }
  function remember(q:any) {
    for (const t of q.tasks) if (t.worker) assigned.set(t.worker,t.id);
  }
  function track(q:any,snapshot?:any) {
    remember(q);
    running=new Set(q.tasks.filter((t:Task)=>t.state==="running").map((t:Task)=>t.worker));
    for (const id of workers.keys()) if (!running.has(id)) workers.delete(id);
    if (snapshot) observe(snapshot);
    if (q.complete) clearInterval(heartbeat);
    publish();
  }
  function queue(s:Session, action:string, data?:unknown) {
    const q=command(s,action,data);
    if (active?.id===s.id && !["start","resume","status","inspect"].includes(action)) track(q);
    return q;
  }
  async function refresh() {
    const s=active;
    if (!s || (!running.size && !replacements.size) || refreshing || Date.now()-lastPoll<1000) return;
    refreshing=true;
    lastPoll=Date.now();
    try {
      const snapshot=(await rpc("status",{})).asyncSnapshot;
      if (active!==s) return;
      observe(snapshot);
      publish();
    } catch {
      if (active===s) {
        workers.clear();
        publish();
      }
    }
    finally { refreshing=false; }
  }
  pi.events.on("subagent:jobs-changed",()=>void refresh());
  pi.on("model_select",(event:any,ctx:any)=>{
    if (active && session(ctx).id===active.id) {
      select(ctx,event.model);
      publish();
    }
  });
  let ownershipWarning=false;
  function wake(s:Session,customType:string,content:string) {
    if (active===s) pi.sendMessage({customType,content,display:true},{triggerTurn:true,deliverAs:"followUp"});
  }
  function uncertain(s:Session) {
    if (s!==active || ownershipWarning) return;
    ownershipWarning=true;
    wake(s,"cuttle-ownership","Worker status unavailable. Check native jobs and the queue before acting. Ownership is retained. Do not launch replacements.");
  }
  function pauseWithWarning(s:Session,reason:string) {
    const q=queue(s,"pause");
    wake(s,"cuttle-paused",reason+" Inspect the queue and report the blocker. Keep dispatch paused until resolved.");
    return q;
  }
  const reportedFailures=new Set<string>();
  function reportFailures(s:Session,q:any) {
    if (active!==s || q.paused) return false;
    const failed=q.tasks.filter((t:Task)=>t.state==="failed");
    const key=(t:Task)=>JSON.stringify([s.id,t.id,t.worker]);
    const fresh=failed.filter((t:Task)=>!reportedFailures.has(key(t)));
    if (fresh.length) {
      const ids=fresh.map((t:any)=>t.id+(t.attempts>=2?" (retry exhausted)":"")).join(", ");
      pi.sendMessage({customType:"cuttle-failed",content:"Failed tasks: "+ids+". Act now in cuttle_swarm. Inspect evidence and any partial work. Verify completed work, retry eligible failures once through the queue or block with a reason. Resolve exhausted tasks yourself or report the blocker. Leave productive workers running.",display:true},{triggerTurn:true,deliverAs:"followUp"});
      for (const t of fresh) reportedFailures.add(key(t));
    }
    return failed.length>0;
  }
  const progress = new Map<string, {mark:string, quiet:number}>();
  let pending = Promise.resolve();
  function serialize<T>(fn: () => Promise<T>) {
    const result = pending.then(fn);
    pending = result.then(()=>{},()=>{});
    return result;
  }
  function rpc(method: string, params: object): Promise<any> {
    const requestId = randomUUID();
    return new Promise((resolve,reject)=>{
      const timer = setTimeout(()=>{
        off();
        reject(new Error("No native runtime acknowledgement. Reconcile before retry."));
      },15000);
      const off = pi.events.on("subagents:rpc:v1:reply:"+requestId,(reply:any)=>{
        clearTimeout(timer);
        off();
        if (reply.success) resolve(reply.data);
        else reject(new Error(reply.error?.message || "Native worker runtime failed"));
      });
      pi.events.emit("subagents:rpc:v1:request",{version:1,requestId,method,params});
    });
  }

  function watch(s: Session) {
    clearInterval(monitor);
    progress.clear();
    monitor = setInterval(()=>{
      void serialize(async()=>{
        if (active!==s) return;
        const before = queue(s,"status");
        if (before.paused || before.complete || !before.tasks.some((t:Task)=>t.state==="running")) {
          clearInterval(monitor);
          monitor=undefined;
          return;
        }
        await reconcile(s,true);
        if (active!==s) return;
        const after = queue(s,"status");
        const failures=reportFailures(s,after);
        if (after.paused || before.revision===after.revision) return;
        await refill(s);
        if (!failures && active===s && !queue(s,"status").paused) {
          pi.sendMessage({customType:"cuttle-reconcile",content:"Recovered a missed worker result. Inspect the queue and verify its output.",display:true},{triggerTurn:true,deliverAs:"followUp"});
        }
      }).catch(()=>uncertain(s));
    },120000);
    monitor.unref?.();
  }

  // A blind retry can duplicate writes. Only a terminal, first-attempt,
  // unchecked read-only failure can be recovered here. Checked tasks already
  // have their own retry policy in the queue.
  function recoverAudit(s:Session,worker:string) {
    const q=queue(s,"inspect");
    if (q.paused || q.pool!=="pool/local-worker-swarm") return;
    const t=q.tasks.find((x:Task)=>x.worker===worker && x.state==="failed");
    if (!t?.read_only || (t.check && !t.guard_stops) || t.attempts!==1) return;
    queue(s,"retry",{id:t.id,evidence:"Read-only worker failed. One fresh attempt with narrower reads.",
      task:t.task+"\nRecovery: narrow searches to the requested evidence. Read short ranges. If a lookup repeats, change the query or stop. Return supported findings or a precise blocker within eight tool calls."});
  }

  function liveRun(run:any) {
    return ["running","queued","starting","pending","resuming"].includes(run.state);
  }

  async function reconcile(s: Session, observe=false) {
    const current = queue(s,"status");
    if (!current.tasks.some((t:Task)=>t.state==="running") && !replacements.size) return;
    const snapshot = (await rpc("status",{})).asyncSnapshot;
    if (!Array.isArray(snapshot?.runs)) {
      uncertain(s);
      return;
    }
    const missing=current.tasks.some((t:Task)=>t.state==="running" &&
      !snapshot.runs.some((run:any)=>run.id===t.worker));
    if (missing && observe) uncertain(s);
    else if (!missing) ownershipWarning=false;
    const hasFailure=current.tasks.some((t:Task)=>t.state==="failed") ||
      (snapshot?.runs ?? []).some((r:any)=>["failed","partial"].includes(r.state) &&
        current.tasks.some((t:Task)=>t.state==="running" && t.worker===r.id));
    for (const run of snapshot?.runs ?? []) {
      if (!current.tasks.some((t:Task)=>t.state==="running" && t.worker===run.id)) continue;
      if (observe && run.state==="running") {
        // A quiet snapshot prompts inspection only. Never cancel based on age.
        const activity=workerActivity(run,[]);
        const mark=JSON.stringify([run.progressUpdatedAt,run.progressText,activity.updated_ms,activity.activity]);
        const old=progress.get(run.id);
        const quiet=old?.mark===mark ? old.quiet+1 : 0;
        progress.set(run.id,{mark,quiet});
        if (!hasFailure && (quiet===2 || (run.activity?.state==="needs_attention" && quiet===0)) && active===s && !queue(s,"status").paused) {
          pi.sendMessage({customType:"cuttle-quiet",content:"No new progress reported for worker "+run.id+". Silence alone cannot establish a stall. Check prefill, generation, tools and worktree progress. Never interrupt or resume a managed worker based on silence.",display:true},{triggerTurn:true,deliverAs:"followUp"});
        }
      }
      const stopped=["stopped","rejected","cancelled","canceled","aborted"].includes(run.state);
      if (stopped || ["failed","partial","complete"].includes(run.state)) {
        if (snapshot.runs.some((r:any)=>r.id===run.id && liveRun(r))) {
          uncertain(s);
          continue;
        }
        queue(s,"ended",{worker:run.id,success:run.state==="complete",reconciled:true});
        if (stopped) queue(s,"pause");
        else if (run.state==="failed" && observe) recoverAudit(s,run.id);
      }
    }
    // Missing or truncated snapshots are not evidence that a writer stopped.
    return snapshot;
  }

  async function refill(s: Session) {
    let limits: Record<string,number> | undefined;
    while (active===s) {
      const q = queue(s,"inspect");
      const next: Task | undefined = q.tasks.find((t:Task)=>t.id===q.ready[0]);
      if (!next) {
        if (!monitor && q.tasks.some((t:Task)=>t.state==="running")) watch(s);
        break;
      }
      const pool=next.pool ?? q.pool;
      if (q.pool==="pool/local-worker-swarm" || pool!==q.pool || next.escalate_to) {
        // Re-read on each refill. Use the per-pool hardware ceiling, never
        // interpret a queued client or a worker between tools as a free slot.
        try {
          limits ??= readCapacity(s);
          for (const id of [q.pool,pool,next.escalate_to].filter(Boolean)) {
            if (!Number.isSafeInteger(limits[id]) || limits[id]<1) throw new Error("No live capacity for "+id);
          }
        } catch (error) {
          return {...pauseWithWarning(s,"Worker capacity is unavailable."),warning:String(error)};
        }
        const live=q.tasks.filter((t:Task)=>t.state==="running" || t.state==="launching");
        if (live.length>=limits[q.pool] || live.filter((t:Task)=>t.pool===pool).length>=limits[pool]) break;
      }
      queue(s,"claim",{id:next.id});
      try {
        const result = await rpc("spawn",{
          agent:next.kind ? "cuttle-"+next.kind : next.read_only ? "reviewer" : "worker",
          async:true, context:"fresh",
          ...(next.check || pool==="pool/local-worker-swarm"
            ? {acceptance:{level:"none",reason:"Cuttle requires a separate independent check or coordinator review."}}
            : {}),
          model:"gateway/"+pool, cwd:next.cwd,
          task:pool==="pool/local-worker-swarm" && next.target
            ? "Only writable file: "+JSON.stringify(next.target)+". "+next.task : next.task
        });
        const worker = result.details?.runId || result.details?.asyncId;
        if (!worker) throw new Error("No worker ID. Check native jobs before recovery.");
        queue(s,"started",{id:next.id,worker});
      } catch (error) {
        // A lost acknowledgement can hide a running writer. Never release its claim.
        return {...pauseWithWarning(s,"Launch acknowledgement lost. Confirm native ownership before any retry."),warning:String(error)};
      }
    }
    return queue(s,"status");
  }

  const managed=(v:any)=>[v?.agent,v?.action].some(x=>typeof x==="string" && x.startsWith("cuttle-"))
      || v?.model==="gateway/pool/local-worker-swarm";

  // Reconstruct older native resumes from structured calls and receipts.
  // Never infer ownership from a task title, worker output or command text.
  function lineage(q:any,ctx:any) {
    const owners=new Map<string,string>(active?.id===q.run ? assigned : []);
    for (const t of q.tasks) if (t.worker) owners.set(t.worker,t.id);
    const calls=new Map<string,string>();
    const direct=new Set<string>();
    const revived=new Map<string,string>();
    const dirs=new Map<string,string>();
    for (const entry of ctx.sessionManager.getBranch?.() ?? []) {
      const m=entry.message;
      if (m?.role==="assistant" && Array.isArray(m.content)) {
        for (const c of m.content) {
          if (c.type!=="toolCall" || c.name!=="subagent") continue;
          if (c.arguments?.action!=="resume") {
            if (managed(c.arguments)) direct.add(c.id);
            continue;
          }
          const origin=c.arguments.id ?? c.arguments.asyncId;
          if (typeof origin==="string") calls.set(c.id,origin);
        }
      } else if (m?.role==="toolResult" && m.toolName==="subagent" && !m.isError) {
        const parent=calls.get(m.toolCallId);
        const id=m.details?.runId ?? m.details?.asyncId;
        if (typeof id!=="string" || !id || id===parent) continue;
        if (!parent) {
          if (direct.has(m.toolCallId) && !owners.has(id)) owners.set(id,"");
          continue;
        }
        const task=owners.get(parent);
        if (task!==undefined) {
          owners.set(id,task);
          revived.set(id,task);
          if (typeof m.details?.asyncDir==="string") dirs.set(id,m.details.asyncDir);
          revived.delete(parent);
        }
      }
    }
    return {owners,revived,dirs};
  }

  // A reload may evict stopped descendants from the in-memory snapshot.
  // Only accept a terminal receipt bound to this worker and this exact session.
  function closedReceipt(ctx:any,id:string,dir?:string) {
    const file=ctx.sessionManager.getSessionFile?.();
    if (!file || !dir || basename(dir)!==id) return false;
    try {
      const path=join(dir,"status.json");
      const stat=lstatSync(path);
      if (!stat.isFile() || stat.size>4*1024*1024) return false;
      const record=JSON.parse(readFileSync(path,"utf8"));
      const terminal=record.processTerminal;
      return record.runId===id && record.sessionId===file && record.endedAt>0 &&
        ["paused","failed","stopped","complete","rejected","partial"].includes(record.state) &&
        terminal?.state==="observed" && terminal.runId===id &&
        terminal.instances?.some((i:any)=>i.kind==="runner" && i.closeObservedAt>0 &&
          i.processInstanceId===terminal.runnerProcessInstanceId);
    } catch { return false; }
  }

  async function checkOwnership(q:any,ctx:any,taskId?:string) {
    const {revived,dirs}=lineage(q,ctx);
    const ids=[...revived].filter(([,task])=>taskId ? task===taskId :
      q.tasks.some((t:Task)=>t.id===task && t.state!=="verified"));
    if (!ids.length) return;
    const snapshot=(await rpc("status",{})).asyncSnapshot;
    for (const [id] of ids) {
      const matches=snapshot?.runs?.filter((r:any)=>r.id===id);
      if (matches?.length===1 &&
          ["failed","partial","stopped","rejected","complete","paused"].includes(matches[0].state)) continue;
      if (matches?.length===0 && closedReceipt(ctx,id,dirs.get(id))) continue;
      throw new Error("Resolve native replacement ownership before changing profiles or retrying.");
    }
  }

  // A queue pause stops dispatch. It never hands control to model-issued
  // native lifecycle calls. Operator controls remain available outside tools.
  pi.on("tool_call",async(event:any,ctx:any)=>{
    if (event.toolName!=="subagent") return;
    const input=event.input ?? {};
    const lifecycle=["interrupt","resume","retry","stop","cancel"].includes(input.action);
    const spawning=managed(input) || [input.tasks,input.chain].some(list=>Array.isArray(list) && list.some(managed));
    if (!lifecycle && !spawning) return;
    await pending;
    const s=session(ctx);
    if (active?.id!==s.id && !existsSync(join(homedir(),".cuttle","swarm",s.id+".json"))) return;
    const q=queue(s,"status");
    if (!spawning && !lineage(q,ctx).owners.has(input.id ?? input.asyncId)) return;
    if (spawning && q.complete && !lifecycle) return;
    return {block:true,reason:"Cuttle owns this swarm even while paused. Inspect cuttle_swarm and use queue actions only. Leave running workers alone. Do not pause or bypass the queue to replace a worker."};
  });

  pi.registerTool({
    name:"cuttle_swarm", label:"Cuttle swarm",
    description:"Manage an explicitly requested Cuttle swarm in this session. Start dispatches approved tasks individually. Give each task a short title and one-sentence objective for the live view. Keep secrets out of both. Swarm edits and tests require one target file. Mark rescued:true when the Brain supplies the solution. Status is read-only. Inspect before resume. When the user explicitly requests Speed or Intelligence on resume, pass the resolved pool in data.pool. Without it resume retains the saved profile. Review each result, verify with test evidence or retry a terminal task once. Pause stops new dispatch. Always use the queue for recovery, including while paused. Never interrupt a quiet worker based on elapsed time.",
    parameters:{type:"object",required:["action"],additionalProperties:false,properties:{
      action:{type:"string",enum:actions},
      data:{type:"object",description:"start: {pool,slots,tasks:[{id,title?:string,objective?:string,cwd,task,target?:relativeFile,after?:string[],read_only?:boolean,kind?:extract|audit|edit|test|implement|review,check?:{equals:string}|{file:string,sha256:string},escalate_to?:string}]}, dependencies first. resume: {pool?} to change the profile of an idle run. verify/retry/block: {id,evidence,rescued?:boolean,task?:updated retry brief}."}
    }},
    async execute(_id:string,params:any,signal:any,_update:any,ctx:any) {
      const s = session(ctx);
      return serialize(async()=>{
        const {action,data}=params;
        if (!actions.includes(action) || signal?.aborted) throw new Error("Invalid or cancelled queue action");
        if (action==="retry") await checkOwnership(queue(s,"status"),ctx,data?.id);
        if (action==="resume") {
          const saved=queue(s,"status");
          if (data?.pool!==undefined && data.pool!==saved.pool) {
            const slots=readCapacity(s)[data.pool];
            if (!Number.isSafeInteger(slots) || slots<1) throw new Error("No live capacity for "+data.pool);
            if (saved.tasks.some((t:Task)=>["running","launching"].includes(t.state)))
              throw new Error("Cannot change profiles with active workers. Inspect their status first.");
            await checkOwnership(saved,ctx);
            queue(s,"reprofile",{pool:data.pool,slots});
          }
          const {revived}=lineage(saved,ctx);
          replacements.clear();
          for (const [id,task] of revived) {
            const original=saved.tasks.find((t:Task)=>t.id===task && t.state==="failed")?.worker;
            if (original) replacements.set(id,original);
          }
        }
        const snapshot=action==="resume" ? await reconcile(s) : undefined;
        let result = queue(s,action,data);
        if (action==="start" || action==="resume") {
          if (active?.id!==s.id) assigned.clear();
          active=s;
          select(ctx);
          clearInterval(heartbeat);
          heartbeat=setInterval(()=>{publish();void refresh()},2500);
          heartbeat.unref?.();
          track(result,snapshot);
          watch(s);
        }
        if (active?.id===s.id && !["pause","status","inspect"].includes(action)) {
          result = await refill(active);
        }
        return {content:[{type:"text",text:JSON.stringify(result)}],details:result};
      });
    }
  });

  pi.events.on("subagent:async-complete",(event:any)=>{
    const s=active;
    if (!s || !event.id) return;
    void serialize(async()=>{
      if (s!==active) return;
      const q=queue(s,"status");
      if (!q.tasks.some((t:Task)=>t.state==="running" && t.worker===event.id)) return;
      const guard=workerStop(event.results?.[0]?.sessionPath);
      const stopped=!guard && (event.cancelled===true || event.aborted===true ||
        ["rejected","stopped","cancelled","canceled","aborted"].includes(event.state) ||
        (!event.success && /stopped by user|cancel[le]*d|aborted|rejected/i.test(event.summary || "")));
      const unavailable=!event.success && /gateway unavailable|no healthy (backend|worker)|unauthorized|connection refused|ECONNREFUSED/i.test(event.summary || "");
      const recover=q.pool==="pool/local-worker-swarm" && !q.paused &&
        event.success===false && !stopped && !guard && !unavailable;
      let confirmed=false;
      if (recover) {
        const snapshot=(await rpc("status",{})).asyncSnapshot;
        if (active!==s) return;
        if (!Array.isArray(snapshot?.runs)) return uncertain(s);
        ownershipWarning=false;
        if (snapshot.runs.some((r:any)=>r.id===event.id && liveRun(r))) return;
        confirmed=true;
      }
      const output=event.results?.length===1 ? event.results[0]?.output : undefined;
      queue(s,"ended",{worker:event.id,guard,success:!guard && !stopped && event.success===true,runtime_failure:unavailable || stopped,
        output:typeof output==="string" && output.length<=65536 ? output : undefined});
      if (unavailable || stopped) {
        if (unavailable && !q.paused) pauseWithWarning(s,"Worker gateway unavailable.");
        else queue(s,"pause");
      } else {
        if (confirmed || (guard && !q.paused)) recoverAudit(s,event.id);
        await refill(s);
      }
      const after=queue(s,"status");
      if (after.paused || reportFailures(s,after)) return;
      // Wake once for a batch, including when the last active job ends.
      const reviews=after.tasks.filter((t:Task)=>t.state==="review");
      if (reviews.length && after.tasks.some((t:Task)=>t.worker===event.id && t.state==="review")
          && (reviews.length===1 || !after.tasks.some((t:Task)=>t.state==="running"))) {
        wake(s,"cuttle-review","Worker output awaits review. Inspect the queue, check evidence and verify or resolve each result.");
      }
    }).catch(()=>uncertain(s));
  });
  pi.on("agent_before_settle",async(event:any,ctx:any)=>{
    const s=active;
    if (!s || event.aborted || event.continue || session(ctx).id!==s.id) return;
    await pending;
    if (active!==s) return;
    const q=queue(s,"status");
    const key=s.id+"/"+q.revision;
    if (q.paused || q.complete || key===reminded) return;
    const reviews=q.tasks.filter((t:Task)=>["failed","review"].includes(t.state));
    if (!reviews.length && !q.ready.length) return;
    reminded=key;
    return {entries:[...event.entries,{type:"custom_message",customType:"cuttle-review",display:false,
      content:"The Cuttle queue still has actionable work. Inspect cuttle_swarm, report failed slices, check diffs and tests, verify or retry eligible terminal work once. Block exhausted work. Respect stops and runtime failures. Never claim completion while incomplete."}],continue:true};
  });
  pi.on("agent_settled",(event:any)=>{
    if (active && event.aborted && !queue(active,"status").complete) queue(active,"pause");
  });
  pi.on("session_shutdown",()=>{
    clearInterval(monitor);
    clearInterval(heartbeat);
    if (active) try { writeLive(active.id); } catch {}
    coordinator=undefined;
    workers.clear();
    running.clear();
    lastPoll=0;
    monitor=undefined;
    reportReplacements(undefined);
    replacements.clear();
    assigned.clear();
    reportedFailures.clear();
    ownershipWarning=false;
    active=undefined;
    reminded="";
  });
}
