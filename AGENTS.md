# Daat Locus Agent Guidelines

This file defines the repository's product and engineering boundaries.
The contribution guides cover development, validation and packaging.

## System Boundaries

The shared WebUI runs in the Windows/macOS Tauri client and optional browser entry.
The Actor/App backend, durable routing, incremental HTTP API and conversation
client are connected.

- A session is one session Core plus the worker Actors it creates. Session Cores
  have the fixed IM presentation; workers have the work presentation, including
  when opened in the main window. Reuse data/control hooks, not a
  container-dependent rendering mode. A narrow app navigation rail contains New
  session, Sessions, Apps, the native shared Browser workspace, device-local
  Virtual Displays on macOS/Android, and the account menu; mobile uses a modal
  navigation drawer. The session list shows active and archived sessions of every
  reachable account device. There is no Contacts page or account-wide Actor
  catalog. Worker references open a conversation dialog over their session.
  Settings use full-page categories.
- Virtual Displays is an Owner-only observation of existing device outputs, with
  transient image bytes rather than Actor resources. Viewing never creates or
  reconfigures screens, reconnects privileged transports, requests permissions or
  grants input control. Stop refreshing while the view is closed or backgrounded.
- Only session Cores accept Owner conversation input. Worker pages are observation
  views; they expose no composer or direct Owner message/attachment endpoints.
  Actor-to-Actor messages and delegation remain available within a session.
- Session Cores use a rounded multiline composer with attachments, a model selector
  and send/cancel controls. Preserve drafts when a send or upload fails.
- Derive local message/activity views from semantic events. Fetch heavy details
  on expansion and reconnect streams from the last consumed event cursor.
- Client interfaces use bounded queries and resumable incremental event streams,
  never repeated full-runtime snapshots.
- The desktop client owns its window and tray. Close hides the window; Quit client
  leaves the independent service running. The tray exposes only window visibility
  and client exit; service maintenance uses OS-owner CLI control.
  Keep the native loop on the main thread and the backend free of GUI dependencies.
  Reuse the existing Logo and account HTTP/SSE contracts. Native WebViews grant no
  JavaScript shell/filesystem/process capabilities; external links stay in the browser.
- The maintenance CLI uses clap for argument parsing, validation, help and version
  exits. Preserve the original terminal character logo and help palette. Parse
  arguments before opening storage or starting the runtime. Android embeds the same
  core with app-private Files, Web and an Owner-enabled PhoneUse native
  backend. PhoneUse alone may use Shizuku or librootkotlinx Root authorization;
  the service and other Apps keep their ordinary UID and sandbox. Terminal and
  broader native Apps remain future work.
- Enforce account ownership, authenticated remote authority and sandbox access at
  every operation. Restrictive process isolation must fail
  closed when the platform cannot enforce it.
  The explicitly approved macOS ComputerUse desktop capability is an exception to
  the device filesystem sandbox: target GUI apps retain the OS owner's access.
  Keep this exception inside ComputerUse; MCP has the separate trusted server
  boundary below, and sandboxed Apps retain their sandbox.
  Reject read-only remote authority and exclude Daat Locus's own processes/windows.
- Do not restore deleted modules merely to make the old product run or compile.
- Sessions are session Core Actors, not a separate entity. Do not recreate the old
  Session module, RuntimeTool, Dashboard, Sleep, or Workflow architecture through
  aliases, adapters, compatibility bridges, or renamed Apps. Git history preserves
  the former implementation.
- SCOPE/LSP and Coding wrappers are removed. Files/Skills are ordinary scoped App
  operations without file-version hash arguments or observations. Do not restore
  the engine or retain its build, hooks, dependency or documentation requirements.
- Preserve independently useful code; remove interfaces, state, dependencies,
  tests, and documentation that exist only to support the deleted system.

## Product Boundaries

- Actor = Agent core + installed App instances. The core is the Actor's execution
  mechanism, not a parallel business management system.
