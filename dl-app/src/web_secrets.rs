//! Browser secret store backed by a non-extractable W3C WebCrypto `AES-GCM`
//! 256-bit `CryptoKey` and IndexedDB ciphertext storage.
//!
//! Security & Architecture:
//! - Generates a non-extractable (`extractable: false`) 256-bit `AES-GCM`
//!   `CryptoKey` via `crypto.subtle.generateKey(...)` and persists the opaque
//!   `CryptoKey` handle in IndexedDB (`"daat-locus-secrets-v1"` / `"keys"`).
//!   Raw key bytes can never be exported or read by JavaScript.
//! - Encrypts Provider API keys/OAuth credentials, GitHub tokens, MCP secrets,
//!   and Device pairing secrets using fresh 96-bit CSPRNG IVs (`getrandom`) and
//!   domain-separated Additional Authenticated Data (`additionalData = full_key`)
//!   so ciphertexts cannot be transplanted across secret identifiers.
//! - Hydrates decrypted entries during `bootstrap().await` (before `dl-app`
//!   renders its first frame) so synchronous `connections.rs`, `mcp_settings.rs`,
//!   and `providers.rs` reads remain non-blocking while mutations immediately
//!   update the in-memory vault and queue ordered write-through encryption to
//!   IndexedDB.

#![cfg(target_family = "wasm")]

use anyhow::{Result, bail};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Mutex;
use wasm_bindgen::{JsCast, JsValue, closure::Closure};

const IDB_NAME: &str = "daat-locus-secrets-v1";
const IDB_VERSION: u32 = 1;
const STORE_KEYS: &str = "keys";
const STORE_CIPHERTEXTS: &str = "ciphertexts";
const MASTER_KEY_ID: &str = "master-aes-gcm-256";
const AES_GCM_IV_BYTES: usize = 12;

/// Logical secret namespace preventing cross-subsystem key collisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretDomain {
    Mcp,
    Github,
    Device,
}

impl SecretDomain {
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::Mcp => "mcp",
            Self::Github => "github",
            Self::Device => "device",
        }
    }

    fn qualify(self, id: &str) -> String {
        format!("{}:{id}", self.prefix())
    }
}

/// Runtime persistence posture of the browser secret vault.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebSecretsStatus {
    Uninitialized,
    PersistentWebCrypto,
    EphemeralMemoryOnly(String),
}

struct VaultCache {
    status: WebSecretsStatus,
    entries: BTreeMap<String, (u64, String)>,
    revisions: BTreeMap<String, u64>,
}

impl Default for VaultCache {
    fn default() -> Self {
        Self {
            status: WebSecretsStatus::Uninitialized,
            entries: BTreeMap::new(),
            revisions: BTreeMap::new(),
        }
    }
}

static VAULT: Mutex<VaultCache> = Mutex::new(VaultCache {
    status: WebSecretsStatus::Uninitialized,
    entries: BTreeMap::new(),
    revisions: BTreeMap::new(),
});

struct JsCryptoBackend {
    db: JsValue,
    subtle: web_sys::SubtleCrypto,
    master_key: web_sys::CryptoKey,
    write_chain: js_sys::Promise,
}

thread_local! {
    static CRYPTO_BACKEND: RefCell<Option<Rc<RefCell<JsCryptoBackend>>>> = const { RefCell::new(None) };
}

/// Initialize the non-extractable WebCrypto `AES-GCM` master key in IndexedDB
/// and hydrate all stored secrets before `dl-app` starts rendering.
pub async fn bootstrap() -> WebSecretsStatus {
    match bootstrap_inner().await {
        Ok((backend, decrypted)) => {
            CRYPTO_BACKEND.with(|slot| {
                *slot.borrow_mut() = Some(Rc::new(RefCell::new(backend)));
            });
            let mut guard = VAULT.lock().unwrap_or_else(|e| e.into_inner());
            guard.entries.clear();
            guard.revisions.clear();
            for (k, rev, plaintext) in decrypted {
                guard.revisions.insert(k.clone(), rev);
                guard.entries.insert(k, (rev, plaintext));
            }
            guard.status = WebSecretsStatus::PersistentWebCrypto;
            WebSecretsStatus::PersistentWebCrypto
        }
        Err(reason) => {
            let status = WebSecretsStatus::EphemeralMemoryOnly(reason);
            let mut guard = VAULT.lock().unwrap_or_else(|e| e.into_inner());
            guard.status = status.clone();
            status
        }
    }
}

