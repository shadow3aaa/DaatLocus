//! Browser OPFS-backed SQLite VFS, `navigator.locks` single-instance authority,
//! and `Storage.Medium` fallback (`DL.SingleApp`, `DL.Runtime.Storage`,
//! `DL.FrontendSettings`, `DL.Terminal.assignWorkspace`).
//!
//! Architecture:
//! - `Backend` and `rusqlite::Connection` remain synchronous on the UI WASM
//!   thread so `dl-app` requires no asynchronous IPC wrapper around snapshot reads.
//! - `DlWebVfs` (`"dl-opfs-vfs"`) registers directly with `rusqlite::ffi::sqlite3_vfs_register`,
//!   serving reads and writes against a sparse 4 KiB page map (`PAGE_BYTES = 4096`)
//!   in WASM RAM so single-page updates are O(1) in database size.
//! - Under `Store::configure_disk` (`PRAGMA locking_mode=EXCLUSIVE;
//!   PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;`), SQLite writes and
//!   syncs `dl.sqlite-journal`, writes and syncs `dl.sqlite`, and then unlinks
//!   `dl.sqlite-journal`. Every `xWrite`, `xTruncate`, `xSync`, and `xDelete`
//!   streams in strict FIFO order to `opfs-sync-worker.js`, which persists each
//!   step through `FileSystemSyncAccessHandle` (`write` + `flush` + `removeEntry`).
//! - On startup hydration, any surviving `dl.sqlite-journal` from an interrupted
//!   prior tab crash is loaded alongside `dl.sqlite` so SQLite performs standard
//!   hot-journal rollback on open.
//! - `navigator.locks` (`"daat-locus.instance.v1"`, `{ mode: "exclusive", ifAvailable: true }`)
//!   enforces `DL.SingleApp` single-writer exclusivity per origin. When another tab
//!   already holds the writer lock or OPFS `FileSystemSyncAccessHandle` is unavailable
//!   (e.g., private browsing restrictions), `bootstrap_web_storage` degrades cleanly to
//!   `WebStorageMedium::MemoryFallback` (`DL.Runtime.Storage.Medium.memory`).

#![cfg(target_family = "wasm")]

use rusqlite::{OpenFlags, ffi};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use wasm_bindgen::{JsCast, JsValue, closure::Closure};

/// SQLite VFS name registered with `sqlite3_vfs_register`.
pub const VFS_NAME: &str = "dl-opfs-vfs";
const VFS_NAME_CSTR: &[u8] = b"dl-opfs-vfs\0";

/// Default logical database filename inside `DlWebVfs` and OPFS.
pub const DEFAULT_DB_FILENAME: &str = "dl.sqlite";

/// Default OPFS root directory namespace.
pub const DEFAULT_OPFS_ROOT: &str = "daat-locus-v1";

/// Exclusive W3C Web Locks resource identifier (`DL.SingleApp`).
pub const INSTANCE_LOCK_NAME: &str = "daat-locus.instance.v1";

const PAGE_BYTES: usize = 4096;
const MAX_PATH_BYTES: usize = 512;
/// SQLite Julian Day epoch offset for `1970-01-01T00:00:00Z` in milliseconds
/// (`2440587.5 * 86_400_000`).
const UNIX_EPOCH_JULIAN_MS: i64 = 210_866_760_000_000;

/// Reason why persistent OPFS disk mode fell back to `Storage.Medium.memory`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebFallbackReason {
    /// Another tab in the same browser origin already holds `INSTANCE_LOCK_NAME`.
    AnotherInstanceRunning,
    /// `DL_IN_MEMORY` / explicit memory mode requested by caller.
    ExplicitMemoryMode,
    /// Browser environment does not expose OPFS or `FileSystemSyncAccessHandle`.
    OpfsUnavailable(String),
    /// Dedicated OPFS Sync Worker failed to initialize.
    WorkerBootFailed(String),
}

impl WebFallbackReason {
    pub fn message(&self) -> String {
        match self {
            Self::AnotherInstanceRunning => {
                "Another DaatLocus tab is already active in this browser profile; running in isolated in-memory mode.".into()
            }
            Self::ExplicitMemoryMode => "Running in explicit in-memory mode.".into(),
            Self::OpfsUnavailable(detail) => {
                format!("Persistent OPFS storage is unavailable ({detail}); running in in-memory mode.")
            }
            Self::WorkerBootFailed(detail) => {
                format!("OPFS storage worker could not start ({detail}); running in in-memory mode.")
            }
        }
    }
}

/// Active storage medium selected during `bootstrap_web_storage`
/// (`DL.Runtime.Storage.Medium.disk` vs `DL.Runtime.Storage.Medium.memory`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebStorageMedium {
    DiskOpfs {
        db_path: String,
        quota_bytes: Option<u64>,
        usage_bytes: Option<u64>,
    },
    MemoryFallback {
        reason: WebFallbackReason,
    },
}

/// Outcome of acquiring the origin-wide single-writer lock (`DL.SingleApp`).
pub enum SingleAppLockOutcome {
    Acquired(WebInstanceLock),
    AlreadyRunning,
    Unavailable,
}

/// Lifetime guard holding the unresolved Web Lock `Promise` until dropped.
pub struct WebInstanceLock {
    release_fn: Option<js_sys::Function>,
    _callback: Option<Closure<dyn FnMut(JsValue) -> js_sys::Promise>>,
}

impl WebInstanceLock {
    pub fn release(&mut self) {
        if let Some(release) = self.release_fn.take() {
            let _ = release.call0(&JsValue::UNDEFINED);
        }
        self._callback = None;
    }
}

impl Drop for WebInstanceLock {
    fn drop(&mut self) {
        self.release();
    }
}