- App is a domain state machine exposing tools. It is the only tool abstraction.
- Standard MCP servers install as device-local App instances through AppsManager or
  the Owner Apps page. Adapt nonportable schemas inside DL; never require a custom
  MCP protocol. MCP servers run outside the device sandbox, including stdio
  children managed by DL. Ordinary local servers inherit the OS user's access;
  installation and calls retain authenticated hard authority and resource ownership.
  Device filesystem grants do not constrain server-internal effects. Keep process
  cleanup and require reviewed Sudo for OS administrator execution; ordinary calls
  cannot borrow an administrator connection.
  Tool execution has no implicit total time limit. Keep transport connection/write
  and cleanup limits separate from optional operation deadlines. MCP installations
  persist connection, startup and request timeouts; null startup/request deadlines
  wait until cancellation. Configuration changes never extend or replay an in-flight
  effect. Cancel MCP requests by their protocol request ID and retain uncertain outcomes.
  Apps declare no action review requirements or permission fingerprints. Refresh only at settled tool-group
  boundaries or the next input, preserving Actor identity/history and unchanged Apps.
  Session Cores compose the portable Actors, AdminActors and SuperSkills Apps. Only session
  Cores receive AdminActors and SuperSkills; Actors exposes the same tools and schemas for every
  Actor, including device discovery and bounded conversation reads within its session.
  Other Actors receive every
  device-provided App; there are no Actor App or tool capability allowlists.
  Do not require a common `get_state` tool or a separate App workspace UI.
- There is no preset Actor. Owner creates sessions; each new session creates its
  session Core on the device that hosts the session. Every worker is created and
  named by an Actor of its session and belongs to exactly that session; never preset
  a device executor. Workers cannot discover, message or delegate to another
  session's Actors. Owner can directly access any Actor through its stable
  conversation link. Creation/ownership is an internal permission relationship,
  not a user-visible access level.
- Ownership determines hierarchy; delegation does not change ownership or
  access. Results remain associated with the originating request.
- Each session Core directly exposes the portable Actors, AdminActors and SuperSkills Apps.
  SuperSkills provides bounded discovery, search and Skill-relative document reads on
  available account devices, including coordination Skills. Skill files stay device-local.
  Other Actors retain local Skills discovery and Files access. Hosted Actors
  on the same device install the same device-provided Apps; creation cannot select
  Apps. Do not retain App access lists, tool allowlists, delegation App ceilings,
  local read-only Actor identities or recipient lists. Hosted Actors perform
  research and filesystem/process/browser work with the account device sandbox.
  Workspace directories select execution locations and never define Actor authority. Authenticated remote authority and Actor-resource
  reference ownership remain execution boundaries, independent of App installation.
- Actor configuration is internal creation/persistence state, not a user management
  surface. Do not expose editors or client/native RPCs that rewrite Apps, workspace,
  instructions or filesystem roots. Assigned roles and task-specific instructions are
  adjustable working context, not permanent mandates. Non-Core Actors receive
  `worker.md` guidance to adapt roles and explicitly reply to role conflicts.
  Owner model selection stays a per-session conversation preference. A session Core
  may adjust its workers' models through AdminActors, never its own. Changes preserve live App
  resources and apply before the next inference at a settled tool-group boundary. There is no account or Actor
  Full access / Ask / Auto selector. Actor creation happens through the Actors App,
  without permission inheritance, and may send the new Actor's first task in the
  same call; a null model selects the account default. Name conflicts fail
  without side effects. Actors have no individual deletion operation.
  Creation accepts an initial authorization group which always includes recursive
  read/write access to the working directory and may include other explicit roots.
  Core grants this group to the execution device without review; ordinary Actors
  use the unified sandbox authorization flow. The group is never Actor configuration
  or an Actor-specific permission set. Persist new Core grants with Actor creation;
  retain input authority, remote restrictions and canonical path bindings.
- All Actors retain identity, configuration, context, and history until their
  session is deleted or an explicit Owner account-wide work reset. Reset is a
  settings-only maintenance operation: it stops execution and clears sessions,
  history, resources and grants on every reachable device, and creates no session;
  it preserves credentials, models, device trust and workspace files. Signed reset
  generations fence old business traffic from devices that reconnect later.
  Never expose reset, session archival or deletion to models or Apps.
  Completion, idleness, restart or worker shutdown must not recycle an Actor.
- Owner archives, unarchives and deletes whole sessions. Archival stops every
  execution in the session, awaits cleanup and rejects new messages on every
  local/remote path while preserving everything. Unarchive restores admission
  without replay. Only an archived session can be deleted; deletion removes its
  Actors, history, resources and events permanently. Individual Actors have no
  deletion operation.
  A session Core may archive/unarchive its workers only on an explicit Owner
  request, without review. Worker archival discards queued inputs and does not
  wait for delegated work; running work is left to finish. A session Core cannot
  archive itself.
