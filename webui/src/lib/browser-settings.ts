import { useEffect, useSyncExternalStore } from "react";
import { browserPreferences, type BrowserPreferences } from "./browser-workspace";
import { AutoSave } from "./auto-save";
import { recoverRead } from "./read-recovery";

export const searchEngines = {
  google: "https://www.google.com/search?q=",
  bing: "https://www.bing.com/search?q=",
  duckduckgo: "https://duckduckgo.com/?q=",
  baidu: "https://www.baidu.com/s?wd=",
};
let snapshot:{value:BrowserPreferences;loading:boolean;pending:boolean;error:string|null}={value:{search_engine:"google",language:"system",default_zoom:1},loading:true,pending:false,error:null};
const listeners=new Set<()=>void>();
let loaded=false;
let users=0;
let scope:AbortController|undefined;
let edits:Partial<BrowserPreferences>={};
const notify=()=>listeners.forEach(listener=>listener());
async function load(signal:AbortSignal){
  try{
    let value=await recoverRead(()=>browserPreferences(),signal,error=>{snapshot={...snapshot,loading:false,error:String(error)};notify();});
    const legacy=localStorage.getItem("dl.browser.search");
    if(legacy){const engine=Object.entries(searchEngines).find(([,url])=>url===legacy)?.[0] as BrowserPreferences["search_engine"]|undefined;if(engine)value=await browserPreferences({search_engine:engine});localStorage.removeItem("dl.browser.search");}
    loaded=true;snapshot={value:{...value,...edits},loading:false,pending:snapshot.pending,error:null};
  }catch{ return; }
  notify();
}
const saver=new AutoSave<Partial<BrowserPreferences>>(async patch=>{
  const value=await browserPreferences(patch);
  if(edits===patch)edits={};
  snapshot={value:{...value,...edits},loading:false,pending:Object.keys(edits).length>0,error:null};notify();
},error=>{snapshot={...snapshot,pending:false,error:String(error)};notify();});
function update(patch:Partial<BrowserPreferences>){
  edits={...edits,...patch};snapshot={...snapshot,value:{...snapshot.value,...patch},pending:true,error:null};notify();
  saver.queue(edits);return saver.flush();
}
export function useBrowserPreferences(){
  const state=useSyncExternalStore(callback=>{listeners.add(callback);return()=>{listeners.delete(callback);};},()=>snapshot);
  useEffect(()=>{if(users++===0&&!loaded){scope=new AbortController();void load(scope.signal);}return()=>{if(--users===0)scope?.abort();};},[]);
  return {...state,update};
}