/// Acquire the exclusive non-blocking `navigator.locks` writer lock (`DL.SingleApp`).
pub async fn acquire_single_app_lock(lock_name: &str) -> SingleAppLockOutcome {
    let global = js_sys::global();
    let Ok(navigator) = js_sys::Reflect::get(&global, &JsValue::from_str("navigator")) else {
        return SingleAppLockOutcome::Unavailable;
    };
    if navigator.is_undefined() || navigator.is_null() {
        return SingleAppLockOutcome::Unavailable;
    }
    let Ok(locks) = js_sys::Reflect::get(&navigator, &JsValue::from_str("locks")) else {
        return SingleAppLockOutcome::Unavailable;
    };
    if locks.is_undefined() || locks.is_null() {
        return SingleAppLockOutcome::Unavailable;
    }
    let Ok(request_val) = js_sys::Reflect::get(&locks, &JsValue::from_str("request")) else {
        return SingleAppLockOutcome::Unavailable;
    };
    let Ok(request_fn) = request_val.dyn_into::<js_sys::Function>() else {
        return SingleAppLockOutcome::Unavailable;
    };

    let options = js_sys::Object::new();
    let _ = js_sys::Reflect::set(
        &options,
        &JsValue::from_str("mode"),
        &JsValue::from_str("exclusive"),
    );
    let _ = js_sys::Reflect::set(&options, &JsValue::from_str("ifAvailable"), &JsValue::TRUE);

    let settled_state: Rc<RefCell<Option<Option<js_sys::Function>>>> = Rc::new(RefCell::new(None));
    let notify_resolve: Rc<RefCell<Option<js_sys::Function>>> = Rc::new(RefCell::new(None));

    let ready_promise = js_sys::Promise::new(&mut |resolve, _reject| {
        *notify_resolve.borrow_mut() = Some(resolve);
    });

    let settled_for_cb = Rc::clone(&settled_state);
    let notify_for_cb = Rc::clone(&notify_resolve);

    let lock_cb = Closure::<dyn FnMut(JsValue) -> js_sys::Promise>::new(move |lock: JsValue| {
        if lock.is_null() || lock.is_undefined() {
            *settled_for_cb.borrow_mut() = Some(None);
            if let Some(wake) = notify_for_cb.borrow_mut().take() {
                let _ = wake.call0(&JsValue::UNDEFINED);
            }
            return js_sys::Promise::resolve(&JsValue::UNDEFINED);
        }
        let mut hold_resolver: Option<js_sys::Function> = None;
        let hold_promise = js_sys::Promise::new(&mut |resolve, _reject| {
            hold_resolver = Some(resolve);
        });
        *settled_for_cb.borrow_mut() = Some(hold_resolver);
        if let Some(wake) = notify_for_cb.borrow_mut().take() {
            let _ = wake.call0(&JsValue::UNDEFINED);
        }
        hold_promise
    });

    let call_res = request_fn.call3(
        &locks,
        &JsValue::from_str(lock_name),
        &options,
        lock_cb.as_ref().unchecked_ref(),
    );
    if call_res.is_err() {
        return SingleAppLockOutcome::Unavailable;
    }

    let _ = wasm_bindgen_futures::JsFuture::from(ready_promise).await;
    let outcome = settled_state.borrow_mut().take();
    match outcome {
        Some(Some(release_fn)) => SingleAppLockOutcome::Acquired(WebInstanceLock {
            release_fn: Some(release_fn),
            _callback: Some(lock_cb),
        }),
        Some(None) => SingleAppLockOutcome::AlreadyRunning,
        None => SingleAppLockOutcome::Unavailable,
    }
}

/// Sparse 4 KiB page-backed file stored in WASM linear memory.
#[derive(Default)]
struct PageFile {
    pages: BTreeMap<u64, Box<[u8; PAGE_BYTES]>>,
    size: u64,
    lock_level: c_int,
}

impl PageFile {
    fn from_bytes(bytes: &[u8]) -> Self {
        let mut file = Self::default();
        if !bytes.is_empty() {
            file.write_at(0, bytes);
        }
        file
    }

    fn read_at(&self, offset: u64, dst: &mut [u8]) -> usize {
        if dst.is_empty() {
            return 0;
        }
        dst.fill(0);
        if offset >= self.size {
            return 0;
        }
        let available = (self.size - offset).min(dst.len() as u64) as usize;
        let mut pos = 0_usize;
        while pos < available {
            let abs = offset + pos as u64;
            let page_idx = abs / PAGE_BYTES as u64;
            let page_off = (abs % PAGE_BYTES as u64) as usize;
            let take = (PAGE_BYTES - page_off).min(available - pos);
            if let Some(page) = self.pages.get(&page_idx) {
                dst[pos..pos + take].copy_from_slice(&page[page_off..page_off + take]);
            }
            pos += take;
        }
        available
    }

    fn write_at(&mut self, offset: u64, src: &[u8]) {
        if src.is_empty() {
            return;
        }
        let mut pos = 0_usize;
        while pos < src.len() {
            let abs = offset + pos as u64;
            let page_idx = abs / PAGE_BYTES as u64;
            let page_off = (abs % PAGE_BYTES as u64) as usize;
            let take = (PAGE_BYTES - page_off).min(src.len() - pos);
            let page = self
                .pages
                .entry(page_idx)
                .or_insert_with(|| Box::new([0_u8; PAGE_BYTES]));
            page[page_off..page_off + take].copy_from_slice(&src[pos..pos + take]);
            pos += take;
        }
        let end = offset.saturating_add(src.len() as u64);
        if end > self.size {
            self.size = end;
        }
    }

    fn truncate(&mut self, new_size: u64) {
        if new_size >= self.size {
            self.size = new_size;
            return;
        }
        let first_drop_page = if new_size == 0 {
            0
        } else {
            (new_size - 1) / PAGE_BYTES as u64 + 1
        };
        self.pages.split_off(&first_drop_page);
        let tail_off = (new_size % PAGE_BYTES as u64) as usize;
        if tail_off != 0 {
            let boundary_idx = new_size / PAGE_BYTES as u64;
            if let Some(page) = self.pages.get_mut(&boundary_idx) {
                page[tail_off..].fill(0);
            }
        }
        self.size = new_size;
    }
}

struct WorkerTransport {
    worker: web_sys::Worker,
    next_seq: u64,
    next_req_id: u64,
    pending_barriers: BTreeMap<u64, js_sys::Function>,
    pending_workspaces: BTreeMap<u64, js_sys::Function>,
    _on_message: Closure<dyn FnMut(web_sys::MessageEvent)>,
    _on_error: Closure<dyn FnMut(web_sys::Event)>,
}

struct VfsRegistry {
    files: BTreeMap<String, PageFile>,
    config_files: BTreeMap<String, Vec<u8>>,
    workspaces: BTreeSet<String>,
    transport: Option<WorkerTransport>,
    instance_lock: Option<WebInstanceLock>,
    latched_error: Option<(c_int, String)>,
    medium: WebStorageMedium,
}

impl Default for VfsRegistry {
    fn default() -> Self {
        Self {
            files: BTreeMap::new(),
            config_files: BTreeMap::new(),
            workspaces: BTreeSet::new(),
            transport: None,
            instance_lock: None,
            latched_error: None,
            medium: WebStorageMedium::MemoryFallback {
                reason: WebFallbackReason::ExplicitMemoryMode,
            },
        }
    }
}

thread_local! {
    static REGISTRY: RefCell<VfsRegistry> = RefCell::new(VfsRegistry::default());
}

static VFS_REGISTERED: AtomicBool = AtomicBool::new(false);

