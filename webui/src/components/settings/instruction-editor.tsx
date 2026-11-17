import { lazy, Suspense, useEffect, useSyncExternalStore } from "react";
import { ArrowLeftIcon, XIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Spinner } from "@/components/ui/spinner";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Field, FieldGroup, FieldLabel } from "@/components/ui/field";
import { t } from "@/lib/i18n";
import { layerError } from "@/lib/system-prompt";
import { validInstruction, type InstructionDrafts } from "@/lib/instruction-drafts";

const MarkdownEditor = lazy(() => import("./markdown-editor"));
const subscribe = (listener: () => void) => { const media = matchMedia("(max-width:767px)"); media.addEventListener("change", listener); return () => media.removeEventListener("change", listener); };

export function InstructionEditor({drafts}: {drafts: InstructionDrafts}) {
  const narrow = useSyncExternalStore(subscribe, () => matchMedia("(max-width:767px)").matches, () => false);
  const {draft} = useSyncExternalStore(drafts.subscribe,drafts.getSnapshot);
  const {text,base,pending,error,remote,conflict} = draft!;
  useEffect(() => {
    const escape = (event: KeyboardEvent) => {if(event.key === "Escape"){event.preventDefault();drafts.close();}};
    if (narrow) window.addEventListener("keydown",escape);
    return () => window.removeEventListener("keydown",escape);
  },[narrow,drafts]);
  const title = t(base ? "context_composition.edit_layer" : "context_composition.new_layer");
  const invalid = Boolean(text.name || text.content) && !validInstruction(text);
  const body = <>
    <header className="dl-instruction-editor-heading">
      <Button autoFocus={narrow} variant="ghost" size="icon" aria-label={t("common.close")} onClick={drafts.close}>{narrow ? <ArrowLeftIcon /> : <XIcon />}</Button>
      {narrow ? <h2>{title}</h2> : <DialogTitle>{title}</DialogTitle>}
      {pending && <Spinner />}
    </header>
    {(error || invalid) && <Alert variant="destructive"><AlertDescription>{invalid ? t("context_composition.invalid_file") : conflict ? t("context_composition.conflict") : layerError(error)}</AlertDescription></Alert>}
    {conflict && remote && <Alert><AlertDescription>
      <details><summary>{t("context_composition.remote_version")}: {remote.name}</summary><pre className="whitespace-pre-wrap">{remote.content}</pre></details>
      <div className="flex gap-2"><Button variant="outline" onClick={() => drafts.resolve(true)}>{t("context_composition.use_remote")}</Button><Button variant="outline" onClick={() => drafts.resolve(false)}>{t("context_composition.keep_local")}</Button></div>
    </AlertDescription></Alert>}
    <FieldGroup><Field data-invalid={invalid || undefined}><FieldLabel htmlFor="dl-instruction-name" className="sr-only">{t("context_composition.file_name")}</FieldLabel><Input id="dl-instruction-name" aria-invalid={invalid || undefined} value={text.name} placeholder={t("context_composition.name_placeholder")} onChange={event => drafts.change({...text,name:event.target.value})} /></Field></FieldGroup>
    <Suspense fallback={<div className="dl-settings-loading"><Spinner /></div>}><MarkdownEditor value={text.content} onChange={content => drafts.change({...text,content})} /></Suspense>
  </>;
  return narrow ? <section className="dl-instruction-editor-page" aria-label={title}>{body}</section> : <Dialog open onOpenChange={open => {if(!open)drafts.close();}}><DialogContent className="dl-instruction-editor-dialog" showCloseButton={false} aria-describedby={undefined}>{body}</DialogContent></Dialog>;
}