- Project, investigation and general Actors use the same core and device Apps.
  Every Actor on a device uses the account's shared sandbox scopes. Workspace is
  an execution directory, never a permission boundary. Files and Terminal
  default to full-disk reads under OS permissions; writes require the shared device
  writable scopes. Explicit denials, remote authority and resource ownership still
  apply. Do not replace this default with runtime/PATH read allowlists.
  Descendant/background processes
  inherit that authority without dropping grants or gaining host-service access.
  Keep native isolation, process cleanup and authenticated remote restrictions.
- Guest conversation sharing, PIN sessions and quick-tunnel publication are removed.
  Accounts run either purely locally or interconnect through one public relay.
  Remove device-direct LAN, SSH, WebRTC, ICE/STUN and hole-punching paths.
  The relay uses one portable WSS protocol on Cloudflare Workers/DO or an ordinary
  public server; it is transport infrastructure, not an execution authority.
- Keep one shared WebUI for native and browser clients. A session Core shows explicit
  user deliveries, decisions and outcomes; it excludes intermediate model
  text and tool pipelines. Each request it delegates appears there as a compact
  task card with the recipient request's live status that opens the Actor
  conversation. While a session's workers run, a compact strip above its composer
  and a count on its session list entry open them; neither takes space when no
  worker runs.
  Other Actors interleave message bubbles, compact
  collapsible groups of consecutive tools and independent outcomes in chronological
  order. There is no elapsed-time bar or outer per-input activity disclosure.
  Activity lists flow in the conversation, without a nested scrolling box
  or fade mask. Actor popups never change this
  identity-based presentation. Keep no Actor sidebar or multi-page Dashboard.
  Show outcomes and failures in their conversation; keep no separate new-update
  notification widget. Private provider diagnostics are not conversation prose.
- Keep Skills as discoverable instruction resources accessed through Apps. Keep
  authentication, configuration, persistence, delivery, diagnostics, and access
  control as infrastructure. Do not introduce another skill execution engine.

Keep implementation and contract tests consistent with these boundaries.
Resource lifecycle, distribution and
profile-local daemon management are infrastructure, not separate business systems.

## Execution And Approval

Every session and every Actor stays on the device that hosts it. Nothing replicates
Actor identity, inbox, model context or conversation across devices; there is no
execution affinity, handoff, consensus, partition-recovery branch or history merge.
Other account devices use a session or Actor through authenticated remote invocation
while its host device is reachable, and see it unavailable otherwise. A session
Core may create workers on another reachable account device; they still belong to
the session, and session archival/deletion reaches them when that device is next
reachable. Interconnected accounts carry remote invocation over authenticated,
end-to-end encrypted logical channels carried exclusively by the public relay.
Worker/DO or an ordinary relay server must not own business state or commits.
Account metadata (configuration, credentials, device trust and reset generations)
synchronizes between devices without Actor replication. Preserve local crash
recovery, durable inputs and uncertain-effect protection. Resume inference, never
replay uncertain App effects. Every effect still requires device-side
authenticated authority and sandbox checks. Sandbox expansion uses the unified
review/application path.

- Each Actor has one serial inference/tool execution stream; Actors and sessions
  advance concurrently. A session Core uses AdminActors `stop` to stop one of its
  workers' whole current execution:
  atomically cancel every pending/running input and
  await worker/App cleanup. Keep identity, configuration, history and completed
  effects; later messages may start new work. Ordinary request `cancel` affects
  only its exact input. Stop never grants cross-account or remote readonly authority.
  Messages, progress, results and runtime notices enter a durable inbox. Each Actor
  has one continuous execution context. Admit buffered inputs while idle or after
  the entire current tool group settles; new messages never interrupt inference,
  retry backoff, tools or reviews. Preserve each input's source, cancellation,
  reply references and hard authority, isolating incompatible authorities.
  End inference naturally when the provider ends its turn. Send collaboration
  updates and results explicitly through messaging; final model text does not
  automatically reply to collaborators. When a local delegated request fails, is
  interrupted or completes without any answer to its requester, queue one runtime
  notice to that requester carrying the outcome and error code, never final model
  text. Keep delivery receipts and operation
  recovery separate from inference scheduling. Related-message IDs express
  correlation only, never authorization. Never promote Actor prose to Owner
  approval or let a restricted input borrow another input's authority.
  Actor communications use clickable bubbles with sender avatars and names above
  the bubble; outgoing bubbles
  retain recipient captions with a small recipient avatar. Creation
  and status queries use ordinary tool rows. Core hides Actor communications and
  tool rows; its delegations appear only as task cards.