fn normalize_vfs_key(raw: &str) -> String {
    let trimmed = raw.trim_start_matches('/');
    if trimmed.is_empty() {
        DEFAULT_DB_FILENAME.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn is_persisted_sqlite_key(key: &str) -> bool {
    key == DEFAULT_DB_FILENAME
        || key == "dl.sqlite-journal"
        || key == "dl.sqlite-wal"
        || key.ends_with(".sqlite")
        || key.ends_with(".sqlite-journal")
}

fn post_worker_op(build: impl FnOnce(u64) -> js_sys::Object) -> Result<(), c_int> {
    REGISTRY.with(|reg| {
        let mut reg = reg.borrow_mut();
        if let Some((code, _)) = &reg.latched_error {
            return Err(*code);
        }
        let Some(transport) = reg.transport.as_mut() else {
            return Ok(());
        };
        transport.next_seq += 1;
        let seq = transport.next_seq;
        let msg = build(seq);
        transport
            .worker
            .post_message(&msg)
            .map_err(|_| ffi::SQLITE_IOERR)
    })
}

/// Register `"dl-opfs-vfs"` with SQLite if not yet registered.
pub fn ensure_vfs_registered() -> Result<(), String> {
    if VFS_REGISTERED.load(Ordering::Acquire) {
        return Ok(());
    }
    let vfs = Box::new(ffi::sqlite3_vfs {
        iVersion: 2,
        szOsFile: std::mem::size_of::<DlVfsFile>() as c_int,
        mxPathname: MAX_PATH_BYTES as c_int,
        pNext: std::ptr::null_mut(),
        zName: VFS_NAME_CSTR.as_ptr().cast::<c_char>(),
        pAppData: std::ptr::null_mut(),
        xOpen: Some(vfs_open),
        xDelete: Some(vfs_delete),
        xAccess: Some(vfs_access),
        xFullPathname: Some(vfs_full_pathname),
        xDlOpen: None,
        xDlError: None,
        xDlSym: None,
        xDlClose: None,
        xRandomness: Some(vfs_randomness),
        xSleep: Some(vfs_sleep),
        xCurrentTime: Some(vfs_current_time),
        xGetLastError: Some(vfs_get_last_error),
        xCurrentTimeInt64: Some(vfs_current_time_i64),
        xSetSystemCall: None,
        xGetSystemCall: None,
        xNextSystemCall: None,
    });
    let raw = Box::into_raw(vfs);
    // SAFETY: `raw` is a heap-allocated, `'static`-lived `sqlite3_vfs` struct
    // with static method tables and null-terminated `VFS_NAME_CSTR`.
    let rc = unsafe { ffi::sqlite3_vfs_register(raw, 0) };
    if rc != ffi::SQLITE_OK {
        // SAFETY: registration failed, reclaim allocation.
        unsafe {
            drop(Box::from_raw(raw));
        }
        return Err(format!("sqlite3_vfs_register failed with code {rc}"));
    }
    VFS_REGISTERED.store(true, Ordering::Release);
    Ok(())
}

/// Bootstrap single-instance `navigator.locks` authority + Dedicated OPFS Sync Worker,
/// hydrating `dl.sqlite`, any surviving crash `dl.sqlite-journal`, `config/*`, and
/// bound `workspaces/*` into `DlWebVfs`.
pub async fn bootstrap_web_storage(
    worker_script_url: &str,
    opfs_root_dir: Option<&str>,
    force_memory: bool,
) -> WebStorageMedium {
    if let Err(err) = ensure_vfs_registered() {
        let medium = WebStorageMedium::MemoryFallback {
            reason: WebFallbackReason::WorkerBootFailed(err),
        };
        REGISTRY.with(|r| r.borrow_mut().medium = medium.clone());
        return medium;
    }

    if force_memory {
        let medium = WebStorageMedium::MemoryFallback {
            reason: WebFallbackReason::ExplicitMemoryMode,
        };
        REGISTRY.with(|r| r.borrow_mut().medium = medium.clone());
        return medium;
    }

    // Step 1: Acquire origin-wide single-writer lock (`DL.SingleApp`).
    let instance_lock = match acquire_single_app_lock(INSTANCE_LOCK_NAME).await {
        SingleAppLockOutcome::Acquired(lock) => Some(lock),
        SingleAppLockOutcome::AlreadyRunning => {
            let medium = WebStorageMedium::MemoryFallback {
                reason: WebFallbackReason::AnotherInstanceRunning,
            };
            REGISTRY.with(|r| r.borrow_mut().medium = medium.clone());
            return medium;
        }
        SingleAppLockOutcome::Unavailable => None,
    };

    // Step 2: Spawn Dedicated OPFS Sync Worker and hydrate persisted files.
    let opts = web_sys::WorkerOptions::new();
    opts.set_name("dl-opfs-sync");
    opts.set_type(web_sys::WorkerType::Classic);
    let worker = match web_sys::Worker::new_with_options(worker_script_url, &opts) {
        Ok(w) => w,
        Err(err) => {
            let detail = err.as_string().unwrap_or_else(|| format!("{err:?}"));
            let medium = WebStorageMedium::MemoryFallback {
                reason: WebFallbackReason::WorkerBootFailed(detail),
            };
            REGISTRY.with(|r| {
                let mut reg = r.borrow_mut();
                reg.instance_lock = instance_lock;
                reg.medium = medium.clone();
            });
            return medium;
        }
    };

    let hydrate_result: Rc<RefCell<Option<Result<JsValue, String>>>> = Rc::new(RefCell::new(None));
    let hydrate_resolve: Rc<RefCell<Option<js_sys::Function>>> = Rc::new(RefCell::new(None));
    let hydrate_promise = js_sys::Promise::new(&mut |resolve, _reject| {
        *hydrate_resolve.borrow_mut() = Some(resolve);
    });

    let hydrate_result_msg = Rc::clone(&hydrate_result);
    let hydrate_resolve_msg = Rc::clone(&hydrate_resolve);

    let on_message =
        Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |event: web_sys::MessageEvent| {
            let data = event.data();
            let msg_type = js_sys::Reflect::get(&data, &JsValue::from_str("type"))
                .ok()
                .and_then(|v| v.as_string())
                .unwrap_or_default();
            match msg_type.as_str() {
                "hydrated" => {
                    *hydrate_result_msg.borrow_mut() = Some(Ok(data));
                    if let Some(wake) = hydrate_resolve_msg.borrow_mut().take() {
                        let _ = wake.call0(&JsValue::UNDEFINED);
                    }
                }
                "io_error" => {
                    let code = js_sys::Reflect::get(&data, &JsValue::from_str("sqliteCode"))
                        .ok()
                        .and_then(|v| v.as_f64())
                        .map(|n| n as c_int)
                        .unwrap_or(ffi::SQLITE_IOERR);
                    let message = js_sys::Reflect::get(&data, &JsValue::from_str("message"))
                        .ok()
                        .and_then(|v| v.as_string())
                        .unwrap_or_else(|| "OPFS sync failure".into());
                    REGISTRY.with(|r| {
                        r.borrow_mut().latched_error = Some((code, message));
                    });
                }
                "barrier_done" => {
                    let id = js_sys::Reflect::get(&data, &JsValue::from_str("id"))
                        .ok()
                        .and_then(|v| v.as_f64())
                        .map(|n| n as u64)
                        .unwrap_or(0);
                    let resolver = REGISTRY.with(|r| {
                        r.borrow_mut()
                            .transport
                            .as_mut()
                            .and_then(|t| t.pending_barriers.remove(&id))
                    });
                    if let Some(resolve) = resolver {
                        let _ = resolve.call1(&JsValue::UNDEFINED, &data);
                    }
                }
                "workspace_created" => {
                    let id = js_sys::Reflect::get(&data, &JsValue::from_str("id"))
                        .ok()
                        .and_then(|v| v.as_f64())
                        .map(|n| n as u64)
                        .unwrap_or(0);
                    let resolver = REGISTRY.with(|r| {
                        r.borrow_mut()
                            .transport
                            .as_mut()
                            .and_then(|t| t.pending_workspaces.remove(&id))
                    });
                    if let Some(resolve) = resolver {
                        let _ = resolve.call1(&JsValue::UNDEFINED, &data);
                    }
                }
                _ => {}
            }
        });

    let hydrate_result_err = Rc::clone(&hydrate_result);
    let hydrate_resolve_err = Rc::clone(&hydrate_resolve);
    let on_error = Closure::<dyn FnMut(web_sys::Event)>::new(move |_event: web_sys::Event| {
        if hydrate_result_err.borrow().is_none() {
            *hydrate_result_err.borrow_mut() = Some(Err(
                "OPFS worker script failed to load or threw an error".into(),
            ));
            if let Some(wake) = hydrate_resolve_err.borrow_mut().take() {
                let _ = wake.call0(&JsValue::UNDEFINED);
            }
        } else {
            REGISTRY.with(|r| {
                r.borrow_mut().latched_error =
                    Some((ffi::SQLITE_IOERR, "OPFS sync worker crashed".into()));
            });
        }
    });

    worker.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    worker.set_onerror(Some(on_error.as_ref().unchecked_ref()));

    let init_msg = js_sys::Object::new();
    let _ = js_sys::Reflect::set(
        &init_msg,
        &JsValue::from_str("op"),
        &JsValue::from_str("hydrate"),
    );
    let _ = js_sys::Reflect::set(&init_msg, &JsValue::from_str("id"), &JsValue::from_f64(1.0));
    let _ = js_sys::Reflect::set(
        &init_msg,
        &JsValue::from_str("rootDir"),
        &JsValue::from_str(opfs_root_dir.unwrap_or(DEFAULT_OPFS_ROOT)),
    );

    if let Err(err) = worker.post_message(&init_msg) {
        worker.terminate();
        let medium = WebStorageMedium::MemoryFallback {
            reason: WebFallbackReason::WorkerBootFailed(format!("{err:?}")),
        };
        REGISTRY.with(|r| {
            let mut reg = r.borrow_mut();
            reg.instance_lock = instance_lock;
            reg.medium = medium.clone();
        });
        return medium;
    }

    let _ = wasm_bindgen_futures::JsFuture::from(hydrate_promise).await;
    let outcome = hydrate_result.borrow_mut().take();
    match outcome {
        Some(Ok(payload)) => {
            let ok = js_sys::Reflect::get(&payload, &JsValue::from_str("ok"))
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !ok {
                let err_msg = js_sys::Reflect::get(&payload, &JsValue::from_str("error"))
                    .ok()
                    .and_then(|v| v.as_string())
                    .unwrap_or_else(|| "OPFS SyncAccessHandle unavailable".into());
                worker.terminate();
                let medium = WebStorageMedium::MemoryFallback {
                    reason: WebFallbackReason::OpfsUnavailable(err_msg),
                };
                REGISTRY.with(|r| {
                    let mut reg = r.borrow_mut();
                    reg.instance_lock = instance_lock;
                    reg.medium = medium.clone();
                });
                return medium;
            }

            let quota_bytes = js_sys::Reflect::get(&payload, &JsValue::from_str("quota"))
                .ok()
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| v as u64);
            let usage_bytes = js_sys::Reflect::get(&payload, &JsValue::from_str("usage"))
                .ok()
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| v as u64);

            let medium = WebStorageMedium::DiskOpfs {
                db_path: DEFAULT_DB_FILENAME.to_owned(),
                quota_bytes,
                usage_bytes,
            };

            REGISTRY.with(|r| {
                let mut reg = r.borrow_mut();
                reg.files.clear();
                reg.config_files.clear();
                reg.workspaces.clear();
                reg.latched_error = None;

                if let Ok(db_buf) = js_sys::Reflect::get(&payload, &JsValue::from_str("dbBytes"))
                    && !db_buf.is_null()
                    && !db_buf.is_undefined()
                {
                    let bytes = js_sys::Uint8Array::new(&db_buf).to_vec();
                    reg.files
                        .insert(DEFAULT_DB_FILENAME.to_owned(), PageFile::from_bytes(&bytes));
                }

                if let Ok(jrnl_buf) =
                    js_sys::Reflect::get(&payload, &JsValue::from_str("journalBytes"))
                    && !jrnl_buf.is_null()
                    && !jrnl_buf.is_undefined()
                {
                    let bytes = js_sys::Uint8Array::new(&jrnl_buf).to_vec();
                    if !bytes.is_empty() {
                        reg.files
                            .insert("dl.sqlite-journal".to_owned(), PageFile::from_bytes(&bytes));
                    }
                }

                if let Ok(cfg_val) =
                    js_sys::Reflect::get(&payload, &JsValue::from_str("configFiles"))
                    && cfg_val.is_array()
                {
                    let arr = js_sys::Array::from(&cfg_val);
                    for entry in arr.iter() {
                        let path = js_sys::Reflect::get(&entry, &JsValue::from_str("path"))
                            .ok()
                            .and_then(|v| v.as_string());
                        let bytes = js_sys::Reflect::get(&entry, &JsValue::from_str("bytes"))
                            .ok()
                            .filter(|v| !v.is_null() && !v.is_undefined())
                            .map(|v| js_sys::Uint8Array::new(&v).to_vec());
                        if let (Some(path), Some(bytes)) = (path, bytes) {
                            reg.config_files.insert(path, bytes);
                        }
                    }
                }

                if let Ok(ws_val) = js_sys::Reflect::get(&payload, &JsValue::from_str("workspaces"))
                    && ws_val.is_array()
                {
                    let arr = js_sys::Array::from(&ws_val);
                    for item in arr.iter() {
                        if let Some(name) = item.as_string() {
                            reg.workspaces.insert(name);
                        }
                    }
                }

                reg.transport = Some(WorkerTransport {
                    worker,
                    next_seq: 0,
                    next_req_id: 1,
                    pending_barriers: BTreeMap::new(),
                    pending_workspaces: BTreeMap::new(),
                    _on_message: on_message,
                    _on_error: on_error,
                });
                reg.instance_lock = instance_lock;
                reg.medium = medium.clone();
            });
            medium
        }
        Some(Err(detail)) => {
            worker.terminate();
            let medium = WebStorageMedium::MemoryFallback {
                reason: WebFallbackReason::WorkerBootFailed(detail),
            };
            REGISTRY.with(|r| {
                let mut reg = r.borrow_mut();
                reg.instance_lock = instance_lock;
                reg.medium = medium.clone();
            });
            medium
        }
        None => {
            worker.terminate();
            let medium = WebStorageMedium::MemoryFallback {
                reason: WebFallbackReason::WorkerBootFailed(
                    "OPFS worker hydration did not respond".into(),
                ),
            };
            REGISTRY.with(|r| {
                let mut reg = r.borrow_mut();
                reg.instance_lock = instance_lock;
                reg.medium = medium.clone();
            });
            medium
        }
    }
}

