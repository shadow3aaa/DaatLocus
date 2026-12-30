//! Cross-platform monotonic and wall-clock time port.
//!
//! `std::time::Instant::now()` and `std::time::SystemTime::now()` panic
//! unconditionally on `wasm32-unknown-unknown`. This module re-exports
//! `std::time` on native targets and `web_time` (backed by `performance.now()`
//! and `Date.now()`) on `target_family = "wasm"`, preserving identical timeout
//! and backoff measurement units for `DL.Runtime.ProviderNetwork`,
//! `DL.Terminal`, and `DL.AgentWebFetch`.

#[cfg(not(target_family = "wasm"))]
pub use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(target_family = "wasm")]
pub use std::time::Duration;
#[cfg(target_family = "wasm")]
pub use web_time::{Instant, SystemTime, UNIX_EPOCH};

/// Current wall-clock timestamp in whole seconds since `UNIX_EPOCH`.
#[allow(dead_code)]
pub fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Current wall-clock timestamp in whole milliseconds since `UNIX_EPOCH`.
pub fn unix_millis() -> u64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

/// Blocking thread sleep on native targets.
#[cfg(not(target_family = "wasm"))]
#[allow(dead_code)]
pub fn sleep_blocking(duration: Duration) {
    std::thread::sleep(duration);
}

/// Async sleep wrapper matching the `wasm` signature on native targets.
#[cfg(not(target_family = "wasm"))]
#[allow(dead_code)]
pub async fn sleep_async(duration: Duration) {
    std::thread::sleep(duration);
}

/// Non-blocking browser/Worker `setTimeout` sleep on `wasm` targets.
///
/// Works identically in both `Window` and `DedicatedWorkerGlobalScope`
/// without requiring a Tokio timer reactor.
#[cfg(target_family = "wasm")]
#[allow(dead_code)]
pub async fn sleep_async(duration: Duration) {
    use wasm_bindgen::{JsCast, JsValue, closure::Closure};

    let millis = i32::try_from(duration.as_millis().min(i32::MAX as u128)).unwrap_or(i32::MAX);
    let global = js_sys::global();
    let Ok(set_timeout_val) = js_sys::Reflect::get(&global, &JsValue::from_str("setTimeout"))
    else {
        return;
    };
    let Ok(set_timeout) = set_timeout_val.dyn_into::<js_sys::Function>() else {
        return;
    };
    let Ok(clear_timeout_val) = js_sys::Reflect::get(&global, &JsValue::from_str("clearTimeout"))
    else {
        return;
    };
    let clear_timeout = clear_timeout_val.dyn_into::<js_sys::Function>().ok();

    struct TimerGuard {
        id: Option<JsValue>,
        clear: Option<js_sys::Function>,
        _callback: Option<Closure<dyn FnMut()>>,
    }

    impl Drop for TimerGuard {
        fn drop(&mut self) {
            if let (Some(clear), Some(id)) = (&self.clear, self.id.take()) {
                let _ = clear.call1(&js_sys::global(), &id);
            }
        }
    }

    let mut guard = TimerGuard {
        id: None,
        clear: clear_timeout,
        _callback: None,
    };

    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        let resolve_fn = resolve;
        let callback = Closure::once(move || {
            let _ = resolve_fn.call0(&JsValue::UNDEFINED);
        });
        if let Ok(timer_id) = set_timeout.call2(
            &js_sys::global(),
            callback.as_ref().unchecked_ref(),
            &JsValue::from_f64(f64::from(millis)),
        ) {
            guard.id = Some(timer_id);
        }
        guard._callback = Some(callback);
    });

    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    // Timer fired naturally; disarm `clearTimeout` in `Drop`.
    guard.id = None;
}