/// Synchronously read a secret from the hydrated vault.
pub fn get(domain: SecretDomain, id: &str) -> Result<Option<String>> {
    if id.is_empty() {
        bail!("Secret identifier cannot be empty");
    }
    let full_key = domain.qualify(id);
    let guard = VAULT.lock().unwrap_or_else(|e| e.into_inner());
    if matches!(guard.status, WebSecretsStatus::Uninitialized) {
        bail!("Browser secret vault has not been bootstrapped yet");
    }
    Ok(guard.entries.get(&full_key).map(|(_, v)| v.clone()))
}

/// Store or clear (`None`) a secret, updating the synchronous vault immediately
/// and queueing ordered `AES-GCM` encryption / deletion to IndexedDB.
pub fn put(domain: SecretDomain, id: &str, value: Option<&str>) -> Result<()> {
    if id.is_empty() {
        bail!("Secret identifier cannot be empty");
    }
    let full_key = domain.qualify(id);
    let rev = {
        let mut guard = VAULT.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(guard.status, WebSecretsStatus::Uninitialized) {
            bail!("Browser secret vault has not been bootstrapped yet");
        }
        let next_rev = guard
            .revisions
            .get(&full_key)
            .copied()
            .unwrap_or(0)
            .saturating_add(1);
        guard.revisions.insert(full_key.clone(), next_rev);
        match value {
            Some(secret) => {
                guard
                    .entries
                    .insert(full_key.clone(), (next_rev, secret.to_owned()));
            }
            None => {
                guard.entries.remove(&full_key);
            }
        }
        next_rev
    };

    let owned_value = value.map(str::to_owned);
    schedule_persist(full_key, rev, owned_value);
    Ok(())
}

// Convenience helpers matching `dl-app/src/{connections.rs, mcp_settings.rs}`.

pub fn mcp_secret(credential_id: &str) -> Result<Option<String>> {
    get(SecretDomain::Mcp, credential_id)
}

pub fn set_mcp_secret(credential_id: &str, value: Option<&str>) -> Result<()> {
    put(SecretDomain::Mcp, credential_id, value)
}

pub fn device_secret(device_id: &str) -> Result<Option<String>> {
    get(SecretDomain::Device, device_id)
}

pub fn set_device_secret(device_id: &str, value: Option<&str>) -> Result<()> {
    put(SecretDomain::Device, device_id, value)
}

// ============================================================================
// Internal WebCrypto (`AES-GCM` 256) & IndexedDB Implementation
// ============================================================================

fn schedule_persist(full_key: String, rev: u64, value: Option<String>) {
    let backend_opt = CRYPTO_BACKEND.with(|slot| slot.borrow().clone());
    let Some(backend_rc) = backend_opt else {
        return;
    };

    wasm_bindgen_futures::spawn_local(async move {
        let prev_chain = backend_rc.borrow().write_chain.clone();
        let mut resolve_next: Option<js_sys::Function> = None;
        let next_gate = js_sys::Promise::new(&mut |resolve, _reject| {
            resolve_next = Some(resolve);
        });
        backend_rc.borrow_mut().write_chain = next_gate;

        let _ = wasm_bindgen_futures::JsFuture::from(prev_chain).await;

        // Check whether a newer revision already superseded `rev` while queued.
        let latest_rev = VAULT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .revisions
            .get(&full_key)
            .copied()
            .unwrap_or(0);

        if latest_rev == rev {
            let (db, subtle, master_key) = {
                let b = backend_rc.borrow();
                (b.db.clone(), b.subtle.clone(), b.master_key.clone())
            };
            let persist_res = match value {
                Some(plaintext) => {
                    encrypt_and_put(&db, &subtle, &master_key, &full_key, rev, &plaintext).await
                }
                None => idb_delete(&db, STORE_CIPHERTEXTS, &full_key).await,
            };
            if let Err(err) = persist_res {
                eprintln!("DL web_secrets persistence error for '{full_key}': {err}");
            }
        }

        if let Some(done) = resolve_next {
            let _ = done.call0(&JsValue::UNDEFINED);
        }
    });
}

