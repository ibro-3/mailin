//! The three-pane mail window: folders, message list and reader.
//!
//! Like the GTK client, the window owns no mail state of its own: everything is
//! read from the core store. A `DispatcherQueueTimer` drains the core event
//! channel on the UI thread and refreshes the panes that changed. Widgets are
//! composed from Rust; there is no XAML compiler in a plain Cargo build.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use mailin_core::{
    Account, AccountId, AttachmentMeta, Event, Folder, FolderId, FolderRole, MessageHeader,
    MessageId, MessageListDensity, OutboxEntry, OutboxState, OutgoingEnvelope, OutgoingMessage,
    html,
};
use mailin_winui_sys::{
    Application, AutomationProperties, Button, CheckBox, ColumnDefinition, ComboBox, ContentDialog,
    ContentDialogButton, DispatcherQueue, FrameworkElement, Grid, GridLength, GridUnitType,
    IControl, IFrameworkElement, IPanel, IToggleButton, IUIElement, IXmlNodeSerializer,
    KeyboardAccelerator, MenuFlyout, MenuFlyoutItem, Orientation, ResourceDictionary, ScrollViewer,
    StackPanel, TextBlock, TextBox, ToastNotification, ToastNotificationManager, ToggleButton,
    VerticalAlignment, VirtualKey, VirtualKeyModifiers, WebView2, Window, XamlRoot,
};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::TryRecvError;
use windows_core::{EventRevoker, Interface};

use crate::account_dialog;
use crate::app::AppState;
use crate::compose;
use crate::design_tokens;
use crate::format;
use crate::move_dialog;
use crate::platform;
use crate::ui;

const SEARCH_LIMIT: u32 = mailin_core::ui_constants::SEARCH_LIMIT;
const MAX_PAGE: u32 = mailin_core::ui_constants::MAX_PAGE;
const EVENT_POLL_MILLIS: i64 = mailin_core::ui_constants::EVENT_POLL_MILLIS as i64;

/// Responsive breakpoints (in effective pixels), shared with the GTK
/// front-end via `mailin_core::ui_constants`. The window follows the user's
/// size and snap layout; the layout adapts below these thresholds.
const BREAKPOINT_MOBILE: f64 = mailin_core::ui_constants::BREAKPOINT_MOBILE;
const BREAKPOINT_TABLET: f64 = mailin_core::ui_constants::BREAKPOINT_TABLET;
const MIN_SIDEBAR_WIDTH: f64 = 200.0;
const MIN_LIST_WIDTH: f64 = 300.0;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum EmptyAction {
    #[default]
    None,
    Retry,
    ClearSearch,
}

#[derive(Debug, Default)]
struct Selection {
    account: Option<AccountId>,
    folder: Option<FolderId>,
    message: Option<MessageId>,
    query: String,
    search: bool,
    /// False scopes the search to the selected folder; true spans all mail
    /// of the selected account.
    search_all: bool,
    limit: u32,
    /// Unified Inbox spans every account. It is shown only with 2+ accounts.
    unified: bool,
}

/// An attachment whose bytes are needed before the save dialog can open.
#[derive(Debug, Clone)]
struct PendingAttachment {
    message_id: MessageId,
    attachment: AttachmentMeta,
    /// Folder the attachment is written into without a dialog. `None` means
    /// the user is asked where to save it.
    target_dir: Option<std::path::PathBuf>,
}

#[derive(Default)]
struct State {
    selection: Selection,
    accounts: Vec<Account>,
    folders: Vec<Folder>,
    messages: Vec<MessageHeader>,
    /// Whether the current list has a further page to fetch. Mirrors the
    /// Load more button's visibility for the automatic scroll paging.
    has_more: bool,
    /// Rows ticked for bulk actions. Always a subset of `messages`, so the
    /// count shown in the bulk bar matches what is on screen.
    selected: BTreeSet<MessageId>,
    /// Keyboard cursor over the visible list (arrows/Space/Enter). Distinct
    /// from the ticked set: ticking is for bulk actions, focus is for
    /// navigation and opening a message.
    focus: Option<MessageId>,
    outbox_entries: Vec<OutboxEntry>,
    /// The outbox entry the user picked in the list. The outbox actions work
    /// on this entry, never on an arbitrary one.
    outbox_selected: Option<i64>,
    show_outbox: bool,
    remote_allowed: Option<MessageId>,
    /// Attachments whose bytes are still being fetched. A batch download
    /// queues one entry per attachment.
    pending_attachments: Vec<PendingAttachment>,
    /// Expanded thread roots (thread_root_key) for threaded view.
    expanded_threads: BTreeSet<String>,
    /// Recent queries for the selected account, mirrored into the search
    /// history combo above the result list.
    search_queries: Vec<String>,
}

struct Widgets {
    window: Window,
    /// Root element whose requested theme follows the saved preference.
    theme_root: mailin_winui_sys::FrameworkElement,
    title: TextBlock,
    /// Status/error feedback as a Fluent InfoBar (severity icon + close).
    banner: mailin_winui_sys::InfoBar,
    banner_details: Button,
    banner_retry: Button,
    account_combo: ComboBox,
    /// Account switcher kept in the folder pane for compact toolbars.
    sidebar_account_combo: ComboBox,
    add_account: Button,
    edit_account: Button,
    compose: Button,
    sync: Button,
    search: TextBox,
    search_button: Button,
    /// Search scope and recent queries live above the result list, where the
    /// user looks after running a search. Both are hidden outside search mode.
    search_scope: ComboBox,
    search_history: ComboBox,
    welcome: StackPanel,
    welcome_add: Button,
    mail: Grid,
    /// Panes and columns that make up the responsive three-pane/single-pane
    /// layout; kept here so selection changes can re-apply the layout.
    sidebar_pane: StackPanel,
    list_pane: Grid,
    reader_host: Grid,
    sidebar_column: ColumnDefinition,
    list_column: ColumnDefinition,
    reader_column: ColumnDefinition,
    /// Back button of the narrow-window reader.
    back_button: Button,
    folder_list: StackPanel,
    folder_status_panel: StackPanel,
    folder_empty: TextBlock,
    folder_status_detail: TextBlock,
    folder_status_action: Button,
    list_title: TextBlock,
    /// Small "Updating…" cue so a cached list stays visible during refresh.
    list_updating: TextBlock,
    bulk_bar: Grid,
    bulk_count: TextBlock,
    bulk_actions: ComboBox,
    /// Enter/leave multi-select mode from the list header.
    select_button: Button,
    message_scroll: ScrollViewer,
    message_list: StackPanel,
    message_empty_panel: StackPanel,
    message_empty: TextBlock,
    message_empty_action: Button,
    load_more: Button,
    reader_empty: StackPanel,
    reader_content: Grid,
    reader_subject: TextBlock,
    reader_from: TextBlock,
    reader_to: TextBlock,
    reader_cc: TextBlock,
    reader_date: TextBlock,
    remote_panel: mailin_winui_sys::InfoBar,
    remote_once: Button,
    remote_trust: Button,
    pgp_panel: StackPanel,
    pgp_status: TextBlock,
    pgp_action: Button,
    attachments_panel: StackPanel,
    body_plain: ScrollViewer,
    body_text: TextBlock,
    body_html: WebView2,
    /// Find bar of the reader (F3). Hidden until the user asks for it.
    find_bar: StackPanel,
    find_entry: TextBox,
    find_prev: Button,
    find_next: Button,
    find_status: TextBlock,
    find_close: Button,
    body_notice: TextBlock,
    html_button: Button,
    reply_button: Button,
    reply_all_button: Button,
    forward_button: Button,
    flag_button: Button,
    read_button: Button,
    archive_button: Button,
    trash_button: Button,
    junk_button: Button,
    outbox_retry_button: Button,
    outbox_discard_button: Button,
    outbox_edit_button: Button,
    /// Sync status indicator (colored dot + text)
    sync_status: TextBlock,
    /// Persistent live region mirroring the sync status so it is announced
    /// even when the visible chip is hidden in compact mode (11.4).
    sync_status_live: TextBlock,
    /// Indeterminate progress ring shown while any account syncs.
    sync_ring: mailin_winui_sys::ProgressRing,
    /// Undo banner for move operations (shown for 5 seconds after a move)
    undo_banner: Grid,
    undo_button: Button,
    /// Keyboard shortcuts help window (created on demand)
    shortcuts_window: std::cell::RefCell<Option<ContentDialog>>,
}

/// Undo state for move operations: the accumulated (message_id,
/// source_folder_id) pairs of every action taken inside the current banner
/// window. Merging keeps an earlier action's Undo alive when a second
/// action replaces the banner. `batches` counts the merged actions (for
/// the banner text). Shared via `Rc` so the auto-hide timer can close the
/// merge window without owning the window.
struct UndoFollowup {
    pairs: Vec<(MessageId, FolderId)>,
    batches: u32,
}

pub struct MainWindow {
    app: Arc<AppState>,
    state: Mutex<State>,
    programmatic: AtomicBool,
    html_mode: AtomicBool,
    /// Whether the current OpenPGP message has been unwrapped.
    pgp_shown: AtomicBool,
    closed: AtomicBool,
    /// Undo state for move operations; see [`UndoFollowup`].
    undo_followup: std::rc::Rc<std::cell::RefCell<UndoFollowup>>,
    /// The auto-hide timer for the undo banner; exactly one at a time.
    undo_timer: std::rc::Rc<std::cell::RefCell<Option<mailin_winui_sys::DispatcherQueueTimer>>>,
    /// True while the main toolbar is in compact mode (narrow window).
    compact_toolbar: Rc<Cell<bool>>,
    /// Mirrored from the account list for the responsive layout handler.
    has_accounts: Rc<Cell<bool>>,
    /// Last known window width; the pane layout adapts to it on every change.
    window_width: Rc<Cell<f64>>,
    /// Whether the narrow-window folder overlay is open.
    sidebar_open: Rc<Cell<bool>>,
    /// Whether a message is open; shared with the responsive handlers so the
    /// hamburger can re-apply the single-pane layout after toggling folders.
    reader_open: Rc<Cell<bool>>,
    events: ui::Revokers,
    folder_events: ui::Revokers,
    message_events: ui::Revokers,
    attachment_events: ui::Revokers,
    /// Toast activation subscriptions. They must outlive the shown
    /// notifications (the user can click a toast long after it appeared), so
    /// they live for the window's lifetime instead of being replaced.
    toast_events: ui::Revokers,
    /// The modal dialogs that are open. The wrapper owns the only strong
    /// reference the front-end holds on the XAML object, so it has to
    /// outlive the call that opened the dialog.
    dialogs: std::cell::RefCell<Vec<ContentDialog>>,
    /// The event subscriptions of the open dialogs. They are revoked when
    /// the dialog closes.
    dialog_events: ui::Revokers,
    /// Untruncated text of the last error, opened by the banner's Details button.
    error_details: std::cell::RefCell<String>,
    /// Last user-facing sync error per account, included in the status tooltip.
    account_errors: std::cell::RefCell<std::collections::HashMap<mailin_core::AccountId, String>>,
    /// When each account's current sync started, for elapsed-time feedback.
    sync_started: std::cell::RefCell<std::collections::HashMap<mailin_core::AccountId, i64>>,
    /// Periodic ticker that refreshes the status chip during long syncs.
    sync_clock_timer: std::cell::RefCell<Option<mailin_winui_sys::DispatcherQueueTimer>>,
    /// Action offered by the current empty state of the message pane.
    empty_action: std::cell::Cell<EmptyAction>,
    /// The row checkboxes, parallel to `State::messages`, used to tick or
    /// untick the whole list at once (Ctrl+A, Escape, bulk actions).
    checkboxes: std::cell::RefCell<Vec<CheckBox>>,
    /// Row content buttons for the currently rendered list, keyed by id.
    /// Used to repaint the keyboard focus cursor and reveal the row's
    /// quick-actions on focus.
    rows_by_id: std::cell::RefCell<HashMap<MessageId, Button>>,
    /// Quick-action bars of the currently rendered rows, keyed by id.
    actions_by_id: std::cell::RefCell<HashMap<MessageId, StackPanel>>,
    /// Rendered message rows kept across refreshes so an unchanged message is
    /// not torn down and rebuilt on every sync event (P1-W2). Keyed by id;
    /// each entry carries a content signature so a changed message rebuilds.
    rendered_rows: std::cell::RefCell<HashMap<MessageId, RenderedMessageRow>>,
    /// Whether the find bar of the reader is open.
    find_open: std::cell::Cell<bool>,
    /// Reader WebView2 readiness: documents are only navigated once the
    /// CoreWebView2 environment exists; until then the latest document is
    /// parked and navigated by the initialization callback.
    reader_ready: std::cell::Cell<bool>,
    reader_failed: std::cell::Cell<bool>,
    pending_reader_document: std::cell::RefCell<Option<String>>,
    /// Reader text zoom (1.0 = 100%). Applied via CSS zoom on the HTML body so
    /// it works without the WebView2 controller interface (4.5).
    reader_zoom: std::cell::Cell<f64>,
    /// Bumped on every `render_body`; guards stale reader-worker results.
    reader_generation: std::cell::Cell<u64>,
    /// Message-list fetch coalescing: a sync storm must not start a thread
    /// per event. While a fetch is inflight, further refreshes only set the
    /// pending flag; one more refresh runs when the current fetch ends.
    messages_inflight: std::cell::Cell<bool>,
    messages_pending: std::cell::Cell<bool>,
    messages_generation: std::cell::Cell<u64>,
    /// Multi-select mode. Row checkboxes are only shown while this is on, so
    /// the default list does not double the tab stops on every message.
    selection_mode: std::cell::Cell<bool>,
    /// Accounts with a sync running; the Sync button stays disabled while
    /// the set is not empty.
    syncing_accounts: std::cell::RefCell<std::collections::HashSet<AccountId>>,
    widgets: Widgets,
}

impl MainWindow {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn show_banner(&self, text: &str) {
        self.show_banner_severity(text, mailin_winui_sys::InfoBarSeverity::Informational);
    }

    /// Show the status InfoBar with a severity. An empty text closes it.
    fn show_banner_severity(&self, text: &str, severity: mailin_winui_sys::InfoBarSeverity) {
        let _ = self.widgets.banner.SetMessage(text);
        let _ = self.widgets.banner.SetSeverity(severity);
        let _ = self.widgets.banner.SetIsOpen(!text.is_empty());
        // A status/information banner has no error actions.
        let _ = ui::set_visible(&self.widgets.banner_details, false);
        let _ = ui::set_visible(&self.widgets.banner_retry, false);
    }