- A session Core is a router with coordination tools only; it never executes device, web or
  code work itself. Its prompt states that structure, and it delegates such work
  without asking first, forwarding the user's original request and attachments
  with routing facts only; Actors own plans and technical choices. Core handles
  short coordination turns. Explicit durable deliveries can precede
  natural turn completion.
  Completing an input does not complete its delegated work. Progress and results
  return as correlated inputs; Core chooses meaningful user updates without polling
  or a second fast-response model. Core excludes platform patches, device project
  instructions and automatically injected Skill catalogs; it reads Skills on demand through SuperSkills.
- The Agent loop has no fixed message, ReAct-step or tool-batch count limit. On
  input-budget pressure have the current Actor write a handoff note before clearing
  the working window and injecting archive recovery instructions; preserve durable
  history. Actors App history reads remain scoped and paginated. Persist and replicate reset anchors and model-bound
  actual-usage calibration, without reusing stale usage or replaying uncertain effects.
- Record interrupted executions. Do not automatically replay App effects after
  restart, cancellation, configuration changes or resource shutdown.
- Auto uses an independent model request without worker history or execution
  tools on the device that executes the operation. Review never uses a session
  Core's serial inbox.
  Its only decisions are approve/deny. Errors, timeouts and invalid
  responses deny the operation without blocking for human approval. After a denial,
  the originating Actor may explicitly appeal its immutable approval ID to its
  session Core ("Core" below). Core judges authorization from its session
  conversation and asks the Owner
  when it is missing or unclear. It may resolve the appeal on any later active
  input, without a required reply format, delivery tool or message adjacency.
  Runtime trusts the current Core's decision, records its originating input and
  binds it to the immutable appeal and scopes. Never automatically replay the
  denied call or treat worker prose as Owner authorization.
  Core sends a bounded native
  decision to the operation device. That device checks the original scope and
  hard authority, records its local grant and notifies the Actor (an internal
  immediate message: inserted at the running request's next boundary, otherwise
  claimed as its next input); it must not run a Core App tool or require Core
  execution-context replication for approval.
- Apps declare no permission requests, action review criteria, approval bypasses
  or operation fingerprints. Sandboxed access is enforced by common sandbox infrastructure;
  MCP server execution follows its explicit OS-user trust boundary.
  Permissions belong to the account on the executing device, never an Actor.
  Only actual sandbox boundaries trigger review. If the backend can safely suspend
  the original operation, independently auto-review and resume only after the
  device scope and actual execution policy are updated. Otherwise return the
  limitation and let the Actor apply explicitly. Never replay whole tool effects.
- Explicit applications synchronously wait for automatic review if the originating
  incident has not been reviewed. Approval immediately remembers device scope and
  returns success without Core. Denial asynchronously forwards to Core and returns
  submitted; previously denied incidents skip automatic review. Deduplicate using
  immutable incident identity, never semantic operation hashes. Core checks Owner
  authorization and uses the existing consent-message decision mechanism.
- Applications and grants contain no Actor authorization key. Preserve request
  provenance separately for audit, resource ownership and reply delivery. Keep
  denials immutable and bind Core decisions to the original scope and authority.
  Cancellation, reconfiguration, reset and stale path bindings fence pending work.
  New scope does not update existing OS process policies by assertion: confirm
  backend application, or retain the old policy and require an explicit restart.
- Ordinary tool arguments contain no runtime review fields. Preserve original
  result/output and attach device-local source references. Only typed sandbox
  observations identify denied targets; never parse stderr, errno or command text.
  Models may propose exact missing roots against a native result reference, without
  claiming that reference proves a denial. Grants never replay the original call.
- Device scopes survive Actor creation, archival and cleanup; account work reset
  explicitly clears them. Directory scopes recursively cover future descendants;
  writes cover reads. No Actor-local grants, delegated scope snapshots, fingerprint
  memory, Ask cards, direct approval HTTP writes or approval-mode settings remain.
  Remote hard authority and resource ownership cannot be broadened by sandbox grants.