/// Query the currently active `WebStorageMedium`.
pub fn current_medium() -> WebStorageMedium {
    REGISTRY.with(|r| r.borrow().medium.clone())
}

/// Open a `rusqlite::Connection` backed by `"dl-opfs-vfs"`.
pub fn open_sqlite_connection(path: &str) -> rusqlite::Result<rusqlite::Connection> {
    ensure_vfs_registered().map_err(|_| {
        rusqlite::Error::SqliteFailure(
            ffi::Error::new(ffi::SQLITE_CANTOPEN),
            Some("Failed to register dl-opfs-vfs".into()),
        )
    })?;
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    rusqlite::Connection::open_with_flags_and_vfs(path, flags, VFS_NAME)
}

/// Return any latched asynchronous OPFS sync failure `(sqlite_error_code, message)`.
pub fn last_sync_error() -> Option<(c_int, String)> {
    REGISTRY.with(|r| r.borrow().latched_error.clone())
}

/// Wait until all queued page writes, journal deletes, and config replacements
/// preceding this call have been flushed to OPFS `FileSystemSyncAccessHandle`s.
pub async fn flush_barrier() -> Result<(), String> {
    let promise_opt = REGISTRY.with(|r| {
        let mut reg = r.borrow_mut();
        if let Some((_, msg)) = &reg.latched_error {
            return Err(msg.clone());
        }
        let Some(transport) = reg.transport.as_mut() else {
            return Ok(None);
        };
        transport.next_req_id += 1;
        let req_id = transport.next_req_id;
        let mut resolver_slot = None;
        let promise = js_sys::Promise::new(&mut |resolve, _reject| {
            resolver_slot = Some(resolve);
        });
        if let Some(resolve) = resolver_slot {
            transport.pending_barriers.insert(req_id, resolve);
        }
        let msg = js_sys::Object::new();
        let _ = js_sys::Reflect::set(
            &msg,
            &JsValue::from_str("op"),
            &JsValue::from_str("barrier"),
        );
        let _ = js_sys::Reflect::set(
            &msg,
            &JsValue::from_str("id"),
            &JsValue::from_f64(req_id as f64),
        );
        if let Err(err) = transport.worker.post_message(&msg) {
            transport.pending_barriers.remove(&req_id);
            return Err(format!("Failed to post OPFS barrier: {err:?}"));
        }
        Ok(Some(promise))
    })?;

    let Some(promise) = promise_opt else {
        return Ok(());
    };
    let resp = wasm_bindgen_futures::JsFuture::from(promise)
        .await
        .map_err(|e| format!("OPFS barrier failed: {e:?}"))?;
    let ok = js_sys::Reflect::get(&resp, &JsValue::from_str("ok"))
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if ok {
        Ok(())
    } else {
        let detail = js_sys::Reflect::get(&resp, &JsValue::from_str("error"))
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_else(|| "OPFS barrier reported an error".into());
        Err(detail)
    }
}