    /// Open the untruncated error text in a modal dialog. Kept as plain text
    /// rather than a raw technical dump in the banner: short copy on screen,
    /// full context available on demand for support.
    fn show_error_details(&self) {
        let text = self.error_details.borrow().clone();
        if text.is_empty() {
            return;
        }
        let Some(dialog) = self.require(
            ContentDialog::new().context("could not create the error details dialog"),
            "open error details",
        ) else {
            return;
        };
        let title: windows_core::IInspectable = match ui::text("Technical details")
            .and_then(|block| block.cast().context("could not cast the dialog title"))
        {
            Ok(title) => title,
            Err(error) => {
                self.show_error(&format!("Could not build the details dialog: {error}"));
                return;
            }
        };
        let _ = dialog.SetTitle(&title);
        let body = ui::text(&text);
        let body = match body {
            Ok(body) => body,
            Err(error) => {
                self.show_error(&format!("Could not build the details dialog: {error}"));
                return;
            }
        };
        // The details exist to be copied into a bug report: make them selectable.
        let _ = body.SetIsTextSelectionEnabled(true);
        let scroll = ui::scroll(&body);
        match scroll.and_then(|viewer| ui::set_content(&dialog, &viewer)) {
            Ok(()) => {}
            Err(error) => {
                self.show_error(&format!("Could not build the details dialog: {error}"));
                return;
            }
        }
        let _ = dialog.SetCloseButtonText("Close");
        let _ = dialog.SetDefaultButton(ContentDialogButton::Close);
        if let Ok(root) = ui::window_xaml_root(&self.widgets.window) {
            let _ = ui::set_xaml_root(&dialog, &root);
        }
        self.keep_dialog(dialog.clone());
        let _ = dialog.ShowAsync();
    }

    /// Render a typed empty state in the message pane. Every state explains
    /// what happened and, where possible, offers the next action.
    fn set_message_empty(&self, title: &str, detail: &str, action: Option<(&str, EmptyAction)>) {
        let text = if detail.is_empty() {
            title.to_owned()
        } else {
            format!("{title}\n\n{detail}")
        };
        let _ = self.widgets.message_empty.SetText(&text);
        match action {
            Some((label, kind)) => {
                let _ = ui::set_button_label(&self.widgets.message_empty_action, label);
                let _ = ui::set_visible(&self.widgets.message_empty_action, true);
                self.empty_action.set(kind);
            }
            None => {
                let _ = ui::set_visible(&self.widgets.message_empty_action, false);
                self.empty_action.set(EmptyAction::None);
            }
        }
        let _ = ui::set_visible(&self.widgets.message_empty_panel, true);
        let _ = ui::set_visible(&self.widgets.message_scroll, false);
    }

    /// Folder pane state: a title, a short explanation and an optional Sync
    /// action. Replaces the old static "Folders appear…" sentence.
    fn set_folder_status(&self, title: &str, detail: &str, action: bool) {
        let _ = self.widgets.folder_empty.SetText(title);
        let _ = self.widgets.folder_status_detail.SetText(detail);
        let _ = ui::set_visible(&self.widgets.folder_status_action, action);
        let _ = ui::set_visible(&self.widgets.folder_status_panel, true);
    }

    fn hide_folder_status(&self) {
        let _ = ui::set_visible(&self.widgets.folder_status_panel, false);
    }

    /// Pick the right message-pane state for an empty result set. Offline and
    /// sync errors take precedence over "no messages" so an empty cached
    /// folder never hides the reason it is empty.
    fn set_message_empty_for_list(&self, empty: bool) {
        use mailin_core::model::SyncStatus;
        if !empty {
            self.hide_message_empty();
            return;
        }
        let (searching, query, account, unified) = {
            let state = self.state();
            (
                state.selection.search,
                state.selection.query.clone(),
                state.selection.account,
                state.selection.unified,
            )
        };
        let status = account.map(|id| self.app.engine.sync_status(&id));
        let error = account.and_then(|id| self.account_errors.borrow().get(&id).cloned());
        match status {
            Some(SyncStatus::Offline) => self.set_message_empty(
                "You're offline",
                "Reconnect and sync to see your messages.",
                Some(("Retry", EmptyAction::Retry)),
            ),
            Some(SyncStatus::Error) => self.set_message_empty(
                "Couldn't load messages",
                error.as_deref().unwrap_or("Sync failed for this account."),
                Some(("Retry", EmptyAction::Retry)),
            ),
            _ if searching => {
                let trimmed = query.trim();
                let title = if trimmed.is_empty() {
                    "No results".to_owned()
                } else {
                    format!("No results for “{trimmed}”")
                };
                self.set_message_empty(
                    &title,
                    "Try a different search term, or clear the search.",
                    Some(("Clear search", EmptyAction::ClearSearch)),
                );
            }
            _ => {
                let detail = if unified {
                    "No messages in any account yet."
                } else {
                    "This folder is empty, or has not been synchronized yet."
                };
                self.set_message_empty(
                    "No messages",
                    detail,
                    Some(("Sync now", EmptyAction::Retry)),
                );
            }
        }
    }

    /// Hide the empty-state overlay when a list has content.
    fn hide_message_empty(&self) {
        let _ = ui::set_visible(&self.widgets.message_empty_panel, false);
        let _ = ui::set_visible(&self.widgets.message_scroll, true);
    }

    /// Show a user-facing error. `retryable` comes from the core event and
    /// decides whether a Sync action belongs in the banner: auth and
    /// configuration failures cannot be fixed by retrying.
    fn show_error_with_details(&self, friendly: &str, details: &str, retryable: bool) {
        *self.error_details.borrow_mut() = details.to_owned();
        self.show_banner_severity(
            &format!("Problem: {friendly}"),
            mailin_winui_sys::InfoBarSeverity::Error,
        );
        let _ = ui::set_visible(&self.widgets.banner_details, true);
        let _ = ui::set_visible(&self.widgets.banner_retry, retryable);
        tracing::warn!(%details, "an error surfaced in the UI");
    }

    /// Move the keyboard focus cursor to `focus` (or clear it). Repaints
    /// the focus ring on the two affected rows and reveals the focused
    /// row's quick actions.
    fn set_focus(&self, focus: Option<MessageId>) {
        let old = {
            let mut state = self.state();
            std::mem::replace(&mut state.focus, focus)
        };
        if old == focus {
            return;
        }
        if let Some(old) = old {
            self.style_focused_row(old, false);
        }
        if let Some(new) = focus {
            self.style_focused_row(new, true);
        }
    }

    /// Paint the focus ring on a row and show/hide its quick-actions bar.
    fn style_focused_row(&self, id: MessageId, focused: bool) {
        let (button, bar) = {
            let rows = self.rows_by_id.borrow();
            let bars = self.actions_by_id.borrow();
            (rows.get(&id).cloned(), bars.get(&id).cloned())
        };
        if let Some(button) = button {
            let hex = if focused {
                design_tokens::tokens().colors.accent
            } else {
                "#00000000"
            };
            if let Ok(brush) = ui::solid_brush(hex)
                && let Ok(control) = button.cast::<IControl>()
            {
                let thickness = if focused { 2.0 } else { 0.0 };
                let _ = control.SetBorderBrush(&brush);
                let _ = control.SetBorderThickness(mailin_winui_sys::Thickness {
                    left: thickness,
                    top: thickness,
                    right: thickness,
                    bottom: thickness,
                });
            }
            // Keep the keyboard cursor visible: scroll the focused row into
            // view so Down past the viewport does not move it off-screen (3.2).
            if focused && let Ok(element) = button.cast::<mailin_winui_sys::IUIElement>() {
                let _ = element.StartBringIntoView();
            }
        }
        if let Some(bar) = bar {
            let _ = ui::set_visible(&bar, focused);
        }
    }

    /// Expand or collapse a thread in the list and rebuild it.
    fn set_thread_expanded(self: &Rc<Self>, key: &str, expanded: bool) {
        {
            let mut state = self.state();
            if expanded {
                state.expanded_threads.insert(key.to_owned());
            } else {
                state.expanded_threads.remove(key);
            }
        }
        self.refresh_messages();
    }

    /// Show the undo banner for a folder-moving action and remember the
    /// per-message source folders. Pending undo pairs accumulate across
    /// actions taken inside the same banner window, so a second move never
    /// discards the first's Undo; the timer hides the banner and drops the
    /// pending set when the window closes.
    fn show_undo_banner(&self, text: &str, pairs: Vec<(MessageId, FolderId)>) {
        let banner_text = {
            let mut followup = self.undo_followup.borrow_mut();
            let had_pending = !followup.pairs.is_empty();
            followup.pairs.extend(pairs);
            followup.batches = followup.batches.saturating_add(1);
            let total = followup.pairs.len();
            if had_pending {
                format!("{total} messages moved — Undo restores all")
            } else {
                text.to_owned()
            }
        };
        let _ = ui::set_visible(&self.widgets.undo_banner, true);
        // Update the text in the undo banner (first child is the text block)
        if let Ok(children) = self
            .widgets
            .undo_banner
            .cast::<IPanel>()
            .and_then(|p| p.Children())
            && children.Size().unwrap_or(0) > 0
            && let Ok(child) = children.GetAt(0)
            && let Ok(text_block) = child.cast::<TextBlock>()
        {
            let _ = text_block.SetText(&banner_text);
        }

        // Auto-hide after 5 seconds. A newer banner drops the previous timer,
        // so only the newest one can hide it. Hiding also drops the pending
        // undo set, closing the merge window.
        let Ok(queue) = DispatcherQueue::GetForCurrentThread() else {
            return;
        };
        let Ok(timer) = queue.CreateTimer() else {
            return;
        };
        if timer
            .SetInterval(windows_time::TimeSpan {
                duration: mailin_core::ui_constants::UNDO_WINDOW_SECS as i64 * 10_000_000,
            })
            .is_err()
        {
            return;
        }
        let _ = timer.SetIsRepeating(false);
        let banner = self.widgets.undo_banner.clone();
        let slot = self.undo_timer.clone();
        let followup = Rc::clone(&self.undo_followup);
        // EventRevoker unsubscribes on drop: keep the Tick subscription alive
        // for as long as the timer lives, or the banner never auto-hides and
        // the pending undo set accumulates forever.
        if let Ok(revoker) = timer.Tick(move |_, _| {
            let _ = ui::set_visible(&banner, false);
            *slot.borrow_mut() = None;
            // Close the merge window: the pending pairs go with the banner.
            let mut followup = followup.borrow_mut();
            followup.pairs.clear();
            followup.batches = 0;
        }) {
            self.events.keep(revoker);
        }
        let _ = timer.Start();
        // Dropping the previous timer (if any) cancels its pending hide.
        *self.undo_timer.borrow_mut() = Some(timer);
    }

    /// (message_id, source_folder) pairs for the given ids. Messages outside
    /// the current view fall back to the selected folder.
    fn undo_pairs(&self, ids: &[MessageId]) -> Vec<(MessageId, FolderId)> {
        let state = self.state();
        let fallback = state.selection.folder;
        ids.iter()
            .filter_map(|id| {
                state
                    .messages
                    .iter()
                    .find(|message| message.id == *id)
                    .map(|message| (message.id, message.folder_id))
                    .or_else(|| fallback.map(|folder| (*id, folder)))
            })
            .collect()
    }

    /// Restore whatever the last undoable action moved, grouped by the
    /// folder each message came from.
    fn undo_last_move(self: &Rc<Self>) {
        let pending = {
            let mut followup = self.undo_followup.borrow_mut();
            followup.batches = 0;
            std::mem::take(&mut followup.pairs)
        };
        if pending.is_empty() {
            let _ = ui::set_visible(&self.widgets.undo_banner, false);
            return;
        }
        let mut groups: std::collections::HashMap<FolderId, Vec<MessageId>> =
            std::collections::HashMap::new();
        for (id, folder) in pending {
            groups.entry(folder).or_default().push(id);
        }
        for (folder, ids) in groups {
            self.app.engine.move_messages(&ids, folder);
        }
        self.refresh_folders();
        self.refresh_messages();
        self.show_banner("Move undone");
        let _ = ui::set_visible(&self.widgets.undo_banner, false);
    }

    /// True when deleting `ids` would permanently destroy at least one
    /// message, because its *source* folder is Trash. The selected view is
    /// not authoritative: in the unified inbox or search results a selection
    /// spans folders, and the engine permanently deletes Trash-sourced
    /// messages even when the current view is not Trash.
    fn delete_is_permanent(&self, ids: &[MessageId]) -> bool {
        // Copy the source folders out of the state first: the store reads
        // must not run while the state is locked.
        let source_folders: Vec<FolderId> = {
            let state = self.state();
            ids.iter()
                .filter_map(|id| {
                    state
                        .messages
                        .iter()
                        .find(|message| message.id == *id)
                        .map(|message| message.folder_id)
                })
                .collect()
        };
        let mailin = &self.app.mailin;
        mailin_core::delete_needs_permanent_confirm(&source_folders, |id| {
            mailin.folder(id).ok().flatten().map(|folder| folder.role)
        })
    }

    fn show_error(&self, message: &str) {
        // Collapse whitespace for the banner; the exact text stays available
        // behind Details so a chain of errors is never truncated away.
        let friendly = message.split_whitespace().collect::<Vec<_>>().join(" ");
        self.show_error_with_details(&friendly, message, false);
    }

