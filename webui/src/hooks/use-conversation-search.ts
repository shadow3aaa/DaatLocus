import { useEffect, useMemo, useSyncExternalStore } from "react";
import { ConversationSearch } from "@/lib/conversation-search";

export function useConversationSearch(actor: string, query: string, enabled: boolean) {
  const search = useMemo(() => new ConversationSearch(actor), [actor]);
  const state = useSyncExternalStore(search.subscribe, search.getSnapshot, search.getSnapshot);
  const term = enabled ? query.trim() : "";
  useEffect(() => {
    if (!term) { void search.search(""); return; }
    const timer = setTimeout(() => { void search.search(term); }, 200);
    return () => { clearTimeout(timer); search.cancel(); };
  }, [search, term]);
  const ready = state.query === term && !state.pending;
  return { ...state, ready, busy: Boolean(term) && !ready, more: (signal: AbortSignal) => search.more(signal) };
}