- Opened filesystem targets must stay within the effective policy; an earlier
  canonical-path check alone does not justify unsafe symlink-following I/O.
- Runtime directory names and roots, including `.daat-locus`, have no built-in
  filesystem blacklist. Apply ordinary scoped filesystem review and remembered
  grants to these paths; Terminal must not infer path permissions from command text.
  OAuth files, Actor delivery directories, native maintenance paths and runtime
  resources follow the same filesystem scope rules. Resource-reference ownership
  and authenticated maintenance authority remain independent of filesystem scope.
- Restrictive native process isolation needs platform-specific positive and
  negative tests. Never replace an unavailable sandbox with host execution.
- Sudo is the explicit desktop exception: review one immutable target invocation
  outside the sandbox as the OS user or through OS administrator authorization.
  Wait for Auto; on denial submit to Core asynchronously. Consent never replays
  effects or remembers unrestricted device access. Preserve hard authority,
  native connection policy identity and descendant cleanup. Android has no Sudo.
- The Web HTTP source uses bounded HTTP GET without page JavaScript,
  validates DNS/redirect destinations and does not inherit ambient credentials.
  Rendered Web uses isolated device-native WebViews under authenticated device authority;
  never share the account WebView's storage or native command grants. Read-only
  remote authority cannot navigate rendered pages.
- BrowserUse operates one device-level shared browser workspace. All hosted
  Actors share tabs and site sessions; per-Actor App instances are facades.
  Owner opens `/browser` through the same navigation as Virtual Displays. It
  replaces the content page, never a concurrent conversation pane or separate
  visible window. Shared WebUI controls an embedded native viewport; detaching
  it preserves tabs. Webpages sit below a transparent shell in the platform's native
  compositor (Windows DirectComposition, macOS view/layer tree, Android hardware
  ViewGroup). Never cut holes in webpages, pause them for overlays, or copy frames
  for composition. Generic DOM foreground geometry routes input only; do not
  enumerate widget types. Native resize updates geometry without hiding/reparenting.
  Native command grants match the main WebView, not every
  WebView parented to the main window. Hide preserves tabs;
  Actor/App shutdown never closes the shared browser. Owner and models can operate at any
  time. Model operations target a tab without changing the Owner's selected tab,
  route, native keyboard focus or foreground window. Keep background pages live
  with independent native input recipients and screenshots; only Owner actions
  attach/select a page. Same-tab Owner/model actions remain independent, with no
  ownership locks, reservations or stale-input blocking. Page changes and Owner
  input never invalidate or block browser operations.
  Observation references only identify screenshot coordinates and remain reusable;
  keep screenshots authorized through the calling Actor's resource ledger.
  The account UI and third-party pages never share native command grants or cookies.

## Client Service Contract

- Use bounded Actor/message/result/approval queries and monotonic event cursors.
  Stream small semantic facts and references; fetch heavy details on expansion.
- Re-check authorization for every live-stream emission and heartbeat, including
  expired/revoked account sessions. Register wakes before queries and
  respect consumer backpressure. No repeated full-runtime snapshots.
- Owner accesses any Actor; session model preferences are user-editable. The client
  opens a new or recent session; only archived sessions have a deletion control.
  Conversation URLs locate an Actor and never grant access.
  Owner decisions use session Core conversation consent. No guest share authorization exists.
- Construct source/reply/authority metadata on the server. Accept only opaque
  attachment IDs; a client path or forged source cannot grant access.
- Cookie writes require a trusted Origin and the request header; don't trust
  Host/Forwarded or add broad CORS. Keep private credentials out of observations.
- Resource bytes require Actor authorization and a controlled ledger path.
  HTML/SVG must use a sandbox CSP without same-origin privileges. Signatures
  cannot replace Actor access checks.
- Private persistence must establish OS Owner permissions before writing secret
  bytes and propagate permission failures, including on Windows.
- Configuration changes prepare a valid candidate and resolve removed Actor model
  preferences to the account default only after persistence succeeds. Providers
  and their models can always be removed; an empty model setup keeps input queued.
  Provider configuration changes hold the lifecycle lock over worker stop, persistence
  and publication. Model-only Actor preferences persist without stopping work. Persist
  the exact candidate in the service profile, not a request rebuilt later.