    /// Unwrap a UI-building result, surfacing the failure through
    /// [`Self::show_error`] and giving the caller an early exit instead of
    /// swallowing it.
    fn require<T, E: std::fmt::Display>(&self, result: Result<T, E>, what: &str) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.show_error(&format!("Could not {what}: {error}"));
                None
            }
        }
    }

    /// Keep a modal dialog alive while it is shown. Only one dialog is open
    /// at a time — a `ContentDialog` is modal — so opening a new one retires
    /// the previous one.
    fn keep_dialog(&self, dialog: ContentDialog) {
        let mut dialogs = self.dialogs.borrow_mut();
        dialogs.clear();
        dialogs.push(dialog);
    }

    /// Show a simple toast notification with no action buttons.
    /// Attach the action buttons to the toast XML. Every step is checked:
    /// a failure is reported so the caller can fall back to a toast without
    /// buttons rather than showing a notification that does nothing.
    fn attach_toast_actions(xml: &mailin_winui_sys::XmlDocument, actions_xml: &str) -> Result<()> {
        let actions_doc = mailin_winui_sys::activate::<
            mailin_winui_sys::XmlDocument,
            mailin_winui_sys::XmlDocument,
        >()
        .context("could not create the toast actions document")?;
        // `LoadXml` lives on `IXmlDocumentIO`, one interface up from the
        // document's primary interface.
        let io = actions_doc
            .cast::<mailin_winui_sys::IXmlDocumentIO>()
            .context("could not cast the toast actions document")?;
        io.LoadXml(actions_xml)
            .context("could not parse the toast actions")?;
        let actions_element = actions_doc
            .DocumentElement()
            .context("could not read the toast actions root")?;
        let doc_element = xml
            .DocumentElement()
            .context("could not read the toast document root")?;
        // `AppendChild` takes an `IXmlNode`.
        let doc_node = doc_element
            .cast::<mailin_winui_sys::IXmlNode>()
            .context("could not cast the toast root")?;
        let action_node = actions_element
            .cast::<mailin_winui_sys::IXmlNode>()
            .context("could not cast the toast actions")?;
        doc_node
            .AppendChild(&action_node)
            .context("could not attach the toast actions")?;
        Ok(())
    }

    /// Show a desktop notification without action buttons.
    fn show_simple_toast(&self, title: &str, body: &str) {
        if !self.app.config().ui.notifications {
            return;
        }
        let Some(notifier) = &self.app.toast_notifier else {
            return;
        };
        let xml = match ToastNotificationManager::GetTemplateContent(
            mailin_winui_sys::TOAST_TEMPLATE_GENERIC,
        ) {
            Ok(xml) => xml,
            Err(error) => {
                tracing::warn!(%error, "failed to get the toast template");
                return;
            }
        };
        let text_nodes = match xml.GetElementsByTagName("text") {
            Ok(nodes) => nodes,
            Err(error) => {
                tracing::warn!(%error, "failed to get the toast text elements");
                return;
            }
        };
        let set_text = |index: u32, value: &str| -> windows_core::Result<()> {
            let node: IXmlNodeSerializer = text_nodes.Item(index)?.cast()?;
            node.SetInnerText(value)
        };
        let _ = set_text(0, title);
        let _ = set_text(1, body);
        let toast = match ToastNotification::CreateToastNotification(&xml) {
            Ok(toast) => toast,
            Err(error) => {
                tracing::warn!(%error, "failed to create the toast notification");
                return;
            }
        };
        if let Err(error) = notifier.Show(&toast) {
            tracing::warn!(%error, "failed to show the toast notification");
        }
    }

    fn show_toast_notification(
        self: &Rc<Self>,
        account_id: AccountId,
        text: &str,
        message_ids: &[MessageId],
    ) {
        // Check if notifications are enabled in config
        if !self.app.config().ui.notifications {
            return;
        }
        // Only show toast if we have a toast notifier
        let Some(notifier) = &self.app.toast_notifier else {
            return;
        };
        // Use ToastGeneric template to support custom action buttons
        let xml = match ToastNotificationManager::GetTemplateContent(
            mailin_winui_sys::TOAST_TEMPLATE_GENERIC,
        ) {
            Ok(xml) => xml,
            Err(error) => {
                tracing::warn!(%error, "failed to get the toast template");
                return;
            }
        };

        // Set up the visual content (title and body)
        let text_nodes = match xml.GetElementsByTagName("text") {
            Ok(nodes) => nodes,
            Err(error) => {
                tracing::warn!(%error, "failed to get the toast text elements");
                return;
            }
        };
        let set_text = |index: u32, value: &str| -> windows_core::Result<()> {
            let node: IXmlNodeSerializer = text_nodes.Item(index)?.cast()?;
            node.SetInnerText(value)
        };
        let _ = set_text(0, "New mail");
        let _ = set_text(1, text);

        // Add action buttons using XML: "Mark as read", "Archive" and "Open".
        // The arguments carry exactly the message IDs this toast is about, so
        // a button never sweeps unrelated unread mail.
        let ids_param = message_ids
            .iter()
            .map(|id| id.0.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let open_id = message_ids.first().map(|id| id.0).unwrap_or_default();
        let actions_xml = format!(
            r#"<actions>
                <action content="Mark as read" arguments="mark-read:{account_id}:{ids_param}" activationType="foreground"/>
                <action content="Archive" arguments="archive:{account_id}:{ids_param}" activationType="foreground"/>
                <action content="Open" arguments="open:{account_id}:{open_id}" activationType="foreground"/>
            </actions>"#
        );

        // Parse the actions XML and append to the toast XML. A failure here
        // must not lose the notification: fall back to a toast without
        // buttons instead of dropping it.
        if let Err(error) = Self::attach_toast_actions(&xml, &actions_xml) {
            tracing::warn!(%error, "could not attach the toast actions");
            self.show_simple_toast("New mail", text);
            return;
        }

        let toast = match ToastNotification::CreateToastNotification(&xml) {
            Ok(toast) => toast,
            Err(error) => {
                tracing::warn!(%error, "failed to create the toast notification");
                return;
            }
        };

        // Handle toast activation (button clicks). The notification raises
        // this on its own thread, so everything stateful — banner, engine
        // calls, window activation — is enqueued onto the UI thread first.
        let this = Rc::clone(self);
        let queue = DispatcherQueue::GetForCurrentThread().ok();
        // EventRevoker unsubscribes on drop: the subscription must outlive
        // the shown notification, or every toast button is inert.
        let activated_revoker = toast.Activated(move |_sender, args| {
            fn parse_action(prefix: &str, argument: &str) -> Option<(AccountId, Vec<MessageId>)> {
                let rest = argument.strip_prefix(prefix)?;
                let mut parts = rest.splitn(2, ':');
                let account_id: AccountId = parts.next()?.parse().ok()?;
                let list = parts.next()?;
                // A truncated or malformed id list must not be turned into
                // "every unread message": an id that does not parse fails
                // the whole list, and the list is capped.
                const MAX_IDS: usize = 500;
                let mut ids = Vec::new();
                for entry in list.split(',') {
                    if ids.len() >= MAX_IDS {
                        tracing::warn!("the toast carried more than {MAX_IDS} message ids");
                        return None;
                    }
                    ids.push(MessageId(entry.parse::<i64>().ok()?));
                }
                if ids.is_empty() {
                    return None;
                }
                Some((account_id, ids))
            }
            // The activation carries the arguments interface behind the
            // plain `IInspectable` the handler receives.
            let activated = args
                .as_ref()
                .and_then(|args| {
                    args.cast::<mailin_winui_sys::IToastNotificationActivatedEventArgs>()
                        .ok()
                })
                .and_then(|toast_args| toast_args.Argument().ok());
            let Some(argument) = activated else {
                return;
            };
            let this = Rc::clone(&this);
            let dispatch = move || {
                if let Some((account_id, ids)) = parse_action("mark-read:", &argument) {
                    this.notification_mark_read(account_id, ids);
                } else if let Some((account_id, ids)) = parse_action("archive:", &argument) {
                    this.notification_archive(account_id, ids);
                } else if let Some((account_id, ids)) = parse_action("open:", &argument) {
                    this.notification_open(account_id, ids);
                }
            };
            // Toasts are raised on the UI thread, so the queue exists; when it
            // does not, dispatch inline instead of dropping the activation.
            match &queue {
                Some(queue) => {
                    let handler = mailin_winui_sys::DispatcherQueueHandler::new(dispatch);
                    let _ = queue.TryEnqueue(handler.to_ref());
                }
                None => dispatch(),
            }
        });
        match activated_revoker {
            Ok(revoker) => self.toast_events.keep(revoker),
            Err(error) => {
                tracing::warn!(%error, "could not subscribe to toast activation");
            }
        }

        if let Err(error) = notifier.Show(&toast) {
            tracing::warn!(%error, "failed to show the toast notification");
        }
    }
}

mod accounts;
mod actions;
mod bulk;
mod compose_actions;
mod events;
mod folders;
mod messages;
mod reader;

use messages::RenderedMessageRow;

/// Register a keyboard accelerator on an element of the window.
///
/// Attach it to the window's content root for app-wide shortcuts, or to a
/// pane to keep a shortcut scoped to that pane's focus. The returned revoker
/// must be kept alive for as long as the shortcut should work; callers store
/// it alongside their other window event revokers.
fn add_accelerator(
    element: &impl Interface,
    key: VirtualKey,
    modifiers: Option<VirtualKeyModifiers>,
    handler: impl Fn() + 'static,
) -> Result<EventRevoker> {
    let accelerator =
        KeyboardAccelerator::new().context("could not create a keyboard accelerator")?;
    accelerator.SetKey(key)?;
    if let Some(modifiers) = modifiers {
        accelerator.SetModifiers(modifiers)?;
    }
    let revoker = accelerator.Invoked(move |_, _| handler())?;
    ui::add_keyboard_accelerator(element, &accelerator)?;
    Ok(revoker)
}

