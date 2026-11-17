import { expect,test } from "bun:test";
import { NativeDisplaySettings } from "../src/lib/native-display-settings";
import { BookmarkDrafts } from "../src/lib/bookmark-drafts";
import type { BrowserBookmark,SavedAction } from "../src/lib/browser-workspace";

function wait(store:{subscribe(fn:()=>void):()=>void},ready:()=>boolean) {
  if(ready())return Promise.resolve();
  return new Promise<void>((resolve,reject)=>{const timer = setTimeout(()=>{off();reject(Error("state transition timed out"));},1000);const off = store.subscribe(()=>{if(ready()){clearTimeout(timer);off();resolve();}});});
}
const screen = {display:{width:1280,height:720,density:160}};
test("native display drafts retain failures, reject invalid input and never replay on observation or remount",async()=>{
  let writes = 0;
  const settings = new NativeDisplaySettings({read:async()=>screen,write:async()=>{writes++;throw Error("uncertain resize");},valid:value=>value.width >= 256},0);
  try {
    await settings.refresh(new AbortController().signal);
    settings.change("width","12");await Bun.sleep(5);expect(writes).toBe(0);
    settings.change("width","1440");await wait(settings,()=>Boolean(settings.getSnapshot().error));
    await settings.refresh(new AbortController().signal);await settings.run(async()=>screen);settings.dispose();settings.start();await settings.refresh(new AbortController().signal);
    expect(settings.getSnapshot().draft?.width).toBe("1440");expect(writes).toBe(1);
  } finally {settings.dispose();}
});
test("new native edits wait for the previous effect and remain independent of its failure",async()=>{
  const writes:number[] = [];let reject!:(error:Error)=>void;
  const first = new Promise<typeof screen>((_resolve,no)=>reject = no);
  const settings = new NativeDisplaySettings({read:async()=>screen,valid:()=>true,write:async value=>{writes.push(value.width);return writes.length === 1 ? first : {display:value};}},0);
  try {
    await settings.refresh(new AbortController().signal);settings.change("width","1440");await wait(settings,()=>settings.getSnapshot().pending);
    settings.change("width","1600");await Bun.sleep(5);expect(writes).toEqual([1440]);reject(Error("failed first candidate"));
    await wait(settings,()=>settings.getSnapshot().status?.display.width === 1600);
    expect(writes).toEqual([1440,1600]);expect(settings.getSnapshot().draft?.width).toBe("1600");
  } finally {settings.dispose();}
});
test("an unmounted native observation cannot initialize or change display state",async()=>{
  let resolve!:(value:typeof screen)=>void,writes = 0;
  const settings = new NativeDisplaySettings({read:()=>new Promise<typeof screen>(yes=>resolve = yes),write:async()=>{writes++;return screen;},valid:()=>true},0);
  const controller = new AbortController(),read = settings.refresh(controller.signal);controller.abort();resolve(screen);await read;
  expect(settings.getSnapshot().status).toBeNull();expect(writes).toBe(0);settings.dispose();
});
test("lost bookmark creation responses retain identity while subsequent URL edits use CAS",async()=>{
  const writes:Record<string,unknown>[] = [];let stored:BrowserBookmark|null = null,release!:()=>void;
  const gate = new Promise<void>(yes=>release = yes);
  const api = async<T>(action:SavedAction,input:object = {}):Promise<T>=>{
    const value = input as Record<string,unknown>;
    if(action === "bookmark")return {item:stored} as T;
    writes.push(value);
    if(writes.length === 1){await gate;stored = {id:String(value.create_id),title:String(value.title),url:String(value.url),time:1};throw Error("response lost");}
    expect(value.expected).toEqual(stored);stored = {...stored!,url:String(value.url),title:String(value.title),time:2};return stored as T;
  };
  const drafts = new BookmarkDrafts(api,0,1);
  try {
    drafts.edit();drafts.change({title:"Draft",url:"https://example.com/first"});await wait(drafts,()=>Boolean(drafts.getSnapshot().draft?.pending));
    drafts.change({title:"Latest",url:"https://example.org/new"});drafts.close();release();
    await wait(drafts,()=>drafts.getSnapshot().draft?.base?.time === 2);
    expect(writes).toHaveLength(2);expect(writes[1].id).toBe(writes[0].create_id);expect(writes[1].create_id).toBeUndefined();
    expect(drafts.getSnapshot().open).toBe(false);expect(drafts.getSnapshot().draft?.text.url).toBe("https://example.org/new");
    drafts.edit();expect(drafts.getSnapshot().draft?.text).toEqual({title:"",url:""});
  } finally {drafts.dispose();}
});
test("a missing bookmark after an uncertain creation is retained, not recreated on dismissal",async()=>{
  let calls = 0;
  const api = async<T>(action:SavedAction,input:object={}):Promise<T>=>{
    if(action === "bookmark")return {item:null} as T;
    if(++calls === 1)throw Error("creation outcome unknown");
    const value = input as Record<string,unknown>;return {id:String(value.create_id),url:value.url,title:value.title,time:2} as T;
  };
  const drafts = new BookmarkDrafts(api,0,1);
  try {
    drafts.edit();drafts.change({title:"Kept",url:"https://example.com/"});
    await wait(drafts,()=>Boolean(drafts.getSnapshot().draft?.error) && !drafts.getSnapshot().draft?.pending);
    drafts.close();drafts.edit();await Bun.sleep(10);expect(calls).toBe(1);
    drafts.change({title:"Corrected",url:"https://example.org/"});await wait(drafts,()=>drafts.getSnapshot().draft?.base?.time === 2);
    expect(calls).toBe(2);expect(drafts.getSnapshot().draft?.base?.url).toBe("https://example.org/");
  } finally {drafts.dispose();}
});
test("bookmark icons stay with their origin and a late deletion cannot close another draft",async()=>{
  let stored:BrowserBookmark = {id:"old",url:"https://a.example/",title:"A",time:1,favicon:"data:image/png;base64,AA"};
  const icons:unknown[] = [];let release!:()=>void;
  const removal = new Promise<void>(yes=>release = yes);
  const api = async<T>(action:SavedAction,input:object={}):Promise<T>=>{
    const value = input as Record<string,unknown>;
    if(action === "remove_bookmark"){await removal;return {} as T;}
    icons.push(value.favicon);stored = {...stored,url:String(value.url),title:String(value.title),time:stored.time+1,favicon:value.favicon as string|null};return stored as T;
  };
  const drafts = new BookmarkDrafts(api,0,1);
  try {
    drafts.edit(stored);drafts.change({title:"B",url:"https://b.example/"});await wait(drafts,()=>drafts.getSnapshot().draft?.base?.time === 2);
    drafts.change({title:"B renamed",url:"https://b.example/"});await wait(drafts,()=>drafts.getSnapshot().draft?.base?.time === 3);
    expect(icons).toEqual([null,null]);
    drafts.close();drafts.edit({...stored,favicon:"data:image/png;base64,NEW"});drafts.change({title:"Updated icon",url:stored.url});await wait(drafts,()=>drafts.getSnapshot().draft?.base?.time === 4);
    expect(icons[2]).toBe("data:image/png;base64,NEW");
    const deleting = drafts.remove();await wait(drafts,()=>Boolean(drafts.getSnapshot().draft?.pending));
    drafts.change({title:"Never recreate",url:"https://b.example/"});drafts.close();drafts.edit();release();await deleting;await Bun.sleep(10);
    expect(drafts.getSnapshot().open).toBe(true);expect(drafts.getSnapshot().draft?.text.url).toBe("");expect(icons).toHaveLength(3);
  } finally {drafts.dispose();}
});
test("bookmark conflicts and invalid drafts survive dismissal without implicit overwrites",async()=>{
  const base:BrowserBookmark = {id:"id",url:"https://example.com/",title:"Original",time:1},remote = {...base,title:"Remote",time:2};let writes = 0;
  const api = async<T>(action:SavedAction):Promise<T>=>{if(action === "bookmark")return {item:remote} as T;writes++;throw Error("CAS conflict");};
  const drafts = new BookmarkDrafts(api,0,1);
  try {
    drafts.edit(base);drafts.change({title:"Mine",url:"https://example.com/"});await wait(drafts,()=>Boolean(drafts.getSnapshot().draft?.remote));
    drafts.change({title:"Mine",url:"not an address"});drafts.close();drafts.edit(base);
    expect(drafts.getSnapshot().draft?.text.url).toBe("not an address");expect(drafts.getSnapshot().draft?.remote?.title).toBe("Remote");expect(writes).toBe(1);
    drafts.resolve(true);expect(drafts.getSnapshot().draft?.text.title).toBe("Remote");
    drafts.close();drafts.edit();drafts.change({title:"Collision",url:remote.url});await wait(drafts,()=>Boolean(drafts.getSnapshot().draft?.remote));
    drafts.resolve(true);drafts.close();drafts.edit();expect(drafts.getSnapshot().draft?.text).toEqual({title:"",url:""});
  } finally {drafts.dispose();}
});
