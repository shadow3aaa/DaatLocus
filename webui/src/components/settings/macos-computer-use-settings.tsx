import { useEffect, useRef, useState } from "react";
import { ChevronDownIcon } from "lucide-react";
import { Input } from "@/components/ui/input";
import { CollapsibleContent } from "@/components/ui/collapsible";
import { t } from "@/lib/i18n";
import { configureComputerUse, getComputerUseStatus, requestComputerUsePermission } from "@/lib/macos-computer-use";
import { macDisplaySettings, useNativeDisplaySettings } from "@/lib/native-display-settings";
import { Button } from "@/components/ui/button";
import { Switch } from "@/components/ui/switch";
import { Spinner } from "@/components/ui/spinner";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Field, FieldContent, FieldDescription, FieldGroup, FieldTitle } from "@/components/ui/field";
import { SettingsGroup, SettingsRow } from "./structure";
import { errorText, Picker, StatusNote } from "./controls";

export function MacComputerUseSettings({settings,active}: {settings:ReturnType<typeof macDisplaySettings>;active:boolean}) {
  const [dialog,setDialog] = useState(false),[advanced,setAdvanced] = useState(false);
  const continuation = useRef(false);
  const {status,draft,pending,error,readError} = useNativeDisplaySettings(settings,active,dialog && continuation.current);
  const authorized = Boolean(status?.accessibility && status.screen_recording), ready = authorized && Boolean(status?.display_ready);
  const visibleDialog = active && dialog && !ready;
  const invalid = Boolean(draft && !settings.valid());
  useEffect(()=>{
    if(!active || pending || !continuation.current || !status?.enabled || !authorized || !status.display_supported)return;
    continuation.current = false;
    if(!status.display_ready)void settings.run(()=>configureComputerUse(true));
  },[active,pending,status,authorized,settings]);
  async function configure(enabled:boolean) {
    continuation.current = false;
    await settings.run(()=>configureComputerUse(enabled));
    const actual = settings.getSnapshot().status;
    if(enabled && !settings.getSnapshot().error && actual && (!actual.accessibility || !actual.screen_recording)){continuation.current = true;setDialog(true);}
  }
  async function authorize(kind:"accessibility"|"screen_recording") {
    continuation.current = true;
    await settings.run(async()=>{await requestComputerUsePermission(kind);return getComputerUseStatus();});
  }
  return <>
    {!visibleDialog && <StatusNote text={error || readError ? errorText(error ?? readError) : null} error />}
    <SettingsGroup><SettingsRow id="dl-computer-use-enabled" label={t("gui_use.enable")} description={t("gui_use.scope")}>
      {pending && <Spinner />}<Switch id="dl-computer-use-enabled" checked={status?.enabled ?? false} disabled={pending || !status} onCheckedChange={value=>{void configure(value);}} />
    </SettingsRow></SettingsGroup>
    {status?.enabled && !ready && <p role="status" className="dl-settings-caption">{t(!status.display_supported ? "macos_computer_use.display_unsupported" : authorized ? "computer_use_settings.unavailable" : "macos_computer_use.permission_required")}</p>}
    {status?.enabled && !authorized && <Button variant="outline" disabled={pending} onClick={()=>{continuation.current = true;setDialog(true);}}>{t("macos_computer_use.finish_authorization")}</Button>}
    <section aria-busy={pending}>
      <Button variant="ghost" className="dl-settings-disclosure" aria-expanded={advanced} aria-controls="dl-macos-display-advanced" onClick={()=>setAdvanced(!advanced)}>{t("gui_use.advanced")}<ChevronDownIcon data-icon="inline-end" /></Button>
      <div id="dl-macos-display-advanced"><CollapsibleContent open={advanced} className="dl-settings-advanced">
        <p className="dl-settings-caption">{t("computer_use_settings.display_effect")}</p>
        <SettingsGroup>{(["width","height"] as const).map(key=><SettingsRow key={key} id={`dl-macos-display-${key}`} label={t(`phone_use.${key}`)} invalid={invalid}>
          <Input id={`dl-macos-display-${key}`} type="number" inputMode="numeric" min={256} max={4096} step={1} aria-invalid={invalid || undefined} value={draft?.[key] ?? ""} disabled={!status} onChange={event=>settings.change(key,event.target.value)} />
        </SettingsRow>)}<Picker id="dl-macos-display-scale" label={t("macos_computer_use.scale")} value={draft?.scale ?? "1"} disabled={!status} options={[{value:"1",label:"1×"},{value:"2",label:"2×"}]} onChange={value=>settings.change("scale",value)} /></SettingsGroup>
        <StatusNote text={invalid ? t("macos_computer_use.display_invalid") : null} error />
      </CollapsibleContent></div>
    </section>
    <Dialog open={visibleDialog} onOpenChange={setDialog}><DialogContent>
      <DialogHeader><DialogTitle>{t("gui_use.enable")}</DialogTitle><DialogDescription>{t("macos_computer_use.permission_description")}</DialogDescription></DialogHeader>
      <StatusNote text={error ? errorText(error) : null} error />
      <FieldGroup>{(["accessibility","screen_recording"] as const).map(kind=><Field key={kind} orientation="horizontal" aria-labelledby={`dl-computer-use-${kind}`}>
        <FieldContent><FieldTitle id={`dl-computer-use-${kind}`}>{t(`macos_computer_use.${kind}`)}</FieldTitle><FieldDescription>{t(`macos_computer_use.${kind}_description`)}</FieldDescription></FieldContent>
        <Button variant="outline" className="shrink-0" disabled={pending || status?.[kind]} onClick={()=>{void authorize(kind);}}>{status?.[kind] ? t("macos_computer_use.granted") : t("macos_computer_use.authorize")}</Button>
      </Field>)}</FieldGroup><p className="dl-settings-caption">{t("macos_computer_use.restart_hint")}</p>
    </DialogContent></Dialog>
  </>;
}