/// Wire events, actions and the core event pump.
fn connect(this: &Rc<MainWindow>) -> Result<()> {
    let closed_revoker = this.widgets.window.Closed({
        let closed = Rc::clone(this);
        move |_, _| {
            closed.closed.store(true, Ordering::Relaxed);
            // C5: save window geometry on close. The WinUI layout has no
            // draggable split, so the paned position stays at its default.
            if let Ok(app_window) = closed
                .widgets
                .window
                .cast::<mailin_winui_sys::IWindow2>()
                .and_then(|window| window.AppWindow())
                && let Ok(size) = app_window.Size()
                && size.width > 0
                && size.height > 0
            {
                closed.persist_ui(|config| {
                    config.ui.window_width = size.width;
                    config.ui.window_height = size.height;
                    config.ui.paned_position = 200;
                });
            }
        }
    })?;
    this.events.keep(closed_revoker);

    this.events
        .keep(ui::on_selection_changed(&this.widgets.account_combo, {
            let this = Rc::clone(this);
            move || {
                if this.programmatic.load(Ordering::Relaxed) {
                    return;
                }
                let index = ui::selected_index(&this.widgets.account_combo);
                // Keep the folder-pane switcher in step with the header one.
                this.programmatic.store(true, Ordering::Relaxed);
                ui::select_index(&this.widgets.sidebar_account_combo, index);
                this.programmatic.store(false, Ordering::Relaxed);
                this.account_combo_selected(index);
            }
        })?);

    this.events.keep(ui::on_selection_changed(
        &this.widgets.sidebar_account_combo,
        {
            let this = Rc::clone(this);
            move || {
                if this.programmatic.load(Ordering::Relaxed) {
                    return;
                }
                let index = ui::selected_index(&this.widgets.sidebar_account_combo);
                this.programmatic.store(true, Ordering::Relaxed);
                ui::select_index(&this.widgets.account_combo, index);
                this.programmatic.store(false, Ordering::Relaxed);
                this.account_combo_selected(index);
            }
        },
    )?);

    this.events
        .keep(ui::on_click(&this.widgets.message_empty_action, {
            let this = Rc::clone(this);
            move || match this.empty_action.get() {
                EmptyAction::ClearSearch => this.clear_search(),
                EmptyAction::Retry => {
                    this.show_banner("Retrying…");
                    this.sync_now();
                }
                EmptyAction::None => {}
            }
        })?);
    this.events
        .keep(ui::on_click(&this.widgets.folder_status_action, {
            let this = Rc::clone(this);
            move || {
                this.show_banner("Retrying…");
                this.sync_now();
            }
        })?);
    this.events.keep(ui::on_click(&this.widgets.add_account, {
        let this = Rc::clone(this);
        move || this.add_account()
    })?);
    this.events.keep(ui::on_click(&this.widgets.edit_account, {
        let this = Rc::clone(this);
        move || this.edit_account()
    })?);
    this.events.keep(ui::on_click(&this.widgets.welcome_add, {
        let this = Rc::clone(this);
        move || this.add_account()
    })?);
    this.events.keep(ui::on_click(&this.widgets.compose, {
        let this = Rc::clone(this);
        move || this.open_compose_new()
    })?);
    this.events.keep(ui::on_click(&this.widgets.sync, {
        let this = Rc::clone(this);
        move || this.sync_now()
    })?);
    this.events
        .keep(ui::on_click(&this.widgets.banner_details, {
            let this = Rc::clone(this);
            move || this.show_error_details()
        })?);
    this.events.keep(ui::on_click(&this.widgets.banner_retry, {
        let this = Rc::clone(this);
        move || {
            this.show_banner("Retrying…");
            this.sync_now();
        }
    })?);
    this.events.keep(ui::on_click(&this.widgets.search_button, {
        let this = Rc::clone(this);
        move || this.run_search()
    })?);
    this.events
        .keep(ui::on_selection_changed(&this.widgets.search_scope, {
            let this = Rc::clone(this);
            move || {
                if this.programmatic.load(Ordering::Relaxed) || !this.state().selection.search {
                    return;
                }
                this.run_search();
            }
        })?);
    this.events
        .keep(ui::on_selection_changed(&this.widgets.search_history, {
            let this = Rc::clone(this);
            move || {
                if this.programmatic.load(Ordering::Relaxed) || !this.state().selection.search {
                    return;
                }
                let index = ui::selected_index(&this.widgets.search_history);
                let Some(query) = index
                    .checked_sub(1)
                    .and_then(|index| this.state().search_queries.get(index).cloned())
                else {
                    return;
                };
                let _ = ui::set_text_value(&this.widgets.search, &query);
                this.run_search();
            }
        })?);
    this.events
        .keep(ui::on_selection_changed(&this.widgets.bulk_actions, {
            let this = Rc::clone(this);
            move || this.run_bulk_action()
        })?);
    this.events.keep(ui::on_text_changed(&this.widgets.search, {
        let this = Rc::clone(this);
        move || {
            if ui::text_value(&this.widgets.search).trim().is_empty() {
                this.clear_search();
            }
        }
    })?);
    // Enter in the search box runs the search.
    this.events
        .keep(this.widgets.search.cast::<IUIElement>()?.KeyDown({
            let this = Rc::downgrade(this);
            move |_, args| {
                let Some(args) = args.as_ref() else {
                    return;
                };
                if let Ok(key) = args.Key()
                    && key == mailin_winui_sys::VirtualKey::Enter
                {
                    if let Some(this) = this.upgrade() {
                        this.run_search();
                    }
                    let _ = args.SetHandled(true);
                }
            }
        })?);
    this.events.keep(ui::on_click(&this.widgets.load_more, {
        let this = Rc::clone(this);
        move || this.request_more()
    })?);

    // Fetch the next page when the user scrolls close to the bottom of a
    // large folder. The Load more button's visibility is the "has more" flag.
    // A one-shot dispatcher timer debounces the burst of ViewChanged events
    // that a refresh produces.
    {
        let loading = Rc::new(std::cell::Cell::new(false));
        let timer = DispatcherQueue::GetForCurrentThread()
            .ok()
            .and_then(|queue| queue.CreateTimer().ok());
        if let Some(ref timer) = timer {
            let _ = timer.SetInterval(windows_time::TimeSpan {
                duration: 400 * 10_000,
            });
            let _ = timer.SetIsRepeating(false);
            let loading_for_tick = Rc::clone(&loading);
            if let Ok(revoker) = timer.Tick(move |_, _| {
                loading_for_tick.set(false);
            }) {
                this.events.keep(revoker);
            }
        }
        this.events.keep(this.widgets.message_scroll.ViewChanged({
            let this = Rc::clone(this);
            let loading = Rc::clone(&loading);
            let timer = timer.clone();
            move |_, _| {
                let has_more = this.state().has_more;
                if loading.get() || !has_more {
                    return;
                }
                let (Ok(offset), Ok(page), Ok(total)) = (
                    this.widgets.message_scroll.VerticalOffset(),
                    this.widgets.message_scroll.ViewportHeight(),
                    this.widgets.message_scroll.ExtentHeight(),
                ) else {
                    return;
                };
                let Some(remaining) = mailin_core::remaining_viewports(offset, page, total) else {
                    return;
                };
                if !mailin_core::should_load_next_page(remaining, 0.5, true) {
                    return;
                }
                loading.set(true);
                if let Some(ref timer) = timer {
                    let _ = timer.Start();
                }
                this.request_more();
            }
        })?);
    }
    this.events.keep(ui::on_click(&this.widgets.read_button, {
        let this = Rc::clone(this);
        move || this.toggle_seen()
    })?);
    this.events.keep(ui::on_click(&this.widgets.flag_button, {
        let this = Rc::clone(this);
        move || this.toggle_flagged()
    })?);
    this.events
        .keep(ui::on_click(&this.widgets.archive_button, {
            let this = Rc::clone(this);
            move || this.archive_selected()
        })?);
    this.events.keep(ui::on_click(&this.widgets.trash_button, {
        let this = Rc::clone(this);
        move || this.delete_selected()
    })?);
    this.events.keep(ui::on_click(&this.widgets.junk_button, {
        let this = Rc::clone(this);
        move || this.mark_selected_junk(true)
    })?);
    this.events
        .keep(ui::on_click(&this.widgets.outbox_retry_button, {
            let this = Rc::clone(this);
            move || this.outbox_retry_selected()
        })?);
    this.events
        .keep(ui::on_click(&this.widgets.outbox_discard_button, {
            let this = Rc::clone(this);
            move || this.outbox_discard_selected()
        })?);
    this.events
        .keep(ui::on_click(&this.widgets.outbox_edit_button, {
            let this = Rc::clone(this);
            move || this.outbox_edit_selected()
        })?);
    this.events.keep(ui::on_click(&this.widgets.html_button, {
        let this = Rc::clone(this);
        move || {
            let mode = !this.html_mode.load(Ordering::Relaxed);
            this.html_mode.store(mode, Ordering::Relaxed);
            // Copy the id out of the state: the guard must not be held
            // while `render_body` locks the state again.
            let message_id = this.state().selection.message;
            if let Some(message_id) = message_id {
                this.render_body(message_id);
            }
        }
    })?);
    this.events.keep(ui::on_click(&this.widgets.pgp_action, {
        let this = Rc::clone(this);
        move || {
            // Copy the id out of the state: the guard must not be held
            // while the body is decrypted.
            let message_id = this.state().selection.message;
            if let Some(message_id) = message_id {
                this.decrypt_pgp_body(message_id);
            }
        }
    })?);
    this.events.keep(ui::on_click(&this.widgets.remote_once, {
        let this = Rc::clone(this);
        move || {
            let Some(message_id) = this.state().selection.message else {
                return;
            };
            this.state().remote_allowed = Some(message_id);
            let _ = ui::set_info_bar_open(&this.widgets.remote_panel, false);
            this.render_body(message_id);
        }
    })?);
    this.events.keep(ui::on_click(&this.widgets.remote_trust, {
        let this = Rc::clone(this);
        move || this.trust_current_sender()
    })?);
    // The InfoBar's built-in close button dismisses the prompt (IsClosable).
    this.events
        .keep(this.widgets.remote_panel.CloseButtonClick({
            let this = Rc::clone(this);
            move |_, _| {
                let _ = ui::set_info_bar_open(&this.widgets.remote_panel, false);
            }
        })?);
    this.events.keep(ui::on_click(&this.widgets.reply_button, {
        let this = Rc::clone(this);
        move || this.compose_reply(false)
    })?);
    this.events
        .keep(ui::on_click(&this.widgets.reply_all_button, {
            let this = Rc::clone(this);
            move || this.compose_reply(true)
        })?);
    this.events
        .keep(ui::on_click(&this.widgets.forward_button, {
            let this = Rc::clone(this);
            move || this.compose_forward()
        })?);

    // Event pump. Polling the broadcast channel on the UI thread keeps every
    // store read where the widgets are.
    let events = Arc::new(Mutex::new(this.app.mailin.subscribe()));
    let queue =
        DispatcherQueue::GetForCurrentThread().context("the UI thread has no dispatcher queue")?;
    let timer = queue
        .CreateTimer()
        .context("could not create the event timer")?;
    timer.SetInterval(windows_time::TimeSpan {
        duration: EVENT_POLL_MILLIS * 10_000,
    })?;
    timer.SetIsRepeating(true)?;
    let timer_for_tick = timer.clone();
    let this_for_tick = Rc::clone(this);
    let tick_revoker = timer.Tick(move |_, _| {
        if this_for_tick.closed.load(Ordering::Relaxed) {
            let _ = timer_for_tick.Stop();
            return;
        }
        this_for_tick.drain_events(&events);
    })?;
    this.events.keep(tick_revoker);
    timer.Start().context("could not start the event timer")?;

    // Keyboard navigation for message list: Up/Down to navigate, Space to toggle
    // selection, Enter to open message.
    let message_scroll = this.widgets.message_scroll.clone();
    let this_weak = Rc::downgrade(this);
    let key_down_revoker = message_scroll
        .cast::<IUIElement>()?
        .KeyDown(move |_, args| {
            let Some(args) = args.as_ref() else {
                return;
            };
            if let Some(this) = this_weak.upgrade()
                && let Ok(key) = args.Key()
            {
                let handled = match key {
                    VirtualKey::Up => {
                        this.select_previous_message();
                        true
                    }
                    VirtualKey::Down => {
                        this.select_next_message();
                        true
                    }
                    VirtualKey::Home => {
                        this.select_first_message();
                        true
                    }
                    VirtualKey::End => {
                        this.select_last_message();
                        true
                    }
                    VirtualKey::PageUp => {
                        this.select_page_up();
                        true
                    }
                    VirtualKey::PageDown => {
                        this.select_page_down();
                        true
                    }
                    VirtualKey::Space => {
                        this.toggle_current_selection();
                        true
                    }
                    VirtualKey::Enter => {
                        this.open_selected_message();
                        true
                    }
                    _ => false,
                };
                if handled {
                    let _ = args.SetHandled(true);
                }
            }
        })?;
    this.events.keep(key_down_revoker);

    Ok(())
}

mod rows;
pub(crate) use rows::folder_title;
use rows::{
    build_shortcuts_window, folder_row, install_control_resources, message_row,
    outbox_entry_recipient, outbox_entry_row, signature_label,
};

// The mailto: draft is captured from the protocol activation at launch and
// consumed when the main window is (or becomes) ready.
thread_local! {
    static MAILTO_DRAFT: std::cell::RefCell<Option<OutgoingMessage>> =
        const { std::cell::RefCell::new(None) };
}

/// Queue a `mailto:` draft captured at process start; the next main window
/// creation opens the composer with it.
pub fn set_mailto_draft(draft: OutgoingMessage) {
    MAILTO_DRAFT.with(|slot| *slot.borrow_mut() = Some(draft));
}

fn take_mailto_draft() -> Option<OutgoingMessage> {
    MAILTO_DRAFT.with(|slot| slot.borrow_mut().take())
}

/// Create and activate the main window.
/// Script injected into the reader document: it marks the matches of the
/// current search, scrolls to the active one and reports the match count
/// back to the front-end. It is appended to the sanitized document, so it
/// never runs code that came from the message.
const FIND_BOOTSTRAP: &str = r#"
(() => {
  if (window.__mailinFindReady) { return; }
  window.__mailinFindReady = true;
  const style = document.createElement('style');
  style.textContent = 'mark.mailin-find{background:#ffe58f;color:inherit;border-radius:2px}' +
    'mark.mailin-find-current{background:#f7b500;outline:2px solid #a67c00}';
  (document.head || document.documentElement).appendChild(style);
  const state = { marks: [], index: -1 };
  window.__mailinFindState = state;
  const unwrap = () => {
    for (const mark of state.marks) {
      if (mark.parentNode) { mark.replaceWith(...mark.childNodes); }
    }
    state.marks = [];
    state.index = -1;
    if (document.body) { document.body.normalize(); }
  };
  const report = () => {
    const payload = { type: 'mailin-find', count: state.marks.length, index: state.index };
    if (window.chrome && window.chrome.webview) {
      window.chrome.webview.postMessage(JSON.stringify(payload));
    }
  };
  const highlight = () => {
    state.marks.forEach((mark, i) => {
      mark.classList.toggle('mailin-find-current', i === state.index);
    });
    const current = state.marks[state.index];
    if (current && current.scrollIntoView) { current.scrollIntoView({ block: 'center' }); }
  };
  window.__mailinFind = (query) => {
    if (!document.body) {
      document.addEventListener('DOMContentLoaded', () => window.__mailinFind(query), { once: true });
      return;
    }
    const needle = String(query || '').toLowerCase();
    unwrap();
    if (!needle) { report(); return; }
    const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
    const nodes = [];
    while (walker.nextNode()) {
      const node = walker.currentNode;
      if (!node.nodeValue || !node.nodeValue.toLowerCase().includes(needle)) { continue; }
      const parent = node.parentElement;
      if (!parent) { continue; }
      const tag = parent.tagName;
      if (tag === 'SCRIPT' || tag === 'STYLE' || tag === 'NOSCRIPT') { continue; }
      nodes.push(node);
    }
    for (const node of nodes) {
      const text = node.nodeValue;
      const lower = text.toLowerCase();
      const fragment = document.createDocumentFragment();
      let from = 0;
      let at = lower.indexOf(needle, from);
      while (at !== -1) {
        if (at > from) { fragment.appendChild(document.createTextNode(text.slice(from, at))); }
        const mark = document.createElement('mark');
        mark.className = 'mailin-find';
        mark.textContent = text.slice(at, at + needle.length);
        fragment.appendChild(mark);
        state.marks.push(mark);
        from = at + needle.length;
        at = lower.indexOf(needle, from);
      }
      if (from < text.length) { fragment.appendChild(document.createTextNode(text.slice(from))); }
      node.replaceWith(fragment);
    }
    state.index = state.marks.length ? 0 : -1;
    highlight();
    report();
  };
  window.__mailinFindStep = (delta) => {
    if (!state.marks.length) { report(); return; }
    const count = state.marks.length;
    state.index = ((state.index + Number(delta)) % count + count) % count;
    highlight();
    report();
  };
  window.__mailinFindClear = () => { unwrap(); report(); };
})();
"#;

/// Add the find-in-message script to a reader document. The script is
/// appended after sanitizing, so it never runs message content, and it
/// carries the document's nonce so the reader's content security policy
/// accepts it.
fn inject_find_script(document: &str, nonce: &str) -> String {
    let script = format!("<script nonce=\"{nonce}\">{FIND_BOOTSTRAP}</script>");
    match document.rfind("</body>") {
        Some(index) => {
            let mut out = String::with_capacity(document.len() + script.len());
            out.push_str(&document[..index]);
            out.push_str(&script);
            out.push_str(&document[index..]);
            out
        }
        None => format!("{document}{script}"),
    }
}

/// Folder-pane visibility: an overlay the hamburger controls below the tablet
/// breakpoint, always present at desktop widths.
fn sidebar_visible(compact: bool, sidebar_open: bool) -> bool {
    !compact || sidebar_open
}

/// Apply the three-pane / single-pane layout for the current width.
///
/// Collapsing a child is not enough: a star column keeps its min width even
/// when empty, so the hidden pane's column is set to zero. On narrow windows a
/// message replaces the list instead of sitting beside a clipped list.
#[allow(clippy::too_many_arguments)]
fn apply_pane_columns(
    narrow: bool,
    compact: bool,
    has_message: bool,
    sidebar_open: bool,
    sidebar_pane: &StackPanel,
    list_pane: &Grid,
    reader_host: &Grid,
    sidebar_column: &ColumnDefinition,
    list_column: &ColumnDefinition,
    reader_column: &ColumnDefinition,
    back_button: &Button,
) -> Result<()> {
    let star = |column: &ColumnDefinition, min: f64| -> Result<()> {
        column.SetMinWidth(min)?;
        column.SetWidth(GridLength {
            value: 1.0,
            grid_unit_type: GridUnitType::Star,
        })?;
        Ok(())
    };
    let zero = |column: &ColumnDefinition| -> Result<()> {
        column.SetMinWidth(0.0)?;
        column.SetWidth(GridLength {
            value: 0.0,
            grid_unit_type: GridUnitType::Pixel,
        })?;
        Ok(())
    };

    // Below the tablet breakpoint the folder pane is an overlay controlled by
    // the hamburger. At desktop widths the pane is always present — the old
    // `compact && sidebar_open` hid it there with no hamburger to recover it.
    let show_sidebar = sidebar_visible(compact, sidebar_open);
    ui::set_visible(sidebar_pane, show_sidebar)?;
    if show_sidebar {
        star(sidebar_column, MIN_SIDEBAR_WIDTH)?;
    } else {
        zero(sidebar_column)?;
    }

    if narrow {
        if has_message {
            // Single-pane reader: list and sidebar give all the width to the
            // message, and the toolbar gets a Back button.
            ui::set_visible(list_pane, false)?;
            ui::set_visible(reader_host, true)?;
            zero(list_column)?;
            star(reader_column, 0.0)?;
            ui::set_visible(back_button, true)?;
        } else {
            ui::set_visible(list_pane, true)?;
            ui::set_visible(reader_host, false)?;
            star(list_column, 0.0)?;
            zero(reader_column)?;
            ui::set_visible(back_button, false)?;
        }
    } else {
        ui::set_visible(list_pane, true)?;
        ui::set_visible(reader_host, true)?;
        ui::set_visible(back_button, false)?;
        star(list_column, MIN_LIST_WIDTH)?;
        star(reader_column, 0.0)?;
    }
    Ok(())
}