async fn bootstrap_inner()
-> std::result::Result<(JsCryptoBackend, Vec<(String, u64, String)>), String> {
    let window = web_sys::window().ok_or_else(|| "Browser Window is unavailable".to_owned())?;
    let crypto = window
        .crypto()
        .map_err(|e| format!("window.crypto is unavailable: {}", js_err_string(&e)))?;
    let subtle = crypto.subtle();

    let db = open_indexed_db().await?;
    let master_key = load_or_create_master_key(&db, &subtle).await?;
    let raw_records = idb_get_all_ciphertexts(&db).await?;

    let mut decrypted = Vec::with_capacity(raw_records.len());
    for (full_key, rev, iv, ciphertext) in raw_records {
        match decrypt_record(&subtle, &master_key, &full_key, &iv, &ciphertext).await {
            Ok(plaintext) => decrypted.push((full_key, rev, plaintext)),
            Err(err) => {
                // Corrupt or tampered ciphertext fails GCM tag verification; skip it cleanly.
                eprintln!("DL web_secrets skipped unverifiable record '{full_key}': {err}");
            }
        }
    }

    Ok((
        JsCryptoBackend {
            db,
            subtle,
            master_key,
            write_chain: js_sys::Promise::resolve(&JsValue::UNDEFINED),
        },
        decrypted,
    ))
}

async fn load_or_create_master_key(
    db: &JsValue,
    subtle: &web_sys::SubtleCrypto,
) -> std::result::Result<web_sys::CryptoKey, String> {
    if let Some(existing) = idb_get(db, STORE_KEYS, MASTER_KEY_ID).await?
        && let Ok(key) = existing.dyn_into::<web_sys::CryptoKey>()
    {
        return Ok(key);
    }

    let alg = js_sys::Object::new();
    let _ = js_sys::Reflect::set(
        &alg,
        &JsValue::from_str("name"),
        &JsValue::from_str("AES-GCM"),
    );
    let _ = js_sys::Reflect::set(
        &alg,
        &JsValue::from_str("length"),
        &JsValue::from_f64(256.0),
    );

    let usages = js_sys::Array::new();
    usages.push(&JsValue::from_str("encrypt"));
    usages.push(&JsValue::from_str("decrypt"));

    // `extractable = false`: browser enforces that raw key bytes can never be exported!
    let promise = subtle
        .generate_key_with_object(&alg, false, &usages)
        .map_err(|e| format!("SubtleCrypto.generateKey failed: {}", js_err_string(&e)))?;
    let key_val = wasm_bindgen_futures::JsFuture::from(promise)
        .await
        .map_err(|e| format!("SubtleCrypto.generateKey rejected: {}", js_err_string(&e)))?;
    let crypto_key: web_sys::CryptoKey = key_val
        .dyn_into()
        .map_err(|_| "SubtleCrypto.generateKey did not return a CryptoKey".to_owned())?;

    idb_put(db, STORE_KEYS, MASTER_KEY_ID, crypto_key.as_ref()).await?;
    Ok(crypto_key)
}

fn build_aes_gcm_params(iv: &[u8], aad: &[u8]) -> js_sys::Object {
    let params = js_sys::Object::new();
    let _ = js_sys::Reflect::set(
        &params,
        &JsValue::from_str("name"),
        &JsValue::from_str("AES-GCM"),
    );
    let iv_arr = js_sys::Uint8Array::from(iv);
    let _ = js_sys::Reflect::set(&params, &JsValue::from_str("iv"), &iv_arr);
    let aad_arr = js_sys::Uint8Array::from(aad);
    let _ = js_sys::Reflect::set(&params, &JsValue::from_str("additionalData"), &aad_arr);
    let _ = js_sys::Reflect::set(
        &params,
        &JsValue::from_str("tagLength"),
        &JsValue::from_f64(128.0),
    );
    params
}

