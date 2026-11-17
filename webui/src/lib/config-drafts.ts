import { getConfig, previewConfig, saveConfig, type ConfigSnapshot, type ProviderConfig, type SetupConfigRequest } from "./actor-api";
import { recoverRead } from "./read-recovery";

const identify = (config: ConfigSnapshot): ConfigSnapshot => ({...config,providers:config.providers.map(provider=>provider.draft_id ? provider : {...provider,draft_id:crypto.randomUUID()})});
export class ConfigDrafts {
  private state: {config:ConfigSnapshot|null;pending:boolean;selection:number;error?:unknown;remote?:ConfigSnapshot} = {config:null,pending:false,selection:0};
  private acknowledged = "";
  private listeners = new Set<()=>void>();
  private scope = new AbortController();
  private timer?: ReturnType<typeof setTimeout>;
  private running?: Promise<void>;
  constructor(private changed:()=>void,private api = {read:getConfig,preview:previewConfig,write:saveConfig},private delay = 450) {}
  subscribe = (listener:()=>void) => {this.listeners.add(listener);return()=>{this.listeners.delete(listener);};};
  getSnapshot = () => this.state;
  start = () => {if(this.scope.signal.aborted)this.scope = new AbortController();};
  private publish(change:Partial<typeof this.state>) {this.state = {...this.state,...change};for(const listener of this.listeners)listener();}
  async load(signal:AbortSignal) {
    signal = AbortSignal.any([signal,this.scope.signal]);
    const value = await recoverRead(()=>this.api.read({signal}),signal,error=>this.publish({error}));
    if(signal.aborted || this.state.config)return;
    const config = identify(value);this.acknowledged = JSON.stringify(config);this.publish({config,error:undefined});
  }
  change = (value:SetupConfigRequest) => {
    const config = identify({...value,revision:this.state.config!.revision});
    this.publish({config,...(!this.state.remote ? {error:undefined} : {})});
    clearTimeout(this.timer);this.timer = setTimeout(()=>{void this.flush();},this.delay);
  };
  provider = (id:string,change:Partial<ProviderConfig>,expected?:ProviderConfig) => {
    const config = this.state.config, current = config?.providers.find(item=>item.draft_id === id);
    if(!config || !current || expected && ["kind","name","codex_auth_method","github_auth_method","opencode_auth_method","codex_auth_file","api_key"].some(key=>current[key as keyof ProviderConfig] !== expected[key as keyof ProviderConfig]))return;
    const next = {...current,...change};
    this.change({...config,providers:config.providers.map(item=>item === current ? next : item),models:config.models.map(model=>model.provider_name === current.name ? {...model,provider_name:next.name} : model)});
  };
  resolve = (useRemote:boolean) => {
    const remote = this.state.remote!;
    const config = useRemote ? identify(remote) : {...this.state.config!,revision:remote.revision};
    this.acknowledged = useRemote ? JSON.stringify(config) : "";
    this.publish({config,remote:undefined,error:undefined,selection:this.state.selection + Number(useRemote)});if(!useRemote)void this.flush();
  };
  private flush():Promise<void> {
    clearTimeout(this.timer);
    if(this.running)return this.running;
    const signal = this.scope.signal;
    this.running = (async()=>{
      while(!signal.aborted && !this.state.remote && this.state.config && JSON.stringify(this.state.config) !== this.acknowledged) {
        const sent = this.state.config;
        if(sent.models.some(model=>!model.name.trim() || !model.model_id.trim() || Object.values(model.number_text ?? {}).some(text=>text !== "" && !Number.isFinite(Number(text)))))break;
        this.publish({pending:true,error:undefined});
        try {
          let preview:Awaited<ReturnType<typeof previewConfig>>;
          try {preview = await this.api.preview(sent,{signal});}
          catch(error) {
            if((error as {status?:number}).status === 409) {
              const remote = await recoverRead(()=>this.api.read({signal}),signal);
              if(!signal.aborted)this.publish({remote});
            }
            throw error;
          }
          signal.throwIfAborted();
          let saved:ConfigSnapshot;
          try {saved = await this.api.write(sent,{signal});}
          catch(error) {
            this.publish({error});
            const remote = await recoverRead(()=>this.api.read({signal}),signal);
            signal.throwIfAborted();
            if(remote.revision !== preview.candidate_revision){this.publish({remote});throw error;}
            saved = remote;
          }
          signal.throwIfAborted();
          const bind = (value:ConfigSnapshot):ConfigSnapshot => ({...value,revision:saved.revision,providers:value.providers.map(provider=>{
            const index = sent.providers.findIndex(item=>item.draft_id === provider.draft_id), original = sent.providers[index];
            const stored = original && saved.providers.find(item=>item.name === preview.provider_names[index] && item.kind === original.kind);
            if(!stored || original!.kind !== provider.kind)return provider;
            const api_key = provider.api_key === original!.api_key ? null : provider.api_key;
            return provider.credential_name === stored.name && provider.credential_configured === stored.credential_configured && provider.api_key === api_key ? provider : {...provider,credential_name:stored.name,credential_configured:stored.credential_configured,api_key};
          })});
          this.acknowledged = JSON.stringify(bind(sent));
          this.publish({config:bind(this.state.config!),error:undefined});this.changed();
        } catch(error) {if(!signal.aborted){this.publish({error});if(this.state.config !== sent && !this.state.remote)this.timer = setTimeout(()=>{void this.flush();},this.delay);}break;}
      }
    })().finally(()=>{if(signal === this.scope.signal){this.running = undefined;if(!signal.aborted)this.publish({pending:false});}});
    return this.running;
  }
  dispose = () => {this.scope.abort();clearTimeout(this.timer);this.running = undefined;this.state = {config:null,pending:false,selection:0};this.acknowledged = "";};
}