- Build the shared WebUI/authentication WASM independently before its consumers.
  Tauri owns native assets through frontendDist and its built-in compression;
  native companion services and Android core disable embedded-webui. Standalone
  browser-serving binaries enable embedded-webui and embed the same dist with zstd;
  headless builds use --no-default-features. DAAT_LOCUS_BUILD_WEBUI=0 remains a
  backend-check override. Rust build scripts never invoke Bun or wasm-pack.
  Packaging validates the appropriate UI host and rejects duplicate native assets.
- Native transport targets only the verified profile-local service, retains
  session cookies in the profile's WebView store and never returns them to JS.
  Preserve HTTP authorization, OPAQUE, bounded pull-based SSE/cancellation and
  resource access checks. Native resource previews have no native command grants;
  do not introduce broad CORS, arbitrary HTTP proxies or business-command replicas.
- Browser account login uses OPAQUE (RFC 9807) with the shared Rust/WASM suite and
  Argon2id. Passwords stay in the client; Worker/DO never stores or validates them.
  Remove the former Owner Token registry, Bearer path and token endpoints completely.
  Bind sessions to the account public-key namespace, exact profile and credential
  revision; use opaque HttpOnly cookies, never JavaScript/URL credential storage.
  Persist only hashed, profile-local sessions across service restarts. Default to
  30-day idle expiry with authenticated renewal; logout, credential changes and
  device revocation invalidate sessions. Startup outages retain retryable login
  recovery rather than opening the sign-in form.
  First registration needs a verified local OS-owner connection, not loopback alone.
  New devices join through OPAQUE account login without pairing codes or manual
  enrollment interfaces. Discovery hints cannot grant trust. Bind bootstrap to
  account, source, target, immutable device proof, Origin and transport context;
  encrypt private enrollment records with the one-login key. Verify local OS-owner
  installation and exact namespace before importing. Protect these records from Apps
  and observations. Local preferences remain separate from account authority.
  Account activation resumes gated workers; login/logout is not an Actor lifecycle.
  Browser builds compile the shared authentication crate to WASM with wasm-pack;
  backend-only builds must not invoke this toolchain.

- Account connectivity has two explicit persisted modes: local and relay.
  Relay accounts discover/synchronize authenticated devices automatically through
  the configured public WSS endpoint. Never infer a mode switch from a transient
  outage or silently turn a relay account into an independent local account.
  An explicit switch to local mode disconnects only this device without waiting
  for relay or peer acknowledgement, retaining local account data and trust.
  Provider OAuth credentials synchronize with account configuration over private
  authenticated device channels; credential files and their paths stay device-local.
  Keep no LAN, SSH, STUN, direct-address or per-feature connection controls.
  Default device labels come from OS APIs. Settings auto-save through serialized
  narrow patches or version-checked updates, including models/providers; keep failed input
  and pending edits without replaying uncertain effects. UI text states fields, actual status and actions, without
  descriptions of architecture, implementation features or redundant guidance.
- Provider settings use list/detail pages within the same dialog. Adding a model
  automatically discovers it; keep no discovery button. Use models.dev metadata
  for defaults and capability choices with custom values, validated cache updates
  and compiled fallback. Translate provider labels in the Chinese UI.

## Tools And Access

- External effects require actual tool calls. Assistant text alone does not
  execute commands, edit files, send messages, or complete a delivery.
- Check paths and access at execution time. UI visibility and model instructions
  cannot substitute for filesystem or tool permissions.
- Preserve explicit identifiers and freshness checks where stale state could
  cause an operation to target the wrong resource.
- Let code perform mechanical lookup, enumeration, deduplication, validation,
  persistence, and delivery bookkeeping. Let the model make semantic choices.
- Keep provider credentials and authorization tokens out of logs, results,
  observations, and client-visible diagnostics.

## Model-Facing JSON Schemas

The portable schema contract applies to App tool inputs, structured model
outputs, and freeform fallback schemas. Provider boundaries must receive valid
schemas; do not silently repair them through provider-specific normalization.

- Use `daat_locus_macros::model_schema` and `model_schema_for::<Type>()` for Rust
  model-facing types. Use a narrow schema-only mirror when necessary, rather
  than handwritten provider JSON.
- Root schemas are objects. Every object has `properties`, `required`, and
  `additionalProperties: false`. `required` lists only mandatory properties and
  is a duplicate-free subset of `properties`.
