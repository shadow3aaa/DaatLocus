import { t } from "@/lib/i18n";
import { forwardRef, useEffect, useImperativeHandle, useLayoutEffect, useRef, useState, useSyncExternalStore } from "react";
import { ArrowLeftIcon, BarChart3Icon, DownloadIcon, GlobeIcon, LayersIcon, MonitorIcon, SearchIcon, SettingsIcon, SlidersHorizontalIcon, SunIcon, UserRoundIcon } from "lucide-react";
import { Spinner } from "@/components/ui/spinner";
import { Button } from "@/components/ui/button";
import { InputGroup, InputGroupAddon, InputGroupInput } from "@/components/ui/input-group";
import { ContextSettings } from "@/components/settings/context-settings";
import { InstructionDrafts } from "@/lib/instruction-drafts";
import { macDisplaySettings, phoneDisplaySettings } from "@/lib/native-display-settings";
import { AppearanceSettings } from "@/components/settings/appearance-settings";
import { UsageSettings } from "@/components/settings/usage-settings";
import { ImportSettings } from "@/components/settings/import-settings";
import { getImportCapabilities } from "@/lib/conversation-import";
import { SettingsGroup } from "@/components/settings/structure";
import { AccountEditor } from "@/components/settings/account-editor";
import { ConfigDrafts } from "@/lib/config-drafts";
import type { Preferences } from "@/lib/preferences";
import { ProvidersSettings } from "@/components/settings/providers-settings";
import { errorText, Picker, StatusNote } from "@/components/settings/controls";
import { PhoneUseSettings } from "@/components/settings/phone-use-settings";
import { isAndroid } from "@/lib/mobile";
import { isMacDesktop } from "@/lib/macos-computer-use";
import { MacComputerUseSettings } from "@/components/settings/macos-computer-use-settings";

import { BrowserSettings } from "@/components/settings/browser-settings";
import { WebSearchSettings } from "@/components/settings/websearch-settings";
import { WebSearchPreferences } from "@/lib/websearch";
import { browserSupported } from "@/lib/browser-workspace";

export type SettingsTab = "general" | "personal" | "account" | "usage" | "models" | "import" | "gui" | "browser" | "websearch" | "context";
export type SettingsPageHandle = { close(): void };
const paths: Record<SettingsTab, string> = {general: "general", personal: "appearance", account: "devices", usage: "usage", models: "providers", import: "import", gui: "gui", browser:"browser", websearch:"websearch", context:"context"};
export function settingsPath(tab: SettingsTab) { return `/settings/${paths[tab]}`; }
export function settingsTabFromPath(path: string): SettingsTab | null {
  return (Object.keys(paths) as SettingsTab[]).find(tab => path === settingsPath(tab)) ?? null;
}

