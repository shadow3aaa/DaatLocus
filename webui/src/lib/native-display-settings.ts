import { recoverRead } from "./read-recovery";
import { getComputerUseStatus, configureComputerUseDisplay, validMacDisplay } from "./macos-computer-use";
import { getPhoneUseStatus, configurePhoneUseDisplay } from "./phone-use";
import { validPhoneUseDisplay } from "./phone-use-display";
import { useEffect, useSyncExternalStore } from "react";

type Text<D> = {[K in keyof D]: string};
export class NativeDisplaySettings<D extends Record<string,number>, S extends {display:D}> {
  private state: {status:S|null;draft:Text<D>|null;pending:boolean;error?:unknown;readError?:unknown} = {status:null,draft:null,pending:false};
  private listeners = new Set<() => void>();
  private scope = new AbortController();
  private timer?: ReturnType<typeof setTimeout>;
  private attempted?: Text<D>;
  private acknowledged?: Text<D>;
  private revision = 0;
  private reading?: {signal:AbortSignal;promise:Promise<void>};
  constructor(private api:{read():Promise<S>;write(value:D):Promise<S>;valid(value:D):boolean},private delay = 450) {}
  subscribe = (listener:()=>void) => {this.listeners.add(listener);return()=>{this.listeners.delete(listener);};};
  getSnapshot = () => this.state;
  private publish(patch:Partial<typeof this.state>) {this.state = {...this.state,...patch};for(const listener of this.listeners)listener();}
  start = () => {if(this.scope.signal.aborted)this.scope = new AbortController();};
  private accept(status:S, submitted?:Text<D>) {
    const draft = Object.fromEntries(Object.entries(status.display).map(([key,value])=>[key,String(value)])) as Text<D>;
    if(!this.state.draft || this.state.draft === submitted || this.state.draft === this.acknowledged) {this.acknowledged = this.attempted = draft;this.publish({status,draft});}
    else this.publish({status});
  }
  valid = () => Boolean(this.state.draft && this.api.valid(this.numbers(this.state.draft)));
  private numbers(text:Text<D>) {return Object.fromEntries(Object.entries(text).map(([key,value])=>[key,Number(value)])) as D;}
  change = (key:keyof D,value:string) => {
    this.publish({draft:{...this.state.draft!,[key]:value},error:undefined});clearTimeout(this.timer);
    this.timer = setTimeout(()=>{void this.flush();},this.delay);
  };
  private flush() {
    const draft = this.state.draft;
    if(this.state.pending || !draft || draft === this.attempted || !this.valid())return;
    this.attempted = draft;
    return this.run(()=>this.api.write(this.numbers(draft)),draft);
  }
  run = async (effect:()=>Promise<S>, submitted?:Text<D>) => {
    if(this.state.pending || this.scope.signal.aborted)return;
    const signal = this.scope.signal;this.revision++;this.publish({pending:true,error:undefined});
    try {const status = await effect();if(!signal.aborted)this.accept(status,submitted);}
    catch(error) {if(!signal.aborted)this.publish({error});}
    finally {
      if(!signal.aborted) {
        this.publish({pending:false});
        // A newer edit is a new candidate, never a replay of the failed invocation.
        if(this.state.draft !== this.attempted)this.timer = setTimeout(()=>{void this.flush();},this.delay);
      }
    }
  };
  refresh = (caller:AbortSignal):Promise<void> => {
    if(this.state.pending)return Promise.resolve();
    if(this.reading && !this.reading.signal.aborted)return this.reading.promise;
    const signal = AbortSignal.any([caller,this.scope.signal]), revision = this.revision;
    const promise = (async()=>{try {
      const status = await recoverRead(this.api.read,signal,readError=>{if(revision === this.revision)this.publish({readError});});
      if(revision === this.revision && !this.state.pending){this.accept(status);this.publish({readError:undefined});}
    } catch {}finally{if(this.reading?.signal === signal)this.reading = undefined;}})();
    this.reading = {signal,promise};return promise;
  };
  dispose = () => {this.scope.abort();clearTimeout(this.timer);this.publish({pending:false});};
}
export const macDisplaySettings = () => new NativeDisplaySettings({read:getComputerUseStatus,write:configureComputerUseDisplay,valid:validMacDisplay});
export const phoneDisplaySettings = () => new NativeDisplaySettings({read:getPhoneUseStatus,write:configurePhoneUseDisplay,valid:validPhoneUseDisplay});
export function useNativeDisplaySettings<D extends Record<string,number>, S extends {display:D}>(settings:NativeDisplaySettings<D,S>,active:boolean,poll:boolean) {
  const state = useSyncExternalStore(settings.subscribe,settings.getSnapshot);
  useEffect(()=>{
    if(!active || state.pending)return;
    settings.start();
    const controller = new AbortController();
    const refresh = () => {if(document.visibilityState !== "hidden")void settings.refresh(controller.signal);};
    refresh();window.addEventListener("focus",refresh);document.addEventListener("visibilitychange",refresh);
    const timer = poll ? setInterval(refresh,1500) : undefined;
    return()=>{controller.abort();clearInterval(timer);window.removeEventListener("focus",refresh);document.removeEventListener("visibilitychange",refresh);};
  },[settings,active,state.pending,poll]);
  return state;
}