- Field presence and nullability are independent. `T` is required and non-null;
  `Nullable<T>` is required and nullable; `Presence<T>` is optional and preserves
  omission; `Presence<Nullable<T>>` preserves missing, explicit null and value.
  Ordinary `Option<T>` is optional and nullable, merging missing and null as None.
  Preserve these semantics recursively through model schemas and deserialization.
- Explicit field-level serde defaults make omission optional without permitting
  null for a non-null type. Apply defaults in business code/deserialization, never
  infer empty values, zero or false from a scalar type. Do not emit JSON Schema
  `default`; serialization omission alone does not define input optionality.
- Keep one canonical schema and validate calls against it. Enable upstream strict
  decoding only when every nested object already has all its properties required.
  Otherwise explicitly use non-strict calls; never turn omission into null or
  rewrite required sets for a provider. Unsupported upstream contracts fail
  explicitly rather than discarding presence information.
- Use scalars, homogeneous arrays, objects, nullable unions, and string enums.
  Avoid dynamic keys/maps, tuple arrays, payload-carrying enums, `prefixItems`,
  and schema-valued `additionalProperties`.
- Avoid composition/conditionals: `oneOf`, `allOf`, `anyOf`, `not`, `if`, `then`,
  `else`, `dependentRequired`, and `dependentSchemas`.
- Avoid nonportable validation keywords: string length, pattern, and format;
  numeric bounds and multiples; array bounds, uniqueness, and contains.
- Prefer inlined schemas. Do not place sibling keywords beside `$ref`.
- Keep names and descriptions concise. Validate dynamically supplied schemas
  when loading them, and test the final model-facing JSON.

## Data And Presentation

- Persisted account data and active work have no arbitrary aggregate size/count quotas.
  Long tool-output files live in profile-local temporary storage and expire 24 hours
  after creation, including across restarts. Keep Actor-resource authorization,
  safe cleanup, bounded reads, provider limits and transport backpressure.

- Shared activity and tool observations describe source facts with the natural
  structure of each domain. They must not contain rendered rows, glyphs,
  truncation, preview text, layout, colors, or expanded/collapsed state.
- Preserve original text for unstructured output and typed data for structured
  domains. Do not reconstruct semantic facts by parsing old render output.
- Clients own drafts, selection, scrolling, expansion, and local presentation.
  Such state must not become Actor execution state or persisted source data.
- Tool activity uses concise rows and domain content views. Never show raw tool
  payload/argument JSON or model-specific transcripts as a product fallback.
  Approval parameters remain fully inspectable through readonly labeled values.
  Actual source files and command output retain their original content.

## Working In This Repository

- Inspect Git status before edits. Preserve unrelated user changes, untracked
  work, and dirty submodules. Do not reset or overwrite them as part of cleanup.
- Work within the user's authorized scope. Do not deploy, publish, message
  others, rewrite pushed history, or delete persistent Actor data without the
  appropriate user authorization.
- Before recursive deletion or moving files, resolve absolute target paths and
  verify each remains inside the intended workspace or explicitly named
  directory. On Windows use native PowerShell operations with `-LiteralPath`;
  do not pass enumerated paths to another shell for deletion.
- Run relevant checks on retained modules. Record passed checks and blocked
  checks accurately; do not claim product usability from a library check.
- Use configured formatters for mechanical changes, inspect their output, and
  keep unrelated formatting out of semantic edits.
- Commit titles must be in English and identify the actual change. Keep commits
  coherent. Do not commit research directories, caches, generated artifacts,
  runtime logs, or unconfirmed experiments.

## Test Design And Maintenance

- Test an observable behavior, failure mode, or stable external contract of this
  repository. Be able to name a plausible regression that would make the test
  fail. Test count and coverage percentages are not goals by themselves.
- Use independent expected results: known vectors, explicit examples, invariants,
  or externally visible outcomes. Do not copy the implementation into a test,
  derive the expected result through the same code path, or merely compare two
  identical calls.
- Do not test Rust/TypeScript language guarantees, derived traits, enum inequality,
  trivial field assignment, constant values, path-joining getters, or third-party
  libraries in isolation. Exercise our integration behavior when it adds a risk.
- Do not use source-code searches or regular expressions over implementation files
  as unit tests. Use compiler, type, lint, or architecture checks for static rules;
  exercise the resulting behavior for runtime contracts.
- Avoid tests that freeze incidental wording, colors, CSS classes, whitespace,
  private helper structure, field counts, or arbitrary batching boundaries. Exact
  assertions are appropriate for wire formats, escaping, accessibility semantics,
  security boundaries, and other explicit contracts.
