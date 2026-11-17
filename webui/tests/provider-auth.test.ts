import {expect,test} from "bun:test";
import {awaitProviderAuth} from "../src/lib/provider-auth";
import type {ProviderAuthProgress} from "../src/lib/actor-api";

test("device authorization continues only from confirmed pending and recovers lost success through reads",async()=>{
  let reads = 0,exchanges = 0;const delays:number[] = [],seen:string[] = [];
  const result = await awaitProviderAuth("flow",new AbortController().signal,status=>seen.push(status.status),{
    read:async()=>++reads === 1 ? {status:"pending",retry_after_ms:5000} : {status:"complete",retry_after_ms:0,result:{message:"authorized",api_key:"private-key"}},
    complete:async()=>{if(++exchanges === 1)return {status:"slow_down",retry_after_ms:10000};throw Error("lost exchange response");},
    wait:async delay=>{delays.push(delay);},
  });
  expect(result).toMatchObject({status:"complete",result:{api_key:"private-key"}});expect(seen).toEqual(["pending","slow_down","complete"]);expect(delays).toEqual([5000,10000]);expect(exchanges).toBe(2);expect(reads).toBe(2);
});
test("uncertain, denied and expired exchanges are terminal, not another confirmation attempt",async()=>{
  for(const status of ["uncertain","failed","expired"] as const){
    let reads = 0,exchanges = 0;
    const terminal:ProviderAuthProgress = {status,retry_after_ms:0};
    const result = await awaitProviderAuth("flow",new AbortController().signal,()=>{}, {
      read:async()=>++reads === 1 ? {status:"pending",retry_after_ms:5000} : terminal,
      complete:async()=>{exchanges++;throw Error("lost response");},wait:async()=>{},
    });
    expect(result.status).toBe(status);expect(exchanges).toBe(1);expect(reads).toBe(2);
  }
});
test("leaving or editing during a poll never applies its late result or starts another exchange",async()=>{
  const controller = new AbortController();let reply!:(value:ProviderAuthProgress)=>void,entered!:()=>void,exchanges = 0;
  const gate = new Promise<void>(yes=>entered = yes),response = new Promise<ProviderAuthProgress>(yes=>reply = yes),seen:string[] = [];
  const work = awaitProviderAuth("flow",controller.signal,status=>seen.push(status.status),{
    read:async()=>({status:"pending",retry_after_ms:0}),complete:async()=>{exchanges++;entered();return response;},wait:async()=>{},
  });
  await gate;controller.abort();reply({status:"complete",retry_after_ms:0,result:{api_key:"late-key",message:"late"}});
  await expect(work).rejects.toThrow();expect(seen).toEqual(["pending"]);expect(exchanges).toBe(1);
});