/// Read a hydrated configuration file (`config/<rel_path>`, e.g. `"config.toml"`,
/// `"connections.json"`, `"mcp.json"`).
pub fn read_config_file(rel_path: &str) -> Option<Vec<u8>> {
    let key = rel_path.trim_start_matches('/');
    REGISTRY.with(|r| r.borrow().config_files.get(key).cloned())
}

/// Atomically replace a configuration file (`DL.FrontendSettings` `AtomicReplacement`)
/// in both the hydrated cache and OPFS `config/<rel_path>`.
pub fn write_config_file_atomic(rel_path: &str, bytes: &[u8]) -> Result<(), String> {
    let key = rel_path.trim_start_matches('/').to_owned();
    if key.is_empty() || key.contains("..") {
        return Err("Invalid configuration file path".into());
    }
    REGISTRY.with(|r| {
        let mut reg = r.borrow_mut();
        if let Some((_, err)) = &reg.latched_error {
            return Err(err.clone());
        }
        reg.config_files.insert(key.clone(), bytes.to_vec());
        if let Some(transport) = reg.transport.as_mut() {
            transport.next_seq += 1;
            let seq = transport.next_seq;
            let msg = js_sys::Object::new();
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("op"),
                &JsValue::from_str("config_write_atomic"),
            );
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("seq"),
                &JsValue::from_f64(seq as f64),
            );
            let _ =
                js_sys::Reflect::set(&msg, &JsValue::from_str("path"), &JsValue::from_str(&key));
            let payload = js_sys::Uint8Array::from(bytes);
            let _ = js_sys::Reflect::set(&msg, &JsValue::from_str("data"), &payload);
            transport
                .worker
                .post_message(&msg)
                .map_err(|e| format!("Failed to persist config '{key}': {e:?}"))?;
        }
        Ok(())
    })
}

/// Remove a configuration file from both the hydrated cache and OPFS.
pub fn remove_config_file(rel_path: &str) -> Result<(), String> {
    let key = rel_path.trim_start_matches('/').to_owned();
    REGISTRY.with(|r| {
        let mut reg = r.borrow_mut();
        reg.config_files.remove(&key);
        if let Some(transport) = reg.transport.as_mut() {
            transport.next_seq += 1;
            let seq = transport.next_seq;
            let msg = js_sys::Object::new();
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("op"),
                &JsValue::from_str("config_delete"),
            );
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("seq"),
                &JsValue::from_f64(seq as f64),
            );
            let _ =
                js_sys::Reflect::set(&msg, &JsValue::from_str("path"), &JsValue::from_str(&key));
            transport
                .worker
                .post_message(&msg)
                .map_err(|e| format!("Failed to remove config '{key}': {e:?}"))?;
        }
        Ok(())
    })
}

/// Check whether an allocated Session workspace directory (`workspace-<uuid>`)
/// exists in the OPFS workspace registry.
pub fn workspace_exists(dir_name: &str) -> bool {
    REGISTRY.with(|r| r.borrow().workspaces.contains(dir_name))
}

/// Synchronously reserve an exclusive Session workspace directory (`workspace-<uuid>`)
/// against the hydrated OPFS workspace registry and queue its OPFS creation
/// before committing its `WorkspaceId` binding row in SQLite (`DL.Terminal.assignWorkspace`).
pub fn reserve_workspace_dir_sync(dir_name: &str) -> Result<bool, String> {
    if dir_name.is_empty() || dir_name.contains('/') || dir_name.contains("..") {
        return Err("Invalid workspace directory name".into());
    }
    REGISTRY.with(|r| {
        let mut reg = r.borrow_mut();
        if let Some((_, err)) = &reg.latched_error {
            return Err(err.clone());
        }
        if reg.workspaces.contains(dir_name) {
            return Ok(false);
        }
        reg.workspaces.insert(dir_name.to_owned());
        if let Some(transport) = reg.transport.as_mut() {
            transport.next_req_id += 1;
            let req_id = transport.next_req_id;
            let msg = js_sys::Object::new();
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("op"),
                &JsValue::from_str("workspace_create_exclusive"),
            );
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("id"),
                &JsValue::from_f64(req_id as f64),
            );
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("name"),
                &JsValue::from_str(dir_name),
            );
            if let Err(err) = transport.worker.post_message(&msg) {
                reg.workspaces.remove(dir_name);
                return Err(format!("Failed to post workspace creation: {err:?}"));
            }
        }
        Ok(true)
    })
}

