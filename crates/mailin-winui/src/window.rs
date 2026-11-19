//! The three-pane mail window: folders, message list and reader.
//!
//! Like the GTK client, the window owns no mail state of its own: everything is
//! read from the core store. A `DispatcherQueueTimer` drains the core event
//! channel on the UI thread and refreshes the panes that changed. Widgets are
//! composed from Rust; there is no XAML compiler in a plain Cargo build.

use std::cell::Cell;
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

const SEARCH_LIMIT: u32 = 200;
const MAX_PAGE: u32 = 1_000;
const EVENT_POLL_MILLIS: i64 = 200;

/// Responsive breakpoints (in effective pixels). The window follows the user's
/// size and snap layout; the layout adapts below these thresholds.
const BREAKPOINT_MOBILE: f64 = 720.0;
const BREAKPOINT_TABLET: f64 = 1024.0;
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
    banner_row: Grid,
    banner: TextBlock,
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
    remote_panel: StackPanel,
    remote_once: Button,
    remote_trust: Button,
    remote_dismiss: Button,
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
    /// M3b-1 prep: checkbox lookup by message ID for future incremental reconcile.
    /// Kept in sync with `checkboxes`/`State::messages` on full rebuilds.
    /// Runtime incremental apply/scroll/focus preservation: Windows CI.
    checkboxes_by_id: std::cell::RefCell<HashMap<MessageId, CheckBox>>,
    /// Row content buttons for the currently rendered list, keyed by id.
    /// Used to repaint the keyboard focus cursor and reveal the row's
    /// quick-actions on focus.
    rows_by_id: std::cell::RefCell<HashMap<MessageId, Button>>,
    /// Quick-action bars of the currently rendered rows, keyed by id.
    actions_by_id: std::cell::RefCell<HashMap<MessageId, StackPanel>>,
    /// Whether the find bar of the reader is open.
    find_open: std::cell::Cell<bool>,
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
        let _ = self.widgets.banner.SetText(text);
        let _ = ui::set_visible(&self.widgets.banner_row, !text.is_empty());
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
        self.show_banner(&format!("Problem: {friendly}"));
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
                duration: 5 * 10_000_000,
            })
            .is_err()
        {
            return;
        }
        let _ = timer.SetIsRepeating(false);
        let banner = self.widgets.undo_banner.clone();
        let slot = self.undo_timer.clone();
        let followup = Rc::clone(&self.undo_followup);
        let _ = timer.Tick(move |_, _| {
            let _ = ui::set_visible(&banner, false);
            *slot.borrow_mut() = None;
            // Close the merge window: the pending pairs go with the banner.
            let mut followup = followup.borrow_mut();
            followup.pairs.clear();
            followup.batches = 0;
        });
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

    /// True when the selected folder is Trash (deletes there are permanent).
    fn current_folder_is_trash(&self) -> bool {
        // Copy the folder id out of the state first: the store read must not
        // run while the state is locked.
        let folder_id = self.state().selection.folder;
        folder_id
            .and_then(|id| self.app.mailin.folder(id).ok().flatten())
            .is_some_and(|folder| folder.role == FolderRole::Trash)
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
        let _activated_token = toast.Activated(move |_sender, args| {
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

        if let Err(error) = notifier.Show(&toast) {
            tracing::warn!(%error, "failed to show the toast notification");
        }
    }

    // ------------------------------------------------------------- accounts

    /// Whether the account picker also offers a Unified Inbox entry. With a
    /// single account the entry would be a redundant mode (C7).
    fn unified_inbox_visible(&self) -> bool {
        self.state().accounts.len() >= 2
    }

    /// Combo-box index of an account, accounting for the optional unified row.
    fn account_combo_index(&self, account_index: usize) -> usize {
        account_index + usize::from(self.unified_inbox_visible())
    }

    fn enter_unified_inbox(self: &Rc<Self>) {
        if !self.unified_inbox_visible() {
            return;
        }
        let previous = {
            let mut state = self.state();
            let previous = state.selection.account.zip(state.selection.folder);
            state.selection.unified = true;
            state.selection.folder = None;
            state.selection.message = None;
            state.selection.search = false;
            state.selection.query.clear();
            state.selection.search_all = false;
            if state.selection.limit == 0 {
                state.selection.limit = self.page_size();
            }
            previous
        };
        self.programmatic.store(true, Ordering::Relaxed);
        ui::select_index(&self.widgets.account_combo, 0);
        self.programmatic.store(false, Ordering::Relaxed);
        if let Some((account, folder)) = previous {
            // Remember where the user left off in the account they exited.
            self.persist_ui(|config| {
                config.ui.last_folders.insert(account, folder);
            });
        }
        self.update_title();
        self.update_account_menu_enabled();
        self.update_sync_status_chip();
        self.show_reader_empty();
        self.refresh_folders();
    }

    fn refresh_accounts(self: &Rc<Self>) {
        let accounts = match self.app.mailin.list_accounts() {
            Ok(accounts) => accounts,
            Err(error) => {
                self.show_error(&error.to_string());
                return;
            }
        };
        let (current, was_unified) = {
            let state = self.state();
            (state.selection.account, state.selection.unified)
        };
        let keep = current.filter(|id| accounts.iter().any(|account| account.id == *id));
        let show_unified = accounts.len() >= 2;
        let still_unified = was_unified && show_unified;

        self.programmatic.store(true, Ordering::Relaxed);
        self.fill_account_combo(
            &self.widgets.account_combo,
            &accounts,
            show_unified,
            still_unified,
            keep,
        );
        self.fill_account_combo(
            &self.widgets.sidebar_account_combo,
            &accounts,
            show_unified,
            still_unified,
            keep,
        );
        self.programmatic.store(false, Ordering::Relaxed);

        self.state().accounts = accounts;
        self.update_sync_status_chip();
        self.update_account_controls();
        let empty = self.state().accounts.is_empty();
        if empty {
            {
                let mut state = self.state();
                state.selection = Selection::default();
                state.folders.clear();
                state.messages.clear();
            }
            let _ = self.widgets.title.SetText("Mailin");
            let _ = ui::set_visible(&self.widgets.welcome, true);
            let _ = ui::set_visible(&self.widgets.mail, false);
            let _ = self.widgets.list_title.SetText("No messages");
            self.clear_messages();
            return;
        }

        let _ = ui::set_visible(&self.widgets.welcome, false);
        let _ = ui::set_visible(&self.widgets.mail, true);
        if still_unified {
            self.update_title();
            self.update_account_menu_enabled();
            self.refresh_folders();
            return;
        }
        match keep {
            Some(_) => {
                self.update_title();
                self.refresh_folders();
            }
            None => {
                let Some(first) = self.state().accounts.first().map(|account| account.id) else {
                    return;
                };
                self.select_account(first);
            }
        }
    }

    fn select_account(self: &Rc<Self>, id: AccountId) {
        // C4: each account remembers its own last folder. A stale id is
        // resolved by `refresh_folders` (it falls back to Inbox).
        let last_folder = self.app.config().ui.last_folders.get(&id).copied();
        let previous = {
            let mut state = self.state();
            let previous = (state.selection.account != Some(id))
                .then(|| (state.selection.account, state.selection.folder));
            if state.selection.account != Some(id) {
                state.selection.folder = last_folder;
                state.selection.message = None;
                state.selection.search = false;
                state.selection.query.clear();
                state.selection.search_all = false;
            }
            state.selection.account = Some(id);
            state.selection.unified = false;
            if state.selection.limit == 0 {
                state.selection.limit = self.page_size();
            }
            previous
        };
        if let Some((Some(account), Some(folder))) = previous {
            self.persist_ui(|config| {
                config.ui.last_folders.insert(account, folder);
            });
        }
        self.refresh_search_history(id);
        self.programmatic.store(true, Ordering::Relaxed);
        // Look the index up in a scoped block: the guard must not be held
        // while the combo box is updated, which can re-enter Rust code that
        // locks the state again.
        let index = {
            let state = self.state();
            state.accounts.iter().position(|account| account.id == id)
        };
        if let Some(index) = index {
            ui::select_index(&self.widgets.account_combo, self.account_combo_index(index));
        }
        self.programmatic.store(false, Ordering::Relaxed);
        self.update_title();
        self.update_account_menu_enabled();
        self.update_sync_status_chip();
        self.show_reader_empty();
        self.refresh_folders();
    }

    fn update_title(&self) {
        let state = self.state();
        if state.selection.unified {
            let _ = self.widgets.title.SetText("Mailin — All Accounts");
            return;
        }
        let account = state.selection.account;
        let subtitle = account
            .and_then(|id| {
                state
                    .accounts
                    .iter()
                    .find(|account| account.id == id)
                    .map(|account| account.email.clone())
            })
            .unwrap_or_else(|| "No account".to_owned());
        let _ = self.widgets.title.SetText(&format!("Mailin — {subtitle}"));
    }

    /// One status chip for the whole window, with an accessible summary that
    /// names the affected accounts, the last successful sync and any error.
    fn update_sync_status_chip(&self) {
        use mailin_core::model::SyncStatus;

        let (accounts, selected, unified) = {
            let state = self.state();
            (
                state.accounts.clone(),
                state.selection.account,
                state.selection.unified,
            )
        };
        let errors = self.account_errors.borrow();
        let started = self.sync_started.borrow();
        let now = format::now_unix();
        let mut problems = Vec::new();
        let mut syncing = Vec::new();
        let mut details = Vec::new();
        let mut longest_sync = 0i64;
        for account in &accounts {
            let status = self.app.engine.sync_status(&account.id);
            let elapsed = started
                .get(&account.id)
                .map(|start| now.saturating_sub(*start))
                .unwrap_or_default();
            longest_sync = longest_sync.max(elapsed);
            let last = self
                .app
                .engine
                .last_sync_at(&account.id)
                .map(|at| format!(", last synced {}", format::list_time(now, at)))
                .unwrap_or_default();
            let error = errors.get(&account.id);
            match status {
                SyncStatus::Error => problems.push(format!("{}: error", account.email)),
                SyncStatus::Offline => problems.push(format!("{}: offline", account.email)),
                SyncStatus::Syncing => syncing.push(account.email.clone()),
                _ => {}
            }
            let state_text = match status {
                SyncStatus::Idle => "idle",
                SyncStatus::Syncing => "syncing",
                SyncStatus::Connected => "connected",
                SyncStatus::Offline => "offline",
                SyncStatus::Error => "error",
            };
            let error_text = error.map(|text| format!(" — {text}")).unwrap_or_default();
            let elapsed_text = if status == SyncStatus::Syncing {
                let slow = elapsed >= 30;
                format!(
                    ", syncing for {elapsed} s{}",
                    if slow {
                        " (taking longer than usual)"
                    } else {
                        ""
                    }
                )
            } else {
                String::new()
            };
            details.push(format!(
                "{} — {state_text}{last}{elapsed_text}{error_text}",
                account.email
            ));
        }
        drop(started);
        drop(errors);

        let has_error = problems.iter().any(|text| text.ends_with("error"));
        let (text, detail_summary) = if !problems.is_empty() {
            let short = if has_error { "Error" } else { "Offline" };
            (
                short.to_owned(),
                format!(
                    "Sync problem: {}. {}",
                    problems.join(", "),
                    details.join("; ")
                ),
            )
        } else if !syncing.is_empty() {
            let short = if accounts.len() > 1 {
                format!("Syncing {}/{}", syncing.len(), accounts.len())
            } else {
                "Syncing…".to_owned()
            };
            (
                short,
                format!("Syncing {}. {}", syncing.join(", "), details.join("; ")),
            )
        } else {
            let status = selected
                .map(|id| self.app.engine.sync_status(&id))
                .unwrap_or(SyncStatus::Idle);
            let short = match status {
                SyncStatus::Idle => "Idle",
                SyncStatus::Syncing => "Syncing…",
                SyncStatus::Connected => "Connected",
                SyncStatus::Offline => "Offline",
                SyncStatus::Error => "Error",
            };
            let scope = if unified {
                "All accounts"
            } else {
                "Sync status"
            };
            (
                short.to_owned(),
                format!("{scope}: {short}. {}", details.join("; ")),
            )
        };

        let brush = if has_error {
            design_tokens::tokens().error_brush().ok()
        } else if !problems.is_empty() {
            design_tokens::tokens().warning_brush().ok()
        } else if !syncing.is_empty() {
            design_tokens::tokens().accent_brush().ok()
        } else {
            design_tokens::tokens().text_muted_brush().ok()
        };
        let _ = self.widgets.sync_status.SetText(&text);
        if let Some(brush) = brush {
            let _ = self.widgets.sync_status.SetForeground(&brush);
        }
        let _ = AutomationProperties::SetHelpText(&self.widgets.sync_status, &detail_summary);

        // Keep the cached list visible during a refresh; show a small,
        // time-stamped cue instead of replacing the content with a spinner.
        let updating = !syncing.is_empty();
        let cue = if longest_sync >= 10 {
            format!("Updating… {} s", longest_sync)
        } else {
            "Updating…".to_owned()
        };
        let _ = self.widgets.list_updating.SetText(&cue);
        let _ = ui::set_visible(&self.widgets.list_updating, updating);
    }

    /// Keep the mail-only toolbar controls out of the welcome screen. There
    /// is nothing to search, compose, refresh, switch or report on yet.
    fn update_account_controls(&self) {
        let has_accounts = !self.state().accounts.is_empty();
        self.has_accounts.set(has_accounts);
        let show_header_switcher = has_accounts && !self.compact_toolbar.get();
        let _ = ui::set_visible(&self.widgets.account_combo, show_header_switcher);
        let _ = ui::set_visible(&self.widgets.sidebar_account_combo, has_accounts);
        let _ = ui::set_visible(&self.widgets.edit_account, has_accounts);
        let _ = ui::set_visible(&self.widgets.compose, has_accounts);
        let _ = ui::set_visible(&self.widgets.sync, has_accounts);
        let _ = ui::set_visible(&self.widgets.sync_status, show_header_switcher);
        let _ = ui::set_visible(&self.widgets.search, has_accounts);
        let _ = ui::set_visible(&self.widgets.search_button, has_accounts);
        // The search box shrinks in compact mode so the toolbar fits at
        // 640 px and at 200% text scaling.
        if let Ok(element) = self.widgets.search.cast::<FrameworkElement>() {
            let _ = element.SetWidth(if self.compact_toolbar.get() {
                120.0
            } else {
                220.0
            });
        }
    }

    /// Fill either account switcher with the same items and selection.
    fn fill_account_combo(
        &self,
        combo: &ComboBox,
        accounts: &[Account],
        show_unified: bool,
        still_unified: bool,
        keep: Option<AccountId>,
    ) {
        let _ = ui::clear_items(combo);
        if show_unified {
            let _ = ui::add_combo_item(combo, "All Accounts (Unified Inbox)");
        }
        for account in accounts {
            let _ = ui::add_combo_item(
                combo,
                &format!("{} <{}>", account.display_name, account.email),
            );
        }
        if still_unified {
            ui::select_index(combo, 0);
        } else if let Some(index) =
            keep.and_then(|id| accounts.iter().position(|account| account.id == id))
        {
            ui::select_index(combo, index + usize::from(show_unified));
        }
    }

    /// Shared handler for the header and folder-pane account switchers.
    fn account_combo_selected(self: &Rc<Self>, index: usize) {
        if self.programmatic.load(Ordering::Relaxed) {
            return;
        }
        if index == 0 && self.unified_inbox_visible() {
            self.enter_unified_inbox();
            return;
        }
        let account_index = index - usize::from(self.unified_inbox_visible());
        if let Some(account) = self.state().accounts.get(account_index) {
            self.select_account(account.id);
        }
    }

    /// Editing an account needs a single selected account: the unified inbox
    /// and the welcome screen have none.
    fn update_account_menu_enabled(&self) {
        let enabled = self.state().selection.account.is_some();
        let _ = ui::set_enabled(&self.widgets.edit_account, enabled);
    }

    // -------------------------------------------------------------- folders

    fn refresh_folders(self: &Rc<Self>) {
        if self.state().selection.unified {
            let unread = self.app.mailin.unread_total_all().unwrap_or(0);
            let mut folders = vec![Folder {
                id: FolderId::UNIFIED_INBOX,
                account_id: mailin_core::AccountId::default(),
                name: "Unified Inbox".to_owned(),
                delimiter: "/".to_owned(),
                role: FolderRole::Other,
                uid_validity: None,
                uid_next: None,
                highest_modseq: None,
                last_synced_at: None,
                subscribed: true,
                message_count: 0,
                unread_count: unread,
            }];
            self.folder_events.replace();
            let _ = ui::clear(&self.widgets.folder_list);
            if let Ok(row) = folder_row(&folders[0], self) {
                let this = Rc::clone(self);
                let folder = folders[0].clone();
                if let Ok(revoker) = ui::on_click(&row, move || this.select_folder(folder.clone()))
                {
                    self.folder_events.keep(revoker);
                    let _ = ui::append(&self.widgets.folder_list, &row);
                }
            }
            self.hide_folder_status();
            self.state().selection.folder = Some(FolderId::UNIFIED_INBOX);
            self.state().folders = std::mem::take(&mut folders);
            self.refresh_messages();
            return;
        }
        let Some(account_id) = self.state().selection.account else {
            self.clear_folders();
            return;
        };
        let mut folders = match self.app.mailin.list_folders(&account_id) {
            Ok(folders) => folders,
            Err(error) => {
                self.show_error(&error.to_string());
                return;
            }
        };

        // Add virtual Outbox folder at the end
        let outbox_len = self.app.mailin.outbox_len().unwrap_or(0);
        if outbox_len > 0 {
            folders.push(Folder {
                id: FolderId::OUTBOX, // UI virtual: Outbox
                account_id,
                name: "Outbox".to_owned(),
                delimiter: "/".to_owned(),
                role: FolderRole::Other,
                uid_validity: None,
                uid_next: None,
                highest_modseq: None,
                last_synced_at: None,
                subscribed: true,
                message_count: outbox_len,
                // Queued mail is not "unread"; the badge renders
                // message_count instead.
                unread_count: 0,
            });
        }

        let selected_id = self.state().selection.folder;
        let index = mailin_core::resolve_folder_index(&folders, selected_id);

        let _ = ui::clear(&self.widgets.folder_list);
        self.folder_events.replace();
        for folder in &folders {
            if let Ok(row) = folder_row(folder, self) {
                let this = Rc::clone(self);
                let folder = folder.clone();
                if let Ok(revoker) = ui::on_click(&row, move || this.select_folder(folder.clone()))
                {
                    self.folder_events.keep(revoker);
                }
                let _ = ui::append(&self.widgets.folder_list, &row);
            }
        }
        if folders.is_empty() {
            self.set_folder_status(
                "Preparing folders…",
                "Folders appear after the first synchronization.",
                true,
            );
        } else {
            self.hide_folder_status();
        }
        self.state().folders = folders;

        match index {
            Some(index) => {
                // Look the folder up without indexing: the list may have
                // changed in the meantime.
                let Some(folder) = self.state().folders.get(index).cloned() else {
                    return;
                };
                if self.state().selection.folder != Some(folder.id) {
                    self.select_folder(folder);
                }
            }
            None => {
                // Only the virtual Outbox exists so far (or nothing at
                // all): keep a "preparing" state and select the Inbox as
                // soon as it arrives.
                let _ = self.widgets.list_title.SetText("Preparing your mailbox…");
                self.clear_messages();
                self.set_message_empty(
                    "Preparing your mailbox…",
                    "Folders appear after the first synchronization.",
                    None,
                );
            }
        }
    }

    fn clear_folders(self: &Rc<Self>) {
        self.folder_events.replace();
        let _ = ui::clear(&self.widgets.folder_list);
        self.set_folder_status(
            "Preparing folders…",
            "Folders appear after the first synchronization.",
            true,
        );
        self.state().folders.clear();
        self.clear_messages();
    }

    fn select_folder(self: &Rc<Self>, folder: Folder) {
        let is_outbox = folder.id.is_outbox();
        {
            let mut state = self.state();
            if state.selection.folder == Some(folder.id)
                && !state.selection.search
                && state.show_outbox == is_outbox
            {
                return;
            }
            state.selection.folder = Some(folder.id);
            state.selection.message = None;
            state.selection.search = false;
            state.selection.query.clear();
            state.selection.search_all = false;
            state.show_outbox = is_outbox;
            state.selection.limit = self.page_size();
        }
        // C4: remember the folder for this account across restarts, outside
        // the selection lock so config I/O never blocks UI state access.
        if let Some(account) = self.state().selection.account {
            let folder_id = folder.id;
            self.persist_ui(|config| {
                config.ui.last_folders.insert(account, folder_id);
            });
        }
        let _ = self.widgets.search.SetText("");
        let _ = self.widgets.list_title.SetText(&folder_title(&folder));
        // Rebuild the folder rows so the selected folder gets its tint.
        self.refresh_folders();
        self.show_reader_empty();
        self.refresh_messages();
        if !is_outbox && !folder.id.is_virtual_ui() {
            let stale = folder
                .last_synced_at
                .is_none_or(|synced| format::now_unix().saturating_sub(synced) >= 60);
            if stale {
                self.app.engine.sync_folder(folder.id);
            }
        }
    }

    // ------------------------------------------------------------- messages

    /// Apply a freshly saved configuration to the widgets that cache values
    /// from it: the reader (HTML preference) and the message list (density,
    /// page size).
    fn apply_config(self: &Rc<Self>) {
        let config = self.app.config();
        self.html_mode
            .store(config.ui.html_enabled, Ordering::Relaxed);
        // The palette is refreshed by the preferences dialog before this
        // callback runs; switching the root's requested theme now recolors the
        // system-themed controls immediately instead of waiting for a restart.
        let theme = match config.ui.theme {
            mailin_core::Theme::System => mailin_winui_sys::ElementTheme::Default,
            mailin_core::Theme::Light => mailin_winui_sys::ElementTheme::Light,
            mailin_core::Theme::Dark => mailin_winui_sys::ElementTheme::Dark,
        };
        if let Err(error) = ui::set_requested_theme(&self.widgets.theme_root, theme) {
            tracing::warn!(%error, "could not apply the live theme");
        }
        self.refresh_messages();
        let message_id = self.state().selection.message;
        if let Some(message_id) = message_id {
            self.render_body(message_id);
        }
    }

    fn page_size(&self) -> u32 {
        self.app.config().ui.page_size.clamp(1, MAX_PAGE)
    }

    /// Write one UI-state change to the config file immediately (C4/C5).
    /// Preferences are shared with the core, so workers observe the new values
    /// on their next read too.
    fn persist_ui(&self, edit: impl FnOnce(&mut mailin_core::Config)) {
        let outcome = (|| -> anyhow::Result<()> {
            let paths = mailin_core::Paths::discover()?;
            let mut config = self
                .app
                .config
                .write()
                .unwrap_or_else(|error| error.into_inner());
            edit(&mut config);
            config.save(&paths)?;
            Ok(())
        })();
        if let Err(error) = outcome {
            tracing::warn!(%error, "could not persist UI state");
        }
    }

    fn refresh_messages(self: &Rc<Self>) {
        let (search, query, folder_id, limit, show_outbox, account_id, unified, search_all) = {
            let state = self.state();
            (
                state.selection.search,
                state.selection.query.clone(),
                state.selection.folder,
                state.selection.limit,
                state.show_outbox,
                state.selection.account,
                state.selection.unified,
                state.selection.search_all,
            )
        };
        let _ = ui::set_visible(&self.widgets.search_scope, search);
        let _ = ui::set_visible(&self.widgets.search_history, search);

        if search {
            if unified {
                // Unified search has no single folder scope: search every
                // account and merge by date, as the GTK client does.
                let mut results = Vec::new();
                let mut failure = None;
                let account_ids: Vec<mailin_core::AccountId> = self
                    .state()
                    .accounts
                    .iter()
                    .map(|account| account.id)
                    .collect();
                for account in account_ids {
                    match self
                        .app
                        .mailin
                        .search_messages(&account, None, &query, SEARCH_LIMIT)
                    {
                        Ok(mut found) => results.append(&mut found),
                        Err(error) => failure = Some(error.to_string()),
                    }
                }
                results.sort_by_key(|message| std::cmp::Reverse(message.received_at));
                results.truncate(SEARCH_LIMIT as usize);
                if let Some(error) = failure {
                    self.show_error(&error);
                }
                let count = results.len();
                self.show_messages(results, format!("Results for “{query}” ({count})"), false);
            } else {
                let Some(account_id) = account_id else {
                    return;
                };
                let result = if search_all {
                    self.app.mailin.search(&account_id, &query, SEARCH_LIMIT)
                } else {
                    self.app
                        .mailin
                        .search_messages(&account_id, folder_id, &query, SEARCH_LIMIT)
                };
                match result {
                    Ok(results) => {
                        let count = results.len();
                        self.show_messages(
                            results,
                            format!("Results for “{query}” ({count})"),
                            false,
                        );
                    }
                    Err(error) => self.show_error(&error.to_string()),
                }
            }
            return;
        }

        if unified {
            let account_ids: Vec<mailin_core::AccountId> = self
                .state()
                .accounts
                .iter()
                .map(|account| account.id)
                .collect();
            let limit = limit.max(self.page_size()).min(MAX_PAGE);
            match self.app.mailin.list_messages_virtual(
                mailin_core::model::VirtualFolderKind::UnifiedInbox,
                &account_ids,
                limit,
                0,
            ) {
                Ok(rows) => {
                    let more = rows.len() as u32 >= limit && limit < MAX_PAGE;
                    let messages = rows.into_iter().map(|(message, _, _)| message).collect();
                    self.show_messages(messages, "Unified Inbox".to_owned(), more);
                }
                Err(error) => self.show_error(&error.to_string()),
            }
            return;
        }

        if show_outbox {
            let Some(account_id) = account_id else {
                self.clear_messages();
                return;
            };
            self.refresh_outbox(account_id);
            return;
        }

        let Some(folder_id) = folder_id else {
            self.clear_messages();
            return;
        };
        let limit = limit.max(self.page_size());
        let thread_mode = self.app.config().ui.thread_mode;
        if thread_mode != mailin_core::config::ThreadMode::Off {
            let title = self
                .app
                .mailin
                .folder(folder_id)
                .ok()
                .flatten()
                .map(|folder| folder_title(&folder))
                .unwrap_or_else(|| "Messages".to_owned());
            let more = false;
            self.show_threaded_messages(folder_id, title, more);
            return;
        }
        match self.app.mailin.list_messages(folder_id, 0, limit) {
            Ok(messages) => {
                let title = self
                    .app
                    .mailin
                    .folder(folder_id)
                    .ok()
                    .flatten()
                    .map(|folder| folder_title(&folder))
                    .unwrap_or_else(|| "Messages".to_owned());
                let more = messages.len() as u32 >= limit && limit < MAX_PAGE;
                self.show_messages(messages, title, more);
            }
            Err(error) => self.show_error(&error.to_string()),
        }
    }

    fn refresh_outbox(self: &Rc<Self>, account_id: AccountId) {
        match self.app.mailin.list_outbox(&account_id) {
            Ok(entries) => {
                let title = format!("Outbox ({})", entries.len());
                self.show_outbox_entries(entries, title);
            }
            Err(error) => self.show_error(&error.to_string()),
        }
    }

    fn show_outbox_entries(self: &Rc<Self>, entries: Vec<OutboxEntry>, title: String) {
        let now = format::now_unix();
        let empty = entries.is_empty();
        self.message_events.replace();
        let _ = ui::clear(&self.widgets.message_list);
        // Outbox rows are not messages; drop any message selection behind them.
        self.reset_bulk_selection();
        for entry in &entries {
            if let Ok(row) = outbox_entry_row(entry, now) {
                let this = Rc::clone(self);
                let entry = entry.clone();
                if let Ok(revoker) =
                    ui::on_click(&row, move || this.select_outbox_entry(entry.clone()))
                {
                    self.message_events.keep(revoker);
                }
                let _ = ui::append(&self.widgets.message_list, &row);
            }
        }
        self.state().outbox_entries = entries;
        let _ = self.widgets.list_title.SetText(&title);
        let empty_text = if empty {
            "Outbox is empty"
        } else {
            "Select an entry to see actions"
        };
        if empty {
            self.set_message_empty(empty_text, "", None);
        } else {
            self.hide_message_empty();
        }
        let _ = ui::set_visible(&self.widgets.load_more, false);
        self.show_reader_empty();
        // Show outbox action buttons, hide regular message buttons
        let _ = ui::set_visible(&self.widgets.outbox_retry_button, true);
        let _ = ui::set_visible(&self.widgets.outbox_discard_button, true);
        let _ = ui::set_visible(&self.widgets.outbox_edit_button, true);
        let _ = ui::set_visible(&self.widgets.archive_button, false);
        let _ = ui::set_visible(&self.widgets.trash_button, false);
        let _ = ui::set_visible(&self.widgets.junk_button, false);
        // The selection survives a refresh as long as the entry is still in
        // the list; an entry that disappeared is not selected any more.
        {
            let mut state = self.state();
            let selected = state.outbox_selected;
            let still_there =
                selected.is_some_and(|id| state.outbox_entries.iter().any(|entry| entry.id == id));
            state.outbox_selected = if still_there { selected } else { None };
        }
        self.update_outbox_actions();
    }

    fn show_messages(self: &Rc<Self>, messages: Vec<MessageHeader>, title: String, more: bool) {
        let now = format::now_unix();
        let empty = messages.is_empty();
        // M3b-1 prep: compute structural diff for future incremental reconcile.
        // Full row reuse requires retaining row/control refs and event revokers
        // per message ID; runtime behavior must be verified on Windows CI.
        let _list_diff = {
            let old = self
                .state()
                .messages
                .iter()
                .map(|m| m.id)
                .collect::<Vec<_>>();
            let new_ids = messages.iter().map(|m| m.id).collect::<Vec<_>>();
            mailin_core::list_diff::diff_by_id(&old, &new_ids, |id| *id)
        };
        let identical_ids = _list_diff.removed_desc.is_empty()
            && _list_diff.inserted_count() == 0
            && _list_diff
                .reuse
                .iter()
                .enumerate()
                .all(|(i, o)| *o == Some(i));
        let _ = identical_ids; // reserved for incremental fast-path (Windows CI)

        // Rebuild state: restore the scroll offset and the keyboard cursor
        // when the rebuilt view is the same view.
        let (scroll_offset, prior_key, prior_focus) = {
            let state = self.state();
            (
                self.widgets.message_scroll.VerticalOffset().ok(),
                (
                    state.selection.folder,
                    state.selection.search,
                    state.selection.query.clone(),
                    state.show_outbox,
                ),
                state.focus,
            )
        };

        self.message_events.replace();
        let _ = ui::clear(&self.widgets.message_list);
        self.checkboxes.borrow_mut().clear();
        // The ticked set never outlives the rows that are on screen.
        let visible: BTreeSet<MessageId> = messages.iter().map(|message| message.id).collect();
        let selected = {
            let mut state = self.state();
            state.selected.retain(|id| visible.contains(id));
            state.selected.clone()
        };
        // Keep the keyboard cursor if the focused message is still on screen.
        let focus = prior_focus.filter(|id| visible.contains(id));
        {
            let mut state = self.state();
            state.focus = focus;
        }
        self.checkboxes_by_id.borrow_mut().clear();
        self.rows_by_id.borrow_mut().clear();
        self.actions_by_id.borrow_mut().clear();
        let quick_actions_enabled = self.app.config().ui.quick_actions;
        let quick_action_items = self.app.config().ui.quick_action_items.clone();
        for message in &messages {
            let ticked = selected.contains(&message.id);
            let density = self.app.config().ui.message_list_density;
            if let Ok((row, button, checkbox, actions_bar, chevron)) = message_row(
                message,
                now,
                density,
                ticked,
                false,
                self.selection_mode.get(),
            ) {
                // The flat view does not expand threads: the control only
                // says that the row is a thread root.
                if let Some(chevron) = &chevron {
                    let _ = ui::set_enabled(chevron, false);
                    let _ = AutomationProperties::SetName(chevron, "Thread root");
                }
                let id = message.id;
                let this = Rc::clone(self);
                let open = message.clone();
                if let Ok(revoker) = ui::on_click(&button, move || {
                    this.set_focus(Some(id));
                    this.open_message(open.clone())
                }) {
                    self.message_events.keep(revoker);
                }
                if let Ok(toggle) = checkbox.cast::<IToggleButton>() {
                    if let Ok(revoker) = toggle.Checked({
                        let this = Rc::clone(self);
                        move |_, _| {
                            this.set_selected(id, true);
                            this.set_focus(Some(id));
                        }
                    }) {
                        self.message_events.keep(revoker);
                    }
                    if let Ok(revoker) = toggle.Unchecked({
                        let this = Rc::clone(self);
                        move |_, _| {
                            this.set_selected(id, false);
                            this.set_focus(Some(id));
                        }
                    }) {
                        self.message_events.keep(revoker);
                    }
                }
                // Quick actions: populate the bar and wire hover handlers.
                if quick_actions_enabled && let Some(actions_bar) = &actions_bar {
                    for action in &quick_action_items {
                        if let Ok(btn) =
                            ui::button(action.label(), Some(action.label()), Some(action.label()))
                        {
                            let this = Rc::clone(self);
                            let action = *action;
                            let mid = id;
                            if let Ok(revoker) = ui::on_click(&btn, move || {
                                this.run_quick_action(action, mid);
                            }) {
                                self.message_events.keep(revoker);
                            }
                            let _ = ui::append(actions_bar, &btn);
                        }
                    }
                    // PointerEntered → show actions bar.
                    if let Ok(element) = row.cast::<mailin_winui_sys::IUIElement>() {
                        let bar = actions_bar.clone();
                        if let Ok(revoker) = element.PointerEntered(move |_, _| {
                            let _ = ui::set_visible(&bar, true);
                        }) {
                            self.message_events.keep(revoker);
                        }
                        // PointerExited → hide actions bar.
                        let bar = actions_bar.clone();
                        if let Ok(revoker) = element.PointerExited(move |_, _| {
                            let _ = ui::set_visible(&bar, false);
                        }) {
                            self.message_events.keep(revoker);
                        }
                    }
                }
                self.checkboxes_by_id
                    .borrow_mut()
                    .insert(id, checkbox.clone());
                self.checkboxes.borrow_mut().push(checkbox);
                self.rows_by_id.borrow_mut().insert(id, button.clone());
                if let Some(bar) = &actions_bar {
                    self.actions_by_id.borrow_mut().insert(id, bar.clone());
                }
                // U22: the row is focusable by keyboard; moving XAML focus
                // onto it moves the keyboard cursor too (and reveals the
                // row's quick actions via `set_focus`).
                if let Ok(element) = button.cast::<mailin_winui_sys::IUIElement>() {
                    let this_weak = Rc::downgrade(self);
                    if let Ok(revoker) = element.GotFocus(move |_, _| {
                        if let Some(this) = this_weak.upgrade() {
                            this.set_focus(Some(id));
                        }
                    }) {
                        self.message_events.keep(revoker);
                    }
                }
                let _ = ui::append(&self.widgets.message_list, &row);
            }
        }
        self.state().messages = messages;
        let _ = self.widgets.list_title.SetText(&title);
        self.set_message_empty_for_list(empty);
        let _ = ui::set_visible(&self.widgets.load_more, more);
        // Show regular message buttons, hide outbox buttons
        let _ = ui::set_visible(&self.widgets.outbox_retry_button, false);
        let _ = ui::set_visible(&self.widgets.outbox_discard_button, false);
        let _ = ui::set_visible(&self.widgets.outbox_edit_button, false);
        let _ = ui::set_visible(&self.widgets.archive_button, true);
        let _ = ui::set_visible(&self.widgets.trash_button, true);
        let _ = ui::set_visible(&self.widgets.junk_button, true);
        // Restore the scroll offset when the rebuilt view is the same view.
        let current_key = {
            let state = self.state();
            (
                state.selection.folder,
                state.selection.search,
                state.selection.query.clone(),
                state.show_outbox,
            )
        };
        if let Some(offset) = scroll_offset
            && current_key == prior_key
        {
            let _ = self.widgets.message_scroll.ScrollToVerticalOffset(offset);
        }
        if let Some(focus) = self.state().focus {
            self.style_focused_row(focus, true);
        }
        self.apply_selection_mode();
    }

    /// Show messages with threaded/conversation view.
    fn show_threaded_messages(self: &Rc<Self>, folder_id: FolderId, title: String, more: bool) {
        let thread_mode = self.app.config().ui.thread_mode;
        if thread_mode == mailin_core::config::ThreadMode::Off {
            // Fall back to flat view
            let limit = self.state().selection.limit.max(self.page_size());
            if let Ok(messages) = self.app.mailin.list_messages(folder_id, 0, limit) {
                self.show_messages(messages, title, more);
            }
            return;
        }

        let now = format::now_unix();

        // Fetch thread roots
        let limit = self.state().selection.limit.max(self.page_size());
        let roots = match self.app.mailin.store().get_thread_roots(folder_id, limit) {
            Ok(r) => r,
            Err(e) => {
                self.show_error(&e.to_string());
                return;
            }
        };

        // Build flat list: roots + expanded replies
        let mut flat_messages = Vec::new();
        let expanded = self.state().expanded_threads.clone();

        for root in &roots {
            flat_messages.push(root.clone());
            let root_key = root.thread_root_key.as_ref().or(root.message_id.as_ref());
            if let Some(key) = root_key
                && expanded.contains(key)
                && let Ok(replies) = self.app.mailin.store().list_thread_replies(key)
            {
                // Fetch replies for this thread
                for mut reply in replies {
                    reply.thread_depth = 1; // All replies at depth 1 for flat view
                    flat_messages.push(reply);
                }
            }
        }

        let empty = flat_messages.is_empty();

        // Rebuild state: restore the scroll offset and the keyboard cursor
        // when the rebuilt view is the same view.
        let (scroll_offset, prior_key, prior_focus) = {
            let state = self.state();
            (
                self.widgets.message_scroll.VerticalOffset().ok(),
                (
                    state.selection.folder,
                    state.selection.search,
                    state.selection.query.clone(),
                    state.show_outbox,
                ),
                state.focus,
            )
        };

        self.message_events.replace();
        let _ = ui::clear(&self.widgets.message_list);
        self.checkboxes.borrow_mut().clear();
        self.checkboxes_by_id.borrow_mut().clear();
        self.rows_by_id.borrow_mut().clear();
        self.actions_by_id.borrow_mut().clear();
        let visible: BTreeSet<MessageId> = flat_messages.iter().map(|message| message.id).collect();
        let selected = {
            let mut state = self.state();
            state.selected.retain(|id| visible.contains(id));
            state.selected.clone()
        };
        // Keep the keyboard cursor if the focused message is still on screen.
        let focus = prior_focus.filter(|id| visible.contains(id));
        {
            let mut state = self.state();
            state.focus = focus;
        }
        let quick_actions_enabled = self.app.config().ui.quick_actions;
        let quick_action_items = self.app.config().ui.quick_action_items.clone();
        for message in &flat_messages {
            let ticked = selected.contains(&message.id);
            let density = self.app.config().ui.message_list_density;
            let root_key = message
                .thread_root_key
                .as_ref()
                .or(message.message_id.as_ref())
                .cloned();
            let thread_expanded = root_key.as_ref().is_some_and(|key| expanded.contains(key));
            if let Ok((row, button, checkbox, actions_bar, chevron)) = message_row(
                message,
                now,
                density,
                ticked,
                thread_expanded,
                self.selection_mode.get(),
            ) {
                // The chevron expands and collapses the thread.
                if let Some(chevron) = &chevron
                    && let Some(key) = root_key
                    && let Ok(toggle) = chevron.cast::<IToggleButton>()
                {
                    let key_expand = key.clone();
                    if let Ok(revoker) = toggle.Checked({
                        let this = Rc::clone(self);
                        move |_, _| this.set_thread_expanded(&key_expand, true)
                    }) {
                        self.message_events.keep(revoker);
                    }
                    if let Ok(revoker) = toggle.Unchecked({
                        let this = Rc::clone(self);
                        move |_, _| this.set_thread_expanded(&key, false)
                    }) {
                        self.message_events.keep(revoker);
                    }
                }
                let id = message.id;
                let this = Rc::clone(self);
                let open = message.clone();
                if let Ok(revoker) = ui::on_click(&button, move || {
                    this.set_focus(Some(id));
                    this.open_message(open.clone())
                }) {
                    self.message_events.keep(revoker);
                }
                if let Ok(toggle) = checkbox.cast::<IToggleButton>() {
                    if let Ok(revoker) = toggle.Checked({
                        let this = Rc::clone(self);
                        move |_, _| {
                            this.set_selected(id, true);
                            this.set_focus(Some(id));
                        }
                    }) {
                        self.message_events.keep(revoker);
                    }
                    if let Ok(revoker) = toggle.Unchecked({
                        let this = Rc::clone(self);
                        move |_, _| {
                            this.set_selected(id, false);
                            this.set_focus(Some(id));
                        }
                    }) {
                        self.message_events.keep(revoker);
                    }
                }
                // Quick actions: populate the bar and wire hover handlers.
                if quick_actions_enabled && let Some(actions_bar) = &actions_bar {
                    for action in &quick_action_items {
                        if let Ok(btn) =
                            ui::button(action.label(), Some(action.label()), Some(action.label()))
                        {
                            let this = Rc::clone(self);
                            let action = *action;
                            let mid = id;
                            if let Ok(revoker) = ui::on_click(&btn, move || {
                                this.run_quick_action(action, mid);
                            }) {
                                self.message_events.keep(revoker);
                            }
                            let _ = ui::append(actions_bar, &btn);
                        }
                    }
                    // PointerEntered → show actions bar.
                    if let Ok(element) = row.cast::<mailin_winui_sys::IUIElement>() {
                        let bar = actions_bar.clone();
                        if let Ok(revoker) = element.PointerEntered(move |_, _| {
                            let _ = ui::set_visible(&bar, true);
                        }) {
                            self.message_events.keep(revoker);
                        }
                        // PointerExited → hide actions bar.
                        let bar = actions_bar.clone();
                        if let Ok(revoker) = element.PointerExited(move |_, _| {
                            let _ = ui::set_visible(&bar, false);
                        }) {
                            self.message_events.keep(revoker);
                        }
                    }
                }
                // U22: the row is focusable by keyboard; moving XAML focus
                // onto it moves the keyboard cursor too (and reveals the
                // row's quick actions via `set_focus`).
                if let Ok(element) = button.cast::<mailin_winui_sys::IUIElement>() {
                    let this_weak = Rc::downgrade(self);
                    if let Ok(revoker) = element.GotFocus(move |_, _| {
                        if let Some(this) = this_weak.upgrade() {
                            this.set_focus(Some(id));
                        }
                    }) {
                        self.message_events.keep(revoker);
                    }
                }
                self.checkboxes_by_id
                    .borrow_mut()
                    .insert(message.id, checkbox.clone());
                self.checkboxes.borrow_mut().push(checkbox);
                self.rows_by_id
                    .borrow_mut()
                    .insert(message.id, button.clone());
                if let Some(bar) = &actions_bar {
                    self.actions_by_id
                        .borrow_mut()
                        .insert(message.id, bar.clone());
                }
                let _ = ui::append(&self.widgets.message_list, &row);
            }
        }
        self.state().messages = flat_messages;
        let _ = self.widgets.list_title.SetText(&title);
        self.set_message_empty_for_list(empty);
        let _ = ui::set_visible(&self.widgets.load_more, more);
        // Show regular message buttons, hide outbox buttons
        let _ = ui::set_visible(&self.widgets.outbox_retry_button, false);
        let _ = ui::set_visible(&self.widgets.outbox_discard_button, false);
        let _ = ui::set_visible(&self.widgets.outbox_edit_button, false);
        let _ = ui::set_visible(&self.widgets.archive_button, true);
        let _ = ui::set_visible(&self.widgets.trash_button, true);
        let _ = ui::set_visible(&self.widgets.junk_button, true);
        // Restore the scroll offset when the rebuilt view is the same view.
        let current_key = {
            let state = self.state();
            (
                state.selection.folder,
                state.selection.search,
                state.selection.query.clone(),
                state.show_outbox,
            )
        };
        if let Some(offset) = scroll_offset
            && current_key == prior_key
        {
            let _ = self.widgets.message_scroll.ScrollToVerticalOffset(offset);
        }
        if let Some(focus) = self.state().focus {
            self.style_focused_row(focus, true);
        }
        self.apply_selection_mode();
    }

    fn clear_messages(self: &Rc<Self>) {
        self.message_events.replace();
        let _ = ui::clear(&self.widgets.message_list);
        self.reset_bulk_selection();
        {
            let mut state = self.state();
            state.messages.clear();
            state.selection.message = None;
        }
        self.set_message_empty("No messages", "", None);
        let _ = ui::set_visible(&self.widgets.load_more, false);
        self.show_reader_empty();
    }

    fn request_more(self: &Rc<Self>) {
        {
            let mut state = self.state();
            if state.selection.search {
                return;
            }
            state.selection.limit = (state.selection.limit + self.page_size()).min(MAX_PAGE);
        }
        self.refresh_messages();
    }

    fn refresh_search_history(&self, account: mailin_core::AccountId) {
        let queries = self
            .app
            .mailin
            .search_history(&account)
            .into_iter()
            .map(|entry| entry.query)
            .collect::<Vec<_>>();
        self.programmatic.store(true, Ordering::Relaxed);
        let _ = ui::clear_items(&self.widgets.search_history);
        let _ = ui::add_combo_item(&self.widgets.search_history, "Recent searches");
        for query in &queries {
            let _ = ui::add_combo_item(&self.widgets.search_history, query);
        }
        ui::select_index(&self.widgets.search_history, 0);
        self.programmatic.store(false, Ordering::Relaxed);
        self.state().search_queries = queries;
    }

    fn run_search(self: &Rc<Self>) {
        let query = ui::text_value(&self.widgets.search).trim().to_owned();
        if query.is_empty() {
            self.clear_search();
            return;
        }
        let search_all = ui::selected_index(&self.widgets.search_scope) == 1;
        if let Some(account) = self.state().selection.account {
            let folder = (!search_all)
                .then(|| self.state().selection.folder)
                .flatten();
            if let Err(error) = self
                .app
                .mailin
                .add_search_history(&account, query.clone(), folder)
            {
                tracing::warn!(%error, "could not store the search history");
            }
            self.refresh_search_history(account);
        }
        {
            let mut state = self.state();
            state.selection.search = true;
            state.selection.query = query;
            state.selection.search_all = search_all;
        }
        self.refresh_messages();
    }

    fn clear_search(self: &Rc<Self>) {
        let was_searching = {
            let mut state = self.state();
            let was_searching = state.selection.search;
            state.selection.search = false;
            state.selection.query.clear();
            state.selection.search_all = false;
            was_searching
        };
        if was_searching {
            self.programmatic.store(true, Ordering::Relaxed);
            ui::select_index(&self.widgets.search_scope, 0);
            ui::select_index(&self.widgets.search_history, 0);
            self.programmatic.store(false, Ordering::Relaxed);
            self.refresh_messages();
        }
    }

    // --------------------------------------------------------------- reader

    fn open_message(self: &Rc<Self>, message: MessageHeader) {
        let is_draft = message.is_draft()
            || self
                .state()
                .folders
                .iter()
                .find(|folder| folder.id == message.folder_id)
                .is_some_and(|folder| folder.role == FolderRole::Drafts);
        if is_draft {
            let body = self
                .app
                .mailin
                .message_body(message.id)
                .ok()
                .flatten()
                .and_then(|(text, _)| text);
            let draft = mailin_core::compose::draft_from_header(&message, body.as_deref());
            self.open_compose(draft);
            return;
        }

        {
            let mut state = self.state();
            state.selection.message = Some(message.id);
            if state.remote_allowed != Some(message.id) {
                state.remote_allowed = None;
            }
        }
        // On a narrow window the reader replaces the list, so close the
        // folder overlay too and give the message the whole width.
        if self.window_width.get() < BREAKPOINT_MOBILE {
            self.sidebar_open.set(false);
        }
        let _ = ui::set_visible(&self.widgets.reader_empty, false);
        let _ = ui::set_visible(&self.widgets.reader_content, true);
        self.reader_open.set(true);
        self.apply_pane_layout();
        self.pgp_shown.store(false, Ordering::Relaxed);
        self.render_headers(&message);
        self.render_attachments(message.id);
        self.render_body(message.id);
        self.update_actions(&message);
        if self.app.config().ui.mark_read_on_open && !message.is_seen() {
            self.app
                .engine
                .set_flags(message.id, vec!["\\Seen".to_owned()], Vec::new());
        }
    }

    // ----------------------------------------------------------- outbox actions

    /// Remember the picked outbox entry and enable the actions that work on
    /// it. The entry id identifies the entry, so the selection survives a
    /// refresh as long as the entry is still in the list.
    fn select_outbox_entry(self: &Rc<Self>, entry: OutboxEntry) {
        {
            let mut state = self.state();
            state.outbox_selected = Some(entry.id);
        }
        self.update_outbox_actions();
    }

    /// Enable or disable the outbox actions. They only make sense with a
    /// selected entry: acting on an arbitrary one would be a guess.
    fn update_outbox_actions(&self) {
        let selected = self.state().outbox_selected.is_some();
        let _ = ui::set_enabled(&self.widgets.outbox_retry_button, selected);
        let _ = ui::set_enabled(&self.widgets.outbox_discard_button, selected);
        let _ = ui::set_enabled(&self.widgets.outbox_edit_button, selected);
    }

    /// The outbox entry the user picked, if it is still in the list.
    fn selected_outbox_entry(&self) -> Option<OutboxEntry> {
        let id = self.state().outbox_selected?;
        self.state()
            .outbox_entries
            .iter()
            .find(|entry| entry.id == id)
            .cloned()
    }

    fn outbox_retry_selected(self: &Rc<Self>) {
        let Some(account_id) = self.state().selection.account else {
            return;
        };
        let Some(entry) = self.selected_outbox_entry() else {
            return;
        };
        self.app.engine.retry_outbox(account_id, entry.id);
        self.show_banner("Retrying…");
    }

    /// Detail text shared by every permanent-delete confirmation.
    const PERMANENT_DELETE_DETAIL: &'static str = "The selected messages will be deleted from the server and from local storage. This cannot be undone.";

    /// Show a modal confirmation before an irreversible deletion. Dismissing
    /// the dialog with Cancel/Esc/close never calls `on_confirm`; confirming
    /// calls it exactly once. Modelled on `outbox_discard_selected` so all
    /// delete paths share one lifetime pattern.
    fn confirm_destructive(
        self: &Rc<Self>,
        title: &str,
        detail: &str,
        ok_label: &str,
        on_confirm: impl FnOnce() + 'static,
    ) {
        let Ok(xaml_root) = ui::window_xaml_root(&self.widgets.window) else {
            self.show_error("The window is not ready yet");
            return;
        };
        let Some(dialog) = self.require(ContentDialog::new(), "create the confirmation") else {
            return;
        };
        let Some(title_text) = self.require(ui::text(title), "write the confirmation title") else {
            return;
        };
        let _ = dialog.SetTitle(&title_text);
        let Some(body) = self.require(ui::text(detail), "write the confirmation text") else {
            return;
        };
        let _ = ui::set_content(&dialog, &body);
        let _ = dialog.SetPrimaryButtonText(ok_label);
        let _ = dialog.SetCloseButtonText("Cancel");
        let _ = dialog.SetDefaultButton(ContentDialogButton::Close);

        // Only one modal is open at a time; retire the previous subscriptions
        // before subscribing to this one.
        self.dialog_events.replace();
        let callback = std::cell::RefCell::new(Some(on_confirm));
        if let Ok(revoker) = dialog.PrimaryButtonClick(move |_, _| {
            if let Some(callback) = callback.borrow_mut().take() {
                callback();
            }
        }) {
            self.dialog_events.keep(revoker);
        }
        let _ = ui::set_xaml_root(&dialog, &xaml_root);
        // Keep the dialog alive for as long as it is shown.
        self.keep_dialog(dialog.clone());
        let _ = dialog.ShowAsync();
    }

    /// Discarding a queued message cannot be undone, so the user has to
    /// confirm it — and the confirmation names the entry that is about to go.
    fn outbox_discard_selected(self: &Rc<Self>) {
        let Some(account_id) = self.state().selection.account else {
            return;
        };
        let Some(entry) = self.selected_outbox_entry() else {
            return;
        };
        let Ok(xaml_root) = ui::window_xaml_root(&self.widgets.window) else {
            self.show_error("The window is not ready yet");
            return;
        };
        let Some(dialog) = self.require(ContentDialog::new(), "create the confirmation") else {
            return;
        };
        let Some(title) = self.require(ui::text("Discard queued message?"), "write the title")
        else {
            return;
        };
        let _ = dialog.SetTitle(&title);
        let Some(body) = self.require(
            ui::text(&format!(
                "The queued message to {} will be removed from the outbox. This cannot be undone.",
                outbox_entry_recipient(&entry)
            )),
            "write the confirmation text",
        ) else {
            return;
        };
        let _ = ui::set_content(&dialog, &body);
        let _ = dialog.SetPrimaryButtonText("Discard");
        let _ = dialog.SetCloseButtonText("Cancel");
        let _ = dialog.SetDefaultButton(ContentDialogButton::Close);
        // The previous dialog is closed by now: its subscriptions can go.
        self.dialog_events.replace();
        let this = Rc::clone(self);
        let entry_id = entry.id;
        if let Ok(revoker) = dialog.PrimaryButtonClick(move |_, _| {
            this.app.engine.cancel_outbox(account_id, entry_id);
            this.show_banner("Discarding…");
            // The entry is gone, so the selection must not point at it any
            // more.
            this.clear_outbox_selection();
        }) {
            self.dialog_events.keep(revoker);
        }
        let _ = ui::set_xaml_root(&dialog, &xaml_root);
        // The dialog object is shared with the front-end after this call:
        // keep it alive until the next one replaces it.
        self.keep_dialog(dialog.clone());
        let _ = dialog.ShowAsync();
    }

    fn outbox_edit_selected(self: &Rc<Self>) {
        let Some(account_id) = self.state().selection.account else {
            return;
        };
        let Some(entry) = self.selected_outbox_entry() else {
            return;
        };
        let Ok(env) = serde_json::from_str::<OutgoingEnvelope>(&entry.envelope_json) else {
            self.show_error("The queued message has no readable envelope");
            return;
        };
        let mut draft = OutgoingMessage {
            from_name: String::new(),
            from_addr: env.from,
            to: env.to.join(", "),
            cc: env.cc.join(", "),
            bcc: env.bcc.join(", "),
            subject: String::new(),
            body: String::new(),
            html_body: None,
            in_reply_to: None,
            references: Vec::new(),
            draft_key: None,
            attachments: Vec::new(),
        };
        // Parse the raw message to get subject and body
        if let Some(parsed) = mail_parser::MessageParser::default().parse(&entry.raw) {
            draft.subject = parsed.subject().unwrap_or_default().to_owned();
            if let Some(text) = parsed.body_text(0) {
                draft.body = text.to_string();
            }
        }
        // The composer is opened first: cancelling the queued entry before
        // the draft is on screen would destroy the message whenever opening
        // the composer fails.
        if self.open_compose_checked(draft) {
            self.app.engine.cancel_outbox(account_id, entry.id);
            self.clear_outbox_selection();
        }
    }

    /// Forget the picked outbox entry and disable the actions that need one.
    fn clear_outbox_selection(&self) {
        {
            let mut state = self.state();
            state.outbox_selected = None;
        }
        self.update_outbox_actions();
    }

    fn render_headers(&self, message: &MessageHeader) {
        let _ = self
            .widgets
            .reader_subject
            .SetText(&format::subject_label(message));
        let _ = self.widgets.reader_from.SetText(&message.from_display());

        if message.to_addrs.is_empty() {
            let _ = ui::set_visible(&self.widgets.reader_to, false);
        } else {
            let _ = self
                .widgets
                .reader_to
                .SetText(&format!("To: {}", message.to_addrs));
            let _ = ui::set_visible(&self.widgets.reader_to, true);
        }
        if message.cc_addrs.is_empty() {
            let _ = ui::set_visible(&self.widgets.reader_cc, false);
        } else {
            let _ = self
                .widgets
                .reader_cc
                .SetText(&format!("Cc: {}", message.cc_addrs));
            let _ = ui::set_visible(&self.widgets.reader_cc, true);
        }

        let timestamp = message.sent_at.unwrap_or(message.received_at);
        let _ = self
            .widgets
            .reader_date
            .SetText(&format::full_date(timestamp));
    }

    // Helper: find the header for a message, preferring cached list over store lookup
    fn header_for(&self, message_id: MessageId) -> Option<MessageHeader> {
        // The cached lookup must not hold the state lock while the store is
        // read, so the list is searched in a scoped block.
        let cached = {
            let state = self.state();
            state
                .messages
                .iter()
                .find(|message| message.id == message_id)
                .cloned()
        };
        cached.or_else(|| self.app.mailin.message(message_id).ok().flatten())
    }

    /// Account that owns a message, derived from its folder rather than the
    /// current selection. This matters in the unified inbox and in search
    /// results, where the selected account may be none or a different one.
    fn account_for_message(&self, message_id: MessageId) -> Option<mailin_core::AccountId> {
        let folder_id = self.header_for(message_id)?.folder_id;
        self.app
            .mailin
            .folder(folder_id)
            .ok()
            .flatten()
            .map(|folder| folder.account_id)
    }

    // Whether the account behind the open message trusts `domain` for remote
    // content. Reads from the store so changes via the account dialog or the
    // banner's trust button are picked up immediately.
    fn sender_domain_allowed(&self, message_id: MessageId, domain: &str) -> bool {
        self.account_for_message(message_id)
            .and_then(|id| self.app.mailin.account(&id).ok().flatten())
            .is_some_and(|account| account.remote_domain_allowed(domain))
    }

    // Persist "always allow" for the sender's domain on the current account
    // and re-render the message with remote content enabled.
    fn trust_current_sender(self: &Rc<Self>) {
        let Some(message_id) = self.state().selection.message else {
            return;
        };
        let Some(account_id) = self.account_for_message(message_id) else {
            return;
        };
        let Some(domain) = self
            .header_for(message_id)
            .and_then(|header| header.from_domain().map(str::to_owned))
        else {
            return;
        };
        let Some(mut account) = self.app.mailin.account(&account_id).ok().flatten() else {
            return;
        };
        if account.allow_remote_domain(&domain)
            && let Err(error) = self.app.mailin.save_account(&account, None)
        {
            tracing::error!(%error, "failed to save trusted domain");
            return;
        }
        self.state().remote_allowed = Some(message_id);
        let _ = ui::set_visible(&self.widgets.remote_panel, false);
        self.render_body(message_id);
    }

    /// Show or hide the find bar (F3).
    fn toggle_find_bar(self: &Rc<Self>) {
        if self.find_open.get() {
            self.hide_find_bar();
        } else {
            self.show_find_bar();
        }
    }

    /// Open the find bar. Only the HTML reader can be searched; the
    /// plain-text view has no search support.
    fn show_find_bar(self: &Rc<Self>) {
        if !self.html_mode.load(Ordering::Relaxed) {
            self.show_banner("Find works in the HTML view of a message.");
            return;
        }
        self.find_open.set(true);
        let _ = ui::set_visible(&self.widgets.find_bar, true);
        if let Ok(element) = self.widgets.find_entry.cast::<IUIElement>() {
            let _ = element.Focus(mailin_winui_sys::FocusState::Programmatic);
        }
    }

    /// Close the find bar and drop the match highlights.
    fn hide_find_bar(&self) {
        let was_open = self.find_open.replace(false);
        let _ = ui::set_visible(&self.widgets.find_bar, false);
        let _ = self.widgets.find_status.SetText("");
        if was_open {
            self.find_clear();
        }
    }

    /// Search the open message and highlight every match.
    fn find_in_message(&self, query: &str) {
        if query.trim().is_empty() {
            self.find_clear();
            return;
        }
        let script = format!(
            "__mailinFind({});",
            serde_json::to_string(query).unwrap_or_else(|_| "\"\"".to_owned())
        );
        if let Err(error) = self.widgets.body_html.ExecuteScriptAsync(&script) {
            tracing::warn!(%error, "could not run the find script");
        }
    }

    /// Move to the next (delta = 1) or previous (delta = -1) match.
    fn find_step(&self, delta: i32) {
        let script = format!("__mailinFindStep({delta});");
        if let Err(error) = self.widgets.body_html.ExecuteScriptAsync(&script) {
            tracing::warn!(%error, "could not run the find script");
        }
    }

    /// Remove the match highlights from the reader.
    fn find_clear(&self) {
        if let Err(error) = self
            .widgets
            .body_html
            .ExecuteScriptAsync("__mailinFindClear();")
        {
            tracing::warn!(%error, "could not clear the find highlights");
        }
    }

    fn render_body(self: &Rc<Self>, message_id: MessageId) {
        let html_mode = self.html_mode.load(Ordering::Relaxed);
        // A new message replaces the reader content: the previous search
        // and its highlights belong to the old document.
        self.hide_find_bar();
        let _ = ui::set_visible(&self.widgets.body_plain, false);
        let _ = ui::set_visible(&self.widgets.body_html, false);
        let _ = ui::set_visible(&self.widgets.remote_panel, false);
        // M4-D: the inline-image notice is recomputed for every message.
        let _ = ui::set_visible(&self.widgets.body_notice, false);

        // OpenPGP messages are unwrapped on demand.
        if let Ok(Some(pgp)) = self.app.mailin.pgp_mime(message_id) {
            if self.pgp_shown.load(Ordering::Relaxed) {
                self.decrypt_pgp_body(message_id);
                return;
            }
            let encrypted = pgp.kind == mailin_core::PgpMimeKind::Encrypted;
            let _ = self.widgets.pgp_status.SetText(if encrypted {
                "This message is encrypted with OpenPGP. Decrypt it to read the content."
            } else {
                "This message is signed with OpenPGP. Verify it to check the signature and read the content."
            });
            let _ = ui::set_button_label(
                &self.widgets.pgp_action,
                if encrypted { "Decrypt" } else { "Verify" },
            );
            let _ = ui::set_enabled(&self.widgets.pgp_action, true);
            let _ = ui::set_visible(&self.widgets.pgp_panel, true);
            let _ = ui::set_enabled(&self.widgets.html_button, false);
            return;
        }
        let _ = ui::set_visible(&self.widgets.pgp_panel, false);

        let Ok(body) = self.app.mailin.message_body(message_id) else {
            let _ = self
                .widgets
                .body_text
                .SetText("Could not read this message.");
            let _ = ui::set_visible(&self.widgets.body_plain, true);
            return;
        };
        match body {
            Some((text, html)) => {
                let has_text = text.as_deref().is_some_and(|text| !text.trim().is_empty());
                let has_html = html.as_deref().is_some_and(|html| !html.trim().is_empty());
                let want_html = has_html && html_mode;

                let _ = ui::set_enabled(&self.widgets.html_button, has_html);
                let label = if want_html {
                    "Show plain text"
                } else {
                    "Show HTML"
                };
                let _ = ui::set_button_label(&self.widgets.html_button, label);

                if want_html {
                    let html_body = html.as_deref().unwrap_or_default();
                    // Determine sender domain for per-sender trust check
                    let sender_domain = self
                        .header_for(message_id)
                        .and_then(|header| header.from_domain().map(str::to_owned));
                    let trusted = sender_domain
                        .as_deref()
                        .is_some_and(|domain| self.sender_domain_allowed(message_id, domain));
                    let allow_remote = self.app.config().ui.remote_content_enabled
                        || self.state().remote_allowed == Some(message_id)
                        || trusted;
                    let images = self.inline_images(message_id);
                    let (document, nonce) =
                        html::document_with_nonce(html_body, allow_remote, &images);
                    // The find-in-message script is appended after
                    // sanitizing, so it never runs message content.
                    let document = inject_find_script(&document, &nonce);
                    let _ = self.widgets.body_html.NavigateToString(&document);
                    let _ = ui::set_visible(&self.widgets.body_html, true);
                    // M4-D: report inline images whose `cid:` part is missing.
                    let unresolved = mailin_core::cid::references(&document);
                    if !unresolved.is_empty() {
                        let _ = self.widgets.body_notice.SetText(&format!(
                            "{} couldn't be loaded.",
                            mailin_core::plural(unresolved.len(), "inline image", "inline images")
                        ));
                        let _ = ui::set_visible(&self.widgets.body_notice, true);
                    }
                    if !allow_remote && html::has_remote_content(html_body) {
                        // Show/hide trust button based on whether we have a domain
                        match sender_domain {
                            Some(domain) => {
                                let _ = ui::set_button_label(
                                    &self.widgets.remote_trust,
                                    &format!("Always allow @{domain}"),
                                );
                                let _ = ui::set_visible(&self.widgets.remote_trust, true);
                            }
                            None => {
                                let _ = ui::set_visible(&self.widgets.remote_trust, false);
                            }
                        }
                        let _ = ui::set_visible(&self.widgets.remote_panel, true);
                    }
                } else if has_text {
                    let _ = self
                        .widgets
                        .body_text
                        .SetText(text.as_deref().unwrap_or_default());
                    let _ = ui::set_visible(&self.widgets.body_plain, true);
                } else if has_html {
                    let _ = self.widgets.body_text.SetText(
                        "This message only provides an HTML body. Use the HTML button to show it.",
                    );
                    let _ = ui::set_visible(&self.widgets.body_plain, true);
                } else {
                    let _ = self
                        .widgets
                        .body_text
                        .SetText("This message has no readable body.");
                    let _ = ui::set_visible(&self.widgets.body_plain, true);
                }
            }
            None => {
                let fetched = self
                    .app
                    .mailin
                    .message(message_id)
                    .ok()
                    .flatten()
                    .is_some_and(|message| message.body_fetched);
                if fetched {
                    let _ = self
                        .widgets
                        .body_text
                        .SetText("This message has no readable body.");
                } else {
                    let _ = self.widgets.body_text.SetText("Loading message…");
                    self.app.engine.fetch_body(message_id);
                }
                let _ = ui::set_visible(&self.widgets.body_plain, true);
            }
        }
    }

    /// Decrypt or verify the selected message and show the unwrapped body.
    fn decrypt_pgp_body(self: &Rc<Self>, message_id: MessageId) {
        let html_mode = self.html_mode.load(Ordering::Relaxed);
        let _ = ui::set_enabled(&self.widgets.pgp_action, false);
        match self.app.mailin.decrypted_body(message_id) {
            Ok((text, html, status)) => {
                self.pgp_shown.store(true, Ordering::Relaxed);
                let _ = self
                    .widgets
                    .pgp_status
                    .SetText(&format!("OpenPGP signature: {}", signature_label(status)));
                let _ = ui::set_visible(&self.widgets.pgp_action, false);

                let has_text = text.as_deref().is_some_and(|text| !text.trim().is_empty());
                let has_html = html.as_deref().is_some_and(|html| !html.trim().is_empty());
                let want_html = has_html && html_mode;
                let _ = ui::set_enabled(&self.widgets.html_button, has_html);
                let _ = ui::set_button_label(
                    &self.widgets.html_button,
                    if want_html {
                        "Show plain text"
                    } else {
                        "Show HTML"
                    },
                );

                if want_html {
                    let html_body = html.as_deref().unwrap_or_default();
                    let document = html::document(html_body, false, &[]);
                    let _ = self.widgets.body_html.NavigateToString(&document);
                    let _ = ui::set_visible(&self.widgets.body_html, true);
                } else if has_text {
                    let _ = self
                        .widgets
                        .body_text
                        .SetText(text.as_deref().unwrap_or_default());
                    let _ = ui::set_visible(&self.widgets.body_plain, true);
                } else if has_html {
                    let _ = self.widgets.body_text.SetText(
                        "This message only provides an HTML body. Use the HTML button to show it.",
                    );
                    let _ = ui::set_visible(&self.widgets.body_plain, true);
                } else {
                    let _ = self
                        .widgets
                        .body_text
                        .SetText("The decrypted message has no readable body.");
                    let _ = ui::set_visible(&self.widgets.body_plain, true);
                }
            }
            Err(error) => {
                let _ = self
                    .widgets
                    .pgp_status
                    .SetText(&format!("Could not open the message: {error}"));
                let _ = ui::set_enabled(&self.widgets.pgp_action, true);
            }
        }
    }

    /// `cid:` images from inline attachment data, ready for the HTML viewer.
    fn inline_images(&self, message_id: MessageId) -> Vec<(String, String)> {
        let attachments = self
            .app
            .mailin
            .list_attachments(message_id)
            .unwrap_or_default();
        attachments
            .into_iter()
            .filter(|attachment| attachment.is_inline)
            .filter_map(|attachment| {
                let content_id = attachment.content_id?;
                let data = self
                    .app
                    .mailin
                    .attachment(message_id, &attachment.part_id)
                    .ok()
                    .flatten()?
                    .data?;
                Some((content_id, html::data_url(&attachment.mime_type, &data)))
            })
            .collect()
    }

    fn render_attachments(self: &Rc<Self>, message_id: MessageId) {
        self.attachment_events.replace();
        let _ = ui::clear(&self.widgets.attachments_panel);
        let attachments = self
            .app
            .mailin
            .list_attachments(message_id)
            .unwrap_or_default();
        let visible: Vec<_> = attachments
            .into_iter()
            .filter(|attachment| !attachment.is_inline)
            .collect();

        // "Download all" button when multiple attachments
        if visible.len() > 1
            && let Ok(download_all_row) = ui::stack(Orientation::Horizontal, 8.0)
        {
            let build_download_all = || -> anyhow::Result<()> {
                ui::margin_all(&download_all_row, 4.0)?;
                let download_all = ui::button(
                    "Download all",
                    Some("Download all"),
                    Some("Download all attachments"),
                )?;
                let this = Rc::clone(self);
                let mid = message_id;
                let visible_clone = visible.clone();
                let revoker = ui::on_click(&download_all, move || {
                    // One folder for the whole batch, like the GTK client:
                    // a dialog per attachment would be a wall of dialogs.
                    let Some(dir) = platform::pick_folder("Save attachments to…") else {
                        return;
                    };
                    this.download_all_to(mid, &visible_clone, dir);
                })?;
                self.attachment_events.keep(revoker);
                ui::append(&download_all_row, &download_all)?;
                let _ = ui::append(&self.widgets.attachments_panel, &download_all_row);
                Ok(())
            };
            if let Err(error) = build_download_all() {
                tracing::warn!(%error, "could not build the download-all attachment row");
            }
        }

        for attachment in &visible {
            if let Ok(row) = self.attachment_row(message_id, attachment.clone()) {
                let _ = ui::append(&self.widgets.attachments_panel, &row);
            }
        }
        let _ = ui::set_visible(&self.widgets.attachments_panel, !visible.is_empty());
    }

    fn attachment_row(
        self: &Rc<Self>,
        message_id: MessageId,
        attachment: AttachmentMeta,
    ) -> Result<Grid> {
        let is_image = attachment.mime_type.starts_with("image/");
        let is_pdf = attachment.mime_type == "application/pdf";
        let is_large = attachment.size.map(|s| s > 40_000_000).unwrap_or(false);

        let row = ui::grid_row(&[
            (GridUnitType::Auto, 0.0),
            (GridUnitType::Star, 1.0),
            (GridUnitType::Auto, 0.0),
            (GridUnitType::Auto, 0.0),
            (GridUnitType::Auto, 0.0),
        ])?;
        ui::margin_all(&row, 4.0)?;

        // Preview for images and PDFs
        if (is_image || is_pdf)
            && let Ok(preview) = self.attachment_preview(message_id, attachment.clone())
        {
            ui::append(&row, &preview)?;
        }

        let name = ui::text(&attachment.display_name())?;
        ui::set_column(&name, 1)?;
        ui::append(&row, &name)?;

        if let Some(size) = attachment.size {
            let size_text = format::file_size(size);
            let size_block = ui::text(&size_text)?;
            if is_large {
                let _ = size_block
                    .SetForeground(&ui::solid_brush(design_tokens::Colors::default().error)?);
            }
            ui::set_column(&size_block, 2)?;
            ui::append(&row, &size_block)?;
        }

        if is_large {
            let warning = ui::text("⚠ Large file")?;
            let _ =
                warning.SetForeground(&ui::solid_brush(design_tokens::Colors::default().error)?);
            ui::set_column(&warning, 3)?;
            ui::append(&row, &warning)?;
        }

        let save = ui::button(
            "Save",
            Some(&format!("Save {}", attachment.display_name())),
            Some(&format!("Save attachment {}", attachment.display_name())),
        )?;
        let this = Rc::clone(self);
        let attachment = attachment.clone();
        let revoker = ui::on_click(&save, move || {
            this.save_attachment(message_id, attachment.clone())
        })?;
        self.attachment_events.keep(revoker);
        ui::set_column(&save, 4)?;
        ui::append(&row, &save)?;
        Ok(row)
    }

    fn attachment_preview(
        self: &Rc<Self>,
        message_id: MessageId,
        attachment: AttachmentMeta,
    ) -> Result<StackPanel> {
        let container = ui::stack(Orientation::Vertical, 2.0)?;
        ui::min_width(&container, 60.0)?;
        ui::min_height(&container, 60.0)?;

        let is_image = attachment.mime_type.starts_with("image/");
        let is_pdf = attachment.mime_type == "application/pdf";

        if is_image {
            // Image preview - show thumbnail
            if let Ok(Some(data)) = self.app.mailin.attachment(message_id, &attachment.part_id)
                && let Some(bytes) = data.data
                && let Ok(bitmap) = Self::bytes_to_bitmap(&bytes)
            {
                let image =
                    mailin_winui_sys::activate::<mailin_winui_sys::Image, mailin_winui_sys::Image>(
                    )?;
                image.SetSource(&bitmap)?;
                image.SetStretch(mailin_winui_sys::Stretch::Uniform)?;
                // `MaxWidth`/`MaxHeight` live on `IFrameworkElement`,
                // one interface up from the image's primary interface.
                if let Ok(element) = image.cast::<IFrameworkElement>() {
                    element.SetMaxWidth(80.0)?;
                    element.SetMaxHeight(80.0)?;
                }
                ui::append(&container, &image)?;
            }
        } else if is_pdf {
            // PDF preview - show icon with page count
            let pdf_icon = ui::text("📄")?;
            pdf_icon.SetFontSize(32.0)?;
            ui::append(&container, &pdf_icon)?;
            let pdf_label = ui::text("PDF")?;
            pdf_label.SetFontSize(10.0)?;
            ui::append(&container, &pdf_label)?;
        }

        Ok(container)
    }

    fn bytes_to_bitmap(bytes: &[u8]) -> Result<mailin_winui_sys::BitmapImage> {
        use mailin_winui_sys::{
            BitmapImage, IBitmapSource, IOutputStream, InMemoryRandomAccessStream,
        };
        use windows_core::Interface;

        // The image bytes go straight into an in-memory stream: the write
        // side of `IRandomAccessStream` is `IOutputStream`.
        let stream =
            mailin_winui_sys::activate::<InMemoryRandomAccessStream, InMemoryRandomAccessStream>()?;
        let output: IOutputStream = stream.cast()?;
        // `IOutputStream` only offers asynchronous writes; `DataWriter` is
        // the synchronous writer on top of it.
        let writer = mailin_winui_sys::DataWriter::CreateDataWriter(&output)?;
        writer.WriteBytes(bytes)?;
        // Detaching flushes the bytes into the underlying stream.
        let _ = writer.DetachStream()?;
        stream.Seek(0)?;

        let bitmap = mailin_winui_sys::activate::<BitmapImage, BitmapImage>()?;
        let source: IBitmapSource = bitmap.cast()?;
        source.SetSource(&stream)?;
        Ok(bitmap)
    }

    fn save_attachment(self: &Rc<Self>, message_id: MessageId, attachment: AttachmentMeta) {
        let result = self.app.mailin.attachment(message_id, &attachment.part_id);
        match result {
            Ok(Some(data)) => match data.data {
                Some(bytes) => self.write_attachment(&attachment, bytes),
                None => self.request_attachment(message_id, attachment),
            },
            Ok(None) => self.request_attachment(message_id, attachment),
            Err(error) => {
                self.show_error(&format!("Could not read the attachment: {error}"));
            }
        }
    }

    fn request_attachment(&self, message_id: MessageId, attachment: AttachmentMeta) {
        self.state().pending_attachments.push(PendingAttachment {
            message_id,
            attachment,
            target_dir: None,
        });
        self.app.engine.refresh_body(message_id);
        self.show_banner("Downloading attachment…");
    }

    /// Queue an attachment whose bytes are not cached yet for a folder
    /// chosen by the user (the "Download all" flow).
    fn request_attachment_to(
        &self,
        message_id: MessageId,
        attachment: AttachmentMeta,
        dir: std::path::PathBuf,
    ) {
        self.state().pending_attachments.push(PendingAttachment {
            message_id,
            attachment,
            target_dir: Some(dir),
        });
        self.app.engine.refresh_body(message_id);
    }

    fn resolve_pending_attachment(&self, message_id: MessageId) {
        // Every queued attachment of this message is written now; a batch
        // download queues one entry per attachment.
        let pending = {
            let mut state = self.state();
            let mut resolved = Vec::new();
            let mut rest = Vec::new();
            for entry in state.pending_attachments.drain(..) {
                if entry.message_id == message_id {
                    resolved.push(entry);
                } else {
                    rest.push(entry);
                }
            }
            state.pending_attachments = rest;
            resolved
        };
        for pending in pending {
            match self
                .app
                .mailin
                .attachment(message_id, &pending.attachment.part_id)
                .ok()
                .flatten()
                .and_then(|data| data.data)
            {
                Some(bytes) => match pending.target_dir {
                    Some(dir) => self.write_attachment_to(&pending.attachment, bytes, &dir),
                    None => self.write_attachment(&pending.attachment, bytes),
                },
                None => {
                    self.show_error("Could not load the attachment; it may no longer be available.")
                }
            }
        }
    }

    fn write_attachment(&self, attachment: &AttachmentMeta, bytes: Vec<u8>) {
        let Some(path) = platform::save_file("Save attachment", &attachment.display_name()) else {
            return;
        };
        match platform::save_attachment(&path, &bytes) {
            Ok(()) => self.show_banner("Attachment saved"),
            Err(message) => self.show_error(&message),
        }
    }

    /// Write an attachment into a folder the user picked earlier.
    fn write_attachment_to(
        &self,
        attachment: &AttachmentMeta,
        bytes: Vec<u8>,
        dir: &std::path::Path,
    ) {
        let path = dir.join(crate::platform::safe_file_name(&attachment.display_name()));
        match platform::save_attachment(&path, &bytes) {
            Ok(()) => self.show_banner(&format!(
                "Saved {}",
                crate::platform::safe_file_name(&attachment.display_name())
            )),
            Err(message) => self.show_error(&message),
        }
    }

    /// Save every attachment of a message into one folder. Attachments whose
    /// bytes are not cached yet are queued and written when they arrive;
    /// the failures are reported together.
    fn download_all_to(
        self: &Rc<Self>,
        message_id: MessageId,
        attachments: &[AttachmentMeta],
        dir: std::path::PathBuf,
    ) {
        let total = attachments.len();
        let mut saved = 0usize;
        let mut queued = 0usize;
        let mut failures: Vec<String> = Vec::new();
        for attachment in attachments {
            let name = crate::platform::safe_file_name(&attachment.display_name());
            match self.app.mailin.attachment(message_id, &attachment.part_id) {
                Ok(Some(data)) => match data.data {
                    Some(bytes) => match platform::save_attachment(&dir.join(&name), &bytes) {
                        Ok(()) => saved += 1,
                        Err(error) => failures.push(format!("{name}: {error}")),
                    },
                    None => {
                        queued += 1;
                        self.request_attachment_to(message_id, attachment.clone(), dir.clone());
                    }
                },
                Ok(None) => {
                    queued += 1;
                    self.request_attachment_to(message_id, attachment.clone(), dir.clone());
                }
                Err(error) => failures.push(format!("{name}: {error}")),
            }
        }
        let mut message = if queued > 0 {
            format!("Saved {saved} of {total}; downloading {queued} more…")
        } else if failures.is_empty() {
            format!(
                "Saved {}",
                mailin_core::plural(saved, "attachment", "attachments")
            )
        } else {
            format!(
                "Saved {saved}, couldn't save {}",
                mailin_core::plural(failures.len(), "attachment", "attachments")
            )
        };
        if let Some(first) = failures.first() {
            message.push_str(&format!(" ({first})"));
        }
        self.show_banner(&message);
    }

    fn update_actions(&self, message: &MessageHeader) {
        let seen = message.is_seen();
        let flagged = message.is_flagged();
        let _ = ui::set_button_label(
            &self.widgets.read_button,
            if seen { "Mark unread" } else { "Mark read" },
        );
        let _ = ui::set_button_label(
            &self.widgets.flag_button,
            if flagged { "Unstar" } else { "Star" },
        );
    }

    fn show_reader_empty(&self) {
        let _ = ui::set_visible(&self.widgets.reader_empty, true);
        let _ = ui::set_visible(&self.widgets.reader_content, false);
        self.reader_open.set(false);
        self.apply_pane_layout();
    }

    /// Re-apply the single-pane/three-pane layout after a selection or resize.
    fn apply_pane_layout(&self) {
        let widgets = &self.widgets;
        let width = self.window_width.get();
        let _ = apply_pane_columns(
            width < BREAKPOINT_MOBILE,
            width < BREAKPOINT_TABLET,
            self.reader_open.get(),
            self.sidebar_open.get(),
            &widgets.sidebar_pane,
            &widgets.list_pane,
            &widgets.reader_host,
            &widgets.sidebar_column,
            &widgets.list_column,
            &widgets.reader_column,
            &widgets.back_button,
        );
    }

    /// Leaving the single-pane reader returns to the message list.
    fn close_reader(self: &Rc<Self>) {
        {
            let mut state = self.state();
            state.selection.message = None;
        }
        self.show_reader_empty();
    }

    fn selected_message(&self) -> Option<MessageHeader> {
        let id = self.state().selection.message?;
        self.app.mailin.message(id).ok().flatten()
    }

    fn toggle_seen(&self) {
        let Some(message) = self.selected_message() else {
            // A7: tell the user why nothing happened instead of a silent no-op.
            self.show_banner("Select a message first.");
            return;
        };
        if message.is_seen() {
            self.app
                .engine
                .set_flags(message.id, Vec::new(), vec!["\\Seen".to_owned()]);
        } else {
            self.app
                .engine
                .set_flags(message.id, vec!["\\Seen".to_owned()], Vec::new());
        }
    }

    fn toggle_flagged(&self) {
        let Some(message) = self.selected_message() else {
            // A7: tell the user why nothing happened instead of a silent no-op.
            self.show_banner("Select a message first.");
            return;
        };
        if message.is_flagged() {
            self.app
                .engine
                .set_flags(message.id, Vec::new(), vec!["\\Flagged".to_owned()]);
        } else {
            self.app
                .engine
                .set_flags(message.id, vec!["\\Flagged".to_owned()], Vec::new());
        }
    }

    fn archive_selected(&self) {
        let Some(message) = self.selected_message() else {
            // A7: tell the user why nothing happened instead of a silent no-op.
            self.show_banner("Select a message first.");
            return;
        };
        let ids = vec![message.id];
        let pairs = self.undo_pairs(&ids);
        self.app.engine.archive_messages(&ids);
        self.show_undo_banner("Archived 1 message", pairs);
    }

    fn delete_selected(self: &Rc<Self>) {
        let Some(message) = self.selected_message() else {
            // A7: tell the user why nothing happened instead of a silent no-op.
            self.show_banner("Select a message first.");
            return;
        };
        let ids = vec![message.id];
        if self.current_folder_is_trash() {
            let this = Rc::clone(self);
            self.confirm_destructive(
                "Delete this message permanently?",
                Self::PERMANENT_DELETE_DETAIL,
                "Delete",
                move || {
                    this.app.engine.permanently_delete_messages(&ids);
                    this.show_banner("Deleting permanently…");
                },
            );
            return;
        }
        let pairs = self.undo_pairs(&ids);
        self.app.engine.delete_messages(&ids);
        self.show_undo_banner("Moved 1 message to Trash", pairs);
    }

    fn mark_selected_junk(&self, junk: bool) {
        let Some(message) = self.selected_message() else {
            // A7: tell the user why nothing happened instead of a silent no-op.
            self.show_banner("Select a message first.");
            return;
        };
        let ids = vec![message.id];
        let pairs = self.undo_pairs(&ids);
        self.app.engine.mark_messages_junk(&ids, junk);
        self.show_undo_banner(
            if junk {
                "Marked 1 message as Junk"
            } else {
                "Moved 1 message to Inbox"
            },
            pairs,
        );
    }

    /// The ids an accelerator acts on: everything ticked, or the keyboard
    /// cursor when nothing is ticked, or the open reader message.
    fn action_ids(&self) -> Vec<MessageId> {
        let state = self.state();
        if !state.selected.is_empty() {
            return state.selected.iter().copied().collect();
        }
        if let Some(focus) = state.focus {
            return vec![focus];
        }
        state.selection.message.into_iter().collect()
    }

    /// Untick every row, leaving the keyboard cursor alone. Accelerator
    /// actions call this after the engine acks the command; the row rebuild
    /// that follows re-syncs the checkboxes anyway.
    fn clear_tick(&self) {
        {
            let mut state = self.state();
            state.selected.clear();
        }
        self.checkboxes.borrow_mut().clear();
        self.checkboxes_by_id.borrow_mut().clear();
        self.update_bulk_bar();
    }

    fn plural_messages(count: usize) -> String {
        mailin_core::plural(count, "message", "messages")
    }

    fn archive_ids(&self, ids: &[MessageId]) {
        if ids.is_empty() {
            return;
        }
        let count = ids.len();
        let pairs = self.undo_pairs(ids);
        self.app.engine.archive_messages(ids);
        let text = if count == 1 {
            "Archived 1 message".to_owned()
        } else {
            format!("Archived {}", Self::plural_messages(count))
        };
        self.show_undo_banner(&text, pairs);
        self.clear_tick();
    }

    fn delete_ids(self: &Rc<Self>, ids: &[MessageId]) {
        if ids.is_empty() {
            return;
        }
        let count = ids.len();
        if self.current_folder_is_trash() {
            let ids = ids.to_vec();
            let this = Rc::clone(self);
            self.confirm_destructive(
                &format!("Delete {} permanently?", Self::plural_messages(count)),
                Self::PERMANENT_DELETE_DETAIL,
                "Delete",
                move || {
                    this.app.engine.permanently_delete_messages(&ids);
                    this.show_banner(&format!(
                        "Deleted {} permanently",
                        MainWindow::plural_messages(count)
                    ));
                    this.clear_tick();
                },
            );
            return;
        }
        let pairs = self.undo_pairs(ids);
        self.app.engine.delete_messages(ids);
        let text = if count == 1 {
            "Moved 1 message to Trash".to_owned()
        } else {
            format!("Moved {} to Trash", Self::plural_messages(count))
        };
        self.show_undo_banner(&text, pairs);
        self.clear_tick();
    }

    fn permanently_delete_ids(self: &Rc<Self>, ids: &[MessageId]) {
        if ids.is_empty() {
            return;
        }
        let ids = ids.to_vec();
        let count = ids.len();
        let this = Rc::clone(self);
        self.confirm_destructive(
            &format!("Delete {} permanently?", Self::plural_messages(count)),
            Self::PERMANENT_DELETE_DETAIL,
            "Delete",
            move || {
                this.app.engine.permanently_delete_messages(&ids);
                this.show_banner(&format!(
                    "Deleted {} permanently",
                    MainWindow::plural_messages(count)
                ));
                this.clear_tick();
            },
        );
    }

    fn junk_ids(&self, ids: &[MessageId], junk: bool) {
        if ids.is_empty() {
            return;
        }
        let count = ids.len();
        let pairs = self.undo_pairs(ids);
        self.app.engine.mark_messages_junk(ids, junk);
        let text = if junk {
            if count == 1 {
                "Marked 1 message as Junk".to_owned()
            } else {
                format!("Marked {} as Junk", Self::plural_messages(count))
            }
        } else if count == 1 {
            "Moved 1 message to Inbox".to_owned()
        } else {
            format!("Moved {} to Inbox", Self::plural_messages(count))
        };
        self.show_undo_banner(&text, pairs);
        self.clear_tick();
    }

    /// Run a quick action on a specific message (from hover/swipe).
    fn run_quick_action(
        self: &Rc<Self>,
        action: mailin_core::config::QuickAction,
        message_id: MessageId,
    ) {
        use mailin_core::config::QuickAction;
        let ids = vec![message_id];
        match action {
            QuickAction::Archive => {
                let pairs = self.undo_pairs(&ids);
                self.app.engine.archive_messages(&ids);
                self.show_undo_banner("Archived 1 message", pairs);
            }
            QuickAction::Delete => {
                if self.current_folder_is_trash() {
                    let this = Rc::clone(self);
                    self.confirm_destructive(
                        "Delete this message permanently?",
                        Self::PERMANENT_DELETE_DETAIL,
                        "Delete",
                        move || {
                            this.app.engine.permanently_delete_messages(&ids);
                            this.show_banner("Deleting permanently…");
                        },
                    );
                    return;
                }
                let pairs = self.undo_pairs(&ids);
                self.app.engine.delete_messages(&ids);
                self.show_undo_banner("Moved 1 message to Trash", pairs);
            }
            QuickAction::Junk => {
                let pairs = self.undo_pairs(&ids);
                self.app.engine.mark_messages_junk(&ids, true);
                self.show_undo_banner("Marked 1 message as Junk", pairs);
            }
            QuickAction::Flag => {
                self.app
                    .engine
                    .bulk_set_flags(&ids, vec!["\\Flagged".to_owned()], Vec::new());
            }
            QuickAction::Unflag => {
                self.app
                    .engine
                    .bulk_set_flags(&ids, Vec::new(), vec!["\\Flagged".to_owned()]);
            }
            QuickAction::MarkRead => {
                self.app
                    .engine
                    .bulk_set_flags(&ids, vec!["\\Seen".to_owned()], Vec::new());
            }
            QuickAction::MarkUnread => {
                self.app
                    .engine
                    .bulk_set_flags(&ids, Vec::new(), vec!["\\Seen".to_owned()]);
            }
        }
    }

    /// Handle "Mark as read" action from a notification.
    ///
    /// `ids` are the message IDs the toast was about; when it is empty the
    /// action falls back to the account's unread inbox messages.
    fn notification_mark_read(&self, account_id: AccountId, ids: Vec<MessageId>) {
        if ids.is_empty() {
            // An empty id list means the toast arguments were truncated or
            // malformed. Acting on "every unread message" instead would
            // touch mail the user never saw in the notification.
            tracing::warn!(%account_id, "the toast carried no message ids; nothing marked");
            return;
        }
        self.app
            .engine
            .bulk_set_flags(&ids, vec!["\\Seen".to_owned()], Vec::new());
        self.show_banner("Marked as read");
    }

    /// Handle "Archive" action from a notification.
    fn notification_archive(&self, account_id: AccountId, ids: Vec<MessageId>) {
        if ids.is_empty() {
            // See `notification_mark_read`: an empty list never means "all".
            tracing::warn!(%account_id, "the toast carried no message ids; nothing archived");
            return;
        }
        self.app.engine.archive_messages(&ids);
        self.show_banner("Archiving…");
    }

    /// Handle the "Open" action from a notification: bring the window
    /// forward, switch to the account the toast was about and show the
    /// newest message it mentioned.
    fn notification_open(self: &Rc<Self>, account_id: AccountId, ids: Vec<MessageId>) {
        let _ = self.widgets.window.Activate();
        if self.state().selection.account != Some(account_id) {
            self.select_account(account_id);
        }
        let Some(message_id) = ids.first().copied() else {
            // Nothing specific to open: the inbox of the selected account is
            // on screen.
            return;
        };
        let Ok(Some(header)) = self.app.mailin.message(message_id) else {
            self.show_error("Could not open the message");
            return;
        };
        self.open_message(header);
    }

    // --------------------------------------------------------- bulk actions

    /// Record or drop a row's tick and refresh the bulk bar.
    ///
    /// Called from the row checkbox handlers; the state lock is released
    /// before the bar is updated because `update_bulk_bar` re-locks it.
    fn set_selected(&self, id: MessageId, selected: bool) {
        {
            let mut state = self.state();
            if selected {
                state.selected.insert(id);
            } else {
                state.selected.remove(&id);
            }
        }
        self.update_bulk_bar();
    }

    /// Show row checkboxes only in multi-select mode. Toggling the mode also
    /// controls their tab stops, so the default list is not twice as long for
    /// keyboard users.
    fn apply_selection_mode(&self) {
        let mode = self.selection_mode.get();
        let _ = ui::set_button_label(
            &self.widgets.select_button,
            if mode { "Done" } else { "Select" },
        );
        let _ = ui::set_visible(&self.widgets.select_button, true);
        for checkbox in self.checkboxes.borrow().iter() {
            let _ = ui::set_visible(checkbox, mode);
            if let Ok(element) = checkbox.cast::<IUIElement>() {
                let _ = element.SetIsTabStop(mode);
            }
        }
        self.update_bulk_bar();
    }

    fn toggle_selection_mode(self: &Rc<Self>) {
        let mode = !self.selection_mode.get();
        self.selection_mode.set(mode);
        if !mode {
            self.state().selected.clear();
            for checkbox in self.checkboxes.borrow().iter() {
                if let Ok(toggle) = checkbox.cast::<IToggleButton>() {
                    let _ = toggle.SetIsChecked(Some(false));
                }
            }
        }
        self.apply_selection_mode();
    }

    /// Show or hide the bulk action bar for the current selection.
    fn update_bulk_bar(&self) {
        let count = self.state().selected.len();
        let _ = self
            .widgets
            .bulk_count
            .SetText(&format!("{count} selected"));
        let visible = count > 0 || self.selection_mode.get();
        let _ = ui::set_visible(&self.widgets.bulk_bar, visible);
        if !visible {
            // Park the dropdown on its placeholder so the next selection
            // starts from a clean slate. Re-entry sees index 0 and returns.
            ui::select_index(&self.widgets.bulk_actions, 0);
        }
    }

    /// The ids of the ticked rows, in list order.
    fn selected_ids(&self) -> Vec<MessageId> {
        let state = self.state();
        state
            .messages
            .iter()
            .filter(|message| state.selected.contains(&message.id))
            .map(|message| message.id)
            .collect()
    }

    fn bulk_mark_seen(&self, seen: bool) {
        let ids = self.selected_ids();
        if ids.is_empty() {
            return;
        }
        if seen {
            self.app
                .engine
                .bulk_set_flags(&ids, vec!["\\Seen".to_owned()], Vec::new());
        } else {
            self.app
                .engine
                .bulk_set_flags(&ids, Vec::new(), vec!["\\Seen".to_owned()]);
        }
    }

    fn bulk_mark_flagged(&self, flagged: bool) {
        let ids = self.selected_ids();
        if ids.is_empty() {
            return;
        }
        if flagged {
            self.app
                .engine
                .bulk_set_flags(&ids, vec!["\\Flagged".to_owned()], Vec::new());
        } else {
            self.app
                .engine
                .bulk_set_flags(&ids, Vec::new(), vec!["\\Flagged".to_owned()]);
        }
    }

    fn bulk_archive(&self) {
        let ids = self.selected_ids();
        if ids.is_empty() {
            return;
        }
        let count = ids.len();
        let pairs = self.undo_pairs(&ids);
        self.app.engine.archive_messages(&ids);
        self.show_undo_banner(
            &format!(
                "Archived {}",
                mailin_core::plural(count, "message", "messages")
            ),
            pairs,
        );
        self.clear_bulk_selection();
    }

    fn bulk_delete(self: &Rc<Self>) {
        let ids = self.selected_ids();
        if ids.is_empty() {
            return;
        }
        let count = ids.len();
        if self.current_folder_is_trash() {
            let this = Rc::clone(self);
            self.confirm_destructive(
                &format!("Delete {} permanently?", Self::plural_messages(count)),
                Self::PERMANENT_DELETE_DETAIL,
                "Delete",
                move || {
                    this.app.engine.permanently_delete_messages(&ids);
                    this.show_banner(&format!(
                        "Deleted {} permanently",
                        MainWindow::plural_messages(count)
                    ));
                    this.clear_bulk_selection();
                },
            );
            return;
        }
        let pairs = self.undo_pairs(&ids);
        self.app.engine.delete_messages(&ids);
        self.show_undo_banner(
            &format!(
                "Moved {} to Trash",
                mailin_core::plural(count, "message", "messages")
            ),
            pairs,
        );
        self.clear_bulk_selection();
    }

    /// Ask for a destination folder and move the given messages there.
    fn move_ids(self: &Rc<Self>, ids: Vec<MessageId>) {
        if ids.is_empty() {
            return;
        }
        let folders = self.state().folders.clone();
        let exclude = self.state().selection.folder;
        let xaml_root = match ui::window_xaml_root(&self.widgets.window) {
            Ok(root) => root,
            Err(error) => {
                tracing::error!(%error, "could not get the window's XAML root");
                return;
            }
        };
        let app = Arc::clone(&self.app);
        let this = Rc::downgrade(self);
        let ids_clone = ids.clone();
        let picked = move |target: FolderId| {
            app.engine.move_messages(&ids, target);
            if let Some(this) = this.upgrade() {
                let count = ids_clone.len();
                let pairs = this.undo_pairs(&ids_clone);
                this.show_undo_banner(
                    &format!(
                        "Moved {}",
                        mailin_core::plural(count, "message", "messages")
                    ),
                    pairs,
                );
                this.clear_bulk_selection();
            }
        };
        if let Err(error) = move_dialog::show(&xaml_root, &self.events, &folders, exclude, picked) {
            self.show_error(&format!("Could not open the folder picker: {error:#}"));
        }
    }

    /// Ask for a destination folder and move every ticked row there.
    fn bulk_move(self: &Rc<Self>) {
        let ids = self.selected_ids();
        self.move_ids(ids);
    }

    /// Move a message to a folder without showing the undo banner (used for undo).
    /// Dispatch the action chosen in the bulk bar's dropdown.
    ///
    /// The dropdown is parked on its placeholder first; that fires
    /// `SelectionChanged` again, but the re-entrant call reads index 0 and
    /// returns immediately.
    fn run_bulk_action(self: &Rc<Self>) {
        let index = ui::selected_index(&self.widgets.bulk_actions);
        if index == 0 {
            return;
        }
        ui::select_index(&self.widgets.bulk_actions, 0);
        match index {
            1 => self.bulk_mark_seen(true),
            2 => self.bulk_mark_seen(false),
            3 => self.bulk_mark_flagged(true),
            4 => self.bulk_mark_flagged(false),
            5 => self.bulk_move(),
            6 => self.bulk_archive(),
            7 => self.bulk_delete(),
            8 => self.clear_bulk_selection(),
            _ => {}
        }
    }

    /// Tick every row currently in the list (Ctrl+A).
    fn select_all(&self) {
        let ids: BTreeSet<MessageId> = {
            let state = self.state();
            // The outbox pane shows entries, not messages; its stale message
            // list must not be ticked.
            if state.show_outbox {
                return;
            }
            state.messages.iter().map(|message| message.id).collect()
        };
        self.state().selected = ids;
        let checkboxes = self.checkboxes.borrow().clone();
        for checkbox in &checkboxes {
            if let Ok(toggle) = checkbox.cast::<IToggleButton>() {
                let _ = toggle.SetIsChecked(Some(true));
            }
        }
        self.update_bulk_bar();
    }

    /// Untick every row while keeping the rows themselves on screen
    /// (Escape, "Clear selection", and after archive/delete/move).
    fn clear_bulk_selection(&self) {
        self.state().selected.clear();
        let checkboxes = self.checkboxes.borrow().clone();
        for checkbox in &checkboxes {
            if let Ok(toggle) = checkbox.cast::<IToggleButton>() {
                let _ = toggle.SetIsChecked(Some(false));
            }
        }
        self.update_bulk_bar();
    }

    /// Forget the selection entirely, including the checkbox widgets; used
    /// when the list is replaced or the view switches to the outbox.
    fn reset_bulk_selection(&self) {
        // Drop any message-row bookkeeping the rows being torn down own:
        // the keyboard cursor, the focus visuals and the quick-action bars.
        {
            let mut state = self.state();
            state.selected.clear();
            state.focus = None;
        }
        self.checkboxes.borrow_mut().clear();
        self.checkboxes_by_id.borrow_mut().clear();
        self.rows_by_id.borrow_mut().clear();
        self.actions_by_id.borrow_mut().clear();
        self.update_bulk_bar();
    }

    /// The visible-list index of the keyboard cursor. Falls back to the
    /// last ticked row when the cursor has never been set, matching the
    /// behavior of the old ticked-set-driven navigation.
    fn focused_index(state: &State) -> Option<usize> {
        state
            .focus
            .and_then(|id| state.messages.iter().position(|m| m.id == id))
            .or_else(|| {
                state
                    .selected
                    .iter()
                    .last()
                    .and_then(|id| state.messages.iter().position(|m| m.id == *id))
            })
    }

    /// Move the keyboard cursor to the previous (Up) or next (Down) visible
    /// row. Moving the cursor does not tick anything.
    fn move_focus(&self, delta: i64) {
        let target = {
            let state = self.state();
            if state.show_outbox {
                return;
            }
            let len = state.messages.len();
            if len == 0 {
                return;
            }
            match Self::focused_index(&state) {
                None => 0,
                Some(index) => {
                    let moved = index as i64 + delta;
                    moved.clamp(0, len as i64 - 1) as usize
                }
            }
        };
        if let Some(id) = self.state().messages.get(target).map(|message| message.id) {
            self.set_focus(Some(id));
        }
    }

    /// Move the cursor to the previous message (Up arrow).
    fn select_previous_message(&self) {
        self.move_focus(-1);
    }

    /// Move the cursor to the next message (Down arrow).
    fn select_next_message(&self) {
        self.move_focus(1);
    }

    /// Toggle selection of the currently focused message (Space).
    fn toggle_current_selection(&self) {
        // Resolve the cursor row first and drop the state guard before the
        // mutation below: update_bulk_bar() locks `state` again, which would
        // deadlock if the guard were still held.
        let target = {
            let state = self.state();
            if state.show_outbox || state.messages.is_empty() {
                return;
            }
            let id = match state
                .focus
                .or_else(|| state.messages.first().map(|message| message.id))
            {
                Some(id) => id,
                None => return,
            };
            match state.messages.iter().position(|message| message.id == id) {
                Some(index) => (index, id, state.selected.contains(&id)),
                None => return,
            }
        };
        let (index, id, selected_before) = target;
        {
            let mut state = self.state();
            if selected_before {
                state.selected.remove(&id);
            } else {
                state.selected.insert(id);
            }
        }
        self.set_focus(Some(id));
        // Release the borrow before touching the control: `SetIsChecked`
        // raises an event that can rebuild the rows.
        let checkbox = {
            let checkboxes = self.checkboxes.borrow();
            checkboxes.get(index).cloned()
        };
        if let Some(checkbox) = checkbox
            && let Ok(toggle) = checkbox.cast::<IToggleButton>()
        {
            let _ = toggle.SetIsChecked(Some(!selected_before));
        }
        self.update_bulk_bar();
    }

    /// Open the currently focused message (Enter). Falls back to the
    /// ticked row when the cursor has never been set.
    fn open_selected_message(self: &Rc<Self>) {
        // Copy the target message out and drop the state guard first:
        // open_message() locks `state` again, which would deadlock here.
        let target = {
            let state = self.state();
            if state.show_outbox {
                None
            } else {
                state
                    .focus
                    .or_else(|| state.selected.iter().next().copied())
                    .and_then(|msg_id| state.messages.iter().find(|m| m.id == msg_id).cloned())
            }
        };
        if let Some(message) = target {
            self.open_message(message);
        }
    }

    // --------------------------------------------------------------- compose

    fn compose_reply(self: &Rc<Self>, all: bool) {
        let Some(message) = self.selected_message() else {
            // A7: tell the user why nothing happened instead of a silent no-op.
            self.show_banner("Select a message first.");
            return;
        };
        let Some(account_id) = self.state().selection.account else {
            self.show_banner("Select an account first.");
            return;
        };
        let Some(account) = self.app.mailin.account(&account_id).ok().flatten() else {
            self.show_error("The selected account is no longer available.");
            return;
        };
        let body = self
            .app
            .mailin
            .message_body(message.id)
            .ok()
            .flatten()
            .and_then(|(text, _)| text)
            .filter(|text| !text.trim().is_empty())
            .or_else(|| message.snippet.clone());
        let draft = if all {
            compose::reply_all(&account, &message, body.as_deref())
        } else {
            compose::reply(&account, &message, body.as_deref())
        };
        self.open_compose(draft);
    }

    fn compose_forward(self: &Rc<Self>) {
        let Some(message) = self.selected_message() else {
            // A7: tell the user why nothing happened instead of a silent no-op.
            self.show_banner("Select a message first.");
            return;
        };
        let Some(account_id) = self.state().selection.account else {
            self.show_banner("Select an account first.");
            return;
        };
        let Some(account) = self.app.mailin.account(&account_id).ok().flatten() else {
            self.show_error("The selected account is no longer available.");
            return;
        };
        let body = self
            .app
            .mailin
            .message_body(message.id)
            .ok()
            .flatten()
            .and_then(|(text, _)| text)
            .or_else(|| message.snippet.clone());
        let draft = compose::forward(&account, &message, body.as_deref());
        self.open_compose(draft);
    }

    /// Draft for a brand-new message: an empty body that already carries the
    /// selected account's signature, so the caret starts above it.
    fn new_draft(&self) -> OutgoingMessage {
        // Copy the account id out of the state first: the store read must not
        // run while the state is locked.
        let account_id = self.state().selection.account;
        let signature = account_id
            .and_then(|account_id| self.app.mailin.account(&account_id).ok().flatten())
            .map(|account| mailin_core::compose::signature_block(&account.signature))
            .unwrap_or_default();
        OutgoingMessage {
            body: signature,
            ..OutgoingMessage::default()
        }
    }

    fn open_compose(self: &Rc<Self>, draft: OutgoingMessage) {
        self.open_compose_checked(draft);
    }

    /// Open the composer and report whether it opened. Callers that move a
    /// message (the outbox "Edit" action) need the answer: the queued entry
    /// must only be cancelled once the draft is on screen.
    fn open_compose_checked(self: &Rc<Self>, draft: OutgoingMessage) -> bool {
        let Some(account_id) = self.state().selection.account else {
            self.show_banner("Add an account before composing mail");
            return false;
        };
        let this = Rc::clone(self);
        match compose::present(Arc::clone(&self.app), account_id, draft, move || {
            // Show a real toast so the user sees confirmation even if the
            // main window is behind other windows.
            this.show_simple_toast("Mailin", "Message queued in the outbox");
        }) {
            Ok(_) => true,
            Err(error) => {
                self.show_error(&format!("Could not open the composer: {error:#}"));
                false
            }
        }
    }

    // M3b-3: the plain reply action (not reply-all) for the Ctrl+R accelerator.
    fn open_reply(self: &Rc<Self>) {
        self.compose_reply(false);
    }

    // Folder management actions (for context menu)
    fn new_folder_action(self: &Rc<Self>) {
        let Some(account_id) = self.state().selection.account else {
            return;
        };
        let this = Rc::clone(self);
        let xaml_root = match ui::window_xaml_root(&self.widgets.window) {
            Ok(root) => root,
            Err(error) => {
                self.show_error(&format!("Could not get window root: {error:#}"));
                return;
            }
        };
        // Use a simple text input dialog for folder name
        let Some(dialog) = self.require(mailin_winui_sys::ContentDialog::new(), "create dialog")
        else {
            return;
        };
        let Some(title) = self.require(ui::text("New Folder"), "build dialog text") else {
            return;
        };
        let _ = dialog.SetTitle(&title);
        let Some(panel) = self.require(
            ui::stack_sm(mailin_winui_sys::Orientation::Vertical),
            "lay out dialog",
        ) else {
            return;
        };
        ui::margin_lg(&panel).unwrap_or_else(|error| {
            self.show_error(&format!("Could not lay out dialog: {error}"));
        });
        let Some(input) = self.require(
            ui::text_box("Folder name", Some("Folder name")),
            "create text box",
        ) else {
            return;
        };
        ui::append(&panel, &input).unwrap_or_else(|error| {
            self.show_error(&format!("Could not lay out dialog: {error}"));
        });
        let _ = ui::set_content(&dialog, &panel);
        let _ = dialog.SetPrimaryButtonText("Create");
        let _ = dialog.SetCloseButtonText("Cancel");
        let this_clone = this.clone();
        let _ = dialog.PrimaryButtonClick(move |_, _| {
            let name = ui::text_value(&input).trim().to_string();
            if !name.is_empty() {
                this_clone.app.engine.create_folder(
                    account_id,
                    name,
                    "/".to_owned(),
                    FolderRole::Other,
                );
                this_clone.refresh_folders();
            }
        });
        let _ = ui::set_xaml_root(&dialog, &xaml_root);
        let _ = dialog.ShowAsync();
    }

    fn rename_folder_action(self: &Rc<Self>, folder_id_str: &str) {
        let Ok(folder_id) = folder_id_str.parse::<i64>() else {
            return;
        };
        let this = Rc::clone(self);
        let xaml_root = match ui::window_xaml_root(&self.widgets.window) {
            Ok(root) => root,
            Err(error) => {
                self.show_error(&format!("Could not get window root: {error:#}"));
                return;
            }
        };
        // Find current folder name
        let folders = this.state().folders.clone();
        let Some(folder) = folders.iter().find(|f| f.id.0 == folder_id) else {
            return;
        };
        let Some(dialog) = self.require(mailin_winui_sys::ContentDialog::new(), "create dialog")
        else {
            return;
        };
        let Some(title) = self.require(ui::text("Rename Folder"), "build dialog text") else {
            return;
        };
        let _ = dialog.SetTitle(&title);
        let Some(panel) = self.require(
            ui::stack_sm(mailin_winui_sys::Orientation::Vertical),
            "lay out dialog",
        ) else {
            return;
        };
        ui::margin_lg(&panel).unwrap_or_else(|error| {
            self.show_error(&format!("Could not lay out dialog: {error}"));
        });
        let Some(input) = self.require(
            ui::text_box("New folder name", Some("New folder name")),
            "create text box",
        ) else {
            return;
        };
        input.SetText(&folder.name).unwrap_or_else(|error| {
            self.show_error(&format!("Could not fill dialog text box: {error}"));
        });
        ui::append(&panel, &input).unwrap_or_else(|error| {
            self.show_error(&format!("Could not lay out dialog: {error}"));
        });
        let _ = ui::set_content(&dialog, &panel);
        let _ = dialog.SetPrimaryButtonText("Rename");
        let _ = dialog.SetCloseButtonText("Cancel");
        let this_clone = this.clone();
        let _ = dialog.PrimaryButtonClick(move |_, _| {
            let name = ui::text_value(&input).trim().to_string();
            if !name.is_empty() {
                this_clone
                    .app
                    .engine
                    .rename_folder(FolderId(folder_id), name);
                this_clone.refresh_folders();
            }
        });
        let _ = ui::set_xaml_root(&dialog, &xaml_root);
        let _ = dialog.ShowAsync();
    }

    fn delete_folder_action(self: &Rc<Self>, folder_id_str: &str) {
        let Ok(folder_id) = folder_id_str.parse::<i64>() else {
            return;
        };
        let this = Rc::clone(self);
        let xaml_root = match ui::window_xaml_root(&self.widgets.window) {
            Ok(root) => root,
            Err(error) => {
                self.show_error(&format!("Could not get window root: {error:#}"));
                return;
            }
        };
        let Some(dialog) = self.require(mailin_winui_sys::ContentDialog::new(), "create dialog")
        else {
            return;
        };
        let Some(title) = self.require(ui::text("Delete Folder"), "build dialog text") else {
            return;
        };
        let _ = dialog.SetTitle(&title);
        let Some(panel) = self.require(
            ui::stack_sm(mailin_winui_sys::Orientation::Vertical),
            "lay out dialog",
        ) else {
            return;
        };
        ui::margin_lg(&panel).unwrap_or_else(|error| {
            self.show_error(&format!("Could not lay out dialog: {error}"));
        });
        let Some(msg) = self.require(
            ui::text("Are you sure you want to delete this folder? This action cannot be undone."),
            "build dialog text",
        ) else {
            return;
        };
        ui::append(&panel, &msg).unwrap_or_else(|error| {
            self.show_error(&format!("Could not lay out dialog: {error}"));
        });
        let _ = ui::set_content(&dialog, &panel);
        let _ = dialog.SetPrimaryButtonText("Delete");
        let _ = dialog.SetCloseButtonText("Cancel");
        let _ = dialog.SetDefaultButton(mailin_winui_sys::ContentDialogButton::Close);
        let this_clone = this.clone();
        let _ = dialog.PrimaryButtonClick(move |_, _| {
            this_clone.app.engine.delete_folder(FolderId(folder_id));
            this_clone.refresh_folders();
        });
        let _ = ui::set_xaml_root(&dialog, &xaml_root);
        let _ = dialog.ShowAsync();
    }

    /// Ask for confirmation, then permanently remove everything in the
    /// selected account's Trash. Offered from the Trash folder's flyout.
    fn empty_trash_action(self: &Rc<Self>) {
        let Some(account_id) = self.state().selection.account else {
            return;
        };
        let this = Rc::clone(self);
        self.confirm_destructive(
            "Empty Trash?",
            "Every message in Trash will be permanently deleted. This action cannot be undone.",
            "Empty Trash",
            move || {
                this.app.engine.empty_trash(account_id);
                this.refresh_folders();
                this.refresh_messages();
                this.show_banner("Trash emptied");
            },
        );
    }

    fn subscribe_folder_action(self: &Rc<Self>, folder_id_str: &str, subscribe: bool) {
        let Ok(folder_id) = folder_id_str.parse::<i64>() else {
            return;
        };
        let this = Rc::clone(self);
        this.app
            .engine
            .subscribe_folder(FolderId(folder_id), subscribe);
        this.refresh_folders();
    }

    fn folder_properties_action(self: &Rc<Self>, folder_id_str: &str) {
        let Ok(folder_id) = folder_id_str.parse::<i64>() else {
            return;
        };
        let this = Rc::clone(self);
        let xaml_root = match ui::window_xaml_root(&self.widgets.window) {
            Ok(root) => root,
            Err(error) => {
                self.show_error(&format!("Could not get window root: {error:#}"));
                return;
            }
        };
        let folders = this.state().folders.clone();
        let Some(folder) = folders.iter().find(|f| f.id.0 == folder_id) else {
            return;
        };
        let Some(dialog) = self.require(mailin_winui_sys::ContentDialog::new(), "create dialog")
        else {
            return;
        };
        let Some(title) = self.require(ui::text("Folder Properties"), "build dialog text") else {
            return;
        };
        let _ = dialog.SetTitle(&title);
        let Some(panel) = self.require(
            ui::stack_sm(mailin_winui_sys::Orientation::Vertical),
            "lay out dialog",
        ) else {
            return;
        };
        ui::margin_lg(&panel).unwrap_or_else(|error| {
            self.show_error(&format!("Could not lay out dialog: {error}"));
        });
        let info = format!(
            "Name: {}\nRole: {:?}\nSubscribed: {}\nUnread: {}\nTotal messages: {}",
            folder.name, folder.role, folder.subscribed, folder.unread_count, folder.message_count
        );
        let Some(msg) = self.require(ui::text(&info), "build dialog text") else {
            return;
        };
        ui::append(&panel, &msg).unwrap_or_else(|error| {
            self.show_error(&format!("Could not lay out dialog: {error}"));
        });
        let _ = ui::set_content(&dialog, &panel);
        let _ = dialog.SetCloseButtonText("Close");
        let _ = ui::set_xaml_root(&dialog, &xaml_root);
        let _ = dialog.ShowAsync();
    }

    fn add_account(self: &Rc<Self>) {
        let this = Rc::clone(self);
        match account_dialog::present(
            Arc::clone(&self.app),
            account_dialog::AccountDialogMode::Add,
            None,
            move |id| {
                this.refresh_accounts();
                this.select_account(id);
            },
        ) {
            Ok(_) => {}
            Err(error) => self.show_error(&format!("Could not open the account wizard: {error:#}")),
        }
    }

    fn edit_account(self: &Rc<Self>) {
        let this = Rc::clone(self);
        let account = self.state().selection.account;
        let Some(account_id) = account else { return };
        let Some(account) = self
            .state()
            .accounts
            .iter()
            .find(|a| a.id == account_id)
            .cloned()
        else {
            return;
        };
        match account_dialog::present(
            Arc::clone(&self.app),
            account_dialog::AccountDialogMode::Edit,
            Some(account),
            move |id| {
                this.refresh_accounts();
                this.select_account(id);
            },
        ) {
            Ok(_) => {}
            Err(error) => self.show_error(&format!("Could not open the account wizard: {error:#}")),
        }
    }

    /// Remove the selected account in the background.
    ///
    /// The account wizard's *Remove Account* button is today's removal path;
    /// this direct entry point is kept for parity with the GTK account menu.
    #[allow(dead_code)]
    fn remove_account_id(self: &Rc<Self>, account_id: mailin_core::AccountId) {
        let Some(account) = self
            .state()
            .accounts
            .iter()
            .find(|account| account.id == account_id)
            .cloned()
        else {
            return;
        };
        let this = Rc::clone(self);
        self.confirm_destructive(
            "Remove account?",
            &format!(
                "Remove “{}” ({})? This deletes all local data for this account and cannot be undone.",
                account.display_name, account.email
            ),
            "Remove",
            move || {
                // Deleting the account publishes `AccountsChanged`, which the
                // event pump turns into a pane refresh on the UI thread.
                let mailin = Arc::clone(&this.app.mailin);
                std::thread::spawn(move || {
                    if let Err(error) = mailin.remove_account(&account.id) {
                        tracing::warn!(%error, "could not remove the account");
                    }
                });
            },
        );
    }

    /// Kept for parity with the GTK account menu. Today the removal paths are
    /// Preferences → Accounts and the account wizard.
    #[allow(dead_code)]
    fn remove_account(self: &Rc<Self>) {
        let Some(account_id) = self.state().selection.account else {
            return;
        };
        self.remove_account_id(account_id);
    }

    /// Show the keyboard shortcuts help dialog.
    fn show_shortcuts_help(self: &Rc<Self>) {
        // Re-activate the help dialog when it is already open. The dialog is
        // cloned out of the cell first: showing it can close it again, and
        // the close handler needs the cell mutably.
        let existing = self.widgets.shortcuts_window.borrow().clone();
        if let Some(existing) = existing {
            let _ = existing.ShowAsync();
            return;
        }

        let xaml_root = match ui::window_xaml_root(&self.widgets.window) {
            Ok(root) => root,
            Err(error) => {
                tracing::error!(%error, "could not get the window's XAML root");
                return;
            }
        };

        let shortcuts_dialog = match build_shortcuts_window(&xaml_root) {
            Ok(dialog) => dialog,
            Err(error) => {
                tracing::error!(%error, "could not create the shortcuts dialog");
                return;
            }
        };

        *self.widgets.shortcuts_window.borrow_mut() = Some(shortcuts_dialog.clone());

        // Drop the cached reference once the dialog closes so the next F1
        // opens a fresh one.
        let this = Rc::clone(self);
        match shortcuts_dialog.Closed(move |_, _| {
            *this.widgets.shortcuts_window.borrow_mut() = None;
        }) {
            Ok(revoker) => self.events.keep(revoker),
            Err(error) => {
                tracing::warn!(%error, "could not watch the shortcuts dialog for closing")
            }
        }

        let _ = shortcuts_dialog.ShowAsync();
    }

    /// Show a small About dialog. Settings and shortcuts have their own
    /// surfaces; this one gives the app menu a third, discoverable destination.
    fn show_about(self: &Rc<Self>) {
        let Ok(xaml_root) = ui::window_xaml_root(&self.widgets.window) else {
            tracing::error!("could not get the window's XAML root");
            return;
        };
        let build = || -> Result<()> {
            let dialog = ContentDialog::new().context("could not create the about dialog")?;
            dialog.SetTitle(&ui::text("About Mailin")?)?;
            dialog.SetPrimaryButtonText("Close")?;
            dialog.SetDefaultButton(ContentDialogButton::Primary)?;
            ui::set_xaml_root(&dialog, &xaml_root)?;

            let content = ui::stack(Orientation::Vertical, 8.0)?;
            ui::append(&content, &ui::heading2("Mailin")?)?;
            ui::append(
                &content,
                &ui::text("A native mail client for IMAP and SMTP.")?,
            )?;
            ui::append(
                &content,
                &ui::text(&format!("Version {}", env!("CARGO_PKG_VERSION")))?,
            )?;
            ui::append(&content, &ui::caption("MIT OR Apache-2.0")?)?;
            ui::set_content(&dialog, &content)?;
            self.keep_dialog(dialog.clone());
            let _ = dialog.ShowAsync();
            Ok(())
        };
        if let Err(error) = build() {
            tracing::error!(%error, "could not show the about dialog");
        }
    }

    fn show_preferences(self: &Rc<Self>) {
        let xaml_root = match ui::window_xaml_root(&self.widgets.window) {
            Ok(root) => root,
            Err(error) => {
                tracing::error!(%error, "could not get the window's XAML root");
                return;
            }
        };
        let this = Rc::clone(self);
        let this_remove = Rc::clone(self);
        if let Err(error) = crate::preferences::show_preferences(
            &self.app,
            &xaml_root,
            &self.events,
            move || this.apply_config(),
            move |id| this_remove.remove_account_id(id),
        ) {
            tracing::error!(%error, "could not show the preferences dialog");
        }
    }

    // ---------------------------------------------------------------- events

    fn drain_events(self: &Rc<Self>, events: &Mutex<broadcast::Receiver<Event>>) {
        let mut accounts_changed = false;
        let mut folders_changed = false;
        let mut messages_changed = false;
        let mut body_ready = None;
        let mut account_error = None;
        let mut action_failed = None;
        let mut new_messages = Vec::new();
        let mut outbox_changed = false;

        {
            let mut events = events.lock().unwrap_or_else(|error| error.into_inner());
            loop {
                match events.try_recv() {
                    Ok(Event::AccountsChanged) => accounts_changed = true,
                    Ok(Event::FoldersChanged { .. }) => folders_changed = true,
                    Ok(Event::MessagesChanged { folder_id }) => {
                        let state = self.state();
                        if state.selection.search || state.selection.folder == Some(folder_id) {
                            messages_changed = true;
                        }
                    }
                    Ok(Event::NewMessages {
                        account_id,
                        count,
                        message_ids,
                        ..
                    }) => new_messages.push((account_id, count, message_ids)),
                    Ok(Event::BodyReady { message_id }) => body_ready = Some(message_id),
                    Ok(Event::OutboxChanged) => outbox_changed = true,
                    Ok(Event::AccountError {
                        account_id,
                        message,
                        retryable,
                        details,
                    }) => {
                        self.account_errors
                            .borrow_mut()
                            .insert(account_id, message.clone());
                        account_error = Some((message, details, retryable));
                    }
                    Ok(Event::ScheduledActionRan { .. }) => {
                        // A scheduled action moved messages around: refresh the
                        // folders and the message list.
                        folders_changed = true;
                        messages_changed = true;
                    }
                    Ok(Event::ActionFailed {
                        message,
                        retryable,
                        details,
                        ..
                    }) => action_failed = Some((message, details, retryable)),
                    Ok(Event::SyncStatusChanged { account_id, status }) => {
                        // The button follows every account's sync state, so a
                        // sync of a background account also disables it.
                        let syncing = status == mailin_core::model::SyncStatus::Syncing;
                        self.update_syncing_accounts(account_id, syncing);
                        {
                            let mut started = self.sync_started.borrow_mut();
                            if syncing {
                                started.entry(account_id).or_insert_with(format::now_unix);
                            } else {
                                started.remove(&account_id);
                            }
                        }
                        if status != mailin_core::model::SyncStatus::Error {
                            self.account_errors.borrow_mut().remove(&account_id);
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Lagged(_)) => {
                        // A slow UI is allowed to miss events: refresh everything
                        // that is visible instead.
                        accounts_changed = true;
                        folders_changed = true;
                        messages_changed = true;
                    }
                    Err(TryRecvError::Closed) => break,
                }
            }
        }

        if accounts_changed {
            self.refresh_accounts();
        } else if folders_changed {
            self.refresh_folders();
        }
        if messages_changed {
            self.refresh_messages();
        }
        if let Some(message_id) = body_ready {
            self.resolve_pending_attachment(message_id);
            if self.state().selection.message == Some(message_id) {
                self.render_body(message_id);
                self.render_attachments(message_id);
                if let Some(message) = self.selected_message() {
                    self.render_headers(&message);
                    self.update_actions(&message);
                }
            }
        }
        for (account_id, count, message_ids) in new_messages {
            let account = self
                .state()
                .accounts
                .iter()
                .find(|account| account.id == account_id)
                .map(|account| account.email.clone())
                .unwrap_or_else(|| "Mailin".to_owned());
            let text = format!(
                "{} in {account}",
                mailin_core::plural(count, "new message", "new messages")
            );
            self.show_banner(&text);
            self.show_toast_notification(account_id, &text, &message_ids);
        }
        if outbox_changed {
            // Read the flag and drop the guard first: refresh_messages() and
            // refresh_folders() lock `state` again, which would deadlock here.
            let show_outbox = self.state().show_outbox;
            if show_outbox {
                self.refresh_messages();
            } else {
                self.refresh_folders();
            }
        }
        if let Some((message, details, retryable)) = account_error {
            self.show_error_with_details(&message, &details, retryable);
        } else if let Some((message, details, retryable)) = action_failed {
            self.show_error_with_details(&message, &details, retryable);
        }
        self.update_sync_status_chip();
    }

    // -------------------------------------------------------------- actions

    fn sync_now(&self) {
        let state = self.state();
        let account_ids: Vec<mailin_core::AccountId> = if state.selection.unified {
            state.accounts.iter().map(|account| account.id).collect()
        } else {
            state.selection.account.into_iter().collect()
        };
        drop(state);
        if account_ids.is_empty() {
            return;
        }
        // The sync button stays disabled until every queued account is idle
        // again, so a second click cannot queue duplicate syncs.
        self.set_syncing(true);
        for account in account_ids {
            self.app.engine.sync_account(account);
        }
    }

    /// Enable or disable the Sync button and show the progress in the
    /// status chip.
    fn set_syncing(&self, syncing: bool) {
        let _ = ui::set_enabled(&self.widgets.sync, !syncing);
        if syncing {
            let _ = self.widgets.sync_status.SetText("Syncing…");
        }
    }

    /// Track which accounts are syncing so the button is only re-enabled
    /// when no account is running a sync.
    fn update_syncing_accounts(&self, account_id: AccountId, syncing: bool) {
        let mut accounts = self.syncing_accounts.borrow_mut();
        if syncing {
            accounts.insert(account_id);
        } else {
            accounts.remove(&account_id);
        }
        let busy = !accounts.is_empty();
        drop(accounts);
        let _ = ui::set_enabled(&self.widgets.sync, !busy);
    }
}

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
    // the hamburger, at any width. Above it the pane is always present.
    let show_sidebar = compact && sidebar_open;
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
    let title = ui::heading("Mailin", Some(20.0), Some(700), Some(1))?;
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

    let add_account = ui::icon_button(
        design_tokens::glyph::ADD,
        "Add account",
        "Add account",
        Some("Add a new mail account (Ctrl+Shift+A)"),
    )?;
    let edit_account = ui::icon_button(
        design_tokens::glyph::SETTINGS,
        "Edit account",
        "Edit account",
        Some("Edit the selected account"),
    )?;
    let compose = ui::icon_button(
        design_tokens::glyph::COMPOSE,
        "Compose",
        "Compose",
        Some("Create a new message (Ctrl+N)"),
    )?;
    // The only primary action in the toolbar: one accent, one obvious start.
    ui::accent_button(&compose)?;
    let sync = ui::icon_button(
        design_tokens::glyph::SYNC,
        "Sync",
        "Sync",
        Some("Synchronize mail (F5)"),
    )?;
    let sync_status = ui::text("Idle")?;
    ui::margin_left(&sync_status, 8.0)?;
    ui::vertical_alignment_center(&sync_status)?;
    // Accessibility: live region so screen readers announce status changes
    AutomationProperties::SetLiveSetting(
        &sync_status,
        mailin_winui_sys::AutomationLiveSetting::Polite,
    )?;
    // The leading commands share the star column; the search controls keep
    // their own Auto columns so they cannot be pushed off the toolbar.
    let toolbar_commands = ui::stack_sm(Orientation::Horizontal)?;
    ui::append(&toolbar_commands, &back_button)?;
    ui::append(&toolbar_commands, &hamburger)?;
    ui::append(&toolbar_commands, &title)?;
    ui::append(&toolbar_commands, &account_combo)?;
    ui::append(&toolbar_commands, &add_account)?;
    ui::append(&toolbar_commands, &edit_account)?;
    ui::append(&toolbar_commands, &compose)?;
    ui::append(&toolbar_commands, &sync)?;
    ui::append(&toolbar_commands, &sync_status)?;
    ui::set_column(&toolbar_commands, 0)?;
    ui::append(&toolbar, &toolbar_commands)?;

    let search = ui::text_box("Search mail", Some("Search mail"))?;
    ui::min_width(&search, 220.0)?;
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

    let banner_row = ui::grid_row(&[
        (GridUnitType::Star, 1.0),
        (GridUnitType::Auto, 0.0),
        (GridUnitType::Auto, 0.0),
    ])?;
    ui::margin_horizontal(&banner_row, 12.0)?;
    ui::margin_vertical(&banner_row, 2.0)?;
    let banner = ui::text("")?;
    // Live region so screen readers announce status changes (Archiving…, errors, etc.)
    AutomationProperties::SetLiveSetting(&banner, mailin_winui_sys::AutomationLiveSetting::Polite)?;
    ui::append(&banner_row, &banner)?;
    let banner_details = ui::button(
        "Details",
        Some("Error details"),
        Some("Show the full error text"),
    )?;
    ui::set_visible(&banner_details, false)?;
    ui::set_column(&banner_details, 1)?;
    ui::append(&banner_row, &banner_details)?;
    let banner_retry = ui::button("Retry", Some("Retry sync"), Some("Try synchronizing again"))?;
    ui::set_visible(&banner_retry, false)?;
    ui::set_column(&banner_retry, 2)?;
    ui::append(&banner_row, &banner_retry)?;
    ui::set_visible(&banner_row, false)?;
    ui::set_row(&banner_row, 1)?;
    ui::append(&root, &banner_row)?;

    // Undo banner for move operations (initially hidden)
    let undo_banner = ui::grid_row(&[(GridUnitType::Star, 1.0), (GridUnitType::Auto, 0.0)])?;
    ui::margin_horizontal(&undo_banner, 12.0)?;
    ui::margin_vertical(&undo_banner, 8.0)?;
    ui::set_visible(&undo_banner, false)?;
    let undo_text = ui::text("Message moved")?;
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
    let welcome_title = ui::heading("Welcome to Mailin", Some(28.0), Some(700), Some(1))?;
    let welcome_body = ui::text("Add a mail account to read and send mail.")?;
    let welcome_add = ui::button(
        "Add Account…",
        Some("Add Account"),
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
    let sidebar = ui::stack(Orientation::Vertical, 6.0)?;
    ui::margin(&sidebar, 10.0, 8.0, 6.0, 8.0)?;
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
    ui::margin(&list_header, 6.0, 0.0, 6.0, 4.0)?;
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
    ui::margin(&bulk_bar, 6.0, 2.0, 6.0, 4.0)?;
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
            "Move to Trash",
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
        &ui::heading("Select a message", Some(22.0), Some(600), Some(2))?,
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

    let header = ui::stack(Orientation::Vertical, 6.0)?;
    // Two Grid columns keep the state toggles at the right edge; a stretched
    // spacer in a horizontal StackPanel has no effect on the stacking axis.
    let actions = ui::grid_row(&[(GridUnitType::Star, 1.0), (GridUnitType::Auto, 0.0)])?;
    let actions_left = ui::stack_sm(Orientation::Horizontal)?;
    let actions_right = ui::stack_sm(Orientation::Horizontal)?;
    let html_button = ui::button(
        "Show HTML",
        Some("Show HTML"),
        Some("Show the original HTML body"),
    )?;
    // Icon-only reader actions: tooltips carry the shortcut, accessible names
    // carry the meaning. Text labels made this bar overflow narrow panes.
    let reply_button = ui::icon_only_button(design_tokens::glyph::SENT, "Reply")?;
    mailin_winui_sys::AutomationProperties::SetHelpText(&reply_button, "Reply to sender (Ctrl+R)")?;
    let reply_all_button = ui::icon_only_button(design_tokens::glyph::SENT, "Reply all")?;
    mailin_winui_sys::AutomationProperties::SetHelpText(
        &reply_all_button,
        "Reply to all recipients (Ctrl+Shift+R)",
    )?;
    let forward_button = ui::icon_only_button(design_tokens::glyph::FORWARD, "Forward")?;
    mailin_winui_sys::AutomationProperties::SetHelpText(&forward_button, "Forward message")?;
    let flag_button = ui::icon_only_button(design_tokens::glyph::STAR, "Star")?;
    mailin_winui_sys::AutomationProperties::SetHelpText(&flag_button, "Toggle star/flag")?;
    let read_button = ui::icon_only_button(design_tokens::glyph::INBOX, "Mark read")?;
    mailin_winui_sys::AutomationProperties::SetHelpText(&read_button, "Toggle read status")?;
    let archive_button = ui::icon_only_button(design_tokens::glyph::ARCHIVE, "Archive")?;
    mailin_winui_sys::AutomationProperties::SetHelpText(
        &archive_button,
        "Archive message (Ctrl+Shift+E)",
    )?;
    let trash_button = ui::icon_only_button(design_tokens::glyph::TRASH, "Trash")?;
    mailin_winui_sys::AutomationProperties::SetHelpText(&trash_button, "Move to trash (Delete)")?;
    let junk_button = ui::icon_only_button(design_tokens::glyph::JUNK, "Junk")?;
    mailin_winui_sys::AutomationProperties::SetHelpText(
        &junk_button,
        "Mark as junk (Ctrl+Shift+J)",
    )?;
    let outbox_retry_button = ui::button("Retry", Some("Retry"), Some("Retry sending"))?;
    let outbox_discard_button = ui::button("Discard", Some("Discard"), Some("Discard message"))?;
    let outbox_edit_button = ui::button("Edit", Some("Edit"), Some("Edit message"))?;
    ui::set_visible(&outbox_retry_button, false)?;
    ui::set_visible(&outbox_discard_button, false)?;
    ui::set_visible(&outbox_edit_button, false)?;
    ui::append(&actions_left, &html_button)?;
    ui::append(&actions_left, &reply_button)?;
    ui::append(&actions_left, &reply_all_button)?;
    ui::append(&actions_left, &forward_button)?;
    ui::append(&actions_left, &archive_button)?;
    ui::append(&actions_left, &junk_button)?;
    ui::append(&actions_left, &trash_button)?;
    ui::append(&actions_left, &outbox_retry_button)?;
    ui::append(&actions_left, &outbox_discard_button)?;
    ui::append(&actions_left, &outbox_edit_button)?;
    ui::append(&actions_right, &flag_button)?;
    ui::append(&actions_right, &read_button)?;
    ui::append(&actions, &actions_left)?;
    ui::set_column(&actions_right, 1)?;
    ui::append(&actions, &actions_right)?;
    ui::append(&header, &actions)?;

    let reader_subject = ui::heading("", Some(22.0), Some(700), Some(2))?;
    let reader_from = ui::heading("", Some(14.0), Some(600), Some(3))?;
    let reader_to = ui::text("")?;
    let reader_cc = ui::text("")?;
    let reader_date = ui::text("")?;
    ui::append(&header, &reader_subject)?;
    ui::append(&header, &reader_from)?;
    ui::append(&header, &reader_to)?;
    ui::append(&header, &reader_cc)?;
    ui::append(&header, &reader_date)?;

    let remote_panel = ui::stack(Orientation::Horizontal, 8.0)?;
    let remote_text = ui::text("Remote content is blocked to protect your privacy.")?;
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
    let remote_dismiss = ui::button("×", Some("Dismiss"), Some("Not now"))?;
    ui::padding(&remote_dismiss, 8.0, 2.0, 8.0, 2.0)?;
    ui::append(&remote_panel, &remote_text)?;
    ui::append(&remote_panel, &remote_once)?;
    ui::append(&remote_panel, &remote_trust)?;
    ui::append(&remote_panel, &remote_dismiss)?;
    ui::set_visible(&remote_panel, false)?;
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
    let search_for_size = search.clone();
    let compact_for_size = Rc::clone(&compact_toolbar);
    let has_accounts_for_size = Rc::clone(&has_accounts);
    let size_changed_token = window.SizeChanged(move |_sender, args| {
        // `NewSize` lives on `ISizeChangedEventArgs`; the window's own event
        // args type only carries the (empty) window-specific interface.
        let size = args
            .as_ref()
            .and_then(|args| {
                args.cast::<mailin_winui_sys::ISizeChangedEventArgs>()
                    .ok()
                    .and_then(|args| args.NewSize().ok())
            })
            .unwrap_or_default();
        let width = size.width as f64;

        // Do not resize the window back to a hard minimum: snapped layouts
        // place windows narrower than that on purpose. The responsive code
        // below adapts the toolbar and panes to whatever width Windows gives us.

        let is_mobile = width < BREAKPOINT_MOBILE;
        let is_tablet = (BREAKPOINT_MOBILE..BREAKPOINT_TABLET).contains(&width);
        let compact = width < BREAKPOINT_TABLET;
        compact_for_size.set(compact);

        // Compact toolbar: the account picker moves to the folder pane, the
        // status text is hidden (its live region remains on the title), and
        // the search box shrinks. This keeps the bar usable at 640 px and
        // 200% text scaling without clipping.
        let show_account_chrome = has_accounts_for_size.get();
        let _ = ui::set_visible(&account_combo_for_size, show_account_chrome && !compact);
        let _ = ui::set_visible(&sync_status_for_size, show_account_chrome && !compact);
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
    // the reader WebView. Anything that is not About/HTTP(S)/mailto is
    // cancelled outright.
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
                crate::platform::open_url(&uri);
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
        dialogs: std::cell::RefCell::new(Vec::new()),
        dialog_events: ui::Revokers::default(),
        error_details: std::cell::RefCell::new(String::new()),
        account_errors: std::cell::RefCell::new(std::collections::HashMap::new()),
        sync_started: std::cell::RefCell::new(std::collections::HashMap::new()),
        sync_clock_timer: std::cell::RefCell::new(None),
        empty_action: std::cell::Cell::new(EmptyAction::None),
        checkboxes: std::cell::RefCell::new(Vec::new()),
        checkboxes_by_id: std::cell::RefCell::new(HashMap::new()),
        rows_by_id: std::cell::RefCell::new(HashMap::new()),
        actions_by_id: std::cell::RefCell::new(HashMap::new()),
        find_open: std::cell::Cell::new(false),
        selection_mode: std::cell::Cell::new(false),
        syncing_accounts: std::cell::RefCell::new(std::collections::HashSet::new()),
        widgets: Widgets {
            window: window.clone(),
            theme_root: root.clone().cast()?,
            title,
            banner_row,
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
            remote_dismiss,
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
        let add_item = |label: &str, handler: Box<dyn Fn() + 'static>| -> Result<()> {
            let item = MenuFlyoutItem::new()?;
            item.SetText(label)?;
            let revoker = item.Click(move |_, _| handler())?;
            this.events.keep(revoker);
            let base: mailin_winui_sys::MenuFlyoutItemBase = item.cast()?;
            flyout.Items()?.Append(&base)?;
            Ok(())
        };
        add_item(
            "Settings",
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
                    this.open_compose(this.new_draft());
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
    // Enter finds the next match, Escape closes the bar. (The projection
    // exposes no key modifiers, so Shift+Enter cannot be distinguished
    // here; the "Previous" button walks backwards.)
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
    // This projection exposes no OEM punctuation keys (no `OemComma`/
    // `OemQuestion`), so preferences uses a letter chord instead of the
    // Windows-native `Ctrl+,`.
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

    let _window = ui::keep_alive(&window);
    window.Activate().context("could not show the window")?;
    tracing::info!("WinUI window activated");
    Ok(window)
}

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
        move || this.open_compose(this.new_draft())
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
            let _ = ui::set_visible(&this.widgets.remote_panel, false);
            this.render_body(message_id);
        }
    })?);
    this.events.keep(ui::on_click(&this.widgets.remote_trust, {
        let this = Rc::clone(this);
        move || this.trust_current_sender()
    })?);
    this.events
        .keep(ui::on_click(&this.widgets.remote_dismiss, {
            let this = Rc::clone(this);
            move || {
                let _ = ui::set_visible(&this.widgets.remote_panel, false);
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

/// Add the WinUI default styles. Without `XamlControlsResources` the templated
/// controls (including WebView2) have no style and render as empty rectangles.
fn install_control_resources() -> Result<()> {
    let application = Application::Current().context("no current XAML application")?;
    let resources =
        ResourceDictionary::new().context("could not create the resource dictionary")?;
    let controls: ResourceDictionary = ui::load(
        "<XamlControlsResources xmlns=\"http://schemas.microsoft.com/winfx/2006/xaml/presentation\" />",
    )
    .context("could not create XamlControlsResources; is the Windows App SDK runtime installed?")?;
    resources
        .MergedDictionaries()
        .context("could not read the merged dictionaries")?
        .Append(&controls)
        .context("could not add XamlControlsResources")?;
    application
        .SetResources(&resources)
        .context("could not install the application resources")
}

// ---------------------------------------------------------------- widgets

fn signature_label(status: mailin_core::SignatureStatus) -> &'static str {
    use mailin_core::SignatureStatus;
    match status {
        SignatureStatus::Valid => "valid",
        SignatureStatus::Invalid => "invalid",
        SignatureStatus::UnknownKey => "unknown key",
        SignatureStatus::Error => "error",
    }
}

fn role_marker(role: FolderRole) -> &'static str {
    use design_tokens::glyph;
    match role {
        FolderRole::Inbox => glyph::INBOX,
        FolderRole::Sent => glyph::SENT,
        FolderRole::Drafts => glyph::DRAFTS,
        FolderRole::Trash => glyph::TRASH,
        FolderRole::Junk => glyph::JUNK,
        FolderRole::Archive => glyph::ARCHIVE,
        FolderRole::Snoozed => glyph::SENT,
        FolderRole::Other => glyph::FOLDER,
    }
}

/// The spoken name of a folder role, used for the accessibility name of the
/// role glyph.
fn role_name(role: FolderRole) -> &'static str {
    match role {
        FolderRole::Inbox => "Inbox",
        FolderRole::Sent => "Sent",
        FolderRole::Drafts => "Drafts",
        FolderRole::Trash => "Trash",
        FolderRole::Junk => "Junk",
        FolderRole::Archive => "Archive",
        FolderRole::Snoozed => "Snoozed",
        FolderRole::Other => "Folder",
    }
}

pub(crate) fn folder_title(folder: &Folder) -> String {
    let leaf = if folder.delimiter.is_empty() {
        folder.name.as_str()
    } else {
        folder
            .name
            .rsplit(folder.delimiter.as_str())
            .next()
            .unwrap_or(folder.name.as_str())
    };
    if leaf.is_empty() {
        folder.name.clone()
    } else {
        leaf.to_owned()
    }
}

fn folder_row(folder: &Folder, this: &Rc<MainWindow>) -> Result<Button> {
    // A star column makes the name (and the unread badge after it) extend to
    // the end of the row. A horizontal StackPanel cannot do this, and a Panel
    // has no Padding property, so the spacing lives on its Margin.
    let row = ui::grid_row(&[
        (GridUnitType::Auto, 0.0),
        (GridUnitType::Star, 1.0),
        (GridUnitType::Auto, 0.0),
    ])?;
    ui::margin_all(&row, 6.0)?;
    let marker = role_marker(folder.role);
    let marker_block = ui::icon(marker)?;
    // The role glyph is decoration; name it so it is announced as the
    // folder kind instead of a meaningless icon name.
    AutomationProperties::SetName(&marker_block, role_name(folder.role))?;
    ui::append(&row, &marker_block)?;
    let name = ui::text(&folder_title(folder))?;
    ui::set_column(&name, 1)?;
    ui::append(&row, &name)?;
    let is_outbox = folder.id.is_outbox();
    // The Outbox badge counts queued messages, not unread ones.
    let badge_count = if is_outbox {
        (folder.message_count > 0).then_some(folder.message_count)
    } else if folder.unread_count > 0 {
        Some(folder.unread_count)
    } else {
        None
    };
    let badge_words = |count: u32| {
        if is_outbox {
            mailin_core::plural(count, "queued message", "queued messages")
        } else {
            mailin_core::plural(count, "unread message", "unread messages")
        }
    };
    if let Some(count) = badge_count {
        let badge = ui::text(&count.to_string())?;
        AutomationProperties::SetName(&badge, &badge_words(count))?;
        ui::set_column(&badge, 2)?;
        ui::append(&row, &badge)?;
    }
    let button_label = match badge_count {
        Some(count) => format!("{}, {}", folder_title(folder), badge_words(count)),
        None => folder_title(folder),
    };
    let button = ui::content_button(&row, Some(&button_label), None)?;
    ui::padding(&button, 0.0, 0.0, 0.0, 0.0)?;
    // Folder rows are Buttons, not a ListView with built-in selection state,
    // so tint the current folder explicitly. Without this the only clue is
    // the list title.
    let selected = {
        let state = this.state();
        state.selection.folder == Some(folder.id) && !state.selection.search
    };
    if selected {
        // Brush.Opacity is not exposed by the projection, so build the
        // translucent selection brush from the active token colour in XAML.
        let brush: mailin_winui_sys::SolidColorBrush = ui::load(&format!(
            "<SolidColorBrush xmlns=\"http://schemas.microsoft.com/winfx/2006/xaml/presentation\" \
             Color=\"{}\" Opacity=\"0.16\" />",
            design_tokens::tokens().colors.accent
        ))?;
        let control: IControl = button.cast()?;
        control.SetBackground(&brush)?;
    }

    // Right-click context menu for folder operations
    let flyout = MenuFlyout::new()?;
    let folder_id = folder.id.0.to_string();

    // Every action row needs both a `MenuFlyoutItemBase` for `Items()` and the
    // concrete item to wire `Click`, so keep the pair around.
    let item_base = |item: MenuFlyoutItem| -> Result<mailin_winui_sys::MenuFlyoutItemBase> {
        item.cast().context("could not cast a menu item")
    };

    // New Folder
    let new_folder_item = MenuFlyoutItem::new()?;
    new_folder_item.SetText("New Folder")?;
    let this_clone = this.clone();
    let new_folder_revoker = new_folder_item.Click(move |_, _| {
        this_clone.new_folder_action();
    })?;
    this.folder_events.keep(new_folder_revoker);
    flyout.Items()?.Append(&item_base(new_folder_item)?)?;

    // Rename Folder
    let rename_item = MenuFlyoutItem::new()?;
    rename_item.SetText("Rename Folder")?;
    let this_clone = this.clone();
    let folder_id_clone = folder_id.clone();
    let rename_revoker = rename_item.Click(move |_, _| {
        this_clone.rename_folder_action(&folder_id_clone);
    })?;
    this.folder_events.keep(rename_revoker);
    flyout.Items()?.Append(&item_base(rename_item)?)?;

    // Delete Folder
    let delete_item = MenuFlyoutItem::new()?;
    delete_item.SetText("Delete Folder")?;
    let this_clone = this.clone();
    let folder_id_clone = folder_id.clone();
    let delete_revoker = delete_item.Click(move |_, _| {
        this_clone.delete_folder_action(&folder_id_clone);
    })?;
    this.folder_events.keep(delete_revoker);
    flyout.Items()?.Append(&item_base(delete_item)?)?;

    // Empty Trash — only for the Trash folder.
    if folder.role == FolderRole::Trash {
        let empty_trash_item = MenuFlyoutItem::new()?;
        empty_trash_item.SetText("Empty Trash…")?;
        let this_clone = this.clone();
        let empty_trash_revoker = empty_trash_item.Click(move |_, _| {
            this_clone.empty_trash_action();
        })?;
        this.folder_events.keep(empty_trash_revoker);
        flyout.Items()?.Append(&item_base(empty_trash_item)?)?;
    }

    // Subscribe/Unsubscribe
    let sub_text = if folder.subscribed {
        "Unsubscribe"
    } else {
        "Subscribe"
    };
    let sub_item = MenuFlyoutItem::new()?;
    sub_item.SetText(sub_text)?;
    let this_clone = this.clone();
    let folder_id_clone = folder_id.clone();
    let sub_scribed = folder.subscribed;
    let sub_revoker = sub_item.Click(move |_, _| {
        this_clone.subscribe_folder_action(&folder_id_clone, !sub_scribed);
    })?;
    this.folder_events.keep(sub_revoker);
    flyout.Items()?.Append(&item_base(sub_item)?)?;

    // Properties
    let props_item = MenuFlyoutItem::new()?;
    props_item.SetText("Properties")?;
    let this_clone = this.clone();
    let folder_id_clone = folder_id.clone();
    let props_revoker = props_item.Click(move |_, _| {
        this_clone.folder_properties_action(&folder_id_clone);
    })?;
    this.folder_events.keep(props_revoker);
    flyout.Items()?.Append(&item_base(props_item)?)?;

    // ContextFlyout gives pointer right-click and Shift+F10/Menu key for free.
    let button_element: mailin_winui_sys::UIElement = button.cast()?;
    let flyout_base: mailin_winui_sys::FlyoutBase = flyout.cast()?;
    let _ = button_element.SetContextFlyout(&flyout_base);

    Ok(button)
}

/// The parts of a rendered message row: the row grid, the content button,
/// the selection checkbox, the quick-action bar and the thread toggle.
type MessageRowParts = (
    Grid,
    Button,
    CheckBox,
    Option<StackPanel>,
    Option<ToggleButton>,
);

/// Build one message row: a selection checkbox beside the content button.
///
/// Returns the row grid, the content button (single click opens the message)
/// and the checkbox, so the caller can wire the selection handlers.
fn message_row(
    message: &MessageHeader,
    now: i64,
    density: MessageListDensity,
    selected: bool,
    thread_expanded: bool,
    selection_mode: bool,
) -> Result<MessageRowParts> {
    use MessageListDensity::{Compact, Cozy};
    let seen = message.is_seen();
    let is_thread_root = message.thread_reply_count > 0
        || (message
            .thread_root_key
            .as_ref()
            .is_some_and(|k| k == message.message_id.as_deref().unwrap_or("")));
    let depth = message.thread_depth;

    let (vertical_padding, horizontal_padding, spacing, show_snippet) = match density {
        MessageListDensity::Comfortable => (8.0, 12.0, 3.0, true),
        Cozy => (5.0, 10.0, 2.0, true),
        Compact => (2.0, 8.0, 1.0, false),
    };

    let column = ui::stack(Orientation::Vertical, spacing)?;

    // Leading column: an unread dot and initials avatar, matching the GTK
    // row anatomy so both clients read the same way at a glance.
    let content = ui::stack_sm(Orientation::Horizontal)?;
    let leading = ui::stack_xs(Orientation::Horizontal)?;
    ui::vertical_alignment_center(&leading)?;
    let dot = ui::text("●")?;
    ui::set_visible(&dot, !seen)?;
    if let Ok(brush) = design_tokens::tokens().accent_brush() {
        let _ = ui::set_foreground(&dot, &brush);
    }
    ui::append(&leading, &dot)?;
    if density != MessageListDensity::Compact {
        let raw = message
            .from_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .or(message.from_addr.as_deref())
            .unwrap_or("?");
        let initials: String = raw
            .split_whitespace()
            .take(2)
            .filter_map(|part| part.chars().next())
            .collect();
        let avatar = ui::text(if initials.is_empty() { "?" } else { &initials })?;
        avatar.SetFontWeight(design_tokens::tokens().semibold_weight())?;
        ui::horizontal_alignment_center(&avatar)?;
        let avatar_element: mailin_winui_sys::FrameworkElement = avatar.cast()?;
        avatar_element.SetWidth(28.0)?;
        if let Ok(brush) = design_tokens::tokens().accent_brush() {
            let _ = ui::set_foreground(&avatar, &brush);
        }
        ui::append(&leading, &avatar)?;
    }
    ui::append(&content, &leading)?;

    // Indent by depth for threaded view. `content` is a StackPanel, so it
    // has no Padding property — set its Margin instead. Thickness is
    // (left, top, right, bottom): horizontal padding (plus the thread indent)
    // belongs on the sides, vertical padding above and below.
    let indent = (depth as f64) * 20.0;
    ui::margin(
        &content,
        horizontal_padding + indent,
        vertical_padding,
        horizontal_padding,
        vertical_padding,
    )?;

    // Auto / star / auto ... columns: the sender consumes the spare width so
    // the timestamp stays at the right edge, while optional badges occupy
    // zero-width auto columns when absent.
    let line = ui::grid_row(&[
        (GridUnitType::Auto, 0.0),
        (GridUnitType::Star, 1.0),
        (GridUnitType::Auto, 0.0),
        (GridUnitType::Auto, 0.0),
        (GridUnitType::Auto, 0.0),
        (GridUnitType::Auto, 0.0),
    ])?;

    // Thread expand/collapse control for thread roots. It is a real toggle
    // (not a decorative glyph), so assistive technology reports its state.
    let mut chevron_toggle: Option<ToggleButton> = None;
    if is_thread_root {
        let chevron = ToggleButton::new().context("could not create the thread toggle")?;
        let content: windows_core::IInspectable =
            ui::icon(design_tokens::glyph::CHEVRON_DOWN)?.cast()?;
        chevron
            .cast::<mailin_winui_sys::IContentControl>()
            .context("could not cast the thread toggle")?
            .SetContent(&content)?;
        let toggle: IToggleButton = chevron.cast()?;
        toggle.SetIsChecked(Some(thread_expanded))?;
        AutomationProperties::SetName(
            &chevron,
            if thread_expanded {
                "Collapse thread"
            } else {
                "Expand thread"
            },
        )?;
        ui::append(&line, &chevron)?; // column 0
        chevron_toggle = Some(chevron);
    } else {
        // Placeholder keeps the sender aligned with thread roots.
        let spacer = ui::text("  ")?;
        ui::append(&line, &spacer)?;
    }

    let sender = ui::text(&format::sender_label(message))?;
    if !seen {
        sender.SetFontWeight(mailin_winui_sys::FontWeight { weight: 600 })?;
    }
    ui::set_column(&sender, 1)?;
    ui::append(&line, &sender)?;

    // Reply count badge for thread roots
    if is_thread_root && message.thread_reply_count > 0 {
        let badge = ui::text(&format!(" ({})", message.thread_reply_count))?;
        // The badge is a number in brackets; name it so it is announced as
        // the reply count instead of a stray "(3)".
        AutomationProperties::SetName(&badge, &format!("{} replies", message.thread_reply_count))?;
        ui::set_column(&badge, 2)?;
        ui::append(&line, &badge)?;
    }

    if message.is_flagged() {
        // A star glyph is read aloud as "black star"; name it instead.
        let star = ui::icon(design_tokens::glyph::STAR)?;
        AutomationProperties::SetName(&star, "Starred")?;
        ui::set_column(&star, 3)?;
        ui::append(&line, &star)?;
    }
    if message.has_attachments {
        let clip = ui::icon(design_tokens::glyph::ATTACH)?;
        AutomationProperties::SetName(&clip, "Has attachments")?;
        ui::set_column(&clip, 4)?;
        ui::append(&line, &clip)?;
    }
    let timestamp = message.sent_at.unwrap_or(message.received_at);
    let time = ui::text(&format::list_time(now, timestamp))?;
    ui::set_column(&time, 5)?;
    ui::append(&line, &time)?;
    ui::append(&column, &line)?;

    let subject = ui::text(&format::subject_label(message))?;
    if !seen {
        subject.SetFontWeight(mailin_winui_sys::FontWeight { weight: 600 })?;
    }
    ui::append(&column, &subject)?;

    if show_snippet && let Some(snippet) = message.snippet.as_deref() {
        let text = format::one_line(snippet, 140);
        if !text.is_empty() {
            ui::append(&column, &ui::text(&text)?)?;
        }
    }

    ui::append(&content, &column)?;
    let button = ui::content_button(
        &content,
        Some(&format!(
            "{}{}{}{} — {}",
            if seen { "" } else { "Unread. " },
            if message.is_flagged() {
                "Starred. "
            } else {
                ""
            },
            if message.has_attachments {
                "Has attachments. "
            } else {
                ""
            },
            message.from_display(),
            format::subject_label(message)
        )),
        None,
    )?;
    ui::padding(&button, 0.0, 0.0, 0.0, 0.0)?;

    // The checkbox is a sibling of the content button rather than its child:
    // ticking a box must not also open the message.
    let checkbox = CheckBox::new().context("could not create a selection checkbox")?;
    let toggle: IToggleButton = checkbox.cast()?;
    toggle.SetIsChecked(Some(selected))?;
    // The box only exists in the tab order while multi-select is active.
    ui::set_visible(&checkbox, selection_mode)?;
    let checkbox_element_for_tab: IUIElement = checkbox.cast()?;
    checkbox_element_for_tab.SetIsTabStop(selection_mode)?;
    // Accessible name for the checkbox (multi-select toggle)
    AutomationProperties::SetName(&checkbox, "Select message")?;
    let checkbox_element: FrameworkElement = checkbox.cast()?;
    checkbox_element.SetVerticalAlignment(VerticalAlignment::Center)?;

    // Quick-actions bar: hidden by default, revealed on hover.
    let actions_bar = ui::stack(Orientation::Horizontal, 4.0)?;
    ui::margin_all(&actions_bar, 4.0)?;
    ui::set_visible(&actions_bar, false)?;

    let row = Grid::new().context("could not create a message row")?;
    ui::add_column(&row, GridUnitType::Auto, 0.0)?;
    let _ = ui::star_column(&row)?;
    ui::add_column(&row, GridUnitType::Auto, 0.0)?;
    ui::set_column(&checkbox, 0)?;
    ui::append(&row, &checkbox)?;
    ui::set_column(&button, 1)?;
    ui::append(&row, &button)?;
    ui::set_column(&actions_bar, 2)?;
    ui::append(&row, &actions_bar)?;
    Ok((row, button, checkbox, Some(actions_bar), chevron_toggle))
}

fn outbox_entry_row(entry: &OutboxEntry, _now: i64) -> Result<Button> {
    let column = ui::stack(Orientation::Vertical, 2.0)?;
    ui::margin_all(&column, 6.0)?;

    let line = ui::grid_row(&[(GridUnitType::Auto, 0.0), (GridUnitType::Star, 1.0)])?;

    let state_text = entry.state.as_str().to_uppercase();
    let state_label = ui::text(&state_text)?;
    // Use the active palette: the hardcoded light colors were unreadable
    // in the dark theme.
    let colors = design_tokens::tokens().colors;
    // Add color based on state
    match entry.state {
        OutboxState::Queued => state_label.SetForeground(&ui::solid_brush(colors.info)?)?,
        OutboxState::Sending => state_label.SetForeground(&ui::solid_brush(colors.warning)?)?,
        OutboxState::Failed => state_label.SetForeground(&ui::solid_brush(colors.error)?)?,
        OutboxState::Sent => state_label.SetForeground(&ui::solid_brush(colors.success)?)?,
    }
    ui::append(&line, &state_label)?;

    if let Some(error) = &entry.last_error {
        let error_label = ui::text(&format!("— {}", error))?;
        ui::set_column(&error_label, 1)?;
        ui::append(&line, &error_label)?;
    } else {
        let attempts_label = ui::text(&format!("attempt {}/5", entry.attempts.saturating_add(1)))?;
        ui::set_column(&attempts_label, 1)?;
        ui::append(&line, &attempts_label)?;
    }
    ui::append(&column, &line)?;

    // Parse envelope to show recipient
    let subject = if let Ok(env) = serde_json::from_str::<OutgoingEnvelope>(&entry.envelope_json) {
        let to = env.to.join(", ");
        let cc = if env.cc.is_empty() {
            String::new()
        } else {
            format!(" (Cc: {})", env.cc.join(", "))
        };
        format!("To: {}{}", to, cc)
    } else {
        "Unknown recipient".to_owned()
    };
    let subject_label = ui::text(&subject)?;
    ui::append(&column, &subject_label)?;

    let button = ui::content_button(&column, Some(&format!("Outbox entry: {}", subject)), None)?;
    ui::padding(&button, 0.0, 0.0, 0.0, 0.0)?;
    Ok(button)
}

/// The recipient of a queued message, used in the discard confirmation so
/// the user can see which message is about to go.
fn outbox_entry_recipient(entry: &OutboxEntry) -> String {
    let Ok(env) = serde_json::from_str::<OutgoingEnvelope>(&entry.envelope_json) else {
        return "an unknown recipient".to_owned();
    };
    let recipients = env
        .recipients()
        .into_iter()
        .filter(|address| !address.trim().is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    if recipients.is_empty() {
        "an unknown recipient".to_owned()
    } else {
        recipients
    }
}

/// Build the keyboard shortcuts help dialog using XAML (ContentDialog for proper modality).
fn build_shortcuts_window(xaml_root: &XamlRoot) -> Result<ContentDialog> {
    let dialog = ContentDialog::new().context("could not create shortcuts dialog")?;
    dialog.SetTitle(&ui::text("Keyboard Shortcuts")?)?;
    dialog.SetPrimaryButtonText("Close")?;
    dialog.SetDefaultButton(ContentDialogButton::Primary)?;
    ui::set_xaml_root(&dialog, xaml_root)?;

    // Build content from XAML
    let content = ui::load::<StackPanel>(
        r#"
        <StackPanel xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation" 
                    Orientation="Vertical" Spacing="8" Margin="24,16,24,24">
            <TextBlock Text="Mailin Keyboard Shortcuts" FontSize="18" FontWeight="SemiBold" Margin="0,0,0,8"/>
            <StackPanel Orientation="Vertical" Spacing="4">
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Ctrl+N" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="New message"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Ctrl+R" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Reply to selected message"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Ctrl+Shift+R" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Reply all"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Ctrl+Shift+F" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Forward"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Ctrl+F" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Search mail"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="F5" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Synchronize"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Ctrl+Shift+A" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Add account"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Ctrl+Shift+P" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Preferences"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Ctrl+Enter" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Send message (in composer)"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="↑ / ↓" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Navigate message list"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Space" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Tick or untick the focused message"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Ctrl+A" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Select all messages"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Esc" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Clear the selection"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Enter" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Open selected message"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="F1" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Show this help"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="F3" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Find in message"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Delete" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Move the focused message to Trash"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Ctrl+Del" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Delete the focused message permanently"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Ctrl+M" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Move the focused message to a folder"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Ctrl+Shift+E" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Archive the focused message"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Ctrl+Shift+J" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Mark the focused message as junk"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Ctrl+Shift+K" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="Move the focused message out of Junk"/>
                </Grid>
                <Grid>
                    <Grid.ColumnDefinitions>
                        <ColumnDefinition Width="Auto"/>
                        <ColumnDefinition Width="24"/>
                        <ColumnDefinition Width="*"/>
                    </Grid.ColumnDefinitions>
                    <TextBlock Grid.Column="0" Text="Ctrl+Shift+N" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                    <TextBlock Grid.Column="2" Text="New folder"/>
                </Grid>
                <TextBlock Text="Ctrl+Shift+P opens Preferences: this build has no Ctrl+, chord." FontSize="12" Opacity="0.7" TextWrapping="Wrap"/>
                <TextBlock Text="Ctrl+/ is not available in this build." FontSize="12" Opacity="0.7" TextWrapping="Wrap"/>
            </StackPanel>
        </StackPanel>
        "#,
    )?;

    // Give the content a floor so the shortcut list does not collapse.
    ui::min_width(&content, 420.0)?;
    ui::min_height(&content, 320.0)?;
    ui::set_content(&dialog, &content)?;

    Ok(dialog)
}