pub fn create(state: &Arc<AppState>) -> Result<Window> {
    install_control_resources()?;

    // Apply the configured theme before the first control is built: a
    // control captures its brushes when it is created, so the theme has to
    // be in place before the window exists. Changing it later only reaches
    // the controls created afterwards — which is why the preferences say
    // that a theme change takes effect after a restart.
    design_tokens::apply_config_theme(state.config().ui.theme);

    let root = Grid::new().context("could not create the root grid")?;
    // Four rows: toolbar, status banner, undo banner, mail host. The undo
    // banner needs its own Auto row so revealing it pushes the mail panes
    // down instead of drawing over them.
    ui::auto_row(&root)?;
    ui::auto_row(&root)?;
    ui::auto_row(&root)?;
    ui::star_row(&root)?;

    // ----------------------------------------------------------- toolbar
    // Grid, not a StackPanel: the search box must stay at the right edge at
    // every width, which a stretched spacer cannot do on a horizontal axis.
    let toolbar = ui::grid_row(&[
        (GridUnitType::Star, 1.0),
        (GridUnitType::Auto, 0.0),
        (GridUnitType::Auto, 0.0),
        (GridUnitType::Auto, 0.0),
    ])?;
    ui::margin_horizontal(&toolbar, 12.0)?;
    ui::margin_vertical(&toolbar, 8.0)?;
    let title = ui::heading("Mailin", Some(20.0), Some(600), Some(1))?;
    let account_combo = ui::combo(&[], 0, Some("Switch account"))?;
    ui::min_width(&account_combo, 220.0)?;
    // Compact toolbars hide the header picker; this copy lives in the folder
    // pane and is always available while accounts exist.
    let sidebar_account_combo = ui::combo(&[], 0, Some("Switch account"))?;
    ui::set_visible(&sidebar_account_combo, false)?;

    // Hamburger menu button (visible on mobile/tablet). Segoe Fluent glyph,
    // never a text character that could render as emoji.
    let hamburger = ui::icon_only_button(design_tokens::glyph::MENU, "Menu")?;
    ui::min_width(&hamburger, 40.0)?;
    ui::set_visible(&hamburger, false)?; // Hidden by default (desktop)
    // Back out of the single-pane reader to the message list on narrow windows.
    let back_button = ui::icon_only_button(design_tokens::glyph::CHEVRON_LEFT, "Back")?;
    ui::min_width(&back_button, 40.0)?;
    ui::set_visible(&back_button, false)?;

    let add_account = ui::app_bar_button(
        design_tokens::glyph::ADD,
        "Add account",
        "Add a new mail account (Ctrl+Shift+A)",
    )?;
    let edit_account = ui::app_bar_button(
        design_tokens::glyph::SETTINGS,
        "Edit account",
        "Edit the selected account",
    )?;
    let compose = ui::app_bar_button(
        design_tokens::glyph::COMPOSE,
        "Compose",
        "Create a new message (Ctrl+N)",
    )?;
    // The only primary action in the toolbar: one accent, one obvious start.
    ui::accent_button(&compose)?;
    let sync = ui::app_bar_button(design_tokens::glyph::SYNC, "Sync", "Synchronize mail (F5)")?;
    let sync_status = ui::text("Idle")?;
    ui::margin_left(&sync_status, 8.0)?;
    ui::vertical_alignment_center(&sync_status)?;
    // Accessibility: live region so screen readers announce status changes
    AutomationProperties::SetLiveSetting(
        &sync_status,
        mailin_winui_sys::AutomationLiveSetting::Polite,
    )?;
    // A persistent live region mirrors the sync status: the visible chip is
    // hidden in compact mode, but this 1px element stays in the accessibility
    // tree so the status is still announced (11.4).
    let sync_status_live = ui::text("")?;
    AutomationProperties::SetLiveSetting(
        &sync_status_live,
        mailin_winui_sys::AutomationLiveSetting::Polite,
    )?;
    let sync_live_element: mailin_winui_sys::FrameworkElement = sync_status_live.cast()?;
    sync_live_element.SetWidth(1.0)?;
    sync_live_element.SetHeight(1.0)?;
    let sync_live_ui: mailin_winui_sys::UIElement = sync_status_live.cast()?;
    sync_live_ui.SetOpacity(0.0)?;
    // Indeterminate progress while any account syncs — a visual cue the old
    // text-only chip lacked (P1-W4 / 11.2).
    let sync_ring =
        mailin_winui_sys::ProgressRing::new().context("could not create the sync ring")?;
    sync_ring.SetIsActive(false)?;
    sync_ring.SetIsIndeterminate(true)?;
    let ring_element: mailin_winui_sys::FrameworkElement = sync_ring.cast()?;
    ring_element.SetWidth(16.0)?;
    ring_element.SetHeight(16.0)?;
    ui::margin_left(&sync_ring, 6.0)?;
    ui::vertical_alignment_center(&sync_ring)?;
    ui::set_visible(&sync_ring, false)?;
    // The leading commands share the star column; the search controls keep
    // their own Auto columns so they cannot be pushed off the toolbar.
    let toolbar_commands = ui::stack_sm(Orientation::Horizontal)?;
    ui::append(&toolbar_commands, &back_button)?;
    ui::append(&toolbar_commands, &hamburger)?;
    ui::append(&toolbar_commands, &title)?;
    ui::append(&toolbar_commands, &account_combo)?;
    // The action buttons live in a CommandBar so they flow into its overflow
    // menu at narrow widths instead of clipping (9.1). Compose stays primary;
    // the account/sync actions overflow first.
    let toolbar_action_bar =
        mailin_winui_sys::CommandBar::new().context("could not create the toolbar command bar")?;
    toolbar_action_bar
        .SetDefaultLabelPosition(mailin_winui_sys::CommandBarDefaultLabelPosition::Collapsed)?;
    toolbar_action_bar.SetIsDynamicOverflowEnabled(true)?;
    {
        let primary = toolbar_action_bar.PrimaryCommands()?;
        let compose_element: mailin_winui_sys::ICommandBarElement = compose.cast()?;
        primary.Append(&compose_element)?;
    }
    {
        let secondary = toolbar_action_bar.SecondaryCommands()?;
        for button in [&add_account, &edit_account, &sync] {
            let element: mailin_winui_sys::ICommandBarElement = button.cast()?;
            secondary.Append(&element)?;
        }
    }
    ui::append(&toolbar_commands, &toolbar_action_bar)?;
    ui::append(&toolbar_commands, &sync_status)?;
    ui::append(&toolbar_commands, &sync_status_live)?;
    ui::append(&toolbar_commands, &sync_ring)?;
    ui::set_column(&toolbar_commands, 0)?;
    ui::append(&toolbar, &toolbar_commands)?;

    let search = ui::text_box("Search mail", Some("Search mail"))?;
    ui::min_width(&search, 220.0)?;
    ui::set_landmark(&search, mailin_winui_sys::AutomationLandmarkType::Search)?;
    let search_button = ui::icon_only_button(design_tokens::glyph::SEARCH, "Search")?;
    // The app menu is the mouse-reachable path to Settings, Shortcuts and
    // About; without it those surfaces are keyboard-only.
    let more_button = ui::icon_only_button(design_tokens::glyph::MORE, "App menu")?;
    ui::set_column(&search, 1)?;
    ui::append(&toolbar, &search)?;
    ui::set_column(&search_button, 2)?;
    ui::append(&toolbar, &search_button)?;
    ui::set_column(&more_button, 3)?;
    ui::append(&toolbar, &more_button)?;
    ui::set_row(&toolbar, 0)?;
    ui::append(&root, &toolbar)?;

    // Status/error feedback is a Fluent InfoBar: severity icon, message and a
    // close button. Details/Retry ride in the content area so the existing
    // handlers keep working; the InfoBar supplies the icon and dismissal the
    // old TextBlock banner lacked (P1-W4).
    let banner = mailin_winui_sys::InfoBar::new().context("could not create the status InfoBar")?;
    banner.SetIsClosable(true)?;
    banner.SetIsOpen(false)?;
    AutomationProperties::SetLiveSetting(&banner, mailin_winui_sys::AutomationLiveSetting::Polite)?;
    let banner_actions = ui::stack_sm(Orientation::Horizontal)?;
    let banner_details = ui::button(
        "Details",
        Some("Error details"),
        Some("Show the full error text"),
    )?;
    ui::set_visible(&banner_details, false)?;
    ui::append(&banner_actions, &banner_details)?;
    let banner_retry = ui::button("Retry", Some("Retry sync"), Some("Try synchronizing again"))?;
    ui::set_visible(&banner_retry, false)?;
    ui::append(&banner_actions, &banner_retry)?;
    let banner_content: windows_core::IInspectable = banner_actions.cast()?;
    banner.SetContent(&banner_content)?;
    ui::margin_horizontal(&banner, 12.0)?;
    ui::margin_vertical(&banner, 2.0)?;
    ui::set_row(&banner, 1)?;
    ui::append(&root, &banner)?;

    // Undo banner for move operations (initially hidden)
    let undo_banner = ui::grid_row(&[(GridUnitType::Star, 1.0), (GridUnitType::Auto, 0.0)])?;
    ui::margin_horizontal(&undo_banner, 12.0)?;
    ui::margin_vertical(&undo_banner, 8.0)?;
    ui::set_visible(&undo_banner, false)?;
    let undo_text = ui::text("Message moved")?;
    // Announce the undo opportunity: a destructive action just happened and
    // the user has a short window to reverse it (11.3).
    AutomationProperties::SetLiveSetting(
        &undo_text,
        mailin_winui_sys::AutomationLiveSetting::Assertive,
    )?;
    ui::append(&undo_banner, &undo_text)?;
    let undo_button = ui::button(
        "Undo",
        Some("Undo move"),
        Some("Undo the last move operation"),
    )?;
    ui::set_column(&undo_button, 1)?;
    ui::append(&undo_banner, &undo_button)?;
    ui::set_row(&undo_banner, 2)?; // Auto row: revealing it pushes the mail panes down
    ui::append(&root, &undo_banner)?;

    // ------------------------------------------------------------- panes
    let host = Grid::new().context("could not create the content host")?;
    ui::star_row(&host)?;
    ui::set_row(&host, 3)?;
    ui::append(&root, &host)?;

    let welcome = ui::stack_md(Orientation::Vertical)?;
    ui::margin_xl(&welcome)?;
    ui::margin_vertical(&welcome, 40.0)?;
    let welcome_title = ui::heading("Welcome to Mailin", Some(28.0), Some(600), Some(1))?;
    let welcome_body = ui::text("Add a mail account to read and send mail.")?;
    let welcome_add = ui::button(
        "Add account…",
        Some("Add account"),
        Some("Add a new mail account"),
    )?;
    ui::accent_button(&welcome_add)?;
    ui::append(&welcome, &welcome_title)?;
    ui::append(&welcome, &welcome_body)?;
    ui::append(&welcome, &welcome_add)?;
    ui::append(&host, &welcome)?;

    let mail = Grid::new().context("could not create the mail layout")?;
    ui::star_row(&mail)?;
    // Responsive columns: sidebar (min 200, max 280), list (min 300), reader (star)
    let sidebar_column = ui::star_column_min(&mail, MIN_SIDEBAR_WIDTH, 280.0)?;
    let list_column = ui::star_column_min(&mail, MIN_LIST_WIDTH, 0.0)?; // 0 = no max
    let reader_column = ui::star_column(&mail)?;
    ui::set_visible(&mail, false)?;
    ui::append(&host, &mail)?;

    // ----------------------------------------------------------- folders
    let sidebar = ui::stack(Orientation::Vertical, 8.0)?;
    ui::margin(&sidebar, 8.0, 8.0, 8.0, 8.0)?;
    // Folder navigation is a Navigation landmark (12.1).
    ui::set_landmark(
        &sidebar,
        mailin_winui_sys::AutomationLandmarkType::Navigation,
    )?;
    ui::append(&sidebar, &sidebar_account_combo)?;
    let folder_heading = ui::subheading("Folders")?;
    ui::append(&sidebar, &folder_heading)?;
    let folder_status_panel = ui::stack(Orientation::Vertical, 8.0)?;
    let folder_empty = ui::text("Preparing folders…")?;
    ui::set_live_region(&folder_empty)?;
    ui::append(&folder_status_panel, &folder_empty)?;
    let folder_status_detail = ui::text("Folders appear after the first synchronization.")?;
    ui::append(&folder_status_panel, &folder_status_detail)?;
    let folder_status_action =
        ui::button("Sync now", Some("Sync now"), Some("Synchronize folders"))?;
    ui::horizontal_alignment_center(&folder_status_action)?;
    ui::set_visible(&folder_status_action, false)?;
    ui::append(&folder_status_panel, &folder_status_action)?;
    ui::append(&sidebar, &folder_status_panel)?;
    let folder_list = ui::stack_xs(Orientation::Vertical)?;
    let folder_scroller = ui::scroll(&folder_list)?;
    ui::append(&sidebar, &folder_scroller)?;
    ui::set_row(&sidebar, 0)?;
    ui::set_column(&sidebar, 0)?;
    ui::append(&mail, &sidebar)?;

    // ------------------------------------------------------ message list
    let list_pane = Grid::new().context("could not create the message pane")?;
    // The message list is the main content region (12.1).
    ui::set_landmark(&list_pane, mailin_winui_sys::AutomationLandmarkType::Main)?;
    ui::auto_row(&list_pane)?;
    ui::auto_row(&list_pane)?; // bulk bar; collapses while nothing is ticked
    ui::star_row(&list_pane)?;
    ui::auto_row(&list_pane)?;
    ui::margin_md(&list_pane)?;
    let list_header = ui::grid_row(&[
        (GridUnitType::Star, 1.0),
        (GridUnitType::Auto, 0.0),
        (GridUnitType::Auto, 0.0),
        (GridUnitType::Auto, 0.0),
        (GridUnitType::Auto, 0.0),
    ])?;
    ui::margin(&list_header, 8.0, 0.0, 8.0, 4.0)?;
    let list_title = ui::subheading("Messages")?;
    ui::append(&list_header, &list_title)?;
    let list_updating = ui::text("Updating…")?;
    ui::set_live_region(&list_updating)?;
    ui::set_visible(&list_updating, false)?;
    ui::set_column(&list_updating, 1)?;
    ui::append(&list_header, &list_updating)?;
    let search_scope = ui::combo(
        &["This folder", "All mail"],
        0,
        Some("Search scope: this folder or all mail"),
    )?;
    ui::min_width(&search_scope, 110.0)?;
    ui::set_visible(&search_scope, false)?;
    ui::set_column(&search_scope, 2)?;
    ui::append(&list_header, &search_scope)?;
    let search_history = ui::combo(&["Recent searches"], 0, Some("Recent searches"))?;
    ui::min_width(&search_history, 120.0)?;
    ui::set_visible(&search_history, false)?;
    ui::set_column(&search_history, 3)?;
    ui::append(&list_header, &search_history)?;
    let select_button = ui::button("Select", Some("Select messages"), None)?;
    ui::set_column(&select_button, 4)?;
    ui::append(&list_header, &select_button)?;
    ui::set_row(&list_header, 0)?;
    ui::append(&list_pane, &list_header)?;
    // The bulk bar sits above the list and stays hidden until a row is
    // ticked. One dropdown keeps it a single row tall even in a narrow pane.
    let bulk_bar = ui::grid_row(&[(GridUnitType::Star, 1.0), (GridUnitType::Auto, 0.0)])?;
    ui::margin(&bulk_bar, 8.0, 4.0, 8.0, 4.0)?;
    let bulk_count = ui::text("0 selected")?;
    ui::append(&bulk_bar, &bulk_count)?;
    let bulk_actions = ui::combo(
        &[
            "Choose an action…",
            "Mark as read",
            "Mark as unread",
            "Star",
            "Unstar",
            "Move to folder…",
            "Archive",
            "Move to trash",
            "Clear selection",
        ],
        0,
        Some("Bulk actions"),
    )?;
    ui::set_column(&bulk_actions, 1)?;
    ui::append(&bulk_bar, &bulk_actions)?;
    ui::set_visible(&bulk_bar, false)?;
    ui::set_row(&bulk_bar, 1)?;
    ui::append(&list_pane, &bulk_bar)?;
    let message_list = ui::stack_xs(Orientation::Vertical)?;
    let message_scroll = ui::scroll(&message_list)?;
    ui::set_row(&message_scroll, 2)?;
    ui::append(&list_pane, &message_scroll)?;
    let message_empty_panel = ui::stack(Orientation::Vertical, 12.0)?;
    ui::margin(&message_empty_panel, 12.0, 24.0, 12.0, 12.0)?;
    let message_empty = ui::text("This folder is empty, or has not been synchronized yet.")?;
    ui::set_live_region(&message_empty)?;
    ui::append(&message_empty_panel, &message_empty)?;
    let message_empty_action = ui::button(
        "Sync now",
        Some("Sync now"),
        Some("Synchronize mail for this account"),
    )?;
    ui::horizontal_alignment_center(&message_empty_action)?;
    ui::set_visible(&message_empty_action, false)?;
    ui::append(&message_empty_panel, &message_empty_action)?;
    ui::set_row(&message_empty_panel, 2)?;
    ui::append(&list_pane, &message_empty_panel)?;
    let load_more = ui::button("Load more", Some("Load more"), Some("Load more messages"))?;
    ui::set_visible(&load_more, false)?;
    ui::set_row(&load_more, 3)?;
    ui::append(&list_pane, &load_more)?;
    ui::set_column(&list_pane, 1)?;
    ui::append(&mail, &list_pane)?;

    // ------------------------------------------------------------ reader
    let reader_host = Grid::new().context("could not create the reader host")?;
    ui::star_row(&reader_host)?;
    ui::set_column(&reader_host, 2)?;
    ui::append(&mail, &reader_host)?;

    let reader_empty = ui::stack_sm(Orientation::Vertical)?;
    ui::margin_lg(&reader_empty)?;
    ui::margin_vertical(&reader_empty, 16.0)?;
    ui::append(
        &reader_empty,
        &ui::heading("Select a message", Some(20.0), Some(600), Some(2))?,
    )?;
    ui::append(
        &reader_empty,
        &ui::text("Pick a message from the list to read it here.")?,
    )?;
    ui::append(&reader_host, &reader_empty)?;

    let reader_content = Grid::new().context("could not create the reader")?;
    ui::auto_row(&reader_content)?;
    ui::star_row(&reader_content)?;
    ui::margin(&reader_content, 16.0, 8.0, 16.0, 8.0)?;
    ui::set_visible(&reader_content, false)?;
    ui::append(&reader_host, &reader_content)?;

    let header = ui::stack(Orientation::Vertical, 8.0)?;
    // Two Grid columns keep the state toggles at the right edge; a stretched
    // spacer in a horizontal StackPanel has no effect on the stacking axis.
    // Reader actions live in a CommandBar: primary commands stay visible and
    // the rest flow into the overflow menu at narrow widths instead of
    // clipping (9.1). AppBarButton derives from Button, so the existing
    // click/automation wiring applies unchanged.
    let actions =
        mailin_winui_sys::CommandBar::new().context("could not create the reader command bar")?;
    actions.SetDefaultLabelPosition(mailin_winui_sys::CommandBarDefaultLabelPosition::Collapsed)?;
    actions.SetIsDynamicOverflowEnabled(true)?;
    let html_button = ui::app_bar_button(
        design_tokens::glyph::DRAFTS,
        "Show HTML",
        "Show the original HTML body",
    )?;
    let reply_button = ui::app_bar_button(
        design_tokens::glyph::SENT,
        "Reply",
        "Reply to sender (Ctrl+R)",
    )?;
    let reply_all_button = ui::app_bar_button(
        design_tokens::glyph::REPLY_ALL,
        "Reply all",
        "Reply to all recipients (Ctrl+Shift+R)",
    )?;
    let forward_button =
        ui::app_bar_button(design_tokens::glyph::FORWARD, "Forward", "Forward message")?;
    let flag_button = ui::app_bar_button(design_tokens::glyph::STAR, "Star", "Toggle star")?;
    let read_button = ui::app_bar_button(
        design_tokens::glyph::INBOX,
        "Mark read",
        "Toggle read status",
    )?;
    let archive_button = ui::app_bar_button(
        design_tokens::glyph::ARCHIVE,
        "Archive",
        "Archive message (Ctrl+Shift+E)",
    )?;
    let trash_button = ui::app_bar_button(
        design_tokens::glyph::TRASH,
        "Trash",
        "Move to trash (Delete)",
    )?;
    let junk_button = ui::app_bar_button(
        design_tokens::glyph::JUNK,
        "Junk",
        "Mark as junk (Ctrl+Shift+J)",
    )?;
    let outbox_retry_button =
        ui::app_bar_button(design_tokens::glyph::SYNC, "Retry", "Retry sending")?;
    let outbox_discard_button =
        ui::app_bar_button(design_tokens::glyph::TRASH, "Discard", "Discard message")?;
    let outbox_edit_button =
        ui::app_bar_button(design_tokens::glyph::COMPOSE, "Edit", "Edit message")?;
    ui::set_visible(&outbox_retry_button, false)?;
    ui::set_visible(&outbox_discard_button, false)?;
    ui::set_visible(&outbox_edit_button, false)?;
    // Primary commands: the common respond/organize actions plus the state
    // toggles. The HTML/plain toggle and outbox actions flow into overflow.
    {
        let primary = actions.PrimaryCommands()?;
        for button in [
            &reply_button,
            &reply_all_button,
            &forward_button,
            &archive_button,
            &trash_button,
            &junk_button,
            &flag_button,
            &read_button,
        ] {
            let element: mailin_winui_sys::ICommandBarElement = button.cast()?;
            primary.Append(&element)?;
        }
    }
    {
        let secondary = actions.SecondaryCommands()?;
        for button in [
            &html_button,
            &outbox_retry_button,
            &outbox_discard_button,
            &outbox_edit_button,
        ] {
            let element: mailin_winui_sys::ICommandBarElement = button.cast()?;
            secondary.Append(&element)?;
        }
    }
    ui::append(&header, &actions)?;

    // Subject is the reader's title (Title 24 semibold); the sender line is
    // BodyStrong 14, not a heading (4.9 / P2-1).
    let reader_subject = ui::heading("", Some(24.0), Some(600), Some(2))?;
    let reader_from = ui::heading("", Some(14.0), Some(600), None)?;
    let reader_to = ui::text("")?;
    let reader_cc = ui::text("")?;
    let reader_date = ui::text("")?;
    ui::append(&header, &reader_subject)?;
    ui::append(&header, &reader_from)?;
    ui::append(&header, &reader_to)?;
    ui::append(&header, &reader_cc)?;
    ui::append(&header, &reader_date)?;

    // Remote-content privacy prompt as a Warning InfoBar: severity icon,
    // message, action buttons and a real close button (the old "×" text was a
    // tiny target and not a Fluent glyph) — P1-W4 / 4.3.
    let remote_panel =
        mailin_winui_sys::InfoBar::new().context("could not create the remote-content InfoBar")?;
    remote_panel.SetSeverity(mailin_winui_sys::InfoBarSeverity::Warning)?;
    remote_panel.SetMessage("Remote content is blocked to protect your privacy.")?;
    remote_panel.SetIsClosable(true)?;
    remote_panel.SetIsOpen(false)?;
    let remote_once = ui::button(
        "Load once",
        Some("Load once"),
        Some("Load remote content for this message only"),
    )?;
    let remote_trust = ui::button(
        "Always allow sender",
        Some("Always allow sender"),
        Some("Always load remote content from this sender"),
    )?;
    let remote_actions = ui::stack_sm(Orientation::Horizontal)?;
    ui::append(&remote_actions, &remote_once)?;
    ui::append(&remote_actions, &remote_trust)?;
    let remote_content: windows_core::IInspectable = remote_actions.cast()?;
    remote_panel.SetContent(&remote_content)?;
    ui::append(&header, &remote_panel)?;

    // PGP: the body is replaced with a Decrypt/Verify action until the user
    // asks for the content to be unwrapped.
    let pgp_panel = ui::stack(Orientation::Vertical, 8.0)?;
    let pgp_status = ui::text("")?;
    let pgp_action = ui::button("Decrypt", Some("Decrypt"), Some("Decrypt this message"))?;
    let pgp_controls = ui::stack(Orientation::Horizontal, 8.0)?;
    ui::append(&pgp_controls, &pgp_action)?;
    ui::append(&pgp_panel, &pgp_status)?;
    ui::append(&pgp_panel, &pgp_controls)?;
    ui::set_visible(&pgp_panel, false)?;
    ui::append(&header, &pgp_panel)?;

    let attachments_panel = ui::stack(Orientation::Vertical, 4.0)?;
    ui::set_visible(&attachments_panel, false)?;
    ui::append(&header, &attachments_panel)?;
    ui::set_row(&header, 0)?;
    ui::append(&reader_content, &header)?;

    let body = Grid::new().context("could not create the reader body")?;
    // Row 0 holds the find bar, row 1 the "inline images could not be
    // loaded" notice, row 2 the body itself.
    ui::auto_row(&body)?;
    ui::auto_row(&body)?;
    ui::star_row(&body)?;

    // Find bar (F3): search the message that is open.
    let find_bar = ui::stack_sm(Orientation::Horizontal)?;
    ui::margin(&find_bar, 4.0, 4.0, 4.0, 4.0)?;
    let find_entry = ui::text_box("Find in message", Some("Find in message"))?;
    ui::min_width(&find_entry, 220.0)?;
    let find_prev = ui::button(
        "Previous",
        Some("Previous match"),
        Some("Find the previous match"),
    )?;
    let find_next = ui::button("Next", Some("Next match"), Some("Find the next match"))?;
    let find_status = ui::text("")?;
    ui::min_width(&find_status, 90.0)?;
    // Announce the match count ("N of M") as it changes (4.8).
    AutomationProperties::SetLiveSetting(
        &find_status,
        mailin_winui_sys::AutomationLiveSetting::Polite,
    )?;
    let find_close = ui::button("Close", Some("Close find bar"), Some("Close the find bar"))?;
    ui::append(&find_bar, &find_entry)?;
    ui::append(&find_bar, &find_prev)?;
    ui::append(&find_bar, &find_next)?;
    ui::append(&find_bar, &find_status)?;
    ui::append(&find_bar, &find_close)?;
    ui::set_visible(&find_bar, false)?;
    ui::set_row(&find_bar, 0)?;
    ui::append(&body, &find_bar)?;

    let body_notice = ui::text("")?;
    ui::margin(&body_notice, 8.0, 4.0, 8.0, 4.0)?;
    ui::set_visible(&body_notice, false)?;
    ui::set_row(&body_notice, 1)?;
    ui::append(&body, &body_notice)?;
    let body_text = ui::text("")?;
    body_text.SetIsTextSelectionEnabled(true)?;
    ui::margin(&body_text, 4.0, 8.0, 4.0, 8.0)?;
    let body_plain = ui::scroll(&body_text)?;
    let body_html = WebView2::new().context("could not create the WebView2 control")?;
    ui::set_visible(&body_plain, false)?;
    ui::set_visible(&body_html, false)?;
    ui::set_row(&body_plain, 2)?;
    ui::set_row(&body_html, 2)?;
    ui::append(&body, &body_plain)?;
    ui::append(&body, &body_html)?;
    ui::set_row(&body, 2)?;
    ui::append(&reader_content, &body)?;

    // ------------------------------------------------------------- window
    let window = Window::new().context("could not create the WinUI window")?;
    {
        // C5: restore the size saved on the previous close.
        let saved = state.config();
        if saved.ui.window_width >= 640
            && saved.ui.window_height >= 480
            && let Ok(app_window) = window
                .cast::<mailin_winui_sys::IWindow2>()
                .and_then(|window| window.AppWindow())
        {
            let _ = app_window.Resize(mailin_winui_sys::SizeInt32 {
                width: saved.ui.window_width,
                height: saved.ui.window_height,
            });
        }
    }
    window.SetTitle("Mailin")?;
    window.SetContent(&root)?;
    crate::platform::apply_window_icon(&window);

    // Custom title bar: the toolbar doubles as the draggable title region and
    // the caption buttons are themed to the app surface (1.2 / 1.3). Reserve
    // their width on the toolbar's right so the app menu never sits under them.
    {
        let toolbar_element: mailin_winui_sys::UIElement = toolbar.cast()?;
        if let Some(inset) = crate::platform::apply_custom_title_bar(&window, &toolbar_element) {
            let toolbar_element: mailin_winui_sys::FrameworkElement = toolbar.cast()?;
            let current = toolbar_element.Margin().unwrap_or_default();
            let _ = toolbar_element.SetMargin(mailin_winui_sys::Thickness {
                left: current.left,
                top: current.top,
                right: current.right + inset as f64,
                bottom: current.bottom,
            });
            // Register for re-theming (id 0: the main window lives for the
            // process).
            if let Ok(app_window) = window
                .cast::<mailin_winui_sys::IWindow2>()
                .and_then(|window| window.AppWindow())
                && let Ok(title_bar) = app_window.TitleBar()
            {
                crate::platform::track_title_bar(0, title_bar);
            }
        }
    }

    // Responsive layout handler.
    //
    // The size handler, the hamburger and MainWindow share the responsive
    // state, so they always agree on which pane is visible.
    let sidebar_for_layout = sidebar.clone();
    let list_pane_for_size = list_pane.clone();
    let reader_host_for_size = reader_host.clone();
    let sidebar_column_for_size = sidebar_column.clone();
    let list_column_for_size = list_column.clone();
    let reader_column_for_size = reader_column.clone();
    let back_button_for_size = back_button.clone();
    let hamburger_btn = hamburger.clone();
    let sidebar_open = Rc::new(Cell::new(true));
    let reader_open = Rc::new(Cell::new(false));
    let window_width = Rc::new(Cell::new(1280.0));
    let sidebar_open_for_size = sidebar_open.clone();
    let reader_open_for_size = reader_open.clone();
    let window_width_for_size = window_width.clone();

    // Shared between the resize handler and MainWindow so the toolbar and
    // the account-visibility rules always agree.
    let compact_toolbar = Rc::new(Cell::new(false));
    let has_accounts = Rc::new(Cell::new(false));

    let account_combo_for_size = account_combo.clone();
    let sync_status_for_size = sync_status.clone();
    let sync_ring_for_size = sync_ring.clone();
    let search_for_size = search.clone();
    let compact_for_size = Rc::clone(&compact_toolbar);
    let has_accounts_for_size = Rc::clone(&has_accounts);
    let root_for_scale = root.clone();
    let size_changed_token = window.SizeChanged(move |_sender, args| {
        // Window.SizeChanged delivers WindowSizeChangedEventArgs, whose
        // Size() is the window size in *physical* pixels. (ISizeChangedEventArgs
        // is the FrameworkElement event's args type — casting to it fails at
        // runtime and silently yielded width 0, i.e. permanent mobile layout.)
        let size = args
            .as_ref()
            .and_then(|args| args.Size().ok())
            .unwrap_or_default();
        // Breakpoints are in effective pixels: undo the display scale so
        // 200% scaling does not halve every threshold.
        let scale = root_for_scale
            .cast::<mailin_winui_sys::IUIElement>()
            .ok()
            .and_then(|element| element.RasterizationScale().ok())
            .filter(|scale| *scale > 0.0)
            .unwrap_or(1.0);
        let width = size.width as f64 / scale;

        // Do not resize the window back to a hard minimum: snapped layouts
        // place windows narrower than that on purpose. The responsive code
        // below adapts the toolbar and panes to whatever width Windows gives us.

        let is_mobile = width < BREAKPOINT_MOBILE;
        let is_tablet = (BREAKPOINT_MOBILE..BREAKPOINT_TABLET).contains(&width);
        let compact = width < BREAKPOINT_TABLET;
        compact_for_size.set(compact);

        // Compact toolbar: the account picker moves to the folder pane, the
        // status chip is hidden (a persistent 1px live region keeps announcing
        // the sync status), and the search box shrinks. This keeps the bar
        // usable at 640 px and 200% text scaling without clipping.
        let show_account_chrome = has_accounts_for_size.get();
        let _ = ui::set_visible(&account_combo_for_size, show_account_chrome && !compact);
        let _ = ui::set_visible(&sync_status_for_size, show_account_chrome && !compact);
        // The ring follows the status text: hidden in compact mode. Its active
        // state is preserved so it resumes spinning when the toolbar widens.
        let _ = ui::set_visible(&sync_ring_for_size, show_account_chrome && !compact);
        if let Ok(element) = search_for_size.cast::<FrameworkElement>() {
            let _ = element.SetWidth(if compact { 120.0 } else { 220.0 });
        }

        // Show/hide hamburger menu
        let _ = ui::set_visible(&hamburger_btn, is_mobile || is_tablet);

        window_width_for_size.set(width);
        if is_mobile && sidebar_open_for_size.get() {
            // Crossing into mobile closes the folder overlay by default; the
            // hamburger can reopen it without leaving single-pane mode.
            sidebar_open_for_size.set(false);
        }
        let _ = apply_pane_columns(
            is_mobile,
            compact,
            reader_open_for_size.get(),
            sidebar_open_for_size.get(),
            &sidebar_for_layout,
            &list_pane_for_size,
            &reader_host_for_size,
            &sidebar_column_for_size,
            &list_column_for_size,
            &reader_column_for_size,
            &back_button_for_size,
        );
    })?;

    // Hamburger click handler for the narrow-window folder overlay.
    let hamburger_btn_click = hamburger.clone();
    let sidebar_for_hamburger = sidebar.clone();
    let list_pane_for_hamburger = list_pane.clone();
    let reader_host_for_hamburger = reader_host.clone();
    let sidebar_column_for_hamburger = sidebar_column.clone();
    let list_column_for_hamburger = list_column.clone();
    let reader_column_for_hamburger = reader_column.clone();
    let back_button_for_hamburger = back_button.clone();
    let sidebar_open_for_hamburger = sidebar_open.clone();
    let reader_open_for_hamburger = reader_open.clone();
    let window_width_for_hamburger = window_width.clone();
    let _hamburger_token = ui::on_click(&hamburger_btn_click, move || {
        let open = !sidebar_open_for_hamburger.get();
        sidebar_open_for_hamburger.set(open);
        let width = window_width_for_hamburger.get();
        let _ = apply_pane_columns(
            width < BREAKPOINT_MOBILE,
            width < BREAKPOINT_TABLET,
            reader_open_for_hamburger.get(),
            open,
            &sidebar_for_hamburger,
            &list_pane_for_hamburger,
            &reader_host_for_hamburger,
            &sidebar_column_for_hamburger,
            &list_column_for_hamburger,
            &reader_column_for_hamburger,
            &back_button_for_hamburger,
        );
    })?;

    // Open links in the system browser/mail client instead of navigating
    // the reader WebView — but only for user-initiated navigations. A mail
    // can carry `<meta http-equiv="refresh">` or an auto-submitting form;
    // without the gesture check those would pop the system browser (a
    // phishing vector) without any click. GTK enforces the same rule via
    // WebKit's `is_user_gesture()`.
    let link_token = body_html.NavigationStarting(move |_, args| {
        let Some(args) = args.as_ref() else {
            return;
        };
        if let Ok(uri) = args.Uri() {
            let lower = uri.to_ascii_lowercase();
            if lower.starts_with("about:") {
                // Initial document from NavigateToString — leave alone.
            } else if lower.starts_with("http://")
                || lower.starts_with("https://")
                || lower.starts_with("mailto:")
            {
                let _ = args.SetCancel(true);
                if args.IsUserInitiated().unwrap_or(false) {
                    crate::platform::open_url(&uri);
                }
            } else {
                let _ = args.SetCancel(true);
            }
        }
    })?;

    let this = Rc::new(MainWindow {
        app: Arc::clone(state),
        state: Mutex::new(State {
            selection: Selection {
                limit: state.config().ui.page_size.clamp(1, MAX_PAGE),
                ..Selection::default()
            },
            ..State::default()
        }),
        programmatic: AtomicBool::new(false),
        html_mode: AtomicBool::new(state.config().ui.html_enabled),
        pgp_shown: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        undo_followup: std::rc::Rc::new(std::cell::RefCell::new(UndoFollowup {
            pairs: Vec::new(),
            batches: 0,
        })),
        undo_timer: std::rc::Rc::new(std::cell::RefCell::new(None)),
        compact_toolbar,
        has_accounts,
        window_width,
        sidebar_open,
        reader_open,
        events: ui::Revokers::default(),
        folder_events: ui::Revokers::default(),
        message_events: ui::Revokers::default(),
        attachment_events: ui::Revokers::default(),
        toast_events: ui::Revokers::default(),
        dialogs: std::cell::RefCell::new(Vec::new()),
        dialog_events: ui::Revokers::default(),
        error_details: std::cell::RefCell::new(String::new()),
        account_errors: std::cell::RefCell::new(std::collections::HashMap::new()),
        sync_started: std::cell::RefCell::new(std::collections::HashMap::new()),
        sync_clock_timer: std::cell::RefCell::new(None),
        empty_action: std::cell::Cell::new(EmptyAction::None),
        checkboxes: std::cell::RefCell::new(Vec::new()),
        rows_by_id: std::cell::RefCell::new(HashMap::new()),
        actions_by_id: std::cell::RefCell::new(HashMap::new()),
        rendered_rows: std::cell::RefCell::new(HashMap::new()),
        find_open: std::cell::Cell::new(false),
        reader_ready: std::cell::Cell::new(false),
        reader_failed: std::cell::Cell::new(false),
        pending_reader_document: std::cell::RefCell::new(None),
        reader_zoom: std::cell::Cell::new(1.0),
        reader_generation: std::cell::Cell::new(0),
        messages_inflight: std::cell::Cell::new(false),
        messages_pending: std::cell::Cell::new(false),
        messages_generation: std::cell::Cell::new(0),
        selection_mode: std::cell::Cell::new(false),
        syncing_accounts: std::cell::RefCell::new(std::collections::HashSet::new()),
        widgets: Widgets {
            window: window.clone(),
            theme_root: root.clone().cast()?,
            title,
            banner,
            banner_details,
            banner_retry,
            account_combo,
            sidebar_account_combo,
            add_account,
            edit_account,
            compose,
            sync,
            search,
            search_button,
            search_scope,
            search_history,
            welcome,
            welcome_add,
            mail,
            sidebar_pane: sidebar.clone(),
            list_pane: list_pane.clone(),
            reader_host: reader_host.clone(),
            sidebar_column: sidebar_column.clone(),
            list_column: list_column.clone(),
            reader_column: reader_column.clone(),
            back_button: back_button.clone(),
            folder_list,
            folder_status_panel,
            folder_empty,
            folder_status_detail,
            folder_status_action,
            list_title,
            list_updating,
            bulk_bar,
            bulk_count,
            bulk_actions,
            select_button,
            message_scroll,
            message_list,
            message_empty_panel,
            message_empty,
            message_empty_action,
            load_more,
            reader_empty,
            reader_content,
            reader_subject,
            reader_from,
            reader_to,
            reader_cc,
            reader_date,
            remote_panel,
            remote_once,
            remote_trust,
            pgp_panel,
            pgp_status,
            pgp_action,
            attachments_panel,
            body_plain,
            body_text,
            body_html,
            find_bar,
            find_entry,
            find_prev,
            find_next,
            find_status,
            find_close,
            body_notice,
            html_button,
            reply_button,
            reply_all_button,
            forward_button,
            flag_button,
            read_button,
            archive_button,
            trash_button,
            junk_button,
            outbox_retry_button,
            outbox_discard_button,
            outbox_edit_button,
            sync_status,
            sync_status_live,
            sync_ring,
            undo_banner,
            undo_button,
            shortcuts_window: std::cell::RefCell::new(None),
        },
    });

    this.events.keep(link_token);

    // Multi-select mode hides the row checkboxes again when leaving it.
    this.events.keep(ui::on_click(&this.widgets.select_button, {
        let this = Rc::downgrade(&this);
        move || {
            if let Some(this) = this.upgrade() {
                this.toggle_selection_mode();
            }
        }
    })?);

    // Back from the single-pane reader returns to the message list.
    this.events.keep(ui::on_click(&this.widgets.back_button, {
        let this = Rc::downgrade(&this);
        move || {
            if let Some(this) = this.upgrade() {
                this.close_reader();
            }
        }
    })?);

    // App menu (Settings / Shortcuts / About). A MenuFlyout on the toolbar
    // button gives these surfaces a discovery path for mouse users; the
    // keyboard accelerators remain as a second path.
    {
        let flyout = MenuFlyout::new().context("could not create the app menu")?;
        let add_item = |label: &str,
                        glyph: &str,
                        accel: &str,
                        access_key: &str,
                        handler: Box<dyn Fn() + 'static>|
         -> Result<()> {
            let item = MenuFlyoutItem::new()?;
            item.SetText(label)?;
            // Icon + accelerator text make the menu scannable and teach the
            // keyboard path (9.2); both APIs are already projected.
            let icon: mailin_winui_sys::IconElement = ui::font_icon(glyph)?.cast()?;
            item.SetIcon(&icon)?;
            item.SetKeyboardAcceleratorTextOverride(accel)?;
            // Alt+letter access key when the menu is open (9.4).
            if !access_key.is_empty() {
                mailin_winui_sys::AutomationProperties::SetAccessKey(&item, access_key)?;
            }
            let revoker = item.Click(move |_, _| handler())?;
            this.events.keep(revoker);
            let base: mailin_winui_sys::MenuFlyoutItemBase = item.cast()?;
            flyout.Items()?.Append(&base)?;
            Ok(())
        };
        add_item(
            "Settings",
            design_tokens::glyph::SETTINGS,
            "Ctrl+,",
            "S",
            Box::new({
                let this = Rc::downgrade(&this);
                move || {
                    if let Some(this) = this.upgrade() {
                        this.show_preferences();
                    }
                }
            }),
        )?;
        add_item(
            "Keyboard shortcuts",
            design_tokens::glyph::KEYBOARD,
            "F1",
            "K",
            Box::new({
                let this = Rc::downgrade(&this);
                move || {
                    if let Some(this) = this.upgrade() {
                        this.show_shortcuts_help();
                    }
                }
            }),
        )?;
        add_item(
            "About Mailin",
            design_tokens::glyph::INFO,
            "",
            "A",
            Box::new({
                let this = Rc::downgrade(&this);
                move || {
                    if let Some(this) = this.upgrade() {
                        this.show_about();
                    }
                }
            }),
        )?;
        let flyout_base: mailin_winui_sys::FlyoutBase = flyout.cast()?;
        more_button
            .cast::<mailin_winui_sys::IButton>()?
            .SetFlyout(&flyout_base)?;
    }

    // Keep the SizeChanged subscription alive: dropping the revoker unhooks
    // the responsive/minimum-size handler immediately.
    this.events.keep(size_changed_token);

    // Undo banner button: restore whatever the last undoable action moved.
    this.events.keep(ui::on_click(&this.widgets.undo_button, {
        let this = Rc::downgrade(&this);
        move || {
            if let Some(this) = this.upgrade() {
                this.undo_last_move();
            }
        }
    })?);
    // D5: pause the undo countdown while the Undo button has keyboard focus,
    // so a keyboard user is not racing the 5-second window. Leaving the button
    // restarts a fresh window.
    this.events
        .keep(this.widgets.undo_button.cast::<IUIElement>()?.GotFocus({
            let this = Rc::downgrade(&this);
            move |_, _| {
                if let Some(this) = this.upgrade()
                    && let Some(timer) = this.undo_timer.borrow().as_ref()
                {
                    let _ = timer.Stop();
                }
            }
        })?);
    this.events
        .keep(this.widgets.undo_button.cast::<IUIElement>()?.LostFocus({
            let this = Rc::downgrade(&this);
            move |_, _| {
                if let Some(this) = this.upgrade()
                    && let Some(timer) = this.undo_timer.borrow().as_ref()
                {
                    let _ = timer.Start();
                }
            }
        })?);

    // Refresh the sync chip on a slow cadence while a sync is in flight, so
    // elapsed time and the "taking longer than usual" hint actually appear
    // even when the engine emits no further events.
    if let Ok(queue) = DispatcherQueue::GetForCurrentThread()
        && let Ok(timer) = queue.CreateTimer()
    {
        let interval = windows_time::TimeSpan {
            duration: 10 * 10_000_000,
        };
        if timer.SetInterval(interval).is_ok() {
            let _ = timer.SetIsRepeating(true);
            let weak = Rc::downgrade(&this);
            if let Ok(revoker) = timer.Tick(move |_, _| {
                if let Some(this) = weak.upgrade() {
                    this.update_sync_status_chip();
                }
            }) {
                this.events.keep(revoker);
            }
            let _ = timer.Start();
            *this.sync_clock_timer.borrow_mut() = Some(timer);
        }
    }

    // Keyboard accelerators, attached to the content root so they fire
    // wherever the focus is inside the window.
    this.events.keep(add_accelerator(
        &root,
        VirtualKey::F,
        Some(VirtualKeyModifiers::Control),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    // Focus-first, like Windows: Enter in the search box runs
                    // the search, the button triggers it too.
                    if let Ok(search) = this.widgets.search.cast::<IUIElement>() {
                        let _ = search.Focus(mailin_winui_sys::FocusState::Programmatic);
                    }
                }
            }
        },
    )?);
    this.events
        .keep(add_accelerator(&root, VirtualKey::F5, None, {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.sync_now();
                }
            }
        })?);
    // M3b-3: register Ctrl+N (new message) and Ctrl+R (reply) so they
    // match the advertised tooltips and the help table.
    this.events.keep(add_accelerator(
        &root,
        VirtualKey::N,
        Some(VirtualKeyModifiers::Control),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.open_compose_new();
                }
            }
        },
    )?);
    this.events.keep(add_accelerator(
        &root,
        VirtualKey::R,
        Some(VirtualKeyModifiers::Control),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.open_reply();
                }
            }
        },
    )?);
    this.events.keep(add_accelerator(
        &root,
        VirtualKey::A,
        Some(VirtualKeyModifiers::Control | VirtualKeyModifiers::Shift),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.add_account();
                }
            }
        },
    )?);
    // M3b-3: register Ctrl+Shift+R (reply-all) and Ctrl+Shift+F (forward).
    this.events.keep(add_accelerator(
        &root,
        VirtualKey::R,
        Some(VirtualKeyModifiers::Control | VirtualKeyModifiers::Shift),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.compose_reply(true);
                }
            }
        },
    )?);
    this.events.keep(add_accelerator(
        &root,
        VirtualKey::F,
        Some(VirtualKeyModifiers::Control | VirtualKeyModifiers::Shift),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.compose_forward();
                }
            }
        },
    )?);
    this.events
        .keep(add_accelerator(&root, VirtualKey::F1, None, {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.show_shortcuts_help();
                }
            }
        })?);
    // Ctrl+/ also opens the shortcuts help (OEM question key = 191), matching
    // the GTK alternate chord.
    this.events.keep(add_accelerator(
        &root,
        VirtualKey(191),
        Some(VirtualKeyModifiers::Control),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.show_shortcuts_help();
                }
            }
        },
    )?);
    // Bulk-selection shortcuts live on the message list itself rather than
    // the window: scoping them to the pane keeps Ctrl+A working as
    // "select all text" inside the search box and keeps Escape available to
    // dialogs and other panes.
    this.events.keep(add_accelerator(
        &this.widgets.message_scroll,
        VirtualKey::A,
        Some(VirtualKeyModifiers::Control),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.select_all();
                }
            }
        },
    )?);
    this.events.keep(add_accelerator(
        &this.widgets.message_scroll,
        VirtualKey::Escape,
        None,
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.clear_bulk_selection();
                }
            }
        },
    )?);
    // Message actions, scoped to the list pane like Ctrl+A/Escape so they
    // never fire while the search box or the reader has focus.
    this.events.keep(add_accelerator(
        &this.widgets.message_scroll,
        VirtualKey::E,
        Some(VirtualKeyModifiers::Control | VirtualKeyModifiers::Shift),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.archive_ids(&this.action_ids());
                }
            }
        },
    )?);
    this.events.keep(add_accelerator(
        &this.widgets.message_scroll,
        VirtualKey::J,
        Some(VirtualKeyModifiers::Control | VirtualKeyModifiers::Shift),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.junk_ids(&this.action_ids(), true);
                }
            }
        },
    )?);
    this.events.keep(add_accelerator(
        &this.widgets.message_scroll,
        VirtualKey::K,
        Some(VirtualKeyModifiers::Control | VirtualKeyModifiers::Shift),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.junk_ids(&this.action_ids(), false);
                }
            }
        },
    )?);
    this.events.keep(add_accelerator(
        &this.widgets.message_scroll,
        VirtualKey::Delete,
        None,
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.delete_ids(&this.action_ids());
                }
            }
        },
    )?);
    this.events.keep(add_accelerator(
        &this.widgets.message_scroll,
        VirtualKey::Delete,
        Some(VirtualKeyModifiers::Control),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.permanently_delete_ids(&this.action_ids());
                }
            }
        },
    )?);
    this.events.keep(add_accelerator(
        &this.widgets.message_scroll,
        VirtualKey::M,
        Some(VirtualKeyModifiers::Control),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    let ids = this.action_ids();
                    this.move_ids(ids);
                }
            }
        },
    )?);
    // Find bar of the reader (F3).
    this.events
        .keep(ui::on_text_changed(&this.widgets.find_entry, {
            let this = Rc::clone(&this);
            move || {
                let query = ui::text_value(&this.widgets.find_entry);
                this.find_in_message(&query);
            }
        })?);
    this.events.keep(ui::on_click(&this.widgets.find_next, {
        let this = Rc::clone(&this);
        move || this.find_step(1)
    })?);
    this.events.keep(ui::on_click(&this.widgets.find_prev, {
        let this = Rc::clone(&this);
        move || this.find_step(-1)
    })?);
    this.events.keep(ui::on_click(&this.widgets.find_close, {
        let this = Rc::clone(&this);
        move || this.hide_find_bar()
    })?);
    // Enter finds the next match, Escape closes the bar. Shift+Enter walks
    // backwards via a scoped accelerator (SetModifiers distinguishes it).
    this.events
        .keep(this.widgets.find_entry.cast::<IUIElement>()?.KeyDown({
            let this = Rc::downgrade(&this);
            move |_, args| {
                let Some(args) = args.as_ref() else {
                    return;
                };
                let Ok(key) = args.Key() else {
                    return;
                };
                if key != mailin_winui_sys::VirtualKey::Enter
                    && key != mailin_winui_sys::VirtualKey::Escape
                {
                    return;
                }
                let Some(this) = this.upgrade() else {
                    return;
                };
                if key == mailin_winui_sys::VirtualKey::Escape {
                    this.hide_find_bar();
                } else {
                    this.find_step(1);
                }
                let _ = args.SetHandled(true);
            }
        })?);
    // Shift+Enter finds the previous match, scoped to the find entry so it
    // does not interfere with Enter-to-send elsewhere.
    this.events.keep(add_accelerator(
        &this.widgets.find_entry,
        VirtualKey::Enter,
        Some(VirtualKeyModifiers::Shift),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.find_step(-1);
                }
            }
        },
    )?);
    // The reader reports the match count back over the WebView bridge.
    {
        let find_status = this.widgets.find_status.clone();
        let find_entry = this.widgets.find_entry.clone();
        let message_token = this
            .widgets
            .body_html
            .WebMessageReceived(move |_sender, args| {
                let Some(message) = args
                    .as_ref()
                    .and_then(|args| args.TryGetWebMessageAsString().ok())
                else {
                    return;
                };
                let Ok(payload) = serde_json::from_str::<serde_json::Value>(&message) else {
                    return;
                };
                if payload.get("type").and_then(|value| value.as_str()) != Some("mailin-find") {
                    return;
                }
                let count = payload
                    .get("count")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0) as usize;
                let index = payload
                    .get("index")
                    .and_then(|value| value.as_i64())
                    .unwrap_or(-1);
                let text = if count == 0 {
                    if ui::text_value(&find_entry).trim().is_empty() {
                        String::new()
                    } else {
                        "No results".to_owned()
                    }
                } else {
                    format!("{} of {count}", index.max(0) + 1)
                };
                let _ = find_status.SetText(&text);
            })?;
        this.events.keep(message_token);
    }
    this.events
        .keep(add_accelerator(&root, VirtualKey::F3, None, {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.toggle_find_bar();
                }
            }
        })?);
    // Reader text zoom: Ctrl+Plus / Ctrl+Minus step, Ctrl+0 resets (4.5).
    // VirtualKey is a newtype over i32: 187 = OEM plus, 189 = OEM minus.
    this.events.keep(add_accelerator(
        &root,
        VirtualKey(187),
        Some(VirtualKeyModifiers::Control),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.step_reader_zoom(0.1);
                }
            }
        },
    )?);
    this.events.keep(add_accelerator(
        &root,
        VirtualKey(189),
        Some(VirtualKeyModifiers::Control),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.step_reader_zoom(-0.1);
                }
            }
        },
    )?);
    this.events.keep(add_accelerator(
        &root,
        VirtualKey::Number0,
        Some(VirtualKeyModifiers::Control),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.reset_reader_zoom();
                }
            }
        },
    )?);
    // Ctrl+Shift+N creates a new folder. (Ctrl+, opens Preferences above;
    // VirtualKey is a newtype over i32, so OEM punctuation keys are usable.)
    this.events.keep(add_accelerator(
        &root,
        VirtualKey::N,
        Some(VirtualKeyModifiers::Control | VirtualKeyModifiers::Shift),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.new_folder_action();
                }
            }
        },
    )?);
    this.events.keep(add_accelerator(
        &root,
        VirtualKey::P,
        Some(VirtualKeyModifiers::Control | VirtualKeyModifiers::Shift),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.show_preferences();
                }
            }
        },
    )?);
    // Ctrl+, opens Preferences, the Windows-native chord. VirtualKey is a
    // newtype over i32, so the OEM comma key (188) is expressible even though
    // the projection names no OemComma constant.
    this.events.keep(add_accelerator(
        &root,
        VirtualKey(188),
        Some(VirtualKeyModifiers::Control),
        {
            let this = Rc::downgrade(&this);
            move || {
                if let Some(this) = this.upgrade() {
                    this.show_preferences();
                }
            }
        },
    )?);

    connect(&this)?;
    // Start with the welcome-only toolbar; refresh_accounts reveals the rest
    // as soon as the stored account list is available.
    this.update_account_controls();
    this.refresh_accounts();

    // A broken preferences file was reset to defaults at startup; say so.
    if let Some(warning) = state.config_warning.clone() {
        this.show_error(&warning);
    }
    // F1c: a panic in the previous run leaves a one-shot notice.
    if let Some(notice) = crate::app::take_startup_notice() {
        this.show_banner(&format!("Mailin recovered from a crash last run. {notice}"));
    }

    // A mailto: draft captured at startup opens the composer once the main
    // window exists. (Protocol activation between launches is not wired yet:
    // that needs AppInstance rather than command-line arguments.)
    if let Some(draft) = take_mailto_draft() {
        match state
            .mailin
            .list_accounts()
            .ok()
            .and_then(|accounts| accounts.into_iter().next().map(|account| account.id))
        {
            Some(account_id) => {
                let _ = crate::compose::present(Arc::clone(state), account_id, draft, move || {});
            }
            None => tracing::warn!("mailto: draft dropped: no account is configured yet"),
        }
    }

    let window_key = ui::keep_alive(&window);
    // Theme the root and keep the token palette following the OS theme when
    // the user picks System (P1-W1). The main window lives for the process.
    design_tokens::theme_root(
        &root,
        design_tokens::ThemeMode::from_config(state.config().ui.theme),
        window_key,
        &this.events,
    );
    window.Activate().context("could not show the window")?;
    tracing::info!("WinUI window activated");

    // Initialize the reader WebView2 now that the window is live. Documents
    // requested before this point are parked on MainWindow and navigated by
    // the readiness callback; a failure is surfaced, never swallowed.
    {
        let this_for_ready = Rc::downgrade(&this);
        let this_for_failure = Rc::downgrade(&this);
        crate::webview::start(
            &this.widgets.body_html,
            move || {
                let Some(this) = this_for_ready.upgrade() else {
                    return;
                };
                this.reader_ready.set(true);
                let parked = this.pending_reader_document.borrow_mut().take();
                if let Some(document) = parked {
                    this.navigate_reader(document);
                }
            },
            move |message| {
                let Some(this) = this_for_failure.upgrade() else {
                    return;
                };
                this.reader_failed.set(true);
                this.show_error(&format!(
                    "The message reader could not start: {message}. \
                     Check that the WebView2 runtime is installed."
                ));
            },
        )
        .context("could not initialize the reader web view")?;
    }
    // Re-apply the text zoom after every navigation: NavigateToString replaces
    // the document, so the injected zoom style must be re-added (4.5).
    {
        let this_for_zoom = Rc::downgrade(&this);
        let zoom_revoker = this.widgets.body_html.NavigationCompleted(move |_, _| {
            if let Some(this) = this_for_zoom.upgrade() {
                this.apply_reader_zoom();
            }
        })?;
        this.events.keep(zoom_revoker);
    }
    Ok(window)
}

#[cfg(test)]
mod tests {
    use super::sidebar_visible;

    #[test]
    fn sidebar_is_always_present_at_desktop_widths() {
        // Desktop (>= tablet breakpoint): the pane is not an overlay and the
        // hamburger is hidden, so it must be visible regardless of the
        // overlay toggle state.
        assert!(sidebar_visible(false, false));
        assert!(sidebar_visible(false, true));
        // Compact: the hamburger-controlled overlay decides.
        assert!(!sidebar_visible(true, false));
        assert!(sidebar_visible(true, true));
    }
}