/// Atomically reserve an exclusive Session workspace directory (`workspace-<uuid>`)
/// before committing its `WorkspaceId` binding row in SQLite
/// (`DL.Terminal.assignWorkspace`: a collision is never adopted).
pub async fn create_workspace_dir_exclusive(dir_name: &str) -> Result<bool, String> {
    if dir_name.is_empty() || dir_name.contains('/') || dir_name.contains("..") {
        return Err("Invalid workspace directory name".into());
    }
    let promise_opt = REGISTRY.with(|r| {
        let mut reg = r.borrow_mut();
        if reg.workspaces.contains(dir_name) {
            return Ok(Err(()));
        }
        let Some(transport) = reg.transport.as_mut() else {
            reg.workspaces.insert(dir_name.to_owned());
            return Ok(Ok(None));
        };
        transport.next_req_id += 1;
        let req_id = transport.next_req_id;
        let mut resolver_slot = None;
        let promise = js_sys::Promise::new(&mut |resolve, _reject| {
            resolver_slot = Some(resolve);
        });
        if let Some(resolve) = resolver_slot {
            transport.pending_workspaces.insert(req_id, resolve);
        }
        let msg = js_sys::Object::new();
        let _ = js_sys::Reflect::set(
            &msg,
            &JsValue::from_str("op"),
            &JsValue::from_str("workspace_create_exclusive"),
        );
        let _ = js_sys::Reflect::set(
            &msg,
            &JsValue::from_str("id"),
            &JsValue::from_f64(req_id as f64),
        );
        let _ = js_sys::Reflect::set(
            &msg,
            &JsValue::from_str("name"),
            &JsValue::from_str(dir_name),
        );
        if let Err(err) = transport.worker.post_message(&msg) {
            transport.pending_workspaces.remove(&req_id);
            return Err(format!("Failed to post workspace creation: {err:?}"));
        }
        Ok(Ok(Some(promise)))
    })?;

    let promise = match promise_opt {
        Err(()) => return Ok(false),
        Ok(None) => return Ok(true),
        Ok(Some(p)) => p,
    };

    let resp = wasm_bindgen_futures::JsFuture::from(promise)
        .await
        .map_err(|e| format!("Workspace creation failed: {e:?}"))?;
    let created = js_sys::Reflect::get(&resp, &JsValue::from_str("created"))
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if created {
        REGISTRY.with(|r| {
            r.borrow_mut().workspaces.insert(dir_name.to_owned());
        });
        Ok(true)
    } else if let Some(err) = js_sys::Reflect::get(&resp, &JsValue::from_str("error"))
        .ok()
        .and_then(|v| v.as_string())
    {
        Err(err)
    } else {
        Ok(false)
    }
}

/// Roll back an uncommitted workspace directory if SQLite insertion of
/// `terminal_workspaces` fails (`DL.Terminal.assignWorkspace`).
pub fn rollback_uncommitted_workspace_dir(dir_name: &str) {
    REGISTRY.with(|r| {
        let mut reg = r.borrow_mut();
        reg.workspaces.remove(dir_name);
        if let Some(transport) = reg.transport.as_mut() {
            transport.next_seq += 1;
            let seq = transport.next_seq;
            let msg = js_sys::Object::new();
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("op"),
                &JsValue::from_str("workspace_remove"),
            );
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("seq"),
                &JsValue::from_f64(seq as f64),
            );
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("name"),
                &JsValue::from_str(dir_name),
            );
            let _ = transport.worker.post_message(&msg);
        }
    });
}

// ============================================================================
// Low-Level `sqlite3_vfs` & `sqlite3_io_methods` Callbacks
// ============================================================================

#[repr(C)]
struct DlVfsFile {
    base: ffi::sqlite3_file,
    key: Option<String>,
    persisted: bool,
    delete_on_close: bool,
    anonymous: Option<PageFile>,
}

static IO_METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 1,
    xClose: Some(io_close),
    xRead: Some(io_read),
    xWrite: Some(io_write),
    xTruncate: Some(io_truncate),
    xSync: Some(io_sync),
    xFileSize: Some(io_file_size),
    xLock: Some(io_lock),
    xUnlock: Some(io_unlock),
    xCheckReservedLock: Some(io_check_reserved_lock),
    xFileControl: Some(io_file_control),
    xSectorSize: Some(io_sector_size),
    xDeviceCharacteristics: Some(io_device_characteristics),
    xShmMap: None,
    xShmLock: None,
    xShmBarrier: None,
    xShmUnmap: None,
    xFetch: None,
    xUnfetch: None,
};

