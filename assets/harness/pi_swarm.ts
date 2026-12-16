// The existing pi-subagents runtime owns execution. Only the coordinator owns the queue.
import { execFileSync } from "node:child_process";
import { randomUUID } from "node:crypto";

type Session = { id: string, cwd: string };
type Task = { id: string, state: string, task: string, cwd: string, worker?: string, read_only?: boolean };
const actions = ["start","status","inspect","pause","resume","verify","retry","block"];
const session = (ctx: any): Session => ({id:ctx.sessionManager.getSessionId(), cwd:ctx.cwd});

function queue(s: Session, action: string, data?: unknown) {
  return JSON.parse(execFileSync("cuttle", ["swarm",action,"--run",s.id], {
    cwd:s.cwd, input:JSON.stringify(data ?? {}), encoding:"utf8", timeout:10000,
    maxBuffer:8*1024*1024, stdio:["pipe","pipe","pipe"]
  }));
}

export default function install(pi: any) {
  if (Number(process.env.PI_SUBAGENT_DEPTH) > 0) return;
  let active: Session | undefined;
  let reminded = "";
  let monitor: ReturnType<typeof setInterval> | undefined;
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
        if (after.paused || before.revision===after.revision) return;
        await refill(s);
        if (active===s && !queue(s,"status").paused) {
          pi.sendMessage({customType:"cuttle-reconcile",content:"Recovered a missed worker result. Inspect the queue and verify its output.",display:true},{triggerTurn:true,deliverAs:"followUp"});
        }
      }).catch(error=>console.error("Cuttle status unavailable, retaining ownership",error));
    },120000);
    monitor.unref?.();
  }

  async function reconcile(s: Session, observe=false) {
    const current = queue(s,"status");
    if (!current.tasks.some((t:Task)=>t.state==="running")) return;
    const snapshot = (await rpc("status",{})).asyncSnapshot;
    for (const run of snapshot?.runs ?? []) {
      if (!current.tasks.some((t:Task)=>t.state==="running" && t.worker===run.id)) continue;
      if (observe && run.state==="running") {
        // A quiet snapshot prompts inspection only. Never cancel based on age.
        const mark=JSON.stringify([run.progressUpdatedAt,run.progressText,run.activity]);
        const old=progress.get(run.id);
        const quiet=old?.mark===mark ? old.quiet+1 : 0;
        progress.set(run.id,{mark,quiet});
        if (quiet===2 && active===s && !queue(s,"status").paused) {
          pi.sendMessage({customType:"cuttle-quiet",content:"No new progress reported for worker "+run.id+". Check native tools, generation and worktree activity before steering. Leave productive work running.",display:true},{triggerTurn:true,deliverAs:"followUp"});
        }
      }
      if (["failed","partial","complete","stopped","rejected"].includes(run.state)) {
        queue(s,"ended",{worker:run.id,success:run.state==="complete"});
      }
    }
    // Missing or truncated snapshots are not evidence that a writer stopped.
  }

  async function refill(s: Session) {
    while (active===s) {
      const q = queue(s,"inspect");
      const next: Task | undefined = q.tasks.find((t:Task)=>t.id===q.ready[0]);
      if (!next) {
        if (!monitor && q.tasks.some((t:Task)=>t.state==="running")) watch(s);
        break;
      }
      queue(s,"claim",{id:next.id});
      try {
        const result = await rpc("spawn",{
          agent:next.read_only ? "reviewer" : "worker", async:true, context:"fresh",
          model:"gateway/"+q.pool, cwd:next.cwd, task:next.task
        });
        const worker = result.details?.runId || result.details?.asyncId;
        if (!worker) throw new Error("No worker ID. Check native jobs before recovery.");
        queue(s,"started",{id:next.id,worker});
      } catch (error) {
        // A lost acknowledgement can hide a running writer. Never release its claim.
        return {...queue(s,"pause"),warning:String(error)};
      }
    }
    return queue(s,"status");
  }

  pi.registerTool({
    name:"cuttle_swarm", label:"Cuttle swarm",
    description:"Manage an explicitly requested Cuttle swarm in this session. Start dispatches approved tasks individually. Status is read-only. Inspect before resume. Review each result, verify with test evidence or retry a terminal task once. Pause stops new dispatch.",
    parameters:{type:"object",required:["action"],additionalProperties:false,properties:{
      action:{type:"string",enum:actions},
      data:{type:"object",description:"start: {pool,slots,tasks:[{id,cwd,task,after?:string[],read_only?:boolean}]}, dependencies first. verify/retry/block: {id,evidence,task?:updated retry brief}."}
    }},
    async execute(_id:string,params:any,signal:any,_update:any,ctx:any) {
      const s = session(ctx);
      return serialize(async()=>{
        const {action,data}=params;
        if (!actions.includes(action) || signal?.aborted) throw new Error("Invalid or cancelled queue action");
        if (action==="resume") await reconcile(s);
        let result = queue(s,action,data);
        if (action==="start" || action==="resume") {
          active=s;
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
      queue(s,"ended",{worker:event.id,success:event.success===true});
      if (!event.success && /gateway unavailable|no healthy (backend|worker)|unauthorized|connection refused|ECONNREFUSED/i.test(event.summary || "")) {
        queue(s,"pause");
      } else await refill(s);
    }).catch(error=>console.error("Cuttle queue reconciliation failed",error));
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
    if (active && event.aborted) queue(active,"pause");
  });
  pi.on("session_shutdown",()=>{
    clearInterval(monitor);
    monitor=undefined;
    active=undefined;
    reminded="";
  });
}