async fn encrypt_and_put(
    db: &JsValue,
    subtle: &web_sys::SubtleCrypto,
    master_key: &web_sys::CryptoKey,
    full_key: &str,
    rev: u64,
    plaintext: &str,
) -> std::result::Result<(), String> {
    let mut iv = [0_u8; AES_GCM_IV_BYTES];
    getrandom::fill(&mut iv).map_err(|_| "CSPRNG unavailable for AES-GCM IV".to_owned())?;

    let params = build_aes_gcm_params(&iv, full_key.as_bytes());
    let pt_arr = js_sys::Uint8Array::from(plaintext.as_bytes());
    let enc_promise = subtle
        .encrypt_with_object_and_js_u8_array(&params, master_key, &pt_arr)
        .map_err(|e| format!("SubtleCrypto.encrypt failed: {}", js_err_string(&e)))?;
    let ct_buf = wasm_bindgen_futures::JsFuture::from(enc_promise)
        .await
        .map_err(|e| format!("SubtleCrypto.encrypt rejected: {}", js_err_string(&e)))?;

    let record = js_sys::Object::new();
    let _ = js_sys::Reflect::set(
        &record,
        &JsValue::from_str("iv"),
        &js_sys::Uint8Array::from(iv.as_slice()),
    );
    let _ = js_sys::Reflect::set(
        &record,
        &JsValue::from_str("ciphertext"),
        &js_sys::Uint8Array::new(&ct_buf),
    );
    let _ = js_sys::Reflect::set(
        &record,
        &JsValue::from_str("rev"),
        &JsValue::from_f64(rev as f64),
    );

    idb_put(db, STORE_CIPHERTEXTS, full_key, &record).await
}

async fn decrypt_record(
    subtle: &web_sys::SubtleCrypto,
    master_key: &web_sys::CryptoKey,
    full_key: &str,
    iv: &[u8],
    ciphertext: &[u8],
) -> std::result::Result<String, String> {
    if iv.len() != AES_GCM_IV_BYTES {
        return Err("Invalid AES-GCM IV length".into());
    }
    let params = build_aes_gcm_params(iv, full_key.as_bytes());
    let ct_arr = js_sys::Uint8Array::from(ciphertext);
    let dec_promise = subtle
        .decrypt_with_object_and_js_u8_array(&params, master_key, &ct_arr)
        .map_err(|e| format!("SubtleCrypto.decrypt failed: {}", js_err_string(&e)))?;
    let pt_buf = wasm_bindgen_futures::JsFuture::from(dec_promise)
        .await
        .map_err(|e| format!("SubtleCrypto.decrypt rejected: {}", js_err_string(&e)))?;
    let bytes = js_sys::Uint8Array::new(&pt_buf).to_vec();
    String::from_utf8(bytes).map_err(|_| "Decrypted secret was not valid UTF-8".into())
}

// ============================================================================
// Reflection-Based IndexedDB Helpers (Zero `web_sys_unstable_apis` Required)
// ============================================================================