unsafe extern "C" fn vfs_open(
    _vfs: *mut ffi::sqlite3_vfs,
    z_name: ffi::sqlite3_filename,
    p_file: *mut ffi::sqlite3_file,
    flags: c_int,
    p_out_flags: *mut c_int,
) -> c_int {
    if p_file.is_null() {
        return ffi::SQLITE_CANTOPEN;
    }
    // Disarm `pMethods` first so SQLite never calls `xClose` on a failed `xOpen`.
    // SAFETY: SQLite allocates `szOsFile` (`size_of::<DlVfsFile>()`) bytes at `p_file`.
    unsafe {
        (*p_file).pMethods = std::ptr::null();
    }

    let delete_on_close = (flags & ffi::SQLITE_OPEN_DELETEONCLOSE) != 0;
    let create = (flags & ffi::SQLITE_OPEN_CREATE) != 0;

    let (key, persisted, anonymous) = if z_name.is_null() {
        (None, false, Some(PageFile::default()))
    } else {
        // SAFETY: `z_name` is a valid NUL-terminated C string supplied by SQLite.
        let Ok(raw_name) = unsafe { CStr::from_ptr(z_name) }.to_str() else {
            return ffi::SQLITE_CANTOPEN;
        };
        let key = normalize_vfs_key(raw_name);
        let exists = REGISTRY.with(|r| {
            let mut reg = r.borrow_mut();
            if reg.files.contains_key(&key) {
                true
            } else if create {
                reg.files.insert(key.clone(), PageFile::default());
                true
            } else {
                false
            }
        });
        if !exists {
            return ffi::SQLITE_CANTOPEN;
        }
        let persisted = !delete_on_close && is_persisted_sqlite_key(&key);
        (Some(key), persisted, None)
    };

    if !p_out_flags.is_null() {
        // SAFETY: `p_out_flags` is non-null and writable per SQLite VFS contract.
        unsafe {
            *p_out_flags = flags;
        }
    }

    let handle = DlVfsFile {
        base: ffi::sqlite3_file {
            pMethods: &IO_METHODS,
        },
        key,
        persisted,
        delete_on_close,
        anonymous,
    };
    // SAFETY: `p_file` has capacity `size_of::<DlVfsFile>()` and proper alignment.
    unsafe {
        std::ptr::write(p_file.cast::<DlVfsFile>(), handle);
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn vfs_delete(
    _vfs: *mut ffi::sqlite3_vfs,
    z_name: *const c_char,
    sync_dir: c_int,
) -> c_int {
    if z_name.is_null() {
        return ffi::SQLITE_IOERR_DELETE;
    }
    // SAFETY: `z_name` is NUL-terminated.
    let Ok(raw_name) = unsafe { CStr::from_ptr(z_name) }.to_str() else {
        return ffi::SQLITE_IOERR_DELETE;
    };
    let key = normalize_vfs_key(raw_name);
    REGISTRY.with(|r| {
        r.borrow_mut().files.remove(&key);
    });
    if is_persisted_sqlite_key(&key) {
        let rc = post_worker_op(|seq| {
            let msg = js_sys::Object::new();
            let _ =
                js_sys::Reflect::set(&msg, &JsValue::from_str("op"), &JsValue::from_str("delete"));
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("seq"),
                &JsValue::from_f64(seq as f64),
            );
            let _ =
                js_sys::Reflect::set(&msg, &JsValue::from_str("file"), &JsValue::from_str(&key));
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("syncDir"),
                &JsValue::from_bool(sync_dir != 0),
            );
            msg
        });
        if let Err(code) = rc {
            return code;
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn vfs_access(
    _vfs: *mut ffi::sqlite3_vfs,
    z_name: *const c_char,
    _flags: c_int,
    p_res_out: *mut c_int,
) -> c_int {
    if z_name.is_null() || p_res_out.is_null() {
        return ffi::SQLITE_IOERR;
    }
    // SAFETY: `z_name` is NUL-terminated and `p_res_out` is writable.
    let exists = unsafe { CStr::from_ptr(z_name) }
        .to_str()
        .ok()
        .is_some_and(|raw| {
            let key = normalize_vfs_key(raw);
            REGISTRY.with(|r| r.borrow().files.contains_key(&key))
        });
    unsafe {
        *p_res_out = c_int::from(exists);
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn vfs_full_pathname(
    _vfs: *mut ffi::sqlite3_vfs,
    z_name: *const c_char,
    n_out: c_int,
    z_out: *mut c_char,
) -> c_int {
    if z_name.is_null() || z_out.is_null() || n_out <= 1 {
        return ffi::SQLITE_CANTOPEN;
    }
    // SAFETY: `z_name` is NUL-terminated.
    let Ok(raw) = unsafe { CStr::from_ptr(z_name) }.to_str() else {
        return ffi::SQLITE_CANTOPEN;
    };
    let normalized = format!("/{}", normalize_vfs_key(raw));
    let Ok(c_str) = CString::new(normalized) else {
        return ffi::SQLITE_CANTOPEN;
    };
    let bytes = c_str.as_bytes_with_nul();
    if bytes.len() > n_out as usize {
        return ffi::SQLITE_CANTOPEN;
    }
    // SAFETY: `z_out` points to an `n_out`-byte buffer and `bytes.len() <= n_out`.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr().cast::<c_char>(), z_out, bytes.len());
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn vfs_randomness(
    _vfs: *mut ffi::sqlite3_vfs,
    n_byte: c_int,
    z_out: *mut c_char,
) -> c_int {
    if n_byte <= 0 || z_out.is_null() {
        return 0;
    }
    let len = n_byte as usize;
    // SAFETY: `z_out` has `len` writable bytes.
    let buf = unsafe { std::slice::from_raw_parts_mut(z_out.cast::<u8>(), len) };
    if getrandom::fill(buf).is_err() {
        buf.fill(0x5a);
    }
    n_byte
}

unsafe extern "C" fn vfs_sleep(_vfs: *mut ffi::sqlite3_vfs, microseconds: c_int) -> c_int {
    microseconds.max(0)
}

unsafe extern "C" fn vfs_current_time(_vfs: *mut ffi::sqlite3_vfs, p_time: *mut f64) -> c_int {
    if p_time.is_null() {
        return ffi::SQLITE_IOERR;
    }
    let mut ms: ffi::sqlite3_int64 = 0;
    let rc = unsafe { vfs_current_time_i64(_vfs, &raw mut ms) };
    if rc == ffi::SQLITE_OK {
        // SAFETY: `p_time` is non-null.
        unsafe {
            *p_time = (ms as f64) / 86_400_000.0;
        }
    }
    rc
}

unsafe extern "C" fn vfs_current_time_i64(
    _vfs: *mut ffi::sqlite3_vfs,
    p_time: *mut ffi::sqlite3_int64,
) -> c_int {
    if p_time.is_null() {
        return ffi::SQLITE_IOERR;
    }
    let unix_ms = i64::try_from(crate::time_port::unix_millis()).unwrap_or(0);
    // SAFETY: `p_time` is non-null.
    unsafe {
        *p_time = UNIX_EPOCH_JULIAN_MS.saturating_add(unix_ms);
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn vfs_get_last_error(
    _vfs: *mut ffi::sqlite3_vfs,
    n_byte: c_int,
    z_err_msg: *mut c_char,
) -> c_int {
    let err = REGISTRY.with(|r| r.borrow().latched_error.clone());
    let Some((code, msg)) = err else {
        return 0;
    };
    if !z_err_msg.is_null() && n_byte > 1 {
        let truncated: String = msg
            .bytes()
            .filter(|&b| b != 0)
            .take((n_byte as usize) - 1)
            .map(char::from)
            .collect();
        if let Ok(c_msg) = CString::new(truncated) {
            let bytes = c_msg.as_bytes_with_nul();
            // SAFETY: `bytes.len() <= n_byte`.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr().cast::<c_char>(),
                    z_err_msg,
                    bytes.len(),
                );
            }
        }
    }
    code
}

unsafe extern "C" fn io_close(p_file: *mut ffi::sqlite3_file) -> c_int {
    if p_file.is_null() {
        return ffi::SQLITE_OK;
    }
    // SAFETY: `p_file` was initialized by `vfs_open` as `DlVfsFile`.
    let handle = unsafe { &mut *p_file.cast::<DlVfsFile>() };
    if handle.delete_on_close
        && let Some(key) = handle.key.take()
    {
        REGISTRY.with(|r| {
            r.borrow_mut().files.remove(&key);
        });
    }
    handle.key = None;
    handle.anonymous = None;
    handle.base.pMethods = std::ptr::null();
    ffi::SQLITE_OK
}

unsafe extern "C" fn io_read(
    p_file: *mut ffi::sqlite3_file,
    z_buf: *mut c_void,
    i_amt: c_int,
    i_ofst: ffi::sqlite3_int64,
) -> c_int {
    if p_file.is_null() || z_buf.is_null() || i_amt < 0 || i_ofst < 0 {
        return ffi::SQLITE_IOERR_READ;
    }
    let len = i_amt as usize;
    let offset = i_ofst as u64;
    // SAFETY: `p_file` is `DlVfsFile` and `z_buf` has `len` writable bytes.
    let handle = unsafe { &*p_file.cast::<DlVfsFile>() };
    let dst = unsafe { std::slice::from_raw_parts_mut(z_buf.cast::<u8>(), len) };

    let read_bytes = if let Some(anon) = &handle.anonymous {
        anon.read_at(offset, dst)
    } else if let Some(key) = &handle.key {
        let Some(n) = REGISTRY.with(|r| r.borrow().files.get(key).map(|f| f.read_at(offset, dst)))
        else {
            return ffi::SQLITE_IOERR_READ;
        };
        n
    } else {
        return ffi::SQLITE_IOERR_READ;
    };

    if read_bytes < len {
        // SQLite requires short reads to zero-fill the unread tail buffer!
        ffi::SQLITE_IOERR_SHORT_READ
    } else {
        ffi::SQLITE_OK
    }
}

unsafe extern "C" fn io_write(
    p_file: *mut ffi::sqlite3_file,
    z_buf: *const c_void,
    i_amt: c_int,
    i_ofst: ffi::sqlite3_int64,
) -> c_int {
    if p_file.is_null() || z_buf.is_null() || i_amt < 0 || i_ofst < 0 {
        return ffi::SQLITE_IOERR_WRITE;
    }
    let len = i_amt as usize;
    let offset = i_ofst as u64;
    // SAFETY: `p_file` is `DlVfsFile` and `z_buf` points to `len` readable bytes.
    let handle = unsafe { &mut *p_file.cast::<DlVfsFile>() };
    let src = unsafe { std::slice::from_raw_parts(z_buf.cast::<u8>(), len) };

    if let Some(anon) = &mut handle.anonymous {
        anon.write_at(offset, src);
        return ffi::SQLITE_OK;
    }
    let Some(key) = handle.key.clone() else {
        return ffi::SQLITE_IOERR_WRITE;
    };

    let latched = REGISTRY.with(|r| r.borrow().latched_error.as_ref().map(|(c, _)| *c));
    if let Some(code) = latched {
        return code;
    }

    REGISTRY.with(|r| {
        let mut reg = r.borrow_mut();
        reg.files
            .entry(key.clone())
            .or_default()
            .write_at(offset, src);
    });

    if handle.persisted && !src.is_empty() {
        let rc = post_worker_op(|seq| {
            let msg = js_sys::Object::new();
            let _ =
                js_sys::Reflect::set(&msg, &JsValue::from_str("op"), &JsValue::from_str("write"));
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("seq"),
                &JsValue::from_f64(seq as f64),
            );
            let _ =
                js_sys::Reflect::set(&msg, &JsValue::from_str("file"), &JsValue::from_str(&key));
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("offset"),
                &JsValue::from_f64(offset as f64),
            );
            let data = js_sys::Uint8Array::from(src);
            let _ = js_sys::Reflect::set(&msg, &JsValue::from_str("data"), &data);
            msg
        });
        if let Err(code) = rc {
            return code;
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn io_truncate(
    p_file: *mut ffi::sqlite3_file,
    size: ffi::sqlite3_int64,
) -> c_int {
    if p_file.is_null() || size < 0 {
        return ffi::SQLITE_IOERR_TRUNCATE;
    }
    let new_size = size as u64;
    // SAFETY: `p_file` is `DlVfsFile`.
    let handle = unsafe { &mut *p_file.cast::<DlVfsFile>() };

    if let Some(anon) = &mut handle.anonymous {
        anon.truncate(new_size);
        return ffi::SQLITE_OK;
    }
    let Some(key) = handle.key.clone() else {
        return ffi::SQLITE_IOERR_TRUNCATE;
    };

    REGISTRY.with(|r| {
        if let Some(file) = r.borrow_mut().files.get_mut(&key) {
            file.truncate(new_size);
        }
    });

    if handle.persisted {
        let rc = post_worker_op(|seq| {
            let msg = js_sys::Object::new();
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("op"),
                &JsValue::from_str("truncate"),
            );
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("seq"),
                &JsValue::from_f64(seq as f64),
            );
            let _ =
                js_sys::Reflect::set(&msg, &JsValue::from_str("file"), &JsValue::from_str(&key));
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("size"),
                &JsValue::from_f64(new_size as f64),
            );
            msg
        });
        if let Err(code) = rc {
            return code;
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn io_sync(p_file: *mut ffi::sqlite3_file, _flags: c_int) -> c_int {
    if p_file.is_null() {
        return ffi::SQLITE_IOERR_FSYNC;
    }
    // SAFETY: `p_file` is `DlVfsFile`.
    let handle = unsafe { &*p_file.cast::<DlVfsFile>() };
    let latched = REGISTRY.with(|r| r.borrow().latched_error.as_ref().map(|(c, _)| *c));
    if let Some(code) = latched {
        return code;
    }
    if handle.persisted
        && let Some(key) = &handle.key
    {
        let key = key.clone();
        let rc = post_worker_op(|seq| {
            let msg = js_sys::Object::new();
            let _ =
                js_sys::Reflect::set(&msg, &JsValue::from_str("op"), &JsValue::from_str("sync"));
            let _ = js_sys::Reflect::set(
                &msg,
                &JsValue::from_str("seq"),
                &JsValue::from_f64(seq as f64),
            );
            let _ =
                js_sys::Reflect::set(&msg, &JsValue::from_str("file"), &JsValue::from_str(&key));
            msg
        });
        if let Err(code) = rc {
            return code;
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn io_file_size(
    p_file: *mut ffi::sqlite3_file,
    p_size: *mut ffi::sqlite3_int64,
) -> c_int {
    if p_file.is_null() || p_size.is_null() {
        return ffi::SQLITE_IOERR;
    }
    // SAFETY: `p_file` is `DlVfsFile` and `p_size` is writable.
    let handle = unsafe { &*p_file.cast::<DlVfsFile>() };
    let size = if let Some(anon) = &handle.anonymous {
        anon.size
    } else if let Some(key) = &handle.key {
        REGISTRY.with(|r| r.borrow().files.get(key).map_or(0, |f| f.size))
    } else {
        0
    };
    unsafe {
        *p_size = size as ffi::sqlite3_int64;
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn io_lock(p_file: *mut ffi::sqlite3_file, lock_type: c_int) -> c_int {
    if p_file.is_null() {
        return ffi::SQLITE_IOERR;
    }
    // SAFETY: `p_file` is `DlVfsFile`.
    let handle = unsafe { &mut *p_file.cast::<DlVfsFile>() };
    if let Some(anon) = &mut handle.anonymous {
        anon.lock_level = anon.lock_level.max(lock_type);
    } else if let Some(key) = &handle.key {
        REGISTRY.with(|r| {
            if let Some(file) = r.borrow_mut().files.get_mut(key) {
                file.lock_level = file.lock_level.max(lock_type);
            }
        });
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn io_unlock(p_file: *mut ffi::sqlite3_file, lock_type: c_int) -> c_int {
    if p_file.is_null() {
        return ffi::SQLITE_IOERR;
    }
    // SAFETY: `p_file` is `DlVfsFile`.
    let handle = unsafe { &mut *p_file.cast::<DlVfsFile>() };
    if let Some(anon) = &mut handle.anonymous {
        anon.lock_level = anon.lock_level.min(lock_type);
    } else if let Some(key) = &handle.key {
        REGISTRY.with(|r| {
            if let Some(file) = r.borrow_mut().files.get_mut(key) {
                file.lock_level = file.lock_level.min(lock_type);
            }
        });
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn io_check_reserved_lock(
    p_file: *mut ffi::sqlite3_file,
    p_res_out: *mut c_int,
) -> c_int {
    if p_file.is_null() || p_res_out.is_null() {
        return ffi::SQLITE_IOERR;
    }
    // SAFETY: `p_file` is `DlVfsFile` and `p_res_out` is writable.
    let handle = unsafe { &*p_file.cast::<DlVfsFile>() };
    let level = if let Some(anon) = &handle.anonymous {
        anon.lock_level
    } else if let Some(key) = &handle.key {
        REGISTRY.with(|r| r.borrow().files.get(key).map_or(0, |f| f.lock_level))
    } else {
        0
    };
    unsafe {
        *p_res_out = c_int::from(level >= ffi::SQLITE_LOCK_RESERVED);
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn io_file_control(
    _p_file: *mut ffi::sqlite3_file,
    _op: c_int,
    _p_arg: *mut c_void,
) -> c_int {
    ffi::SQLITE_NOTFOUND
}

unsafe extern "C" fn io_sector_size(_p_file: *mut ffi::sqlite3_file) -> c_int {
    PAGE_BYTES as c_int
}

unsafe extern "C" fn io_device_characteristics(_p_file: *mut ffi::sqlite3_file) -> c_int {
    // Intentionally 0 (conservative POSIX device assumptions) so SQLite never
    // elides rollback-journal headers or page syncs across our async OPFS stream.
    0
}