- Assert the claimed outcome. A nonempty file, successful serialization, absence
  of an exception, or echoed input alone does not establish correct contents,
  persistence, fallback, authorization, or execution. Mocks must not supply the
  behavior the test claims to verify.
- Static rendering can verify initial markup, escaping, and accessibility
  attributes. It cannot prove clicks, subscriptions, language updates on mounted
  views, refresh, synchronization, or draft retention across a transition.
  Exercise that transition through the real controller/component, or remove the
  claim and the redundant test; wiring the expected state in a fixture proves
  nothing about the production integration.
- Do not assert literal translated copy to test localization or business status.
  Check locale selection and resource integrity separately. UI behavior tests may
  locate a semantic control through the current resource, and must assert the
  actual state/action. Preserve exact fixture text when testing user data,
  original tool output, escaping, or privacy; it is not interface copy.
- Put each case at the narrowest useful boundary. Unit tests cover nontrivial
  decisions and transformations; integration tests cover persistence, HTTP,
  process isolation, and coordination. Repeat a scenario at another layer only
  when it protects a distinct failure mode. Prefer table cases to copied tests.
- Keep normal tests deterministic and isolated: temporary storage, controlled
  inputs and clocks, local fake services, bounded waits, and restored global
  state. Never depend on a real account, credentials, mutable external catalogs,
  public network, or a developer's home data. External-environment checks must be
  explicitly opt-in and report unavailable prerequisites accurately.
- Await asynchronous assertions and propagate failures. Missing prerequisites
  must be reported as ignored/opt-in or fail with a clear reason, never silently
  return early and report success. Native process sandbox tests are the narrow
  exception: run them in the normal suite and return only when the shared
  capability probe explicitly reports an unsupported platform prerequisite,
  writing the reason directly to stderr. Such a return is unavailable coverage,
  not a passing isolation check. Probe errors, malformed output, permission
  failures and real sandbox launch failures must fail the test. Keep platform CI
  sandbox prerequisites provisioned; explicitly run opt-in privilege cases there.
  Use self-cleaning unique temporary directories; normal tests must not write
  benchmark reports or fixed paths in the checkout.
- Regression tests must exercise the mechanism that caused the bug and assert
  the corrected result; where practical, confirm they fail before the fix. Keep
  authentication, authorization, sandbox positive/negative cases, protocol/schema
  contracts, data integrity, recovery, and uncertain-effect replay protections.
- Do not add tests for every reversible cosmetic edit or one-line wrapper.
  Remove obsolete, tautological, or redundant cases and their unused fixtures;
  do not weaken meaningful assertions or delete valuable coverage to hide a failure.
  Report separately which checks ran and which were not run.

## Source And Documentation

- Keep prompts short and imperative. Define desired actions with positive
  instructions; keep each rule focused and state it once.
  Ground instructions in context the reading model can observe and actions it
  can perform through its outputs or tools. Preserve abstract solution and recovery
  methods; keep concrete call names and parameter recipes in schemas. Keep
  explanations, examples and implementation details only when needed for action.
  Integrate user-facing language requirements into the reply style: concise
  natural language, task names, and avoidance of raw tool names and internal
  details. Provide technical detail when requested or needed for a user decision.
- Actor and approval-role instructions live in `src/prompts`; runner
  injects Actor instructions independently of App installation. Put on-demand
  cross-tool guidance in `src/builtin_skills`; keep tool descriptions and schemas
  with each App. Apps have no ambient documentation interface. Keep no partial
  root `prompts` directory.
- WebUI text uses matching `webui/src/locales/en-US.json` and `zh-CN.json` catalogs.
  Default to the browser's first supported language, with English fallback;
  General settings offer browser default, Chinese and English with automatic save.
  Language changes update existing views. Preserve user text and original source content.
- Use `tests/http_api.rs` with contract suites in `tests/http` and reusable isolated
  account/server fixtures in `tests/support`. Do not restore the simulated UI example.
- Keep implementation contracts in code and behavior tests. Development,
  validation and packaging instructions belong in CONTRIBUTING documents.
  Keep architecture documents, task journals, screenshot handoff records,
  progress checklists and release-log Markdown out of the repository. Publish
  release notes on GitHub Releases. The repository needs no Git submodules.
