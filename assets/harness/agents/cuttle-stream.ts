import { basename, dirname } from "node:path";

// Single-step async jobs store their session under <runId>/run-0/.
// Unknown layouts stay unlinked. Never infer ownership from a shared model.
export default function linkStream(pi:any) {
  pi.on("before_provider_request",(event:any,ctx:any)=>{
    if (ctx.model?.provider!=="gateway" || !ctx.model.id?.startsWith("pool/")) return;
    const file=ctx.sessionManager?.getSessionFile?.();
    if (!file || basename(dirname(file))!=="run-0") return;
    const worker=basename(dirname(dirname(file)));
    if (!/^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i.test(worker)) return;
    const payload=event.payload;
    return {...payload,metadata:{...payload.metadata,cuttle_worker:worker}};
  });
}
