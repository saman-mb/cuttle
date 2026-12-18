import { createHash } from "node:crypto";
import { writeFileSync } from "node:fs";

// Run only in native children using the bounded pool. A stall in one job must
// not masquerade as a user cancellation of the whole queue.
export default function guardWorker(pi:any) {
  const maxReads=64;
  let consecutive=0, reads=0;
  const recent:string[]=[];
  // Remember only fingerprints. A changing response to the same read is progress.
  function repeated(call:any,result:any) {
    if (!call || !["read","grep","find"].includes(result.toolName)) {
      recent.length=0;
      return false;
    }
    reads++;
    const args=Object.entries(call.arguments ?? {}).sort(([a],[b])=>a.localeCompare(b));
    recent.push(createHash("sha256").update(JSON.stringify([result.toolName,args,result.content])).digest("hex"));
    if (recent.length>12) recent.shift();
    for (const period of [1,2,3]) {
      const tail=recent.slice(-4*period);
      if (tail.length===4*period && tail.every((v,i)=>v===tail[i%period])) return true;
    }
    return false;
  }
  // Bound the text entering the next model turn. Never alter tool inputs,
  // errors, binary content or the underlying file.
  pi.on("tool_result",(event:any,ctx:any)=>{
    if (ctx.model?.provider!=="gateway" || ctx.model.id!=="pool/local-worker-swarm") return;
    if (event.isError || !["read","grep","find"].includes(event.toolName)) return;
    if (event.content?.length!==1 || event.content[0]?.type!=="text") return;
    const text=event.content[0].text;
    const limit=8192;
    if (typeof text!=="string") return;
    const reminder=reads>=maxReads-8
      ? "\n[Read budget nearly spent. Report the evidence already collected or a specific blocker now.]" : "";
    if (text.length<=limit) {
      if (reminder) return {content:[{type:"text",text:text+reminder}]};
      return;
    }
    const end=text.lastIndexOf("\n",limit-1)+1;
    const snippet=text.slice(0,end || limit);
    let hint="Results truncated. Narrow the search by path or pattern.";
    if (event.toolName==="read") {
      const offset=(Number(event.input?.offset)||1)+snippet.split("\n").length-1;
      hint=end ? "Partial read. Search for the target first. If needed continue with offset="+offset+" and a small limit."
        : "Partial long line. Narrow the search. Do not use this fragment as a complete line.";
    }
    return {content:[{type:"text",text:snippet+"\n["+hint+"]"+reminder}]};
  });
  pi.on("turn_end",(event:any,ctx:any)=>{
    if (ctx.model?.provider!=="gateway" || ctx.model.id!=="pool/local-worker-swarm") return;
    const results=event.toolResults ?? [];
    if (!results.length) return;
    const calls=(event.message?.content ?? []).filter((c:any)=>c.type==="toolCall");
    let loop=false;
    for (const result of results) {
      consecutive=result.isError ? consecutive+1 : 0;
      const call=calls.find((c:any)=>c.id===result.toolCallId);
      if (repeated(call,result)) loop=true;
    }
    const usage=ctx.getContextUsage?.();
    const tight=usage?.tokens!=null && usage.contextWindow>0 &&
      usage.tokens >= usage.contextWindow - Math.min(8192,usage.contextWindow*0.12);
    const reason=consecutive>=4 || loop ? "tool_loop" : tight || reads>=maxReads ? "context_limit" : undefined;
    if (!reason) return;
    const file=ctx.sessionManager.getSessionFile?.();
    if (file) {
      try { writeFileSync(file+".cuttle-stop",reason,{mode:0o600,flag:"wx"}); }
      catch { /* Missing evidence defaults to a manual stop. */ }
    }
    ctx.abort();
  });
}
