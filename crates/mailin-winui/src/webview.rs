//! WebView2 initialization, lockdown and UI-thread marshalling.
//!
//! A `WebView2` control does not have a `CoreWebView2` until
//! `EnsureCoreWebView2Async` completes; calling `NavigateToString` or
//! `ExecuteScriptAsync` before that fails silently. Every web view in the
//! app therefore goes through [`start`], which initializes the environment,
//! applies the security settings and only then runs the caller's setup on
//! the UI thread.
//!
//! The reader keeps JavaScript enabled because the find-in-message helper
//! needs its nonce'd script; mail-authored scripts are blocked by the
//! Content-Security-Policy that `mailin_core::html::document` prepends
//! *before any mail content*. The composer needs scripts for its editing
//! bridge. Both views get every other surface locked down here.
//!
//! # Threading
//!
//! WinRT invokes async completion handlers on a thread-pool thread, but the
//! UI state they touch (`Rc`/`RefCell` widget handles) is single-threaded.
//! The callbacks are therefore moved to the UI thread with
//! [`DispatcherQueue::TryEnqueue`]. The projected `DispatcherQueueHandler`
//! only accepts `Fn() + 'static` (not `Send`), so the closure is handed over
//! as a raw pointer and reconstituted on the UI thread. This is sound
//! because the owning window is kept alive for the whole process
//! (`ui::keep_alive`), so the captured state outlives every callback, and
//! each closure runs exactly once, on the thread that owns the state.

use std::cell::RefCell;
use std::rc::Rc;

use anyhow::{Context, Result};
use mailin_winui_sys::{DispatcherQueue, DispatcherQueueHandler, WebView2};
use windows_core::Interface;

use crate::ui;

/// How long a content capture may wait for the editor's answer before it is
/// abandoned. Without this a lost `contentResponse` wedges Send/Save forever
/// ("Still finishing the previous capture").
pub const CAPTURE_TIMEOUT_SECS: u64 = 15;

/// Run a boxed closure on the UI thread, from any thread.
///
/// # Safety contract (upheld by every caller in this module)
///
/// The closure may capture non-`Send` UI state (`Rc`, widget handles). It is
/// only ever invoked on the UI thread, exactly once, and the state it
/// captures must outlive the call — the callers capture window-lifetime
/// handles kept alive by `ui::keep_alive`. The pointer is a valid `Box`
/// until the enqueued handler runs and drops it; if the queue refuses the
/// callback the box is reclaimed on the calling thread instead.
/// A one-shot UI callback parked in a slot until the dispatcher runs it.
type UiCallbackSlot = Rc<RefCell<Option<Box<dyn FnOnce()>>>>;

/// Run a boxed closure on `queue` (the UI thread's dispatcher queue).
///
/// The queue must be captured **on the UI thread** by the caller:
/// `GetForCurrentThread` returns nothing on a thread-pool thread, and the
/// queue handle itself is what makes this callable from a completion handler.
pub(crate) fn enqueue_ui_boxed(queue: &DispatcherQueue, f: Box<dyn FnOnce()>) -> Result<()> {
    let slot: UiCallbackSlot = Rc::new(RefCell::new(Some(f)));
    let ptr = Rc::into_raw(slot) as *const ();
    let handler = DispatcherQueueHandler::new(move || {
        // SAFETY: reconstructing the exact `Rc` leaked above, once, on the
        // UI thread — the only thread that touches it after this point.
        let slot = unsafe { Rc::from_raw(ptr as *const RefCell<Option<Box<dyn FnOnce()>>>) };
        if let Some(f) = slot.borrow_mut().take() {
            f();
        }
    });
    let enqueued = queue
        .TryEnqueue(handler.to_ref())
        .context("could not enqueue work on the UI thread")?;
    if !enqueued {
        // SAFETY: the handler never ran, so the `Rc` is still ours alone.
        let slot = unsafe { Rc::from_raw(ptr as *const RefCell<Option<Box<dyn FnOnce()>>>) };
        drop(slot);
        anyhow::bail!("the dispatcher queue refused the callback");
    }
    Ok(())
}

/// Lock down a web view's settings. Scripts stay enabled (the reader's
/// nonce'd find helper and the composer's editing bridge need them); every
/// other surface is disabled. Must run after initialization.
fn harden(webview: &WebView2) -> Result<()> {
    let core = webview
        .CoreWebView2()
        .context("the web view has no CoreWebView2 after initialization")?;
    let settings = core
        .Settings()
        .context("could not read web view settings")?;
    settings
        .SetAreDevToolsEnabled(false)
        .context("could not disable dev tools")?;
    settings
        .SetAreDefaultScriptDialogsEnabled(false)
        .context("could not disable script dialogs")?;
    settings
        .SetAreDefaultContextMenusEnabled(false)
        .context("could not disable context menus")?;
    settings
        .SetAreHostObjectsAllowed(false)
        .context("could not disable host objects")?;
    settings
        .SetIsStatusBarEnabled(false)
        .context("could not disable the status bar")?;
    settings
        .SetIsZoomControlEnabled(false)
        .context("could not disable zoom control")?;
    settings
        .SetIsBuiltInErrorPageEnabled(false)
        .context("could not disable built-in error pages")?;
    Ok(())
}

