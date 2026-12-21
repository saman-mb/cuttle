import { createHash } from "node:crypto";
import { writeFileSync } from "node:fs";

// Guard repeated, unchanged tool failures in local children. Only the
// bounded pool limits exploration before an edit or caps context use.
export default function guardWorker(pi:any) {
  const maxReads=64;
  let consecutive=0, reads=0, edited=false;
  const recent:string[]=[];
  // Remember only fingerprints. A changing response to the same read is progress.
  function repeated(call:any,result:any,watchReads:boolean) {
    const reading=watchReads && ["read","grep","find"].includes(result.toolName);
    if (!call || (!reading && !result.isError)) {
      recent.length=0;
      return false;
    }
    if (reading) reads++;
    const args=Object.entries(call.arguments ?? {}).sort(([a],[b])=>a.localeCompare(b));
    recent.push(createHash("sha256").update(JSON.stringify([result.toolName,args,result.isError,result.content])).digest("hex"));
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
    if (ctx.model?.provider!=="gateway" || !/^pool\/local-worker(?:-speed|-intelligence|-swarm)?$/.test(ctx.model.id)) return;
    const bounded=ctx.model.id==="pool/local-worker-swarm";
    const results=event.toolResults ?? [];
    if (!results.length) return;
    const calls=(event.message?.content ?? []).filter((c:any)=>c.type==="toolCall");
    let loop=false;
    for (const result of results) {
      consecutive=result.isError ? consecutive+1 : 0;
      const call=calls.find((c:any)=>c.id===result.toolCallId);
      if (result.toolName==="edit" && !result.isError) edited=true;
      if (repeated(call,result,bounded || edited)) loop=true;
    }
    // End a successful one-file edit with a text-only reply. Leaving just
    // the supervisor tool available can turn a finished edit into a call loop.
    if (results.some((r:any)=>r.toolName==="edit") && results.every((r:any)=>!r.isError)) {
      const active:string[]=pi.getActiveTools?.() ?? [];
      const tools=active.filter(name=>name!=="contact_supervisor");
      if (tools.length===2 && tools.includes("read") && tools.includes("edit"))
        pi.setActiveTools?.([]);
    }
    if (!bounded && !loop) return;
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