async fn open_indexed_db() -> std::result::Result<JsValue, String> {
    let global = js_sys::global();
    let idb_factory = js_sys::Reflect::get(&global, &JsValue::from_str("indexedDB"))
        .map_err(|e| format!("indexedDB lookup failed: {}", js_err_string(&e)))?;
    if idb_factory.is_null() || idb_factory.is_undefined() {
        return Err("indexedDB is unavailable in this browser context".into());
    }
    let open_fn = js_sys::Reflect::get(&idb_factory, &JsValue::from_str("open"))
        .and_then(|v| v.dyn_into::<js_sys::Function>())
        .map_err(|_| "indexedDB.open is not a function".to_owned())?;

    let req = open_fn
        .call2(
            &idb_factory,
            &JsValue::from_str(IDB_NAME),
            &JsValue::from_f64(f64::from(IDB_VERSION)),
        )
        .map_err(|e| format!("indexedDB.open threw: {}", js_err_string(&e)))?;

    let req_upgrade = req.clone();
    let on_upgrade = Closure::<dyn FnMut(JsValue)>::new(move |_event: JsValue| {
        if let Ok(db) = js_sys::Reflect::get(&req_upgrade, &JsValue::from_str("result"))
            && let Ok(names) = js_sys::Reflect::get(&db, &JsValue::from_str("objectStoreNames"))
            && let Ok(contains_fn) = js_sys::Reflect::get(&names, &JsValue::from_str("contains"))
                .and_then(|v| v.dyn_into::<js_sys::Function>())
            && let Ok(create_fn) =
                js_sys::Reflect::get(&db, &JsValue::from_str("createObjectStore"))
                    .and_then(|v| v.dyn_into::<js_sys::Function>())
        {
            for store_name in [STORE_KEYS, STORE_CIPHERTEXTS] {
                let exists = contains_fn
                    .call1(&names, &JsValue::from_str(store_name))
                    .ok()
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if !exists {
                    let _ = create_fn.call1(&db, &JsValue::from_str(store_name));
                }
            }
        }
    });
    let _ = js_sys::Reflect::set(
        &req,
        &JsValue::from_str("onupgradeneeded"),
        on_upgrade.as_ref().unchecked_ref(),
    );

    let db = await_idb_request(&req).await?;
    drop(on_upgrade);
    Ok(db)
}

fn open_object_store(
    db: &JsValue,
    store_name: &str,
    mode: &str,
) -> std::result::Result<(JsValue, JsValue), String> {
    let tx_fn = js_sys::Reflect::get(db, &JsValue::from_str("transaction"))
        .and_then(|v| v.dyn_into::<js_sys::Function>())
        .map_err(|_| "IDBDatabase.transaction is unavailable".to_owned())?;
    let tx = tx_fn
        .call2(db, &JsValue::from_str(store_name), &JsValue::from_str(mode))
        .map_err(|e| format!("IDBDatabase.transaction failed: {}", js_err_string(&e)))?;
    let store_fn = js_sys::Reflect::get(&tx, &JsValue::from_str("objectStore"))
        .and_then(|v| v.dyn_into::<js_sys::Function>())
        .map_err(|_| "IDBTransaction.objectStore is unavailable".to_owned())?;
    let store = store_fn
        .call1(&tx, &JsValue::from_str(store_name))
        .map_err(|e| format!("IDBTransaction.objectStore failed: {}", js_err_string(&e)))?;
    Ok((tx, store))
}

async fn idb_get(
    db: &JsValue,
    store_name: &str,
    key: &str,
) -> std::result::Result<Option<JsValue>, String> {
    let (_tx, store) = open_object_store(db, store_name, "readonly")?;
    let get_fn = js_sys::Reflect::get(&store, &JsValue::from_str("get"))
        .and_then(|v| v.dyn_into::<js_sys::Function>())
        .map_err(|_| "IDBObjectStore.get is unavailable".to_owned())?;
    let req = get_fn
        .call1(&store, &JsValue::from_str(key))
        .map_err(|e| format!("IDBObjectStore.get failed: {}", js_err_string(&e)))?;
    let val = await_idb_request(&req).await?;
    if val.is_undefined() || val.is_null() {
        Ok(None)
    } else {
        Ok(Some(val))
    }
}

async fn idb_put(
    db: &JsValue,
    store_name: &str,
    key: &str,
    value: &JsValue,
) -> std::result::Result<(), String> {
    let (tx, store) = open_object_store(db, store_name, "readwrite")?;
    let put_fn = js_sys::Reflect::get(&store, &JsValue::from_str("put"))
        .and_then(|v| v.dyn_into::<js_sys::Function>())
        .map_err(|_| "IDBObjectStore.put is unavailable".to_owned())?;
    let req = put_fn
        .call2(&store, value, &JsValue::from_str(key))
        .map_err(|e| format!("IDBObjectStore.put failed: {}", js_err_string(&e)))?;
    let _ = await_idb_request(&req).await?;
    await_idb_transaction(&tx).await
}

