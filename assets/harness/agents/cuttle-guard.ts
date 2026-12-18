import { writeFileSync } from "node:fs";

// Run only in native children using the bounded pool. A stall in one job must
// not masquerade as a user cancellation of the whole queue.
export default function guardWorker(pi:any) {
  let consecutive=0;
  pi.on("turn_end",(event:any,ctx:any)=>{
    if (ctx.model?.provider!=="gateway" || ctx.model.id!=="pool/local-worker-swarm") return;
    const results=event.toolResults ?? [];
    if (!results.length) return;
    for (const result of results) consecutive=result.isError ? consecutive+1 : 0;
    const usage=ctx.getContextUsage?.();
    const tight=usage?.tokens!=null && usage.contextWindow>0 &&
      usage.tokens >= usage.contextWindow - Math.min(1024,usage.contextWindow*0.12);
    const reason=consecutive>=4 ? "tool_loop" : tight ? "context_limit" : undefined;
    if (!reason) return;
    const file=ctx.sessionManager.getSessionFile?.();
    if (file) {
      try { writeFileSync(file+".cuttle-stop",reason,{mode:0o600,flag:"wx"}); }
      catch { /* Missing evidence defaults to a manual stop. */ }
    }
    ctx.abort();
  });
}