/// Initialize `webview`, harden it, then run `on_ready` on the UI thread.
///
/// `on_failure` reports an initialization failure on the UI thread; the web
/// view stays unusable, so the caller must surface the error instead of
/// pretending the content loaded. Both callbacks may capture UI state; they
/// are marshalled to the UI thread (see the module threading note).
/// A closure that is only ever invoked on the UI thread.
///
/// WinRT async completions arrive on a thread-pool thread, so the handler
/// that carries this wrapper must be `Send` — but the closure itself captures
/// single-threaded UI state (`Rc`, widget handles). The wrapper asserts the
/// module-level contract: the closure is moved across threads *without being
/// called*, and runs exactly once on the UI thread, where its captures live.
pub(crate) struct UiCallback<F>(pub(crate) F);
// SAFETY: `F` is never invoked off the UI thread; see the module threading
// note. The captured state is kept alive by the owning window's
// `ui::keep_alive` for the whole process.
unsafe impl<F> Send for UiCallback<F> {}

pub fn start(
    webview: &WebView2,
    on_ready: impl FnOnce() + 'static,
    on_failure: impl FnOnce(String) + 'static,
) -> Result<()> {
    let action = webview
        .EnsureCoreWebView2Async()
        .context("could not start the WebView2 environment")?;
    let webview = webview.clone();
    // Capture the queue on the UI thread: the completion handler runs on a
    // thread-pool thread where GetForCurrentThread would return nothing.
    let queue =
        DispatcherQueue::GetForCurrentThread().context("the UI thread has no dispatcher queue")?;
    let on_ready = UiCallback(on_ready);
    let on_failure = UiCallback(on_failure);
    // The completion handler runs on a thread-pool thread: only the WebView2
    // handle, the queue and the (never-called-off-thread) callbacks are
    // touched here.
    action
        .when(move |result| {
            let outcome = result
                .map_err(|error| format!("{error:#}"))
                .and_then(|()| harden(&webview).map_err(|error| format!("{error:#}")));
            let marshalled = match outcome {
                Ok(()) => {
                    drop(on_failure);
                    // Keep the callback wrapped (Send) until it is inside the
                    // UI-thread box; only then unwrap and call it.
                    enqueue_ui_boxed(&queue, Box::new(move || (on_ready.0)()))
                }
                Err(message) => {
                    drop(on_ready);
                    enqueue_ui_boxed(&queue, Box::new(move || (on_failure.0)(message)))
                }
            };
            if let Err(error) = marshalled {
                tracing::error!(%error, "could not report the WebView2 initialization result");
            }
        })
        .context("could not subscribe to WebView2 initialization")?;
    Ok(())
}

/// One in-flight content capture with a watchdog.
///
/// The composer asks the editor for its content over the JS bridge and
/// waits for the answer on the UI thread. If the answer never arrives (the
/// editor failed to load, the script was lost), the watchdog abandons the
/// capture after [`CAPTURE_TIMEOUT_SECS`] so Send and Save can never wedge
/// permanently. Everything here lives on the UI thread.
pub struct CaptureGuard {
    pending: Rc<RefCell<Option<u64>>>,
    timer: mailin_winui_sys::DispatcherQueueTimer,
    /// The Tick subscription; dropping it would disarm the watchdog.
    _events: ui::Revokers,
}

impl CaptureGuard {
    /// Create the guard. `on_timeout(request_id)` runs on the UI thread when
    /// a capture is abandoned; it must clear the pending capture and report
    /// the failure to the user.
    pub fn new(on_timeout: impl Fn(u64) + 'static) -> Result<Self> {
        let queue = DispatcherQueue::GetForCurrentThread()
            .context("the UI thread has no dispatcher queue")?;
        let timer = queue
            .CreateTimer()
            .context("could not create the capture watchdog timer")?;
        timer.SetInterval(windows_time::TimeSpan {
            duration: CAPTURE_TIMEOUT_SECS as i64 * 10_000_000,
        })?;
        timer.SetIsRepeating(false)?;
        let pending: Rc<RefCell<Option<u64>>> = Rc::new(RefCell::new(None));
        let events = ui::Revokers::default();
        let pending_for_tick = Rc::clone(&pending);
        let revoker = timer.Tick(move |_, _| {
            if let Some(request_id) = pending_for_tick.borrow_mut().take() {
                on_timeout(request_id);
            }
        })?;
        events.keep(revoker);
        Ok(Self {
            pending,
            timer,
            _events: events,
        })
    }

    /// Arm the watchdog for `request_id`, replacing any previous capture.
    pub fn arm(&self, request_id: u64) {
        *self.pending.borrow_mut() = Some(request_id);
        let _ = self.timer.Start();
    }

    /// Disarm the watchdog: the capture answered in time.
    pub fn disarm(&self) {
        *self.pending.borrow_mut() = None;
        let _ = self.timer.Stop();
    }
}