async fn idb_delete(db: &JsValue, store_name: &str, key: &str) -> std::result::Result<(), String> {
    let (tx, store) = open_object_store(db, store_name, "readwrite")?;
    let del_fn = js_sys::Reflect::get(&store, &JsValue::from_str("delete"))
        .and_then(|v| v.dyn_into::<js_sys::Function>())
        .map_err(|_| "IDBObjectStore.delete is unavailable".to_owned())?;
    let req = del_fn
        .call1(&store, &JsValue::from_str(key))
        .map_err(|e| format!("IDBObjectStore.delete failed: {}", js_err_string(&e)))?;
    let _ = await_idb_request(&req).await?;
    await_idb_transaction(&tx).await
}

async fn idb_get_all_ciphertexts(
    db: &JsValue,
) -> std::result::Result<Vec<(String, u64, Vec<u8>, Vec<u8>)>, String> {
    let (_tx, store) = open_object_store(db, STORE_CIPHERTEXTS, "readonly")?;
    let get_keys_fn = js_sys::Reflect::get(&store, &JsValue::from_str("getAllKeys"))
        .and_then(|v| v.dyn_into::<js_sys::Function>())
        .map_err(|_| "IDBObjectStore.getAllKeys is unavailable".to_owned())?;
    let get_vals_fn = js_sys::Reflect::get(&store, &JsValue::from_str("getAll"))
        .and_then(|v| v.dyn_into::<js_sys::Function>())
        .map_err(|_| "IDBObjectStore.getAll is unavailable".to_owned())?;

    let keys_req = get_keys_fn
        .call0(&store)
        .map_err(|e| format!("getAllKeys failed: {}", js_err_string(&e)))?;
    let vals_req = get_vals_fn
        .call0(&store)
        .map_err(|e| format!("getAll failed: {}", js_err_string(&e)))?;

    let keys_arr = js_sys::Array::from(&await_idb_request(&keys_req).await?);
    let vals_arr = js_sys::Array::from(&await_idb_request(&vals_req).await?);

    let count = keys_arr.length().min(vals_arr.length());
    let mut records = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let Some(key) = keys_arr.get(idx).as_string() else {
            continue;
        };
        let entry = vals_arr.get(idx);
        let iv = js_sys::Reflect::get(&entry, &JsValue::from_str("iv"))
            .ok()
            .filter(|v| !v.is_null() && !v.is_undefined())
            .map(|v| js_sys::Uint8Array::new(&v).to_vec());
        let ciphertext = js_sys::Reflect::get(&entry, &JsValue::from_str("ciphertext"))
            .ok()
            .filter(|v| !v.is_null() && !v.is_undefined())
            .map(|v| js_sys::Uint8Array::new(&v).to_vec());
        let rev = js_sys::Reflect::get(&entry, &JsValue::from_str("rev"))
            .ok()
            .and_then(|v| v.as_f64())
            .map(|n| n as u64)
            .unwrap_or(1);
        if let (Some(iv), Some(ciphertext)) = (iv, ciphertext) {
            records.push((key, rev, iv, ciphertext));
        }
    }
    Ok(records)
}

