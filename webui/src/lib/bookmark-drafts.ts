import { browserDestination } from "./browser-address";
import { browserSaved, type BrowserBookmark } from "./browser-workspace";
import { recoverRead } from "./read-recovery";

type Text = {title:string;url:string};
type Draft = {key:string;text:Text;base?:BrowserBookmark;icon?:{url:string;value:string|null};pending:boolean;error?:unknown;remote?:BrowserBookmark};
type Job = {value:Draft;retired?:boolean;rejected?:Text;acknowledged?:Text;timer?:ReturnType<typeof setTimeout>;running?:Promise<void>;operation?:{text:Text;base?:BrowserBookmark}};
export function bookmarkUrl(text:Text) {const url = browserDestination(text.url,"");return url && /^https?:\/\//i.test(url) && new TextEncoder().encode(text.title.trim()).length <= 4096 ? url : null;}
const matches = (text:Text,other?:Text) => {const url = bookmarkUrl(text);return Boolean(url && other && url === bookmarkUrl(other) && (text.title.trim() || new URL(url).hostname) === (other.title.trim() || new URL(url).hostname));};
const version = (file:BrowserBookmark) => JSON.stringify([file.id,file.title,file.url,file.time,file.favicon??null]);
export class BookmarkDrafts {
  private jobs = new Map<string,Job>();
  private selected?:Job;
  private scope = new AbortController();
  private listeners = new Set<()=>void>();
  private state:{draft?:Draft;open:boolean} = {open:false};
  constructor(private api = browserSaved,private delay = 450,private retryDelay = 2000,private reconciled = ()=>{}) {}
  subscribe = (listener:()=>void) => {this.listeners.add(listener);return()=>{this.listeners.delete(listener);};};
  getSnapshot = () => this.state;
  start = () => {if(this.scope.signal.aborted)this.scope = new AbortController();};
  private publish(open = this.state.open) {this.state = {draft:this.selected?.value,open};for(const listener of this.listeners)listener();}
  private bind(job:Job,base:BrowserBookmark) {job.value = {...job.value,base};for(const [key,value] of this.jobs)if(value === job && key !== base.id)this.jobs.delete(key);this.jobs.set(base.id,job);}
  edit = (input:Partial<BrowserBookmark> = {}) => {
    const key = input.id ?? input.url ?? "new";
    let job = this.jobs.get(key);
    if(!job){job = {value:{key:crypto.randomUUID(),text:{title:input.title??"",url:input.url??""},base:input.id ? input as BrowserBookmark : undefined,icon:input.url ? {url:input.url,value:input.favicon??null} : undefined,pending:false},acknowledged:input.id ? input as BrowserBookmark : undefined};this.jobs.set(key,job);}
    else if(input.id && !job.running && !job.operation && !job.value.remote && matches(job.value.text,job.acknowledged)){job.acknowledged = input as BrowserBookmark;job.value = {...job.value,base:input as BrowserBookmark,text:{title:input.title!,url:input.url!}};}
    this.selected = job;this.publish(true);
  };
  change = (text:Text) => {const job = this.selected!;if(job.retired)return;job.value = {...job.value,text,error:undefined};clearTimeout(job.timer);if(!job.value.remote)job.timer = setTimeout(()=>{void this.flush(job);},this.delay);this.publish();};
  close = () => {if(this.selected)void this.flush(this.selected);this.publish(false);};
  resolve = (useRemote:boolean) => {const job = this.selected!,remote = job.value.remote;if(!remote)return;this.bind(job,remote);job.value = {...job.value,text:useRemote?{title:remote.title,url:remote.url}:job.value.text,remote:undefined,error:undefined};job.rejected = undefined;job.acknowledged = remote;this.publish();void this.flush(job);};
  remove = async () => {
    const job = this.selected!,signal = this.scope.signal;
    clearTimeout(job.timer);await job.running;clearTimeout(job.timer);
    if(signal.aborted || !job.value.base)return;
    const id = job.value.base.id;
    job.value = {...job.value,pending:true};this.publish();
    try {await this.api("remove_bookmark",{id});if(!signal.aborted){job.retired = true;clearTimeout(job.timer);for(const [key,value] of this.jobs)if(value === job)this.jobs.delete(key);this.publish(this.selected === job ? false : this.state.open);}}
    catch(error){if(!signal.aborted){job.value = {...job.value,error};this.publish();}}
    finally{job.value = {...job.value,pending:false};if(!signal.aborted)this.publish();}
  };
  private flush(job:Job):Promise<void> {
    clearTimeout(job.timer);
    if(job.running)return job.running;
    if(job.value.pending || job.retired || job.rejected === job.value.text && !job.operation)return Promise.resolve();
    if(job.value.remote || !job.operation && (!bookmarkUrl(job.value.text) || matches(job.value.text,job.acknowledged)))return Promise.resolve();
    const signal = this.scope.signal;
    job.running = (async()=>{
      while(!signal.aborted && !job.value.remote && (job.operation || bookmarkUrl(job.value.text) && !matches(job.value.text,job.acknowledged))){
        const operation = job.operation ??= {text:job.value.text,base:job.value.base};
        const {text,base} = operation,url = bookmarkUrl(text)!;
        job.value = {...job.value,pending:true};this.publish();
        try {
          let saved:BrowserBookmark;
          const icon = base ? {url:base.url,value:base.favicon??null} : job.value.icon;
          try {saved = await this.api<BrowserBookmark>("save_bookmark",{id:base?.id??null,expected:base,create_id:base?undefined:job.value.key,title:text.title,url,favicon:icon && new URL(icon.url).origin === new URL(url).origin ? icon.value : null});}
          catch(error){
            signal.throwIfAborted();job.value = {...job.value,error};this.publish();
            const {item} = await recoverRead(()=>this.api<{item:BrowserBookmark|null}>("bookmark",{id:base?.id??job.value.key,...(base?{}:{url})}),signal,()=>{},this.retryDelay);
            if(item && matches(text,item)){saved = item;this.reconciled();}
            else if(item && (!base || version(item) !== version(base))){job.value = {...job.value,remote:item};job.operation = undefined;break;}
            else {job.operation = undefined;job.rejected = text;if(text !== job.value.text)continue;break;}
          }
          signal.throwIfAborted();job.operation = undefined;job.rejected = undefined;job.acknowledged = text;
          job.value = {...job.value,error:undefined};this.bind(job,saved);
        } catch(error){if(!signal.aborted)job.value = {...job.value,error};break;}
      }
    })().finally(()=>{job.running = undefined;job.value = {...job.value,pending:false};if(!signal.aborted)this.publish();});
    return job.running;
  }
  dispose = () => {this.scope.abort();for(const job of this.jobs.values())clearTimeout(job.timer);this.jobs.clear();this.selected = undefined;this.state = {open:false};};
}
