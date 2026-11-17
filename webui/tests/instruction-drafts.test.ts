import { expect, test } from "bun:test";
import { ActorApiError } from "../src/lib/actor-api";
import { InstructionDrafts, type InstructionText } from "../src/lib/instruction-drafts";
import type { InstructionLayerDetail } from "../src/lib/system-prompt";

const file = (text = "Original", revision = "first"): InstructionLayerDetail => ({id:"file",name:"notes.md",content:text,revision,bytes:8,tokens:2,roles:[]});
const error = (status: number) => new ActorApiError("test",status);
function wait(drafts: InstructionDrafts, ready: () => boolean): Promise<void> {
  if(ready())return Promise.resolve();
  return new Promise((resolve,reject) => {
    const timer = setTimeout(() => {off();reject(Error("draft transition timed out"));},1000);
    const off = drafts.subscribe(() => {if(ready()){clearTimeout(timer);off();resolve();}});
  });
}
test("unacknowledged creation retains its identity and immutable payload while newer edits wait",async () => {
  const calls: {id:string;text:InstructionText;revision?:string}[] = [];
  let stored: InstructionLayerDetail | undefined, release!: () => void;
  const blocked = new Promise<void>(resolve => release = resolve);
  const drafts = new InstructionDrafts({read:async () => {if(!stored)throw error(404);return stored;},write:async (id,text,revision) => {
    calls.push({id,text,revision});
    if(calls.length === 1){await blocked;throw error(503);}
    return stored = {...file(text.content,String(calls.length)),id,name:text.name+".md"};
  }},0,1);
  try {
    drafts.edit();drafts.change({name:"draft",content:"First"});
    await wait(drafts,() => Boolean(drafts.getSnapshot().draft?.pending));
    drafts.change({name:"draft",content:"Newer"});drafts.close();release();
    await wait(drafts,() => drafts.getSnapshot().draft?.base?.content === "Newer");
    expect(calls.map(call => call.text.content)).toEqual(["First","First","Newer"]);
    expect(new Set(calls.map(call => call.id)).size).toBe(1);
    expect(calls.map(call => call.revision)).toEqual([undefined,undefined,"2"]);
    expect(drafts.getSnapshot().open).toBe(false);
  } finally {drafts.dispose();}
});
test("a lost response is observed as committed without replaying creation",async () => {
  let stored: InstructionLayerDetail | undefined, calls = 0;
  const drafts = new InstructionDrafts({read:async () => stored!,write:async (id,text) => {calls++;stored = {...file(text.content,"saved"),id,name:"new.md"};throw error(0);}},0,1);
  try {
    drafts.edit();drafts.change({name:"new",content:"Accepted"});
    await wait(drafts,() => drafts.getSnapshot().draft?.base?.revision === "saved");
    expect(calls).toBe(1);expect(drafts.getSnapshot().draft?.text.content).toBe("Accepted");
  } finally {drafts.dispose();}
});
test("a conflict retains both versions and original revision until an explicit choice",async () => {
  for(const useRemote of [false,true]) {
    let stored = file("Other edit","remote");const writes: (string | undefined)[] = [];
    const drafts = new InstructionDrafts({read:async () => stored,write:async (_id,text,revision) => {writes.push(revision);if(revision !== stored.revision)throw error(409);return stored = {...stored,...text,revision:"resolved"};}},0,1);
    try {
      drafts.edit(file());drafts.change({name:"notes.md",content:"Mine"});
      await wait(drafts,() => Boolean(drafts.getSnapshot().draft?.conflict));
      drafts.change({name:"notes.md",content:"Mine, revised"});drafts.close();drafts.edit(file());
      expect(drafts.getSnapshot().draft?.base?.revision).toBe("first");
      expect(drafts.getSnapshot().draft?.remote?.content).toBe("Other edit");
      expect(writes).toEqual(["first"]);
      drafts.resolve(useRemote);
      await wait(drafts,() => !drafts.getSnapshot().draft?.pending);
      expect(stored.content).toBe(useRemote ? "Other edit" : "Mine, revised");
      expect(writes).toEqual(useRemote ? ["first"] : ["first","remote"]);
    } finally {drafts.dispose();}
  }
});
test("invalid drafts survive dismissal and lifetime cancellation prevents queued writes",async () => {
  let calls = 0;
  const drafts = new InstructionDrafts({read:async () => file(),write:async () => {calls++;return file();}},20,1);
  drafts.edit();drafts.change({name:"../bad",content:"Retained"});drafts.close();drafts.edit();
  expect(drafts.getSnapshot().draft?.text).toEqual({name:"../bad",content:"Retained"});
  drafts.change({name:"valid",content:"Do not send after logout"});drafts.dispose();
  await Bun.sleep(30);expect(calls).toBe(0);
  drafts.start();drafts.edit();expect(drafts.getSnapshot().draft?.text).toEqual({name:"",content:""});drafts.dispose();
});
test("acknowledgement uses submitted text even when the server redacts its response",async () => {
  let calls = 0;
  const drafts = new InstructionDrafts({read:async () => file(),write:async () => {calls++;return file("[redacted]","saved");}},0,1);
  try {
    drafts.edit(file());drafts.change({name:"notes.md",content:"private input"});
    await wait(drafts,() => drafts.getSnapshot().draft?.base?.revision === "saved");
    drafts.close();await Bun.sleep(5);
    expect(calls).toBe(1);expect(drafts.getSnapshot().draft?.text.content).toBe("private input");
    drafts.edit(file("Fresh remote content","fresh"));
    expect(drafts.getSnapshot().draft?.text.content).toBe("Fresh remote content");
  } finally {drafts.dispose();}
});
test("a corrected name queued during a rejected creation is saved without another edit",async () => {
  let reject!: (error: Error) => void, calls = 0;
  const first = new Promise<InstructionLayerDetail>((_resolve,no) => reject = no);
  const drafts = new InstructionDrafts({read:async () => {throw error(404);},write:async (id,text) => {
    if(++calls === 1)return first;
    return {...file(text.content,"corrected"),id,name:text.name+".md"};
  }},0,1);
  try {
    drafts.edit();drafts.change({name:"taken",content:"Retained"});
    await wait(drafts,() => Boolean(drafts.getSnapshot().draft?.pending));
    drafts.change({name:"unique",content:"Retained"});await Bun.sleep(5);reject(error(409));
    await wait(drafts,() => drafts.getSnapshot().draft?.base?.revision === "corrected");
    expect(calls).toBe(2);expect(drafts.getSnapshot().draft?.base?.name).toBe("unique.md");
  } finally {drafts.dispose();}
});
