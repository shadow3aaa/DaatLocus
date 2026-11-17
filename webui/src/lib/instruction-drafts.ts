import { ActorApiError } from "./actor-api";
import { instructionLayer, saveInstructionLayer, type InstructionLayerDetail } from "./system-prompt";

export type InstructionText = { name: string; content: string };
export const validInstruction = ({name, content}: InstructionText) => Boolean(name.trim() && content.trim() && new TextEncoder().encode(name.trim()).length <= 240 && !/[\x00-\x1f\x7f-\x9f/\\:*?"<>|]/.test(name.trim()) && ![".", "..", ".md"].includes(name.trim()));
const normalizedName = (name: string) => name.trim().endsWith(".md") ? name.trim() : `${name.trim()}.md`;
const matches = (draft: InstructionText, other?: InstructionText) => Boolean(other && normalizedName(other.name) === normalizedName(draft.name) && other.content === draft.content);
type Draft = { id: string; text: InstructionText; base?: InstructionLayerDetail; remote?: InstructionLayerDetail; conflict: boolean; error?: unknown; pending: boolean };
type Job = { value: Draft; acknowledged?: InstructionText; timer?: ReturnType<typeof setTimeout>; running?: Promise<void>; operation?: {text: InstructionText; base?: InstructionLayerDetail} };

/** Owned by the authenticated settings lifetime, not by a category or editor mount. */
export class InstructionDrafts {
  private jobs = new Map<string, Job>();
  private selected?: Job;
  private creating?: Job;
  private scope = new AbortController();
  private listeners = new Set<() => void>();
  private snapshot: { draft?: Draft; open: boolean } = {open:false};
  constructor(private api = {read: instructionLayer, write: saveInstructionLayer}, private delay = 450, private retryDelay = 2000) {}
  subscribe = (listener: () => void) => {this.listeners.add(listener); return () => {this.listeners.delete(listener);};};
  getSnapshot = () => this.snapshot;
  start = () => {if(this.scope.signal.aborted)this.scope = new AbortController();};
  private publish(open = this.snapshot.open) {
    this.snapshot = {draft:this.selected?.value, open};
    for (const listener of this.listeners) listener();
  }
  edit = (file?: InstructionLayerDetail) => {
    let job = file ? this.jobs.get(file.id) : this.creating;
    if (!job) {
      const id = file?.id ?? crypto.randomUUID();
      job = {value:{id, text:file ? {name:file.name,content:file.content} : {name:"",content:""}, base:file, conflict:false, pending:false},acknowledged:file};
      this.jobs.set(id, job);
      if (!file) this.creating = job;
    } else if (file && !job.running && !job.operation && !job.value.conflict && matches(job.value.text,job.acknowledged)) {
      job.acknowledged = file;job.value = {...job.value,text:{name:file.name,content:file.content},base:file};
    }
    this.selected = job; this.publish(true);
  };
  change = (text: InstructionText) => {
    const job = this.selected!;
    job.value = {...job.value, text};
    clearTimeout(job.timer);
    if (!job.value.conflict) {job.value = {...job.value,error:undefined};job.timer = setTimeout(() => {void this.flush(job);},this.delay);}
    this.publish();
  };
  close = () => {if (this.selected) void this.flush(this.selected); this.publish(false);};
  resolve = (useRemote: boolean) => {
    const job = this.selected!, remote = job.value.remote;
    if (!remote) return;
    job.value = {...job.value, base:remote, text:useRemote ? {name:remote.name,content:remote.content} : job.value.text, remote:undefined, conflict:false, error:undefined};
    job.acknowledged = remote;
    this.publish(); void this.flush(job);
  };
  private flush(job: Job): Promise<void> {
    clearTimeout(job.timer);
    if (job.running) return job.running;
    if (job.value.conflict || !job.operation && (!validInstruction(job.value.text) || matches(job.value.text,job.acknowledged))) return Promise.resolve();
    const signal = this.scope.signal;
    job.running = (async () => {
      while (!signal.aborted && !job.value.conflict && (job.operation || validInstruction(job.value.text) && !matches(job.value.text,job.acknowledged))) {
        const {id} = job.value;
        const {text, base} = job.operation ??= {text:job.value.text,base:job.value.base};
        job.value = {...job.value,pending:true};this.publish();
        try {
          let saved: InstructionLayerDetail;
          try {saved = await this.api.write(id,text,base?.revision,{signal});}
          catch (error) {
            signal.throwIfAborted();job.value = {...job.value,error};this.publish();
            const remote = await this.api.read(id,{signal}).catch(cause => {
              if (cause instanceof ActorApiError && cause.status === 404 && !base) return undefined;
              throw cause;
            });
            if (matches(text,remote)) saved = remote!;
            else if (remote && remote.revision !== base?.revision) {
              job.value = {...job.value,remote,conflict:true};job.operation = undefined;break;
            } else {
              const status = (error as {status?:number})?.status;
              if (status && status < 500 && ![408,429].includes(status)) {job.operation = undefined;throw error;}
              // Retry only the immutable create-only/CAS request after observing its target.
              job.timer = setTimeout(() => {void this.flush(job);},this.retryDelay);break;
            }
          }
          signal.throwIfAborted();job.operation = undefined;job.acknowledged = text;
          job.value = {...job.value,base:saved,error:undefined,remote:undefined};
          if (this.creating === job) this.creating = undefined;
        } catch (error) {
          if (!signal.aborted) job.value = {...job.value,error};
          if (!signal.aborted && !job.operation && text !== job.value.text) job.timer = setTimeout(() => {void this.flush(job);},this.delay);
          break;
        }
      }
    })().finally(() => {job.running = undefined;job.value = {...job.value,pending:false};if(!signal.aborted)this.publish();});
    return job.running;
  }
  dispose = () => {this.scope.abort(); for(const job of this.jobs.values())clearTimeout(job.timer);this.jobs.clear();this.selected = this.creating = undefined;this.snapshot = {open:false};};
}
