import {completeProviderAuth,getProviderAuth,type ProviderAuthProgress} from "./actor-api";
import {recoverRead} from "./read-recovery";

function wait(delay:number,signal:AbortSignal) {
  signal.throwIfAborted();
  return new Promise<void>((resolve,reject)=>{
    const abort = ()=>{clearTimeout(timer);reject(signal.reason);};
    const timer = setTimeout(()=>{signal.removeEventListener("abort",abort);resolve();},delay);
    signal.addEventListener("abort",abort,{once:true});
  });
}
export async function awaitProviderAuth(id:string,signal:AbortSignal,update:(status:ProviderAuthProgress)=>void,api = {read:getProviderAuth,complete:completeProviderAuth,wait}) {
  let status = await recoverRead(()=>api.read(id,{signal}),signal);
  for (;;) {
    signal.throwIfAborted();update(status);
    if(status.status !== "pending" && status.status !== "slow_down")return status;
    await api.wait(status.retry_after_ms,signal);signal.throwIfAborted();
    try {status = await api.complete(id,{signal});}
    catch {status = await recoverRead(()=>api.read(id,{signal}),signal);}
  }
}
