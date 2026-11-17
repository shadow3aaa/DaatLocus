import { systemPromptRoute } from "./system-prompt";
import { examplesForScene } from "./tool-showcase";
import { prepareToolPreviewRead, liveToolResult } from "./tool-showcase-state";
import { toolPreviewControls } from "./tool-preview-controls";
import { acceptCoreMotionInput, advanceCoreMotionPreview } from "./core-motion";
import { appsRoute } from "./apps";
import { importsRoute } from "./imports";
import { advanceActivityPreview } from "./activity";
/**
 * Development fixtures for the client HTTP/SSE wire shapes. Authentication,
 * permissions and actual execution remain the real service's responsibility.
 */
import type {
  Access,
  ApprovalRecord,
  Attachment,
  ConfigReadiness,
  MessageRecord,
  Page,
  SessionSummary,
  SetupConfigRequest,
  TokenUsage,
  ActorUsage,
} from "../src/lib/actor-api";
import type { Device, DeviceSettings, PublicLoginStatus, StageInfo, StageStatus } from "../src/lib/stage-api";
import { cancelTurn, isActorBusy, submitTurn } from "./engine";
import { activateScenario, previewState, scenarios } from "./scenarios";
import { sseResponse } from "./sse";
import { resetAccountWork } from "./fixtures";
import {
  ACCOUNT_ID,
  ACCOUNT_NAME,
  CATALOG_KEY,
  MOCK_PORT,
  STAGE_ID,
  addMessage,
  configHolder,
  createActor,
  emitEvent,
  emitSessionChanged,
  findApproval,
  getActor,
  maxSeq,
  newId,
  now,
  sessionSummary,
  sessionWorkers,
  setActorStatus,
  stageSettings,
  store,
  toolSummary,
  touchMessage,
  workReset,
  type ActorStore,
  type SessionMeta,
} from "./state";

/** Mirrors AccountInfo in src/lib/account-api.ts (that module pulls WASM imports, so it is not type-imported). */
export type AccountInfo = {
  registered: boolean;
  account_id: string | null;
  name: string | null;
  can_create: boolean;
  relay_origin: string | null;
};

const ACCESS: Access = {
  kind: "owner",
  manage: true,
  account: { account_id: ACCOUNT_ID, name: ACCOUNT_NAME, revision: 1 },
  session_id: "mock-session",
};

function json(data: unknown, status = 200): Response {
  return new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });
}
function notFound(message = "Resource not found"): Response {
  return json({ message, code: "not_found" }, 404);
}
/** Backend maps validation failures to 422 invalid_request, never 400. */
function invalidRequest(message = "Request is invalid"): Response {
  return json({ message, code: "invalid_request" }, 422);
}
function conflict(message = "Operation conflicts with current state"): Response {
  return json({ message, code: "conflict" }, 409);
}
function noContent(): Response {
  return new Response(null, { status: 204 });
}

/**
 * Backend contract (src/actors/store.rs): the query fetches newest-first with
 * one extra row, then reverses — items arrive ASCENDING by seq and
 * next_cursor is the oldest seq of the page when more remain.
 */
function pageDesc<T extends { seq: number }>(items: T[], before: number | null, limit: number): Page<T, number> {
  const filtered = items.filter(item => before === null || item.seq < before).sort((a, b) => b.seq - a.seq);
  const page = filtered.slice(0, limit);
  const next = filtered.length > page.length && page.length ? page[page.length - 1].seq : null;
  return { items: page.reverse(), next_cursor: next };
}

function pageAsc<T extends { seq: number }>(items: T[], after: number | null, limit: number): Page<T, number> {
  const filtered = items.filter(item => after === null || item.seq > after).sort((a, b) => a.seq - b.seq);
  const page = filtered.slice(0, limit);
  return { items: page, next_cursor: filtered.length > page.length && page.length ? page[page.length - 1].seq : null };
}

function intParam(url: URL, name: string): number | null {
  const raw = url.searchParams.get(name);
  if (raw === null || raw === "") return null;
  const value = Number.parseInt(raw, 10);
  return Number.isFinite(value) ? value : null;
}

/** Returns null when the parameter is present but out of range (backend: 422). */
function limitParam(url: URL, name: string, fallback: number, max = 100): number | null {
  const raw = url.searchParams.get(name);
  if (raw === null || raw === "") return fallback;
  const value = Number.parseInt(raw, 10);
  return Number.isFinite(value) && value >= 1 && value <= max ? value : null;
}

async function jsonBody(req: Request): Promise<Record<string, unknown> | null> {
  try {
    return await req.json() as Record<string, unknown>;
  } catch {
    return null;
  }
}

function publicLogin(): PublicLoginStatus {
  return { state: "not_configured", error_code: null, changed_at_ms: 0, last_confirmed_at_ms: null, retry_at_ms: null };
}

function readiness(): ConfigReadiness {
  const ready=configHolder.current.models.length>0;
  return { kind: ready?"complete":"unconfigured", port: MOCK_PORT, recovered: false, ready };
}

