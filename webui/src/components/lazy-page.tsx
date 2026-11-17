import { useEffect, useRef, useState, type RefObject } from "react";
import { recoverRead } from "@/lib/read-recovery";
import { Spinner } from "@/components/ui/spinner";

// Mount only inside visible content. Each visible boundary consumes one
// cursor; the next page is observed again after React has laid out its content.
export function pageScrollRoot(node: HTMLElement): HTMLElement | null {
  for (let parent = node.parentElement; parent; parent = parent.parentElement) {
    if (/(auto|scroll|overlay)/.test(getComputedStyle(parent).overflowY)) return parent;
  }
  return null;
}
export function LazyPage({ cursor, onLoad, errorMessage, scrollRoot, enabled = true }: { cursor: number | string; onLoad(signal: AbortSignal): Promise<unknown>; errorMessage: string; scrollRoot?: RefObject<HTMLElement | null>; enabled?: boolean }) {
  const boundary = useRef<HTMLDivElement>(null);
  const load = useRef(onLoad);
  load.current = onLoad;
  const [loading, setLoading] = useState(false);
  const [failed, setFailed] = useState(false);
  const [visibilityVersion, setVisibilityVersion] = useState(0);
  useEffect(() => {
    const node = boundary.current;
    if (!node || !enabled) return;
    const controller = new AbortController();
    let requested = false;
    let visible = false;
    let attempt: AbortController | undefined;
    setLoading(false);
    setFailed(false);
    function start() {
      if (!visible || requested || attempt || controller.signal.aborted) return;
      attempt = new AbortController();
      const signal = AbortSignal.any([controller.signal, attempt.signal]);
      setLoading(true);
      void recoverRead(() => load.current(signal), signal, () => setFailed(true)).then(() => { requested = true; setFailed(false); observer.disconnect(); }).catch(() => { if (!signal.aborted) requested = true; }).finally(() => {
        attempt = undefined;
        if (!controller.signal.aborted) { setLoading(false); if(signal.aborted&&visible)setVisibilityVersion(value=>value+1); }
      });
    }
    const observer = new IntersectionObserver(entries => {
      visible = entries.some(entry => entry.isIntersecting);
      if (!visible) attempt?.abort();
      else start();
    }, { root: scrollRoot?.current ?? pageScrollRoot(node), rootMargin: "160px 0px" });
    observer.observe(node);
    return () => { observer.disconnect(); controller.abort(); };
  }, [cursor, scrollRoot, enabled, visibilityVersion]);
  return <div ref={boundary} data-lazy-page className="min-h-px" aria-busy={loading}>
    {loading && <div className="flex justify-center py-2"><Spinner /></div>}
    {failed && <div className="dl-client-error" role="alert">{errorMessage}</div>}
  </div>;
}