export const SettingsPage = forwardRef<SettingsPageHandle, {
  open: boolean; onOpenChange: (open: boolean) => void;
  onActorChanged: (actorId?: string) => void;
  onViewSession(id: string): void;
  preferences: Preferences; onPreferencesChanged: (preferences: Preferences) => void;
  initialTab?: SettingsTab; canManage?: boolean; onTabChange(tab: SettingsTab): void;
}>(function SettingsPage({open, onOpenChange, onActorChanged, onViewSession, preferences, onPreferencesChanged, initialTab = "general", canManage = true, onTabChange}, ref) {
  const [tab, setTab] = useState<SettingsTab>(initialTab);
  const onChanged = useRef(onActorChanged);onChanged.current = onActorChanged;
  const [configDrafts] = useState(()=>new ConfigDrafts(()=>onChanged.current()));
  const {config,pending,error,remote,selection} = useSyncExternalStore(configDrafts.subscribe,configDrafts.getSnapshot);
  useEffect(()=>{if(canManage)configDrafts.start();else configDrafts.dispose();return()=>configDrafts.dispose();},[configDrafts,canManage]);
  const [mobileDetail, setMobileDetail] = useState(false);
  const [accountVisited, setAccountVisited] = useState(initialTab === "account");
  const [guiVisited, setGuiVisited] = useState(initialTab === "gui");
  const [websearchVisited, setWebsearchVisited] = useState(initialTab === "websearch");
  const [searchPreferences] = useState(() => new WebSearchPreferences());
  const [instructionDrafts] = useState(() => new InstructionDrafts());
  const [macDisplay] = useState(macDisplaySettings),[phoneDisplay] = useState(phoneDisplaySettings);
  useEffect(()=>{if(!canManage){macDisplay.dispose();phoneDisplay.dispose();}return()=>{macDisplay.dispose();phoneDisplay.dispose();};},[macDisplay,phoneDisplay,canManage]);
  useEffect(() => {if(canManage)instructionDrafts.start();else instructionDrafts.dispose();return () => instructionDrafts.dispose();}, [instructionDrafts,canManage]);
  const [query, setQuery] = useState("");
  const [importsSupported, setImportsSupported] = useState(false);
  useEffect(() => {
    if (!open || !canManage) return;
    const controller = new AbortController();
    void getImportCapabilities(controller.signal).then(capabilities => {
      if(controller.signal.aborted)return;
      setImportsSupported(capabilities.codex);
      if(!capabilities.codex&&initialTab==="import"){setTab("general");onTabChange("general");}
    }).catch(()=>{if(!controller.signal.aborted){setImportsSupported(false);if(initialTab==="import"){setTab("general");onTabChange("general");}}});
    return ()=>controller.abort();
  }, [open, canManage]);
  const scroll = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => { if (scroll.current) scroll.current.scrollTop = 0; }, [tab]);

  useEffect(() => {
    if (!open) return;
    setQuery("");setMobileDetail(initialTab !== "general");setAccountVisited(initialTab === "account");
  }, [open]);
  useEffect(() => { setTab(canManage ? initialTab : "personal"); if (initialTab === "account") setAccountVisited(true); if (initialTab === "websearch") setWebsearchVisited(true); }, [initialTab, canManage]);
  useEffect(() => {
    if (!open || !canManage || tab !== "models" || config !== null) return;
    const controller = new AbortController();
    void configDrafts.load(controller.signal).catch(()=>{});
    return () => controller.abort();
  }, [open, canManage, tab, config===null]);


  useImperativeHandle(ref, () => ({close: () => onOpenChange(false)}));
  const categories = [
    {id: "general" as const, label: t("settings_page.general"), icon: SettingsIcon, keywords: t("common.language")},
    {id: "personal" as const, label: t("settings_dialog.appearance"), icon: SunIcon, keywords: [t("settings_dialog.theme"), t("settings_dialog.light"), t("settings_dialog.dark"), t("settings_dialog.system"), t("appearance.code_theme"), t("appearance.accent"), t("appearance.interface_size"), t("appearance.content_size"), t("appearance.full_width")].join(" ")},
    ...(canManage ? [
      {id:"context" as const, label:t("context_composition.title"), icon:LayersIcon, keywords:"system prompt AGENTS.md Skills"},
      {id:"websearch" as const, label:t("websearch.title"), icon:SearchIcon, keywords:"OpenCode Tavily Exa Brave Serper Firecrawl Parallel"},
      ...(browserSupported()?[{id:"browser" as const,label:t("browser_settings.title"),icon:GlobeIcon,keywords:[t("browser_use.search_engine"),t("browser_settings.language"),t("browser_settings.zoom")].join(" ")}]:[]),
      ...(importsSupported ? [{id: "import" as const, label: t("imports.title"), icon: DownloadIcon, keywords: "Codex"}] : []),
      {id: "account" as const, label: t("settings_dialog.configuration"), icon: UserRoundIcon, keywords: [t("access_gate.account_name"), t("account_editor.devices"), t("account_editor.connectivity"), t("access_gate.public_connection_service"), t("reset_work.title")].join(" ")},
      ...(isAndroid() || isMacDesktop() ? [{id: "gui" as const, label: t("gui_use.title"), icon: MonitorIcon, keywords: ["Shizuku Root ComputerUse PhoneUse macOS", t("gui_use.advanced"), t("computer_use_settings.resolution")].join(" ")}] : []),
      {id: "usage" as const, label: t("usage_page.title"), icon: BarChart3Icon, keywords: [t("usage_page.history"), t("usage_page.agent_ranking"), t("usage_page.cache_ranking"), t("usage_page.column_used")].join(" ")},
      {id: "models" as const, label: t("providers_settings.providers"), icon: SlidersHorizontalIcon, keywords: [t("composer.models"), t("composer.default_model"), t("provider_editor.api_key")].join(" ")},
    ] : []),
  ];
  const filtered = categories.filter(category => `${category.label} ${category.keywords}`.toLocaleLowerCase().includes(query.trim().toLocaleLowerCase()));
  function selectTab(next: SettingsTab) {setTab(next);setMobileDetail(true);if(next === "account")setAccountVisited(true);if(next === "gui")setGuiVisited(true);if(next === "websearch")setWebsearchVisited(true);onTabChange(next);}
  if (!open) return null;

  return <section className="dl-settings-page" data-mobile-detail={mobileDetail} data-category={tab} aria-label={t("app.settings")}>
    <aside className="dl-settings-sidebar">
      <header data-window-drag-region><Button variant="ghost" size="icon-sm" className="dl-settings-mobile-back" aria-label={t("settings_page.back_to_chat")} onClick={() => onOpenChange(false)}><ArrowLeftIcon /></Button><h1>{t("app.settings")}</h1></header>
      <InputGroup className="dl-settings-search"><InputGroupAddon><SearchIcon /></InputGroupAddon><InputGroupInput type="search" aria-label={t("settings_page.search_settings")} placeholder={t("settings_page.search_placeholder")} value={query} onChange={event => setQuery(event.target.value)} /></InputGroup>
      <nav aria-label={t("settings_dialog.settings_categories")}><p>{t("settings_page.personal")}</p>{filtered.map(category => <Button key={category.id} variant="ghost" className="dl-settings-category" aria-current={tab === category.id ? "page" : undefined} onClick={() => selectTab(category.id)}><category.icon data-icon="inline-start" />{category.label}</Button>)}{!filtered.length && <p role="status">{t("search_dialog.no_results")}</p>}</nav>
    </aside>
    <div ref={scroll} className="dl-settings-scroll">
      <div className="dl-settings-content">
        <header className="dl-settings-page-heading" data-window-drag-region><Button variant="ghost" size="icon-sm" className="dl-settings-mobile-back" aria-label={t("settings_page.back_to_settings")} onClick={() => setMobileDetail(false)}><ArrowLeftIcon /></Button><h1>{categories.find(category => category.id === tab)?.label}</h1></header>
        <div hidden={tab !== "general"}><SettingsGroup>
          <Picker id="dl-client-language" label={t("common.language")} description={t("settings_page.interface_language")} value={preferences.language} options={[{value: "system", label: t("settings_page.detect_language")}, {value: "zh-CN", label: t("common.chinese")}, {value: "en-US", label: t("common.english")}]} onChange={value=>onPreferencesChanged({...preferences,language:value as Preferences["language"]})} />
        </SettingsGroup><details className="mt-6 text-xs text-muted-foreground"><summary>{t("settings_page.third_party_notices")}</summary><p className="mt-2"><a href="https://github.com/winfsp/winfsp" target="_blank" rel="noreferrer">{t("settings_page.winfsp_notice")}</a></p></details></div>
        <div hidden={tab !== "personal"}><AppearanceSettings preferences={preferences} onChange={onPreferencesChanged} /></div>
        {canManage && tab === "context" && <ContextSettings drafts={instructionDrafts} />}
        {canManage && <div hidden={tab !== "websearch"}>{websearchVisited && <WebSearchSettings preferences={searchPreferences} />}</div>}
        {canManage && browserSupported() && tab==="browser" && <BrowserSettings/>}
        {canManage && importsSupported && <div hidden={tab !== "import"}><ImportSettings onViewSession={onViewSession} /></div>}
        {canManage&&<div hidden={tab !== "account"}>{accountVisited && <AccountEditor onChanged={()=>onActorChanged()}/>}</div>}
        {canManage && (isAndroid() || isMacDesktop()) && <div hidden={tab !== "gui"}>{(guiVisited || initialTab === "gui") && (isAndroid() ? <PhoneUseSettings settings={phoneDisplay} active={tab === "gui"} /> : <MacComputerUseSettings settings={macDisplay} active={tab === "gui"} />)}</div>}

        {canManage && <div hidden={tab !== "usage"}>{tab === "usage" && <UsageSettings />}</div>}
        {canManage ? <div hidden={tab !== "models"}>
          <StatusNote text={error ? errorText(error) : null} error />
          {pending && <Spinner />}
          {remote && <div role="status"><p>{t("providers_settings.conflict")}</p><Button variant="outline" onClick={()=>configDrafts.resolve(true)}>{t("context_composition.use_remote")}</Button><Button onClick={()=>configDrafts.resolve(false)}>{t("context_composition.keep_local")}</Button></div>}
          {!config ? <div className="dl-settings-loading" role="status"><Spinner />{t("settings_dialog.loading_configuration")}</div> : <ProvidersSettings key={selection} config={config} onChange={configDrafts.change} onProviderChange={configDrafts.provider} />}
        </div> : null}
      </div>
    </div>
  </section>;
});