function decodeSegment(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

function findMessage(actor: ActorStore, id: string): MessageRecord | undefined {
  return actor.messages.find(message => message.id === id);
}

function attachmentsFromIds(ids: unknown): Attachment[] {
  if (!Array.isArray(ids)) return [];
  const attachments: Attachment[] = [];
  for (const id of ids)
    if (typeof id === "string") {
      const blob = store.attachments.get(id);
      if (blob) attachments.push(blob.attachment);
    }
  return attachments;
}

/** Backend (src/service/mod.rs): optional key, 1..=128 ASCII graphic. */
function invalidKey(key: string | null): boolean {
  return key !== null && (key.length > 128 || !/^[\x21-\x7e]+$/.test(key));
}

/** Session ids created per Idempotency-Key, so a retried create returns the same session. */
const sessionKeys = new Map<string, string>();

const sessionTitle = (value: unknown) => typeof value === "string" && value.trim() ? value.trim() : null;
const nullableString = (value: unknown) => value === undefined || value === null || typeof value === "string";

/** Opaque session page cursor: the last row's activity time and id. */
const sessionCursor = (session: SessionSummary) => `${session.last_activity_at_ms}.${session.id}`;
function sessionsAfter(all: SessionSummary[], cursor: string): number | null {
  const split = cursor.indexOf(".");
  const at = Number(cursor.slice(0, split)), id = cursor.slice(split + 1);
  if (split < 1 || !Number.isSafeInteger(at) || !id) return null;
  const index = all.findIndex(session => session.last_activity_at_ms < at || (session.last_activity_at_ms === at && session.id < id));
  return index < 0 ? all.length : index;
}

/** Stop every queued or running input of an Actor, as session archival does. */
function stopInputs(actor: ActorStore): void {
  for (const message of actor.messages) {
    if (!["queued", "running"].includes(message.status)) continue;
    touchMessage(message, { cancel_requested: true });
    if (!cancelTurn(message.id)) {
      touchMessage(message, { status: "cancelled", finished_at_ms: now() });
      emitEvent(actor.summary.id, { type: "message_updated", message_id: message.id, status: "cancelled" });
    }
  }
}

function uploadedAttachment(actor: ActorStore, req: Request, bytes: Uint8Array): Attachment | Response {
  // Header/limits contract from src/service/resources.rs.
  const rawName = req.headers.get("x-file-name");
  if (!rawName) return invalidRequest("X-File-Name header is required");
  const nameEncoding = req.headers.get("x-file-name-encoding");
  if (nameEncoding !== null && nameEncoding !== "utf-8-percent") return invalidRequest("Unsupported X-File-Name-Encoding");
  const name = decodeSegment(rawName);
  if (!name || name.length > 255 || /[\/\\:]|[\x00-\x1f]/.test(name)) return invalidRequest("Invalid file name");
  const mediaType = (req.headers.get("content-type") || "application/octet-stream").split(";")[0].trim();
  if (bytes.byteLength === 0) return invalidRequest("Attachment body must not be empty");
  if (bytes.byteLength > 32 * 1024 * 1024) return json({ message: "Payload exceeds the attachment limit", code: "payload_too_large" }, 413);
  if (mediaType.startsWith("image/") && bytes.byteLength > 10 * 1024 * 1024) return invalidRequest("Image attachments are limited to 10 MiB");
  const id = newId();
  const attachment: Attachment = { id, name, media_type: mediaType, size_bytes: bytes.byteLength, uri: `/v1/actors/${actor.summary.id}/resources/${id}` };
  store.attachments.set(id, { attachment, bytes, media_type: mediaType });
  return attachment;
}

const RE_ACTOR = /^\/v1\/actors\/([^/]+)$/;

/** Deterministic per-agent usage fixture; the Usage page consumes the real wire shape. */
function mockUsage(id: string, _createdAt: number): ActorUsage {
  let seed = 0;
  for (const character of id) seed = (seed * 31 + character.charCodeAt(0)) >>> 0;
  const random = () => (seed = (seed * 1664525 + 1013904223) >>> 0) / 4294967296;
  const today = new Date();
  const daily: { date: string; usage: TokenUsage }[] = [];
  const total: TokenUsage = { input_tokens: 0, cached_input_tokens: 0, output_tokens: 0, reasoning_output_tokens: 0, total_tokens: 0 };
  for (let offset = 29; offset >= 0; offset--) {
    const day = new Date(today.getFullYear(), today.getMonth(), today.getDate() - offset);
    // Quiet days stay absent, like real history.
    if (random() < .3) continue;
    const input = Math.round((60_000 + random() * 240_000) * (1 + (29 - offset) / 40));
    const cached = Math.round(input * (.45 + random() * .4));
    const output = Math.round(input * (.08 + random() * .1));
    const reasoning = Math.round(output * (.15 + random() * .3));
    const usage: TokenUsage = { input_tokens: input, cached_input_tokens: cached, output_tokens: output, reasoning_output_tokens: reasoning, total_tokens: input + output };
    for (const key of Object.keys(total) as (keyof TokenUsage)[]) total[key] += usage[key];
    daily.push({ date: `${day.getFullYear()}-${String(day.getMonth() + 1).padStart(2, "0")}-${String(day.getDate()).padStart(2, "0")}`, usage });
  }
  const zero = (): TokenUsage => ({ input_tokens: 0, cached_input_tokens: 0, output_tokens: 0, reasoning_output_tokens: 0, total_tokens: 0 });
  const modelDays: typeof daily[] = [[], [], []];
  for (const [index, day] of daily.entries()) {
    const remaining = { ...day.usage };
    for (let part = 0; part < 3; part++) {
      const usage = zero();
      for (const key of Object.keys(usage) as (keyof TokenUsage)[]) {
        usage[key] = part === 2 ? remaining[key] : Math.floor(day.usage[key] * (part === 0 ? .6 : .3));
        remaining[key] -= usage[key];
      }
      modelDays[(part + index + id.length) % 3].push({ date: day.date, usage });
    }
  }
  const models = ["mock-large", "mock-mini", "mock-motion"].map((model, index) => {
    const days = modelDays[index];
    const sum = zero();
    for (const day of days) for (const key of Object.keys(sum) as (keyof TokenUsage)[]) sum[key] += day.usage[key];
    return { model, provider: "mock", model_id: `${model}-001`, total_token_usage: sum,
      last_token_usage: days.at(-1)?.usage ?? zero(), daily_token_usage: days, model_context_window: 200_000 };
  });
  return { total_token_usage: total, last_token_usage: daily.at(-1)?.usage ?? zero(), model_context_window: 200_000, daily_token_usage: daily, models };
}
const RE_ACTOR_USAGE = /^\/v1\/actors\/([^/]+)\/usage$/;
const RE_MESSAGES = /^\/v1\/actors\/([^/]+)\/messages$/;
const RE_MESSAGE_SEARCH = /^\/v1\/actors\/([^/]+)\/messages\/search$/;
const RE_MESSAGE = /^\/v1\/actors\/([^/]+)\/messages\/([^/]+)$/;
const RE_MESSAGE_ACTION = /^\/v1\/(actors|sessions)\/([^/]+)\/messages\/([^/]+)\/(cancel|edit|withdraw)$/;
const RE_ACTIVITY = /^\/v1\/actors\/([^/]+)\/messages\/([^/]+)\/activity$/;
const RE_RESULTS = /^\/v1\/actors\/([^/]+)\/messages\/([^/]+)\/results$/;
const RE_RESULT = /^\/v1\/actors\/([^/]+)\/results\/([^/]+)$/;
const RE_QUEUE = /^\/v1\/actors\/([^/]+)\/queue$/;
const RE_SESSION = /^\/v1\/sessions\/([^/]+)(?:\/(archive|unarchive|actors|messages|attachments|queue\/clear))?$/;
const RE_ACTOR_APPROVALS = /^\/v1\/actors\/([^/]+)\/approvals$/;
const RE_ACTOR_APPROVAL_ITEM = /^\/v1\/actors\/([^/]+)\/approvals\/([^/]+)$/;
const RE_APPROVAL = /^\/v1\/approvals\/([^/]+)$/;
const RE_RESOURCE = /^\/v1\/actors\/([^/]+)\/resources\/([^/]+)$/;
const RE_ACTOR_STREAM = /^\/v1\/actors\/([^/]+)\/event-stream$/;
const RE_REMOTE = /^\/v1\/stages\//;

/** The real service adds these to every response (src/service/mod.rs). */
function contract(response: Response): Response {
  response.headers.set("Cache-Control", "private, no-store");
  response.headers.set("X-Content-Type-Options", "nosniff");
  return response;
}

export async function handle(req: Request): Promise<Response> {
  const url = new URL(req.url);
  const path = url.pathname.length > 1 ? url.pathname.replace(/\/+$/, "") : url.pathname;
  const method = req.method.toUpperCase();
  if (method === "OPTIONS") return contract(noContent());
  try {
    const response = await route(method, path, url, req);
    return contract(response ?? notFound(`No mock route for ${method} ${path}`));
  } catch {
    return contract(json({ message: "Internal server error", code: "internal" }, 500));
  }
}

async function route(method: string, path: string, url: URL, req: Request): Promise<Response | null> {
  const virtualDisplaysSupported = process.env.DAAT_LOCUS_MOCK_MACOS === "1" || process.env.DAAT_LOCUS_MOCK_PHONE === "1";
  if (path === "/v1/device/virtual-displays/capabilities" && method === "GET") return json({ supported: virtualDisplaysSupported });
  if (path === "/v1/device/virtual-displays" && method === "GET") return json({ supported: virtualDisplaysSupported, state: virtualDisplaysSupported ? "ready" : "unsupported", displays: [] });
  let match: RegExpMatchArray | null;

  if (RE_MESSAGES.test(path) && method === "GET") {
    if(previewState.id==="loading") await new Promise(resolve=>setTimeout(resolve,2000));
    if(previewState.id==="request-error") return json({message:"Service unavailable",code:"unavailable"},503);
  }
  if(previewState.id==="reconnecting" && (path==="/v1/event-stream"||RE_ACTOR_STREAM.test(path))) return json({message:"Stream unavailable",code:"unavailable"},503);

  // ---- mock control -------------------------------------------------------
  if (path === "/__mock/core-motion/step" && method === "POST") {
    return previewState.id === "core-motion" ? json(advanceCoreMotionPreview()) : conflict("Select the motion preview first");
  }
  if (path === "/__mock/activity/step" && method === "POST") {
    return ["activity-replay", "activity-overflow"].includes(previewState.id) && advanceActivityPreview() ? noContent() : conflict("No further activity phase");
  }
  if(path==="/__mock/frame" && method==="GET") {
    const id=url.searchParams.get("scene")??"conversation";
    const scene=scenarios.find(item=>item.id===id);
    if(!scene) return invalidRequest("Unknown preview scenario");
    const exampleId=url.searchParams.get("case") ?? undefined;
    if(exampleId&&!examplesForScene(id).some(example=>example.id===exampleId)) return invalidRequest("Unknown tool example");
    const toolControls=toolPreviewControls(id,exampleId);
    const caseQuery=exampleId?`&case=${encodeURIComponent(exampleId)}`:"";
    const previewSource=`/__mock/open?scene=${scene.id}${caseQuery}`;
    const requestedWidth=Number(url.searchParams.get("width")??390);
    const width=Number.isInteger(requestedWidth)&&requestedWidth>=320&&requestedWidth<=1440?requestedWidth:390;
    return new Response(`<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>${scene.label} · ${width}px</title><style>body{margin:0;height:100dvh;display:flex;flex-direction:column;background:#e9e9e9;font:14px/1.5 system-ui,sans-serif}nav{display:flex;flex-wrap:wrap;justify-content:center;align-items:center;gap:16px;padding:8px 12px;min-height:45px;box-sizing:border-box}a{color:#333}label{display:inline-flex;align-items:center;gap:6px}input{width:76px;font:inherit;padding:2px 6px}iframe{display:block;flex:1;min-height:0;border:0;margin:0 auto;width:${width}px;max-height:844px;max-width:100%;background:#fcfcfc}</style><nav><a href="/__mock">All scenes</a><a href="/__mock/frame?scene=${scene.id}&width=320${caseQuery}">320px</a><a href="/__mock/frame?scene=${scene.id}&width=390${caseQuery}">390px</a>${["activity-replay","activity-overflow","core-motion"].includes(scene.id)?"<button id=\"activity-step\" type=\"button\">Next step</button><a href=\"/__mock/frame?scene="+scene.id+'&width='+width+"\">Restart</a>":""}${toolControls.html}<label>Preview width <input id="preview-width" type="number" min="320" max="1440" value="${width}">px</label></nav><iframe id="preview-frame" title="${scene.label}" src="${previewSource}"></iframe><script>${toolControls.script}const widthInput=document.getElementById('preview-width');widthInput.addEventListener('input',()=>{const next=widthInput.valueAsNumber;if(Number.isInteger(next)&&next>=320&&next<=1440)document.getElementById('preview-frame').style.width=next+'px';});const step=document.getElementById('activity-step');let phase=0;if(step)step.addEventListener('click',async()=>{step.disabled=true;const response=await fetch('${scene.id === "core-motion" ? "/__mock/core-motion/step" : "/__mock/activity/step"}',{method:'POST'});if(response.ok){if(response.headers.get("content-type")?.includes("json")){const data=await response.json();if(data.input){const frame=document.getElementById("preview-frame"),doc=frame.contentDocument,win=frame.contentWindow,input=doc.querySelector("textarea");Object.getOwnPropertyDescriptor(win.HTMLTextAreaElement.prototype,"value").set.call(input,data.input);input.dispatchEvent(new win.Event("input",{bubbles:true}));await new Promise(requestAnimationFrame);await new Promise(resolve=>{const observer=new win.MutationObserver(()=>{if([...doc.querySelectorAll(".dl-bubble-user")].some(node=>node.textContent===data.input)){observer.disconnect();resolve();}});observer.observe(doc.body,{subtree:true,childList:true});doc.querySelector(".dl-send-button").click();setTimeout(()=>{observer.disconnect();resolve();},3000);});}}phase++;step.textContent=phase===${scene.id === "core-motion" ? 6 : 4}?'Demo complete':'Next step ('+phase+'/${scene.id === "core-motion" ? 6 : 4})';step.disabled=phase===${scene.id === "core-motion" ? 6 : 4};}else{step.textContent='Please restart';}});</script></html>`,{headers:{"Content-Type":"text/html; charset=utf-8"}});
  }
  if(path==="/__mock" && method==="GET") return new Response(`<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Daat Locus · UI Preview</title><style>body{font:15px/1.5 system-ui,sans-serif;margin:0;background:#fafafa;color:#222}main{max-width:800px;margin:48px auto;padding:0 24px}h1{font-size:24px;margin-bottom:8px}p{color:#666}nav{display:grid;grid-template-columns:repeat(auto-fit,minmax(220px,1fr));gap:12px;margin-top:28px}article{padding:16px;border:1px solid #ddd;border-radius:12px;background:white}article>a{display:block}article>span{display:flex;gap:16px;margin-top:12px}article>span a{font-size:13px;color:#666}a{color:inherit;text-decoration:none;padding:0;border:1px solid #ddd;border-radius:12px;background:white}a:hover{border-color:#999}small{display:block;margin-top:6px;color:#777}</style><main><h1>WebUI Scenario previews</h1><p>Uses the actual WebUI components and in-memory data. Switching scenes resets preview data except drafts; no real accounts or devices are connected.</p><nav>${scenarios.map(scene=>`<article><a href="/__mock/${(["activity-replay","activity-overflow","core-motion"].includes(scene.id)||scene.id.startsWith("tools-"))?"frame":"open"}?scene=${scene.id}${(["activity-replay","activity-overflow","core-motion"].includes(scene.id)||scene.id.startsWith("tools-"))?"&width=1000":""}">${scene.label}<small>${scene.id}</small></a><span><a href="/__mock/frame?scene=${scene.id}&width=390">Mobile 390px</a><a href="/__mock/frame?scene=${scene.id}&width=320">Narrow 320px</a></span></article>`).join("")}</nav></main></html>`,{headers:{"Content-Type":"text/html; charset=utf-8"}});
  if(path==="/__mock/scenarios" && method==="GET") return json({items:scenarios,current:previewState.id});
  if(path==="/__mock/open" && method==="GET") {
    const id=url.searchParams.get("scene")??"conversation";
    if(!activateScenario(id,url.searchParams.get("case") ?? undefined)) return invalidRequest("Unknown preview scenario or tool example");
    const scene=scenarios.find(item=>item.id===id)!;
    return new Response(null,{status:303,headers:{Location:scene.id.startsWith("sessions")?"/sessions":scene.id==="empty"?"/":scene.id==="imports"?"/settings/import":scene.id.startsWith("apps")?"/apps":`/actors/${scene.actor}`}});
  }
  if(path==="/__mock/scenario" && method==="POST") {const body=await jsonBody(req);if(typeof body?.id!=="string"||!activateScenario(body.id))return invalidRequest("Unknown preview scenario");return json({id:previewState.id});}
  if (path === "/__mock/health" && method === "GET") return json({ ok: true });
  if (path === "/__mock/reset" && method === "POST") {
    activateScenario("conversation");
    return json({ ok: true, reset: true });
  }

  if (path.startsWith("/v1/apps")) {
    if (!previewState.authenticated) return json({code:"unauthorized"},401);
    if (method === "GET" && previewState.id === "apps-loading") await new Promise(resolve => setTimeout(resolve, 2000));
    if (method === "GET" && previewState.id === "apps-error") return json({code:"unavailable"},503);
    return appsRoute(method, path, url, req);
  }

  // ---- account / access ---------------------------------------------------
  if (path === "/v1/access" && method === "GET") return previewState.authenticated?json(ACCESS):json({message:"Sign in required",code:"unauthorized"},401);
  if (path === "/v1/account" && method === "GET") {
    const account: AccountInfo = {
      registered: previewState.registered,
      account_id: ACCOUNT_ID,
      name: ACCOUNT_NAME,
      can_create: true,
      relay_origin: null,
    };
    return json(account);
  }
  if (path === "/v1/account/connection" && method === "PUT") return noContent();
  if (path === "/v1/account/reset") {
    if (!previewState.authenticated) return json({code: "unauthorized", message: "Sign in required"}, 401);
    if (method === "GET") return json({account_id: ACCOUNT_ID, name: ACCOUNT_NAME, generation: workReset.generation, resetting: false});
    if (method === "POST") {
      const body = await jsonBody(req);
      if (body?.account_id !== ACCOUNT_ID) return invalidRequest();
      if (JSON.stringify(body?.expected_generation) !== JSON.stringify(workReset.generation)) return json({code: "conflict", message: "Account work changed"}, 409);
      resetAccountWork();
      return noContent();
    }
  }
  if (path === "/v1/account/session" && method === "DELETE") return noContent();
  if (path === "/v1/account/session" && method === "POST") return previewState.authenticated ? noContent() : json({code:"unauthorized"},401);

  // ---- stage --------------------------------------------------------------
  if (path === "/v1/imports" && method === "GET") return json({codex: previewState.id !== "imports-unsupported"});
  if (path.startsWith("/v1/imports/") && ["POST","GET"].includes(method)) {
    if(previewState.id==="imports-unsupported")return notFound();
    if (!previewState.authenticated) return json({code: "unauthorized"}, 401);
    return importsRoute(path, req);
  }
  if (path === "/v1/stage" && method === "GET") {
    const stage: StageInfo = {
      stage_id: STAGE_ID,
      account_id: ACCOUNT_ID,
      name: ACCOUNT_NAME,
      settings: { ...stageSettings },
      public_login: publicLogin(),
    };
    return json(stage);
  }
  if (/^\/v1\/stages\/[^/]+\/skills$/.test(path) && method === "GET") {
    const stage = path.split("/")[3];
    if (stage !== STAGE_ID && !previewState.devices.some(device => device.stage_id === stage)) return notFound("Unknown device");
    const workspace = stage === STAGE_ID ? "C:/Projects/DaatLocus" : "/home/owner/projects";
    const catalog = [
      {name:"actor-coordination", description:"拆解任务，并行分配 Actor，并汇总执行结果", scope:"user"},
      {name:"code-review", description:"检查代码的正确性、边界与潜在回归", scope:"project"},
      {name:"browser-use", description:"浏览网页、检索资料并核实来源", scope:"builtin"},
      {name:"documents", description:"创建、阅读和编辑多文档项目", scope:"user"},
      {name:"skill-creator", description:"创建和完善可复用的 Skill", scope:"builtin"},
      {name:"spreadsheets", description:"分析表格数据、公式与图表", scope:"user"},
    ].map(item => ({...item, path:`${workspace}/.agents/skills/${item.name}/SKILL.md`, auto_use_enabled:true}));
    const query = (url.searchParams.get("query") || "").toLowerCase();
    const cursor = Number(url.searchParams.get("cursor") || 0);
    const limit = limitParam(url, "limit", 20, 100);
    if (limit === null || !Number.isSafeInteger(cursor) || cursor < 0) return invalidRequest();
    const matches = catalog.filter(skill => `${skill.name} ${skill.description}`.toLowerCase().includes(query));
    return json({workspace, skills:matches.slice(cursor,cursor+limit), next_cursor:cursor+limit<matches.length?cursor+limit:null});
  }
  if (path === "/v1/stage/status" && method === "GET") return json({ public_login: publicLogin(), work_generation: workReset.generation, model_ready: previewState.modelReady && readiness().ready } satisfies StageStatus);
  if (path === "/v1/stage/devices" && method === "GET") {
    const limit = limitParam(url, "limit", 64, 64);
    if (limit === null) return invalidRequest();
    const device: Device = {
      stage_id: STAGE_ID,
      label: stageSettings.label,
      error_code: null,
      connection: { status: "online", route: null, generation: 1, retry_at_ms: 0 },
    };
    const after=url.searchParams.get("after")??"";
    const all=[device,...previewState.devices].sort((a,b)=>a.stage_id.localeCompare(b.stage_id)).filter(item=>item.stage_id>after);
    const items=all.slice(0,limit);
    return json({ items, next_cursor:all.length>limit?items.at(-1)!.stage_id:null } satisfies Page<Device, string>);
  }
  if (path === "/v1/stage/settings" && method === "PATCH") {
    const body = await jsonBody(req);
    if (!body) return invalidRequest("Expected a JSON body");
    const merged: DeviceSettings = { ...stageSettings };
    if (typeof body.label === "string") merged.label = body.label;
    if (body.relay_origin === null || typeof body.relay_origin === "string") merged.relay_origin = body.relay_origin;
    if (body.mode === "local" || body.mode === "relay") merged.mode = body.mode;
    Object.assign(stageSettings, merged);
    return json({ ...stageSettings });
  }

  // ---- SSE streams --------------------------------------------------------
  if (path === "/v1/event-stream" && method === "GET") return sseResponse(CATALOG_KEY, req.headers.get("last-event-id"));
  if ((match = RE_ACTOR_STREAM.exec(path)) && method === "GET") {
    const actor = getActor(decodeSegment(match[1]));
    if (!actor) return notFound("Unknown actor");
    return sseResponse(actor.summary.id, req.headers.get("last-event-id"));
  }

  { const prompt = await systemPromptRoute(req, url); if (prompt) return prompt; }

  // ---- sessions -----------------------------------------------------------
  if (path === "/v1/sessions" || RE_SESSION.test(path)) {
    if (!previewState.authenticated) return json({code:"unauthorized"},401);
    const response = await sessionRoute(method, path, url, req);
    if (response) return response;
  }

  // ---- actors -------------------------------------------------------------
  if (path === "/v1/actors" && method === "GET") {
    const after = url.searchParams.get("after");
    const session = url.searchParams.get("session");
    const limit = limitParam(url, "limit", 50);
    if (limit === null) return invalidRequest();
    const order = session === null ? store.order : store.order.filter(id => store.actors.get(id)?.summary.session_id === session);
    const start = after ? Math.max(0, order.indexOf(after) + 1) : 0;
    const ids = after && order.indexOf(after) < 0 ? [] : order.slice(start, start + limit);
    const items = ids.map(id => store.actors.get(id)?.summary).filter((summary): summary is NonNullable<typeof summary> => Boolean(summary));
    const next = start + limit < order.length && ids.length ? ids[ids.length - 1] : null;
    return json({ items, next_cursor: next } satisfies Page<NonNullable<ReturnType<typeof getActor>>["summary"], string>);
  }
  if ((match = RE_ACTOR_USAGE.exec(path))) {
    const actor = getActor(decodeSegment(match[1]));
    if (!actor) return notFound("Unknown actor");
    if (method !== "GET") return null;
    return json(mockUsage(actor.summary.id, actor.summary.created_at_ms));
  }
  if ((match = RE_ACTOR.exec(path))) {
    const actor = getActor(decodeSegment(match[1]));
    if (!actor) return notFound("Unknown actor");
    if (method === "GET") return json(actor.detail);
    if (method === "PATCH") {
      const body = await jsonBody(req);
      if (!body) return invalidRequest("Expected a JSON body");
      const config = actor.detail.config;
      if (body.model !== undefined) {
        if (body.model !== null && typeof body.model !== "string") return invalidRequest("model must be a string or null");
        if (config) config.model = body.model as string | null;
      }

      const ts = now();
      actor.summary.updated_at_ms = ts;
      actor.detail.updated_at_ms = ts;
      emitEvent(actor.summary.id, { type: "actor_changed", actor: { ...actor.summary } });
      return json(actor.detail);
    }
    return null;
  }
  // Phase 1 has no remote stages; any /v1/stages/... address is unknown.
  if (RE_REMOTE.test(path)) return notFound("Unknown remote stage");

  // ---- messages -----------------------------------------------------------
  if ((match = RE_MESSAGES.exec(path))) {
    const actor = getActor(decodeSegment(match[1]));
    if (!actor) return notFound("Unknown actor");
    if (method === "GET") {
      const before = intParam(url, "before");
      const limit = limitParam(url, "limit", 30);
      if ((before !== null && before < 0) || limit === null) return invalidRequest();
      const page = pageDesc(actor.messages, before, limit);
      return json({ ...page, ...(before === null ? {active:[...actor.messages].reverse().find(message=>message.status === "running") ?? null} : {}), event_cursor: actor.eventSeq });
    }
    return json({code:"method_not_allowed"},405);
  }
  if ((match = RE_MESSAGE_SEARCH.exec(path)) && method === "GET") {
    const actor = getActor(decodeSegment(match[1]));
    if (!actor) return notFound("Unknown actor");
    const query = (url.searchParams.get("q") ?? "").toLowerCase();
    const matches = query
      ? actor.messages.filter(message =>
          message.content.toLowerCase().includes(query) || (message.reply ?? "").toLowerCase().includes(query))
      : actor.messages;
    const before = intParam(url, "before");
    const limit = limitParam(url, "limit", 30);
    if ((before !== null && before < 0) || limit === null) return invalidRequest();
    const page = pageDesc(matches, before, limit);
    return json({ ...page, event_cursor: actor.eventSeq });
  }
  if ((match = RE_MESSAGE_ACTION.exec(path)) && method === "POST") {
    const [, collection, actorId, messageId, action] = match;
    if ((collection === "actors") !== (action === "cancel")) return notFound("Unknown action");
    const actor = getActor(decodeSegment(actorId));
    if (!actor || (collection === "sessions" && actor.summary.role !== "session")) return notFound("Unknown actor");
    const message = findMessage(actor, decodeSegment(messageId));
    if (!message) return notFound("Unknown message");
    if (action === "cancel") {
      touchMessage(message, { cancel_requested: true });
      const stopped = cancelTurn(message.id);
      if (!stopped && ["queued", "running"].includes(message.status)) {
        touchMessage(message, { status: "cancelled", finished_at_ms: now() });
        emitEvent(actor.summary.id, { type: "message_updated", message_id: message.id, status: "cancelled" });
      }
      return noContent();
    }
    if (message.status !== "queued") return invalidRequest("Only queued messages support this action");
    const body = await jsonBody(req);
    if (!body) return invalidRequest("Expected a JSON body");
    if (typeof body.expected_updated_at_ms === "number" && body.expected_updated_at_ms !== message.updated_at_ms)
      return conflict("Message changed since it was loaded");
    if (action === "edit") {
      if (typeof body.content !== "string") return invalidRequest("content must be a string");
      touchMessage(message, { content: body.content, attachments: attachmentsFromIds(body.attachments) });
      return json(message);
    }
    if (action === "withdraw") {
      touchMessage(message, { status: "cancelled", finished_at_ms: now() });
      emitEvent(actor.summary.id, { type: "message_updated", message_id: message.id, status: "cancelled" });
      return json(message);
    }
    return invalidRequest("Unknown message action");
  }
  if ((match = RE_ACTIVITY.exec(path)) && method === "GET") {
    const actor = getActor(decodeSegment(match[1]));
    if (!actor) return notFound("Unknown actor");
    const messageId = decodeSegment(match[2]);
    if (!findMessage(actor, messageId)) return notFound("Unknown message");
    if (!await prepareToolPreviewRead(messageId,true)) return json({message:"Preview activity temporarily unavailable",code:"unavailable"},503);
    const matches = actor.events.filter(record => {
      const event = record.event as { message_id?: string };
      return typeof event.message_id === "string" && event.message_id === messageId;
    });
    const limit = limitParam(url, "limit", 100);
    if (limit === null) return invalidRequest();
    const page = pageAsc(matches, intParam(url, "after"), limit);
    return json({ ...page, event_cursor: actor.eventSeq });
  }
  if ((match = RE_RESULTS.exec(path)) && method === "GET") {
    const actor = getActor(decodeSegment(match[1]));
    if (!actor) return notFound("Unknown actor");
    const messageId = decodeSegment(match[2]);
    const entries = actor.tools.filter(entry => entry.result.message_id === messageId).map(toolSummary);
    const limit = limitParam(url, "limit", 30);
    if (limit === null) return invalidRequest();
    return json(pageDesc(entries, intParam(url, "before"), limit));
  }
  if ((match = RE_RESULT.exec(path)) && method === "GET") {
    const actor = getActor(decodeSegment(match[1]));
    if (!actor) return notFound("Unknown actor");
    const resultId = decodeSegment(match[2]);
    const live=liveToolResult(resultId);
    if(live&&live.actor_id===actor.summary.id)return json(live);
    const entry = actor.tools.find(item => item.result.id === resultId);
    if (entry && !await prepareToolPreviewRead(resultId)) return json({message:"Preview tool result temporarily unavailable",code:"unavailable"},503);
    return entry ? json(entry.result) : notFound("Unknown tool result");
  }
  if ((match = RE_MESSAGE.exec(path)) && method === "GET") {
    const actor = getActor(decodeSegment(match[1]));
    if (!actor) return notFound("Unknown actor");
    const message = findMessage(actor, decodeSegment(match[2]));
    return message ? json(message) : notFound("Unknown message");
  }

  // ---- queue --------------------------------------------------------------
  if ((match = RE_QUEUE.exec(path)) && method === "GET") {
    const actor = getActor(decodeSegment(match[1]));
    if (!actor) return notFound("Unknown actor");
    const queued = actor.messages.filter(message => message.status === "queued" && message.kind !== "delivery");
    const active = actor.messages.find(message => message.status === "running" && message.kind === "request") ?? null;
    const limit = limitParam(url, "limit", 24);
    if (limit === null) return invalidRequest();
    const page = pageAsc(queued, intParam(url, "after"), limit);
    return json({ ...page, active });
  }

  // ---- approvals ----------------------------------------------------------
  if (path === "/v1/approvals" && method === "GET") {
    if ([...url.searchParams.keys()].some(key=>!["before","limit"].includes(key))) return json({code:"invalid_query"},400);
    const all: ApprovalRecord[] = [];
    for (const actor of store.actors.values()) all.push(...actor.approvals);
    const items = all;
    const limit = limitParam(url, "limit", 30);
    if (limit === null) return invalidRequest();
    const page = pageDesc(items, intParam(url, "before"), limit);
    return json({ ...page, event_cursor: maxSeq(CATALOG_KEY) });
  }
  if ((match = RE_ACTOR_APPROVALS.exec(path)) && method === "GET") {
    const actor = getActor(decodeSegment(match[1]));
    if (!actor) return notFound("Unknown actor");
    const items = actor.approvals;
    const limit = limitParam(url, "limit", 30);
    if (limit === null) return invalidRequest();
    const page = pageDesc(items, intParam(url, "before"), limit);
    return json({ ...page, event_cursor: actor.eventSeq });
  }
  if ((match = RE_ACTOR_APPROVAL_ITEM.exec(path))) {
    const actor = getActor(decodeSegment(match[1]));
    if (!actor) return notFound("Unknown actor");
    const approvalId = decodeSegment(match[2]);
    const record = actor.approvals.find(item => item.id === approvalId);
    if (!record) return notFound("Unknown approval");
    if (method === "GET") return json(record);

    return json({code:"method_not_allowed"},405);
  }
  if ((match = RE_APPROVAL.exec(path))) {
    const approvalId = decodeSegment(match[1]);
    if (method === "GET") {
      const record = findApproval(approvalId);
      return record ? json(record) : notFound("Unknown approval");
    }

    return json({code:"method_not_allowed"},405);
  }

  // ---- attachments / resources ---------------------------------------------
  if ((match = RE_RESOURCE.exec(path)) && (method === "GET" || method === "HEAD")) {
    const actor = getActor(decodeSegment(match[1]));
    if (!actor) return notFound("Unknown actor");
    const blob = store.attachments.get(decodeSegment(match[2]));
    if (!blob) return notFound("Unknown resource");
    // Response-header contract from src/service/resources.rs.
    const headers = new Headers({
      "Content-Type": blob.media_type,
      "Content-Length": String(blob.bytes.byteLength),
      "Cache-Control": "private, no-store",
      "X-Content-Type-Options": "nosniff",
      "Referrer-Policy": "no-referrer",
      "Content-Security-Policy": "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; connect-src 'none'; form-action 'none'; base-uri 'none'; frame-ancestors 'self'",
    });
    const INLINE_TYPES = new Set(["text/html", "image/svg+xml", "image/png", "image/jpeg", "image/webp", "image/gif", "application/pdf", "text/plain"]);
    if (!INLINE_TYPES.has(blob.media_type)) headers.set("Content-Disposition", "attachment");
    return method === "HEAD" ? new Response(null, { status: 200, headers }) : new Response(blob.bytes as unknown as BodyInit, { status: 200, headers });
  }

  // ---- config --------------------------------------------------------------
  if (path === "/v1/config" && method === "GET") return json(await configView());
  if ((path === "/v1/config" && method === "PUT") || (path === "/v1/config/preview" && method === "POST")) {
    const body = await jsonBody(req);
    if (!body || !Array.isArray(body.models) || !Array.isArray(body.providers)) return invalidRequest();
    const base = configHolder.current, revision = await configRevision(base);
    if(body.revision !== revision)return conflict();
    const input = body as unknown as SetupConfigRequest;
    const name = (value:string)=>value.trim().replace(/[^\p{L}\p{N}_.-]/gu,"-").replace(/^-+|-+$/g,"");
    const providers = input.providers.map(({credential_configured:_configured,draft_id:_draft,...provider})=>({...provider,name:name(provider.name),credential_name:name(provider.name),api_key:provider.api_key ?? base.providers.find(old=>old.name === (provider.credential_name ?? provider.name) && old.kind === provider.kind)?.api_key ?? null}));
    if(providers.some(provider=>!provider.name || provider.kind !== "ollama" && !provider.kind.startsWith("open_code") && provider.kind !== "codex" && !provider.api_key) || new Set(providers.map(provider=>provider.name)).size !== providers.length)return invalidRequest();
    const removed = base.providers.filter(old=>!providers.some(provider=>provider.name === old.name)).map(provider=>provider.name);
    const models = input.models.filter(model=>!removed.includes(name(model.provider_name))).map(model=>({...model,name:name(model.name),provider_name:name(model.provider_name),model_id:model.model_id.trim()}));
    if(models.some(model=>!model.name || !model.model_id || !providers.some(provider=>provider.name === model.provider_name)) || new Set(models.map(model=>model.name)).size !== models.length)return invalidRequest();
    const candidate:SetupConfigRequest = {...input,providers,models,main_model:models.some(model=>model.name === name(input.main_model ?? "")) ? name(input.main_model!) : models[0]?.name ?? null,approval_model:models.some(model=>model.name === name(input.approval_model ?? "")) ? name(input.approval_model!) : null};
    if(path.endsWith("/preview"))return json({candidate_revision:await configRevision(candidate),provider_names:providers.map(provider=>provider.name)});
    if(configHolder.current !== base)return conflict();
    configHolder.current = candidate;
    return json(await configView());
  }
  if (path === "/v1/config/readiness" && method === "GET") return json(readiness());
  if (path === "/v1/config/models/discover" && method === "POST") return json({ models: [], source: "catalog" });
  if (/^\/v1\/config\/auth\/(run|start|complete)$/.test(path) && method === "POST")
    return notFound("Provider authentication is not available in the mock server");

  return null;
}

function configValue(config:SetupConfigRequest) {
  const {revision:_revision,...value} = config as SetupConfigRequest & {revision?:string};
  return {...value,providers:[...value.providers].sort((a,b)=>a.name.localeCompare(b.name)),models:[...value.models].sort((a,b)=>a.name.localeCompare(b.name))};
}
async function configRevision(config:SetupConfigRequest) {
  const bytes = new TextEncoder().encode(JSON.stringify(configValue(config)));
  return Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256",bytes)),byte=>byte.toString(16).padStart(2,"0")).join("");
}
async function configView() {
  const current = configHolder.current;
  return {...configValue(current),revision:await configRevision(current),providers:configValue(current).providers.map(provider=>({...provider,credential_name:provider.name,api_key:null,credential_configured:Boolean(provider.api_key)}))};
}

async function sessionRoute(method: string, path: string, url: URL, req: Request): Promise<Response | null> {
  if (path === "/v1/sessions") {
    if (method === "GET") {
      const archived = url.searchParams.get("archived") ?? "false";
      const limit = limitParam(url, "limit", 50);
      if (!["true", "false"].includes(archived) || limit === null) return invalidRequest();
      const all = [...store.sessions.keys()].map(sessionSummary)
        .filter((session): session is SessionSummary => session !== null && (session.status === "archived") === (archived === "true"))
        .sort((a, b) => b.last_activity_at_ms - a.last_activity_at_ms || (a.id < b.id ? 1 : a.id > b.id ? -1 : 0));
      const after = url.searchParams.get("after");
      const start = after ? sessionsAfter(all, after) : 0;
      if (start === null) return invalidRequest("Invalid cursor");
      const items = all.slice(start, start + limit);
      const next = start + limit < all.length && items.length ? sessionCursor(items.at(-1)!) : null;
      return json({ items, next_cursor: next, event_cursor: maxSeq(CATALOG_KEY) } satisfies Page<SessionSummary, string>);
    }
    if (method === "POST") {
      const key = req.headers.get("idempotency-key");
      if (invalidKey(key)) return invalidRequest("Idempotency-Key must be 1-128 ASCII graphic characters");
      const body = await jsonBody(req);
      if (!body || !nullableString(body.title) || !nullableString(body.model)) return invalidRequest("title and model must be strings or null");
      const existing = key ? sessionKeys.get(key) : undefined;
      if (existing && store.sessions.has(existing)) return json(sessionSummary(existing), 201);
      const id = newId();
      createActor({ id, name: "Daat Locus", parent_id: null, apps: [], model: (body.model as string | null | undefined) ?? null, workspace: "~", instructions: "", title: sessionTitle(body.title) });
      if (key) sessionKeys.set(key, id);
      return json(emitSessionChanged(id), 201);
    }
    return json({code:"method_not_allowed"},405);
  }
  const match = RE_SESSION.exec(path)!;
  const id = decodeSegment(match[1]), sub = match[2];
  const meta = store.sessions.get(id), core = getActor(id);
  if (!meta || !core) return notFound("Unknown session");
  const members = () => [core, ...sessionWorkers(id)];
  if (!sub) {
    if (method === "GET") return json(sessionSummary(id));
    if (method === "PATCH") {
      const body = await jsonBody(req);
      if (!body || !nullableString(body.title) || !nullableString(body.model)) return invalidRequest("title and model must be strings or null");
      const fields: Partial<SessionMeta> = { updated_at_ms: now() };
      if (body.title !== undefined) fields.title = sessionTitle(body.title);
      if (body.model !== undefined && core.detail.config) core.detail.config.model = body.model as string | null;
      return json(emitSessionChanged(id, fields));
    }
    if (method === "DELETE") {
      if (!meta.archived) return conflict("Only archived sessions can be deleted");
      emitEvent(id, { type: "session_deleted", session_id: id });
      for (const actor of members()) {
        store.actors.delete(actor.summary.id);
        store.order.splice(store.order.indexOf(actor.summary.id), 1);
      }
      store.sessions.delete(id);
      return noContent();
    }
    return json({code:"method_not_allowed"},405);
  }
  if (sub === "actors") {
    if (method !== "GET") return json({code:"method_not_allowed"},405);
    const status = url.searchParams.get("status");
    const limit = limitParam(url, "limit", 50);
    if ((status !== null && status !== "running") || limit === null) return invalidRequest();
    const workers = sessionWorkers(id).filter(actor => status === null || actor.summary.status === "running").map(actor => actor.summary);
    const after = url.searchParams.get("after");
    const start = after ? workers.findIndex(actor => actor.id === after) + 1 : 0;
    const items = after && start === 0 ? [] : workers.slice(start, start + limit);
    const next = start + limit < workers.length && items.length ? items.at(-1)!.id : null;
    return json({ items, next_cursor: next } satisfies Page<typeof workers[number], string>);
  }
  if (method !== "POST") return json({code:"method_not_allowed"},405);
  if (sub === "archive") {
    for (const actor of members()) { stopInputs(actor); setActorStatus(actor, "archived"); }
    return json(emitSessionChanged(id, { archived: true, updated_at_ms: now() }));
  }
  if (sub === "unarchive") {
    for (const actor of members()) if (actor.summary.status === "archived") setActorStatus(actor, "idle");
    return json(emitSessionChanged(id, { archived: false, updated_at_ms: now() }));
  }
  if (sub === "queue/clear") {
    let cancelled = 0;
    for (const message of core.messages)
      if (message.status === "queued" && ["user", "remote_user"].includes(message.source.kind)) {
        touchMessage(message, { status: "cancelled", finished_at_ms: now() });
        emitEvent(id, { type: "message_updated", message_id: message.id, status: "cancelled" });
        cancelled += 1;
      }
    return json({ cancelled_count: cancelled });
  }
  if (meta.archived) return conflict("The session is archived");
  if (sub === "attachments") {
    const attachment = uploadedAttachment(core, req, new Uint8Array(await req.arrayBuffer()));
    return attachment instanceof Response ? attachment : json(attachment, 201);
  }
  // sub === "messages"
  const key = req.headers.get("idempotency-key");
  if (invalidKey(key)) return invalidRequest("Idempotency-Key must be 1-128 ASCII graphic characters");
  const body = await jsonBody(req);
  if (!body || typeof body.content !== "string") return invalidRequest("content must be a string");
  const attachmentIds = JSON.stringify(Array.isArray(body.attachments) ? body.attachments : []);
  const skills = Array.isArray(body.skills) ? body.skills : [];
  if (key) {
    const existing = store.idempotency.get(key);
    if (existing && existing.actor_id === id) {
      // Same key + identical payload replays the record (202 again); a changed payload conflicts.
      if (existing.content === body.content && JSON.stringify(existing.attachments.map(item => item.id)) === attachmentIds && JSON.stringify(existing.skills || []) === JSON.stringify(skills))
        return json(existing, 202);
      return conflict();
    }
  }
  if (!previewState.modelReady || !readiness().ready) return json({ message: "No model is configured", code: "not_ready" }, 503);
  const message = addMessage(core, {
    kind: "request",
    source: { kind: "user" },
    reply_to: { kind: "user" },
    content: body.content,
    status: isActorBusy(id) ? "queued" : "running",
    attachments: attachmentsFromIds(body.attachments),
    skills,
  });
  if (key) store.idempotency.set(key, message);
  if (previewState.id === "core-motion") acceptCoreMotionInput(message);
  emitEvent(id, { type: "message_added", message_id: message.id });
  if (previewState.id !== "core-motion") submitTurn(core, message);
  return json(message, 202);
}
