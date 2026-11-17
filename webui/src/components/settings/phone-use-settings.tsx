import { useState } from "react";
import { t } from "@/lib/i18n";
import { configurePhoneUse, type PhoneUseMethod } from "@/lib/phone-use";
import { phoneDisplaySettings, useNativeDisplaySettings } from "@/lib/native-display-settings";
import { ChevronDownIcon } from "lucide-react";
import { Input } from "@/components/ui/input";
import { CollapsibleContent } from "@/components/ui/collapsible";
import { Button } from "@/components/ui/button";
import { Switch } from "@/components/ui/switch";
import { Spinner } from "@/components/ui/spinner";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { errorText, StatusNote } from "./controls";
import { SettingsGroup, SettingsRow } from "./structure";
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";

export function PhoneUseSettings({settings,active}: {settings:ReturnType<typeof phoneDisplaySettings>;active:boolean}) {
  const [dialog,setDialog] = useState(false),[advanced,setAdvanced] = useState(false);
  const [method,setMethod] = useState<PhoneUseMethod>("shizuku");
  const {status,draft,pending,error,readError} = useNativeDisplaySettings(settings,active,dialog);
  const invalid = Boolean(draft && !settings.valid());
  async function update(enabled:boolean,selected = status?.method ?? method) {
    setMethod(selected);
    await settings.run(()=>configurePhoneUse(enabled,selected));
    if(!settings.getSnapshot().error)setDialog(false);
  }
  return <>
    {!dialog && <StatusNote text={error || readError ? errorText(error ?? readError) : null} error />}
    <SettingsGroup><SettingsRow id="dl-phone-use-enabled" label={t("gui_use.enable")} description={t("gui_use.scope")}>
      {pending && <Spinner />}
      <Switch id="dl-phone-use-enabled" checked={status?.enabled ?? false} disabled={pending || !status} onCheckedChange={value=>{if(value){setMethod(status?.method ?? "shizuku");setDialog(true);}else void update(false);}} />
    </SettingsRow></SettingsGroup>
    {status?.enabled && status.state !== "ready" && <p role="status" className="dl-settings-caption">{t(`phone_use.${pending ? "connecting" : status.state}`)}</p>}
    {status?.enabled && <p className="dl-settings-caption">{t("phone_use.disable_effect")}</p>}
    {status?.enabled && status.state !== "ready" && status.state !== "unsupported" && <Button variant="outline" disabled={pending} onClick={()=>setDialog(true)}>{t("phone_use.authorize")}</Button>}
    <section aria-busy={pending}>
      <Button variant="ghost" className="dl-settings-disclosure" aria-expanded={advanced} aria-controls="dl-phone-use-advanced" onClick={()=>setAdvanced(!advanced)}>{t("gui_use.advanced")}<ChevronDownIcon data-icon="inline-end" /></Button>
      <div id="dl-phone-use-advanced"><CollapsibleContent open={advanced} className="dl-settings-advanced">
        <p className="dl-settings-caption">{t("phone_use.display_effect")}</p>
        <SettingsGroup>{(["width","height","density"] as const).map(key=><SettingsRow key={key} id={`dl-phone-use-${key}`} label={t(`phone_use.${key}`)} invalid={invalid}>
          <Input id={`dl-phone-use-${key}`} type="number" inputMode="numeric" min={key === "density" ? 80 : 256} max={key === "density" ? 640 : 4096} step={1} value={draft?.[key] ?? ""} disabled={!status} aria-invalid={invalid || undefined} onChange={event=>settings.change(key,event.target.value)} />
        </SettingsRow>)}</SettingsGroup>
        <StatusNote text={invalid ? t("phone_use.display_invalid") : null} error />
      </CollapsibleContent></div>
    </section>
    <Dialog open={active && dialog} onOpenChange={setDialog}><DialogContent>
      <DialogHeader><DialogTitle>{t("phone_use.authorize")}</DialogTitle><DialogDescription>{t("phone_use.choose_method")}</DialogDescription></DialogHeader>
      <StatusNote text={error ? errorText(error) : null} error />
      <ToggleGroup id="dl-phone-use-method" type="single" aria-label={t("phone_use.method")} value={pending ? method : ""} disabled={pending} onValueChange={value=>{if(value)void update(true,value as PhoneUseMethod);}}>
        <ToggleGroupItem value="shizuku">{t("phone_use.methods.shizuku")}</ToggleGroupItem><ToggleGroupItem value="root">{t("phone_use.methods.root")}</ToggleGroupItem>
      </ToggleGroup>
      {pending && <p role="status" className="flex items-center gap-2"><Spinner />{t("phone_use.connecting")}</p>}
      {status?.enabled && status.state !== "ready" && <p role="status">{t(`phone_use.${status.state}`)}</p>}
    </DialogContent></Dialog>
  </>;
}
