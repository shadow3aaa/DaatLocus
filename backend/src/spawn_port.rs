//! Cross-platform background task executor port.
//!
//! Preserves `dl-backend`'s actor-safe concurrency boundary:
//! 1. Immutable request parameters are snapshotted while holding `&mut Backend`,
//! 2. Background network/tool work runs without holding any reference to `Backend`,
//! 3. Incremental chunks and terminal outcomes return over `std::sync::mpsc::Sender`
//!    and are drained non-blockingly inside `Backend::pump()`.
//!
//! On native targets, tasks run on named OS threads via `std::thread::Builder`.
//! On `target_family = "wasm"`, tasks run as cooperative microtasks on the
//! browser/Worker event loop via `wasm_bindgen_futures::spawn_local`.

use std::future::Future;
use std::io;

/// Marker trait requiring `Send` on multi-threaded native targets while
/// permitting `!Send` browser JS handles (`JsValue`, `AbortController`,
/// `ReadableStreamDefaultReader`) on single-threaded `wasm` targets.
#[cfg(not(target_family = "wasm"))]
pub trait PlatformSend: Send {}
#[cfg(not(target_family = "wasm"))]
impl<T: Send> PlatformSend for T {}

#[cfg(target_family = "wasm")]
pub trait PlatformSend {}
#[cfg(target_family = "wasm")]
impl<T> PlatformSend for T {}

/// Spawn a synchronous closure on a named native OS thread, or schedule it as
/// an immediate local microtask on `wasm`.
#[allow(dead_code)]
pub fn spawn_named<F>(name: &str, task: F) -> io::Result<()>
where
    F: FnOnce() + PlatformSend + 'static,
{
    #[cfg(not(target_family = "wasm"))]
    {
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(task)
            .map(|_| ())
    }
    #[cfg(target_family = "wasm")]
    {
        let _ = name;
        wasm_bindgen_futures::spawn_local(async move {
            task();
        });
        Ok(())
    }
}

/// Spawn an asynchronous future on a named native OS thread (driven to
/// completion by a zero-dependency thread-park executor) or on the browser
/// microtask queue via `wasm_bindgen_futures::spawn_local`.
pub fn spawn_future<Fut>(name: &str, future: Fut) -> io::Result<()>
where
    Fut: Future<Output = ()> + PlatformSend + 'static,
{
    #[cfg(not(target_family = "wasm"))]
    {
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || block_on_native(future))
            .map(|_| ())
    }
    #[cfg(target_family = "wasm")]
    {
        let _ = name;
        wasm_bindgen_futures::spawn_local(future);
        Ok(())
    }
}

/// Minimal single-future executor for native OS worker threads so `async`
/// `http_port` pipelines run on native without requiring a Tokio runtime.
#[cfg(not(target_family = "wasm"))]
pub fn block_on_native<Fut: Future>(future: Fut) -> Fut::Output {
    use std::pin::pin;
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};
    use std::thread::{self, Thread};

    struct ThreadWaker(Thread);

    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }

    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread::park(),
        }
    }
}
