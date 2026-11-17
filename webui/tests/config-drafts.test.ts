import {expect,test} from "bun:test";
import {ConfigDrafts} from "../src/lib/config-drafts";
import {ActorApiError,type ConfigSnapshot} from "../src/lib/actor-api";

const initial:ConfigSnapshot = {revision:"v1",providers:[{name:"old",kind:"openai",api_key:null,credential_name:"old",credential_configured:true}],models:[{name:"model",model_id:"model",provider_name:"old"}],main_model:"model"};
const wait = (drafts:ConfigDrafts,ready:()=>boolean) => ready() ? Promise.resolve() : new Promise<void>((yes,no)=>{const timer = setTimeout(()=>{off();no(Error("state transition timed out"));},1000);const off = drafts.subscribe(()=>{if(ready()){clearTimeout(timer);off();yes();}});});
const read = async()=>structuredClone(initial);
test("lost responses bind canonical credential identities without replacing newer edits or reordering the editor",async()=>{
  let release!:()=>void,entered!:()=>void;const gate = new Promise<void>(yes=>release = yes),started = new Promise<void>(yes=>entered = yes),writes:ConfigSnapshot[] = [];
  const stored:ConfigSnapshot = {...initial,revision:"v2",providers:[{...initial.providers[0],name:"New-Provider",credential_name:"New-Provider"}],models:[{...initial.models[0],provider_name:"New-Provider"}]};
  let reads = 0;
  const drafts = new ConfigDrafts(()=>{}, {read:async()=>++reads === 1 ? read() : stored,preview:async()=>({candidate_revision:"v2",provider_names:["New-Provider"]}),write:async config=>{
    writes.push(config);if(writes.length === 1){entered();await gate;throw Error("lost response");}return {...stored,revision:"v3"};
  }},0);
  try {
    await drafts.load(new AbortController().signal);const provider = drafts.getSnapshot().config!.providers[0];
    drafts.provider(provider.draft_id!,{name:"New Provider"});await started;
    drafts.provider(provider.draft_id!,{name:"Latest",api_key:"new private key"});await Bun.sleep(5);expect(writes).toHaveLength(1);release();
    await wait(drafts,()=>drafts.getSnapshot().config?.revision === "v3" && !drafts.getSnapshot().pending);
    expect(writes[1].providers[0]).toMatchObject({name:"Latest",credential_name:"New-Provider",api_key:"new private key"});
    expect(drafts.getSnapshot().config?.providers[0]).toMatchObject({name:"Latest",draft_id:provider.draft_id,api_key:null});expect(writes).toHaveLength(2);
  } finally {drafts.dispose();}
});
test("an unchanged redacted credential cannot confirm a failed write, and reopening never replays it",async()=>{
  let writes = 0;const drafts = new ConfigDrafts(()=>{}, {read,preview:async()=>({candidate_revision:"different-secret",provider_names:["old"]}),write:async()=>{writes++;throw Error("uncertain");}},0);
  try {
    await drafts.load(new AbortController().signal);const provider = drafts.getSnapshot().config!.providers[0];
    drafts.provider(provider.draft_id!,{api_key:"replacement"});await wait(drafts,()=>Boolean(drafts.getSnapshot().remote) && !drafts.getSnapshot().pending);
    await drafts.load(new AbortController().signal);drafts.start();drafts.provider(provider.draft_id!,{base_url:"https://example.test/v1"});await Bun.sleep(10);
    expect(writes).toBe(1);expect(drafts.getSnapshot().config?.providers[0].api_key).toBe("replacement");
    drafts.resolve(true);expect(drafts.getSnapshot().config?.providers[0].api_key).toBeNull();expect(drafts.getSnapshot().remote).toBeUndefined();
  } finally {drafts.dispose();}
});
test("stale previews retain both versions until an explicit choice and never write before that choice",async()=>{
  let previews = 0,writes = 0;
  const remote = {...initial,revision:"remote",main_model:"remote-model"};
  const drafts = new ConfigDrafts(()=>{}, {read:async()=>previews ? remote : read(),preview:async()=>{if(++previews === 1)throw new ActorApiError("changed",409);return {candidate_revision:"saved",provider_names:["old"]};},write:async config=>{writes++;expect(config.revision).toBe("remote");return {...config,revision:"saved"};}},0);
  try {
    await drafts.load(new AbortController().signal);drafts.change({...drafts.getSnapshot().config!,approval_model:"model"});
    await wait(drafts,()=>Boolean(drafts.getSnapshot().remote) && !drafts.getSnapshot().pending);
    expect(drafts.getSnapshot().config?.main_model).toBe("model");expect(drafts.getSnapshot().remote?.main_model).toBe("remote-model");expect(writes).toBe(0);
    drafts.resolve(false);await wait(drafts,()=>drafts.getSnapshot().config?.revision === "saved");expect(writes).toBe(1);
  } finally {drafts.dispose();}
});
test("invalid numeric drafts survive observations; only a new valid candidate saves, and stale authorization cannot overwrite it",async()=>{
  let writes = 0;const drafts = new ConfigDrafts(()=>{}, {read,preview:async()=>({candidate_revision:"saved",provider_names:["old"]}),write:async config=>{writes++;return {...config,revision:"saved"};}},0);
  try {
    await drafts.load(new AbortController().signal);const current = drafts.getSnapshot().config!,provider = current.providers[0];
    drafts.change({...current,models:[{...current.models[0],temperature:NaN,number_text:{temperature:"-"}}]});await Bun.sleep(5);
    expect(drafts.getSnapshot().config?.providers[0]).toBe(provider);
    await drafts.load(new AbortController().signal);expect(drafts.getSnapshot().config?.models[0].number_text?.temperature).toBe("-");expect(writes).toBe(0);
    drafts.provider(provider.draft_id!,{kind:"ollama"});drafts.provider(provider.draft_id!,{api_key:"late auth result"},provider);expect(drafts.getSnapshot().config?.providers[0].api_key).toBeNull();
    drafts.change({...drafts.getSnapshot().config!,models:[{...current.models[0],temperature:0.7,number_text:{temperature:"0.7"}}]});await wait(drafts,()=>!drafts.getSnapshot().pending && writes === 1);
    drafts.dispose();drafts.start();expect(drafts.getSnapshot().config).toBeNull();
  } finally {drafts.dispose();}
});
test("a newer candidate is not stranded by a failed in-flight preview",async()=>{
  let reject!:(error:Error)=>void;const gate = new Promise<never>((_yes,no)=>reject = no);let previews = 0;
  const drafts = new ConfigDrafts(()=>{}, {read,preview:async()=>++previews === 1 ? gate : {candidate_revision:"saved",provider_names:["old"]},write:async config=>({...config,revision:"saved"})},0);
  try {
    await drafts.load(new AbortController().signal);drafts.change({...drafts.getSnapshot().config!,approval_model:"first"});await wait(drafts,()=>drafts.getSnapshot().pending);
    drafts.change({...drafts.getSnapshot().config!,approval_model:"latest"});await Bun.sleep(5);reject(Error("preview failed"));
    await wait(drafts,()=>drafts.getSnapshot().config?.revision === "saved");expect(drafts.getSnapshot().config?.approval_model).toBe("latest");
  } finally {drafts.dispose();}
});
