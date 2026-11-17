import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { ActorApiError, subscribeCatalogEvents, type SessionSummary } from "@/lib/actor-api";
import { listSessions } from "@/lib/session-api";
import { getDevices, type Device } from "@/lib/stage-api";
import { conversationDevice } from "@/lib/conversation-links";
import { recoverRead } from "@/lib/read-recovery";
import { applySessionEvent, compareSessions, nextSessionSource, sessionCursorKey, upsertSession, visibleSessions, type SessionSource } from "@/lib/session-list";

const PAGE = 30;

async function onlineDevices(signal: AbortSignal): Promise<Device[]> {
  const devices: Device[] = [];
  let after: string | undefined;
  do {
    const page = await getDevices({after, signal});
    devices.push(...page.items);
    after = page.next_cursor ?? undefined;
  } while (after);
  const local = conversationDevice();
  return devices.filter(device => device.stage_id !== local && device.connection.status === "online");
}

/**
 * Sessions of every reachable account device, merged by last activity. Each
 * device streams its own catalog while the list is active.
 */
export function useSessionList(archived: boolean, active: boolean, onAccessRevoked: () => void) {
  const [sources, setSources] = useState<SessionSource[]>([]);
  const [loading, setLoading] = useState(true);
  const [discovering, setDiscovering] = useState(true);
  const [failed, setFailed] = useState(false);
  const [deviceListFailed, setDeviceListFailed] = useState(false);
  const [revision, setRevision] = useState(0);
  const revoked = useRef(onAccessRevoked);
  revoked.current = onAccessRevoked;
  const scope = useRef<AbortController | null>(null);
  const shown = useRef(archived);
  const denied = (error: unknown) => { if (error instanceof ActorApiError && [401, 403, 410].includes(error.status)) { revoked.current(); return true; } return false; };

  useEffect(() => {
    if (!active) return;
    const controller = new AbortController();
    scope.current = controller;
    const signal = controller.signal;
    if (shown.current !== archived) { shown.current = archived; setSources([]); }
    setLoading(true); setFailed(false); setDiscovering(true);
    const replace = (stage: string | null, change: (source: SessionSource) => SessionSource) =>
      setSources(old => old.map(source => source.stage === stage ? change(source) : source));
    let resyncTimer: ReturnType<typeof setTimeout> | undefined;
    const resync = () => { clearTimeout(resyncTimer); resyncTimer = setTimeout(() => setRevision(value => value + 1), 300); };
    function stream(stage: string | null, after: number) {
      void subscribeCatalogEvents({after, signal,
        onEvent: record => replace(stage, source => applySessionEvent(source, record.event, archived)),
        onAccessRevoked: () => revoked.current(),
        onResync: resync,
      }, stage ?? undefined).catch(error => { if (!signal.aborted) denied(error); });
    }
    async function load(stage: string | null, label: string | null) {
      try {
        const page = await recoverRead(() => listSessions({archived, limit: PAGE, stage: stage ?? undefined, signal}), signal, error => {
          if (!denied(error)) { if (stage === null) setFailed(true); else replace(stage, source => ({...source, failed: true})); }
        });
        const source = {stage, label, items: page.items, next: page.next_cursor, failed: false};
        setSources(old => [...old.filter(item => item.stage !== stage), source]);
        if (stage === null) setFailed(false);
        stream(stage, page.event_cursor ?? 0);
      } catch (error) { if (!signal.aborted) denied(error); }
      finally { if (stage === null && !signal.aborted) setLoading(false); }
    }
    void load(null, null);
    void recoverRead(() => onlineDevices(signal), signal, error => { if (!denied(error)) { setDeviceListFailed(true); setDiscovering(false); } }).then(devices => {
      setDeviceListFailed(false); setDiscovering(false);
      setSources(old => old.filter(source => source.stage === null || devices.some(device => device.stage_id === source.stage)));
      for (const device of devices) {
        setSources(old => old.some(source => source.stage === device.stage_id) ? old : [...old, {stage: device.stage_id, label: device.label, items: [], next: null, failed: false, loading: true}]);
        void load(device.stage_id, device.label);
      }
    }).catch(error => { if (!signal.aborted) denied(error); });
    return () => { controller.abort(); clearTimeout(resyncTimer); };
  }, [archived, active, revision]);

  const more = useCallback(async (signal: AbortSignal) => {
    const source = nextSessionSource(sources);
    if (!source?.next || !scope.current) return;
    const combined = AbortSignal.any([signal, scope.current.signal]);
    try {
      const page = await listSessions({archived, after: source.next, limit: PAGE, stage: source.stage ?? undefined, signal: combined});
      if (combined.aborted) return;
      setSources(old => old.map(item => item.stage === source.stage && item.next === source.next
        ? {...item, items: [...item.items, ...page.items.filter(session => !item.items.some(old => old.id === session.id))].sort(compareSessions), next: page.next_cursor}
        : item));
    } catch (error) {
      if (!combined.aborted) { denied(error); throw error; }
    }
  }, [sources, archived]);

  /** Apply a summary returned by a session mutation before its catalog event arrives. */
  const update = useCallback((stage: string | null, session: SessionSummary) =>
    setSources(old => old.map(source => source.stage === stage ? upsertSession(source, session, archived) : source)), [archived]);
  const remove = useCallback((stage: string | null, id: string) =>
    setSources(old => old.map(source => source.stage === stage ? {...source, items: source.items.filter(item => item.id !== id)} : source)), []);

  const entries = useMemo(() => visibleSessions(sources), [sources]);
  return {
    entries: discovering ? [] : entries, loading: loading || discovering || sources.some(source => source.loading && !source.failed), failed, more, update, remove,
    hasMore: nextSessionSource(sources) !== null,
    cursor: sessionCursorKey(sources),
    unavailable: sources.filter(source => source.failed).length + Number(deviceListFailed),
  };
}