async fn await_idb_request(req: &JsValue) -> std::result::Result<JsValue, String> {
    let mut on_success_holder: Option<Closure<dyn FnMut(JsValue)>> = None;
    let mut on_error_holder: Option<Closure<dyn FnMut(JsValue)>> = None;

    let promise = js_sys::Promise::new(&mut |resolve, reject| {
        let resolve_fn = resolve;
        let reject_fn = reject;
        let req_for_ok = req.clone();
        let req_for_err = req.clone();
        let ok_cb = Closure::once(move |_ev: JsValue| {
            let res = js_sys::Reflect::get(&req_for_ok, &JsValue::from_str("result"))
                .unwrap_or(JsValue::UNDEFINED);
            let _ = resolve_fn.call1(&JsValue::UNDEFINED, &res);
        });
        let err_cb = Closure::once(move |_ev: JsValue| {
            let err = js_sys::Reflect::get(&req_for_err, &JsValue::from_str("error"))
                .unwrap_or_else(|_| JsValue::from_str("IndexedDB request error"));
            let _ = reject_fn.call1(&JsValue::UNDEFINED, &err);
        });
        let _ = js_sys::Reflect::set(
            req,
            &JsValue::from_str("onsuccess"),
            ok_cb.as_ref().unchecked_ref(),
        );
        let _ = js_sys::Reflect::set(
            req,
            &JsValue::from_str("onerror"),
            err_cb.as_ref().unchecked_ref(),
        );
        on_success_holder = Some(ok_cb);
        on_error_holder = Some(err_cb);
    });

    let result = wasm_bindgen_futures::JsFuture::from(promise)
        .await
        .map_err(|e| format!("IndexedDB request failed: {}", js_err_string(&e)));
    let _ = js_sys::Reflect::set(req, &JsValue::from_str("onsuccess"), &JsValue::NULL);
    let _ = js_sys::Reflect::set(req, &JsValue::from_str("onerror"), &JsValue::NULL);
    drop((on_success_holder, on_error_holder));
    result
}

async fn await_idb_transaction(tx: &JsValue) -> std::result::Result<(), String> {
    let mut on_complete_holder: Option<Closure<dyn FnMut(JsValue)>> = None;
    let mut on_error_holder: Option<Closure<dyn FnMut(JsValue)>> = None;
    let mut on_abort_holder: Option<Closure<dyn FnMut(JsValue)>> = None;

    let promise = js_sys::Promise::new(&mut |resolve, reject| {
        let resolve_fn = resolve;
        let reject_err = reject.clone();
        let reject_abort = reject;
        let tx_err = tx.clone();
        let tx_abort = tx.clone();
        let ok_cb = Closure::once(move |_ev: JsValue| {
            let _ = resolve_fn.call0(&JsValue::UNDEFINED);
        });
        let err_cb = Closure::once(move |_ev: JsValue| {
            let err = js_sys::Reflect::get(&tx_err, &JsValue::from_str("error"))
                .unwrap_or_else(|_| JsValue::from_str("IndexedDB transaction error"));
            let _ = reject_err.call1(&JsValue::UNDEFINED, &err);
        });
        let abort_cb = Closure::once(move |_ev: JsValue| {
            let err = js_sys::Reflect::get(&tx_abort, &JsValue::from_str("error"))
                .unwrap_or_else(|_| JsValue::from_str("IndexedDB transaction aborted"));
            let _ = reject_abort.call1(&JsValue::UNDEFINED, &err);
        });
        let _ = js_sys::Reflect::set(
            tx,
            &JsValue::from_str("oncomplete"),
            ok_cb.as_ref().unchecked_ref(),
        );
        let _ = js_sys::Reflect::set(
            tx,
            &JsValue::from_str("onerror"),
            err_cb.as_ref().unchecked_ref(),
        );
        let _ = js_sys::Reflect::set(
            tx,
            &JsValue::from_str("onabort"),
            abort_cb.as_ref().unchecked_ref(),
        );
        on_complete_holder = Some(ok_cb);
        on_error_holder = Some(err_cb);
        on_abort_holder = Some(abort_cb);
    });

    let res = wasm_bindgen_futures::JsFuture::from(promise)
        .await
        .map(|_| ())
        .map_err(|e| format!("IndexedDB transaction failed: {}", js_err_string(&e)));
    let _ = js_sys::Reflect::set(tx, &JsValue::from_str("oncomplete"), &JsValue::NULL);
    let _ = js_sys::Reflect::set(tx, &JsValue::from_str("onerror"), &JsValue::NULL);
    let _ = js_sys::Reflect::set(tx, &JsValue::from_str("onabort"), &JsValue::NULL);
    drop((on_complete_holder, on_error_holder, on_abort_holder));
    res
}

fn js_err_string(val: &JsValue) -> String {
    if let Some(s) = val.as_string() {
        return s;
    }
    js_sys::Reflect::get(val, &JsValue::from_str("message"))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_else(|| format!("{val:?}"))
}
