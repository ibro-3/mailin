//! Run blocking work off the WinUI UI thread and continue on it.
//!
//! The core is synchronous (SQLite behind a mutex, keyring calls, PGP
//! decryption, RSA key generation), so call screens must never run it inside
//! widget handlers: the UI freezes for as long as the call takes. This is the
//! WinUI counterpart of the GTK client's `background.rs`; the port had
//! reintroduced every freeze the GTK side was engineered to avoid.
//!
//! Use [`spawn_result`] to push the work to a background thread and receive
//! the outcome back on the UI thread via the dispatcher queue.

use mailin_winui_sys::{DispatcherQueue, DispatcherQueueHandler};
use windows_core::Interface;

/// The background worker did not produce a result (it panicked).
#[derive(Debug)]
pub struct WorkerFailed {
    /// The panic message, when the worker could provide one.
    pub message: String,
}

impl std::fmt::Display for WorkerFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// Result of a background worker: either its value or a failure.
pub type WorkerResult<T> = Result<T, WorkerFailed>;

/// A one-shot UI callback parked in a slot until the dispatcher runs it.
type UiCallbackSlot = std::rc::Rc<std::cell::RefCell<Option<Box<dyn FnOnce()>>>>;

/// A callback that is only ever invoked on the UI thread.
///
/// The worker completes on a pool thread, so the closure that carries it must
/// be `Send` — but `done` captures single-threaded UI state (`Rc`, widgets).
/// The wrapper asserts the contract: the closure moves across threads without
/// being called, and runs exactly once on the UI thread where its captures
/// live (the window is kept alive for the process by `ui::keep_alive`).
struct UiCallback<F>(F);
// SAFETY: `F` is never invoked off the UI thread; see the module note.
unsafe impl<F> Send for UiCallback<F> {}

/// Run `work` on a background thread and call `done` with its result on the
/// UI thread.
///
/// `done` runs on the UI thread and may capture `Rc` handles and touch
/// widgets. `work` must never touch either: keep it to `Send` data such as a
/// cloned `Arc<Mailin>` handle and plain values captured before spawning.
///
/// `done` is called with [`WorkerFailed`] when the worker panics, so callers
/// can always clear their "work in progress" state instead of waiting for a
/// result that never arrives.
pub fn spawn_result<F, T, D>(work: F, done: D)
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
    D: FnOnce(WorkerResult<T>) + 'static,
{
    // Capture the queue on the UI thread: the worker completes on a pool
    // thread where GetForCurrentThread would return nothing.
    let Ok(queue) = DispatcherQueue::GetForCurrentThread() else {
        tracing::error!("no dispatcher queue; running the work inline");
        done(Ok(work()));
        return;
    };
    let done = UiCallback(done);
    // Hand the callback over as a raw pointer so the worker closure is Send;
    // it is reconstituted exactly once, inside the UI-thread box below.
    let done_ptr = std::boxed::Box::into_raw(std::boxed::Box::new(done)) as usize;
    std::thread::spawn(move || {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
        let result: WorkerResult<T> = match outcome {
            Ok(value) => Ok(value),
            Err(payload) => Err(WorkerFailed {
                message: panic_message(payload),
            }),
        };
        // The completion runs on the worker thread; hand the result to the UI
        // thread through the same raw-pointer slot pattern the webview module
        // uses (the projected handler only accepts `Fn`, not `FnOnce`).
        let slot: UiCallbackSlot =
            std::rc::Rc::new(std::cell::RefCell::new(Some(Box::new(move || {
                // SAFETY: reconstructing the exact box leaked above, once, on
                // the UI thread — the only thread that calls the callback.
                let done = unsafe { std::boxed::Box::from_raw(done_ptr as *mut UiCallback<D>) };
                (done.0)(result);
            }))));
        let ptr = std::rc::Rc::into_raw(slot) as *const ();
        let handler = DispatcherQueueHandler::new(move || {
            // SAFETY: reconstructing the exact Rc leaked above, once, on the
            // UI thread — the only thread that touches it after this point.
            let slot = unsafe {
                std::rc::Rc::from_raw(ptr as *const std::cell::RefCell<Option<Box<dyn FnOnce()>>>)
            };
            if let Some(f) = slot.borrow_mut().take() {
                f();
            }
        });
        let enqueued = queue.TryEnqueue(handler.to_ref());
        let refused = match enqueued {
            Ok(true) => false,
            Ok(false) => {
                tracing::error!("the dispatcher queue refused the worker result");
                true
            }
            Err(error) => {
                tracing::error!(%error, "could not enqueue the worker result");
                true
            }
        };
        if refused {
            // SAFETY: the handler never ran, so both the Rc and the callback
            // box are still ours; drop them so neither leaks.
            unsafe {
                let slot = std::rc::Rc::from_raw(
                    ptr as *const std::cell::RefCell<Option<Box<dyn FnOnce()>>>,
                );
                drop(slot);
                drop(std::boxed::Box::from_raw(done_ptr as *mut UiCallback<D>));
            }
        }
    });
}

/// Best-effort description of a panic payload.
fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "the worker panicked".to_owned()
    }
}
