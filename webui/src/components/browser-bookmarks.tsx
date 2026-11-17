import {useEffect,useRef,useState,useSyncExternalStore} from "react";
import {PencilIcon,PlusIcon,SearchIcon,StarIcon,Trash2Icon} from "lucide-react";
import {t} from "@/lib/i18n";
import {browserSaved,type BrowserBookmark,type BrowserPageInfo,type BookmarkPage} from "@/lib/browser-workspace";
import {BookmarkDrafts,bookmarkUrl} from "@/lib/bookmark-drafts";
import {LazyPage} from "@/components/lazy-page";
import {Button} from "@/components/ui/button";
import {Input} from "@/components/ui/input";
import {Field,FieldGroup,FieldLabel} from "@/components/ui/field";
import {Dialog,DialogContent,DialogTitle,DialogFooter} from "@/components/ui/dialog";
import {Alert,AlertDescription} from "@/components/ui/alert";
import {Empty,EmptyHeader,EmptyMedia,EmptyTitle} from "@/components/ui/empty";
import {InputGroup,InputGroupAddon,InputGroupInput} from "@/components/ui/input-group";
import {BrowserSiteIcon} from "./browser-site-icon";

export function BookmarkEditor({drafts}:{drafts:BookmarkDrafts}){
  const {draft,open} = useSyncExternalStore(drafts.subscribe,drafts.getSnapshot);
  if(!draft)return null;
  const {text,base,pending,error,remote} = draft,invalid = Boolean(text.url && !bookmarkUrl(text));
  return <Dialog open={open} onOpenChange={value=>{if(!value)drafts.close();}}><DialogContent className="dl-browser-bookmark-editor" aria-describedby={undefined}>
    <DialogTitle>{t(base?"browser_use.edit_bookmark":"browser_use.new_bookmark")}</DialogTitle>
    <FieldGroup><Field><FieldLabel htmlFor="dl-bookmark-title">{t("browser_use.bookmark_name")}</FieldLabel><Input id="dl-bookmark-title" value={text.title} onChange={event=>drafts.change({...text,title:event.target.value})} autoComplete="off"/></Field>
      <Field data-invalid={invalid||undefined}><FieldLabel htmlFor="dl-bookmark-url">{t("browser_use.address")}</FieldLabel><Input id="dl-bookmark-url" aria-invalid={invalid} value={text.url} onChange={event=>drafts.change({...text,url:event.target.value})} spellCheck={false} autoCapitalize="off" autoComplete="url"/>{invalid&&<span role="alert">{t("browser_use.invalid_bookmark_url")}</span>}</Field></FieldGroup>
    {Boolean(error)&&<Alert variant="destructive"><AlertDescription>{t("browser_use.bookmarks_failed")}</AlertDescription></Alert>}
    {remote&&<Alert><AlertDescription><p>{remote.title}<br/>{remote.url}</p><div className="flex gap-2"><Button variant="outline" onClick={()=>drafts.resolve(true)}>{t("context_composition.use_remote")}</Button><Button variant="outline" onClick={()=>drafts.resolve(false)}>{t("context_composition.keep_local")}</Button></div></AlertDescription></Alert>}
    <DialogFooter>{base&&<Button type="button" variant="ghost" disabled={pending} onClick={()=>void drafts.remove()}><Trash2Icon data-icon="inline-start"/>{t("browser_use.remove_bookmark")}</Button>}<Button type="button" variant="outline" onClick={drafts.close}>{t("common.close")}</Button></DialogFooter>
  </DialogContent></Dialog>;
}
export function BrowserBookmarkButton({page,drafts}:{page?:BrowserPageInfo;drafts:BookmarkDrafts}){
  const [bookmark,setBookmark]=useState<BrowserBookmark|null>(null),[failed,setFailed]=useState(false);
  const url=page?.url;
  useEffect(()=>{
    let live=true;setBookmark(null);
    const load=()=>{if(!url||url==="about:blank")return;void browserSaved<{item:BrowserBookmark|null}>("bookmark",{url}).then(value=>{if(live){setBookmark(value.item);setFailed(false);}}).catch(()=>{if(live)setFailed(true);});};
    load();window.addEventListener("dl-browser-saved-changed",load);return()=>{live=false;window.removeEventListener("dl-browser-saved-changed",load);};
  },[url]);
  useEffect(()=>{function edit(){if(page&&url!=="about:blank")drafts.edit(bookmark??{title:page.title,url:page.url,favicon:page.favicon});}window.addEventListener("dl-browser-bookmark-current",edit);return()=>window.removeEventListener("dl-browser-bookmark-current",edit);},[page,bookmark,url,drafts]);
  return <Button type="button" variant="ghost" size="icon-sm" disabled={!url||url==="about:blank"} aria-label={t(bookmark?"browser_use.edit_bookmark":"browser_use.add_bookmark")} aria-pressed={Boolean(bookmark)} title={t(failed?"browser_use.bookmarks_failed":bookmark?"browser_use.edit_bookmark":"browser_use.add_bookmark")} onClick={()=>drafts.edit(bookmark??{title:page?.title,url,favicon:page?.favicon})}><StarIcon fill={bookmark?"currentColor":"none"}/></Button>;
}
export function BrowserBookmarks({onNavigate,drafts}:{onNavigate(url:string):void;drafts:BookmarkDrafts}){
  const [query,setQuery]=useState(""),[page,setPage]=useState<BookmarkPage>({items:[],next_offset:null}),[failed,setFailed]=useState(false),[revision,setRevision]=useState(0);
  const request=useRef(0);
  const [pending,setPending]=useState(false);
  useEffect(()=>{const update=()=>setRevision(value=>value+1);window.addEventListener("dl-browser-saved-changed",update);return()=>window.removeEventListener("dl-browser-saved-changed",update);},[]);
  useEffect(()=>{const id=++request.current;setPending(true);setPage({items:[],next_offset:null});const timer=setTimeout(()=>{void browserSaved<BookmarkPage>("bookmarks",{query,offset:0}).then(value=>{if(request.current===id){setPage(value);setFailed(false);}}).catch(()=>{if(request.current===id)setFailed(true);}).finally(()=>{if(request.current===id)setPending(false);});},query?100:0);return()=>{++request.current;clearTimeout(timer);};},[query,revision]);
  async function more(signal:AbortSignal){
    if(pending||page.next_offset===null)return;
    const id=++request.current;
    const value=await browserSaved<BookmarkPage>("bookmarks",{query,offset:page.next_offset});
    if(!signal.aborted&&request.current===id)setPage(previous=>({items:[...previous.items,...value.items.filter(item=>!previous.items.some(old=>old.id===item.id))],next_offset:value.next_offset}));
  }

   return <section className="dl-browser-bookmarks"><div className="dl-browser-bookmarks-tools"><InputGroup><InputGroupAddon><SearchIcon/></InputGroupAddon><InputGroupInput aria-label={t("browser_use.search_bookmarks")} placeholder={t("browser_use.search_bookmarks")} value={query} onChange={event=>setQuery(event.target.value)}/></InputGroup><Button variant="outline" onClick={()=>drafts.edit()}><PlusIcon data-icon="inline-start"/>{t("browser_use.new_bookmark")}</Button></div>
    {failed&&<Alert variant="destructive"><AlertDescription>{t("browser_use.bookmarks_failed")}</AlertDescription></Alert>}
    <div className="dl-browser-recent">{page.items.map(item=><div className="dl-browser-history-row" key={item.id}><button type="button" onClick={()=>onNavigate(item.url)}><span className="dl-browser-row-icon"><BrowserSiteIcon src={item.favicon}/></span><span><strong>{item.title}</strong><small>{item.url}</small></span></button><Button variant="ghost" size="icon-sm" aria-label={t("browser_use.edit_bookmark_named",{title:item.title})} onClick={()=>drafts.edit(item)}><PencilIcon/></Button></div>)}</div>
    {!page.items.length&&!failed&&<Empty><EmptyHeader><EmptyMedia variant="icon"><StarIcon/></EmptyMedia><EmptyTitle>{t(query?"browser_use.no_results":"browser_use.no_bookmarks")}</EmptyTitle></EmptyHeader></Empty>}
    {page.next_offset!==null&&<LazyPage key={`${query}:${revision}`} cursor={page.next_offset} onLoad={more} errorMessage={t("browser_use.bookmarks_failed")}/>}</section>;
}
