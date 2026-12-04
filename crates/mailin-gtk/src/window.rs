//! The three-pane mail window: folders, message list and reader.
//!
//! The window owns no mail state of its own: everything is read from the core
//! store. A small timer drains the core event channel and refreshes the widgets
//! that changed, which keeps the UI correct regardless of whether an update
//! came from the network worker or from a local edit.

use libadwaita as adw;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gdk::{Key, ModifierType};
use gdk_pixbuf::prelude::*;
use glib::variant::ToVariant;
use gtk::accessible::Property;
use gtk::prelude::*;
use gtk::{gio, glib, pango};
use mailin_core::{
    Account, AccountId, AttachmentMeta, ClientEvent, Folder, FolderId, FolderRole, MessageHeader,
    MessageId, MessageListDensity, OutboxEntry, OutboxState, OutgoingEnvelope, OutgoingMessage,
    SyncStatus,
};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::TryRecvError;
use webkit6::prelude::*;

use crate::app::AppState;
use crate::background;
use crate::compose;
use crate::format;
use crate::html;

/// How often the core event channel is drained on the GTK main loop.
const EVENT_POLL: Duration = Duration::from_millis(mailin_core::ui_constants::EVENT_POLL_MILLIS);
/// Debounce for the search entry.
const SEARCH_DELAY: Duration = Duration::from_millis(250);
const SEARCH_LIMIT: u32 = mailin_core::ui_constants::SEARCH_LIMIT;
const MAX_PAGE: u32 = mailin_core::ui_constants::MAX_PAGE;

/// Responsive breakpoints (in CSS pixels), shared with the WinUI front-end
/// via `mailin_core::ui_constants`.
const BREAKPOINT_MOBILE: f64 = mailin_core::ui_constants::BREAKPOINT_MOBILE;
const BREAKPOINT_TABLET: f64 = mailin_core::ui_constants::BREAKPOINT_TABLET;

/// Which panes are visible at a given window width. Kept as a pure decision so
/// the boundary values can be unit-tested without a display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayoutMode {
    Mobile,
    Tablet,
    Desktop,
}

fn layout_for_width(width: f64) -> LayoutMode {
    if width < BREAKPOINT_MOBILE {
        LayoutMode::Mobile
    } else if width < BREAKPOINT_TABLET {
        LayoutMode::Tablet
    } else {
        LayoutMode::Desktop
    }
}

/// Search entry width in characters. A full-width entry plus the header's
/// icon buttons exceeds the toolbar's minimum width on laptop screens, so
/// keep it compact until there is room for the long form.
fn search_width_chars(width: f64) -> i32 {
    if width >= 1280.0 { 18 } else { 12 }
}

/// Secondary header controls (history, search scope, manual sync) all have an
/// identical overflow-menu item and an accelerator. Show them only at desktop
/// width so the header bar stays sparse on laptops; the search entry and the
/// sync-status indicator remain at every width.
fn show_secondary_header_actions(width: f64) -> bool {
    layout_for_width(width) == LayoutMode::Desktop
}

#[derive(Debug, Default, Clone)]
struct Selection {
    account: Option<AccountId>,
    folder: Option<FolderId>,
    /// When `true`, the message list shows outbox entries instead of the selected folder.
    show_outbox: bool,
    /// When `true`, the message list shows unified inbox across all accounts.
    unified_inbox: bool,
    message: Option<MessageId>,
    /// Outbox entries currently shown (when show_outbox is true)
    outbox_entries: Vec<OutboxEntry>,
    query: String,
    search: bool,
    /// Search scope: false = current folder, true = all mail
    search_all_mail: bool,
    /// Number of headers requested for the current folder.
    limit: u32,
    /// Current window width for responsive layout.
    window_width: f64,
    /// Whether we're in mobile layout (stack navigation).
    is_mobile: bool,
    /// Navigation stack for mobile message list -> reader navigation.
    nav_stack: Vec<NavTarget>,
}

/// Navigation target for mobile stack navigation.
#[derive(Debug, Clone)]
enum NavTarget {
    MessageReader,
}

struct Widgets {
    window: adw::ApplicationWindow,
    title: adw::WindowTitle,
    /// Folder sidebar toggle; hidden until an account exists.
    sidebar_toggle: gtk::ToggleButton,
    stack: gtk::Stack,
    toast: adw::ToastOverlay,
    /// E15: hidden status role that mirrors toasts for screen readers.
    live_region: gtk::Label,
    banner: adw::Banner,
    /// Revealer wrapping the error banner + its dismiss button (S5).
    banner_row: gtk::Revealer,
    banner_dismiss: gtk::Button,
    account_dropdown: gtk::DropDown,
    add_button: gtk::Button,
    account_menu_button: gtk::MenuButton,
    compose_button: gtk::Button,
    empty_add: gtk::Button,
    /// Header refresh button; hidden until an account exists.
    sync_button: gtk::Button,
    /// First-run progress view: stage label and "Skip and open mail" link.
    progress_label: gtk::Label,
    progress_skip: gtk::Button,
    folder_list: gtk::ListBox,
    folder_stack: gtk::Stack,
    list_title: gtk::Label,
    archive_button: gtk::Button,
    junk_button: gtk::Button,
    trash_button: gtk::Button,
    message_menu_button: gtk::MenuButton,
    /// Enter/leave multi-select mode from the header bar.
    select_button: gtk::ToggleButton,
    bulk_bar: gtk::Revealer,
    bulk_count: gtk::Label,
    bulk_select_all: gtk::Button,
    bulk_select_none: gtk::Button,
    bulk_read: gtk::Button,
    bulk_unread: gtk::Button,
    bulk_flag: gtk::Button,
    bulk_unflag: gtk::Button,
    bulk_move: gtk::Button,
    bulk_clear: gtk::Button,
    message_list: gtk::ListBox,
    /// Scroller for the message list, whose vertical offset is preserved
    /// across background refreshes (E1).
    message_scroller: gtk::ScrolledWindow,
    message_empty: adw::StatusPage,
    /// Contextual action on the empty page (Clear search / Retry).
    message_empty_action: gtk::Button,
    list_stack: gtk::Stack,
    load_more: gtk::Button,
    search: gtk::SearchEntry,
    scope_button: gtk::ToggleButton,
    history_button: gtk::Button,
    overflow_button: gtk::MenuButton,
    reader_stack: gtk::Stack,
    reader_subject: gtk::Label,
    reader_avatar: adw::Avatar,
    reader_from: gtk::Label,
    reader_to: gtk::Label,
    reader_cc: gtk::Label,
    reader_date: gtk::Label,
    remote_panel: gtk::Revealer,
    remote_once: gtk::Button,
    remote_trust: gtk::Button,
    remote_manage: gtk::Button,
    remote_dismiss: gtk::Button,
    reader_attachments: gtk::Box,
    reader_find_revealer: gtk::Revealer,
    reader_find_entry: gtk::SearchEntry,
    reader_find_prev: gtk::Button,
    reader_find_next: gtk::Button,
    reader_find_close: gtk::Button,
    reader_find_status: gtk::Label,
    reader_body: gtk::Box,
    read_button: gtk::Button,
    flag_button: gtk::ToggleButton,
    html_button: gtk::ToggleButton,
    reply_button: gtk::Button,
    reply_all_button: gtk::Button,
    forward_button: gtk::Button,
    sync_status: gtk::Image,
    /// Back button for mobile navigation (reader -> message list).
    back_button: gtk::Button,
    /// Message list pane; hidden while the mobile reader is on screen.
    list_pane: gtk::Box,
    /// Paned widget for message list / reader split.
    split: adw::OverlaySplitView,
    /// List/reader split, persisted on close (C5).
    paned: gtk::Paned,
}

/// An attachment whose bytes are needed before the save dialog can open.
/// `target_dir`, when set, means "save there" instead of prompting (e.g. Download all).
#[derive(Debug, Clone)]
struct PendingAttachment {
    message_id: MessageId,
    attachment: AttachmentMeta,
    target_dir: Option<PathBuf>,
}

/// Holder for a mailto: draft that should be opened on the next window creation.
/// Used when the mailto: link activates before the main window exists.
static MAILTO_DRAFT: std::sync::Mutex<Option<OutgoingMessage>> = std::sync::Mutex::new(None);

/// Request a new compose window (e.g. from `--compose` / desktop action).
static COMPOSE_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Public API to set a mailto draft for the next window.
pub fn set_mailto_draft(draft: OutgoingMessage) {
    if let Ok(mut guard) = MAILTO_DRAFT.lock() {
        *guard = Some(draft);
    }
}

/// Take the mailto draft if one was set.
pub fn take_mailto_draft() -> Option<OutgoingMessage> {
    if let Ok(mut guard) = MAILTO_DRAFT.lock() {
        guard.take()
    } else {
        None
    }
}

/// Request a new compose window on the next activation / when the main window is ready.
pub fn set_compose_requested() {
    COMPOSE_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
}

fn take_compose_requested() -> bool {
    COMPOSE_REQUESTED.swap(false, std::sync::atomic::Ordering::SeqCst)
}

// The live main window, weakly held on the GTK main thread so runtime
// `mailto:` activations can find it after startup.
thread_local! {
    static MAIN_WINDOW: RefCell<Option<std::rc::Weak<MainWindow>>> =
        const { RefCell::new(None) };
}

/// Cached attachment thumbnails, keyed by (message id, MIME part id).
type PreviewCache = std::collections::HashMap<(MessageId, String), Option<gtk::gdk::Texture>>;

/// Monotonic id for each window instance, so that background results started
/// by one window are never applied to another.
static NEXT_WINDOW_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The live window, if any, for background work that finished after the user
/// navigated or closed the UI (the fetch result ferry below runs on the main
/// thread, so `Rc` handling here is fine).
fn live_window() -> Option<Rc<MainWindow>> {
    MAIN_WINDOW
        .with(|slot| slot.borrow().clone())
        .and_then(|weak| weak.upgrade())
}

/// Open (or queue) the mailto draft captured at launch or runtime.
///
/// If the main window exists, present it and open the composer now; otherwise
/// keep the draft for the next window creation.
pub fn handle_mailto_draft() {
    let Some(draft) = take_mailto_draft() else {
        return;
    };
    let window = MAIN_WINDOW
        .with(|slot| slot.borrow().clone())
        .and_then(|weak| weak.upgrade());
    match window {
        Some(window) => {
            window.present();
            if window.selection.borrow().account.is_none() {
                // The accounts are still loading: keep the draft until an
                // account is selected.
                set_mailto_draft(draft);
                return;
            }
            window.open_compose_loading(draft);
        }
        None => {
            // No window yet; leave it for MainWindow::new to consume.
            set_mailto_draft(draft);
        }
    }
}

/// Open a new compose window if one was requested (e.g. `--compose`).
pub fn handle_compose_requested() {
    if !take_compose_requested() {
        return;
    }
    let window = MAIN_WINDOW
        .with(|slot| slot.borrow().clone())
        .and_then(|weak| weak.upgrade());
    if let Some(window) = window {
        window.present();
        if window.selection.borrow().account.is_none() {
            // The accounts are still loading: keep the request until an
            // account is selected.
            set_compose_requested();
            return;
        }
        window.open_compose_new();
    } else {
        // No window yet; MainWindow::new will consume the flag.
        set_compose_requested();
    }
}

/// Which differentiated empty state the message list is showing (C2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum EmptyState {
    #[default]
    Normal,
    Preparing,
    NoResults,
    Offline,
    Error,
}

/// One error to surface on the banner. `account_id` is `None` for
/// background-worker failures that carry no account context.
struct BannerError {
    account_id: Option<AccountId>,
    friendly: String,
    retryable: bool,
    details: String,
}

pub struct MainWindow {
    app: Rc<AppState>,
    selection: RefCell<Selection>,
    accounts: RefCell<Vec<Account>>,
    folders: RefCell<Vec<Folder>>,
    messages: RefCell<Vec<MessageHeader>>,
    /// Message rows kept across refreshes, keyed by message id together with
    /// the content signature they were built from. Unchanged rows are re-used
    /// instead of rebuilding a whole page on every sync event.
    message_rows:
        RefCell<std::collections::HashMap<MessageId, (messages::RowSignature, gtk::ListBoxRow)>>,
    /// Set while widgets are being updated from code; signal handlers ignore
    /// those changes so a refresh never re-enters itself.
    programmatic: Cell<bool>,
    /// Multi-select mode: the bulk bar stays visible and selection has an
    /// explicit Done action instead of lingering after a bulk operation.
    selection_mode: Cell<bool>,
    search_generation: Cell<u64>,
    closed: Rc<Cell<bool>>,
    /// Identifies this window instance. Background fetches started by this
    /// window only apply their results to it, never to a later window that
    /// replaces it.
    window_id: Cell<u64>,
    html_view: RefCell<Option<webkit6::WebView>>,
    /// HTML view currently targeted by find-in-message (main or decrypted).
    find_target_view: Rc<RefCell<Option<webkit6::WebView>>>,
    /// Per-message HTML/plain choice (E4). Falls back to the user preference
    /// for messages the user has not toggled yet.
    html_modes: RefCell<std::collections::HashMap<MessageId, bool>>,
    /// True while the first-account onboarding progress view is on screen.
    first_run: Cell<bool>,
    /// 0 = connecting, 1 = discovering folders, 2 = fetching headers.
    onboarding_stage: Cell<u8>,
    /// The empty state currently shown in the message list.
    empty_state: Cell<EmptyState>,
    /// Next message-list render should start at the top (folder/search change)
    /// instead of restoring the previous scroll offset.
    reset_scroll: Cell<bool>,
    /// Message for which the user explicitly allowed remote content.
    remote_allowed: Cell<Option<MessageId>>,
    pending_attachment: Rc<RefCell<Vec<PendingAttachment>>>,
    /// Last folder used by "Save all", remembered across messages (E7).
    attachment_dir: Rc<RefCell<Option<PathBuf>>>,
    /// Bumped on every `refresh_folders`; background fetches whose
    /// generation no longer matches are dropped instead of rendered.
    folders_generation: Cell<u64>,
    /// A folder fetch is running; further requests are coalesced into one
    /// follow-up refresh instead of starting a thread per event.
    folders_inflight: Cell<bool>,
    folders_pending: Cell<bool>,
    /// Bumped on every `refresh_messages`; same staleness guard as folders.
    messages_generation: Cell<u64>,
    /// A message-list fetch is running; further requests are coalesced.
    messages_inflight: Cell<bool>,
    messages_pending: Cell<bool>,
    /// Bumped on every `render_body`; guards stale inline-image loads.
    reader_generation: Cell<u64>,
    /// Bumped on every `render_attachments`; guards stale attachment lists.
    attachment_generation: Cell<u64>,
    /// Decoded attachment thumbnails, keyed by (message, part). Background
    /// decodes deposit their results here so re-renders never re-decode.
    preview_cache: Rc<RefCell<PreviewCache>>,
    /// Thumbnail decodes currently running, to avoid duplicate work while the
    /// first decode of an attachment is still pending.
    preview_inflight: Rc<RefCell<std::collections::HashSet<(MessageId, String)>>>,
    /// Draft edit window per message, so selecting the same draft row again
    /// focuses the open composer instead of spawning a second one.
    last_draft: RefCell<Option<(MessageId, glib::WeakRef<gtk::Window>)>>,
    /// Expanded thread roots (thread_root_key) for threaded view.
    expanded_threads: RefCell<std::collections::HashSet<String>>,
    /// Last known sync status per account; drives the header chip so an
    /// offline or failed account stays visible while another is selected.
    sync_status: RefCell<std::collections::HashMap<AccountId, mailin_core::model::SyncStatus>>,
    /// Technical details of the currently shown error banner, for the
    /// Details dialog. Empty while no error is showing.
    error_details: RefCell<String>,
    /// Whether the banner's action button is "Retry" (retryable errors) or
    /// "Details" (at least one non-retryable error in the cycle).
    error_button_is_retry: Cell<bool>,
    widgets: Widgets,
}

/// The reader content, prepared off the main thread.
enum ReaderContent {
    /// The message is OpenPGP/MIME: the payload still has to be decrypted.
    Pgp(mailin_core::PgpMime),
    /// The HTML view is active and the document is ready to load.
    Html {
        document: String,
        /// Number of `cid:` references that could not be resolved.
        unresolved_cids: usize,
        /// Whether the document may load remote resources.
        allow_remote: bool,
        /// Whether the body refers to remote resources.
        has_remote: bool,
        /// The sender's domain, for the "always allow" button.
        sender_domain: Option<String>,
    },
    /// The plain-text view is active.
    Text {
        body: String,
        /// Whether the message also has an HTML part.
        has_html: bool,
    },
    /// The message only has an HTML body, but the reader shows plain text.
    HtmlOnly,
    /// The message has no readable body.
    Empty,
    /// The body still has to be downloaded.
    NotFetched,
    /// The body could not be read. The string is the technical detail shown
    /// behind the disclosure in the failure state (E6).
    Failed(String),
}

/// Search scope for a single-account search result, transferred from the
/// background fetch so the apply step can label the list.
#[derive(Clone, Copy)]
enum SearchScope {
    AllMail,
    CurrentFolder,
}

/// Result of the background message-list fetch in `refresh_messages`.
enum MessageFetch {
    /// Nothing to do (e.g. search requested but no account): keep the list.
    NoChange,
    /// No folder/outbox selected: clear the list.
    Clear,
    Failed(String),
    Unified(Vec<MessageHeader>),
    UnifiedSearch {
        results: Vec<MessageHeader>,
        failure: Option<String>,
    },
    Search {
        results: Vec<MessageHeader>,
        scope: SearchScope,
    },
    Outbox {
        entries: Vec<OutboxEntry>,
    },
    Flat {
        messages: Vec<MessageHeader>,
        title: String,
        more: bool,
    },
    Threaded {
        flat_messages: Vec<MessageHeader>,
        title: String,
    },
}

impl MainWindow {
    pub fn new(application: &adw::Application, app: Rc<AppState>) -> Rc<Self> {
        let (window_width, window_height, paned_position) = {
            let ui = &app.config.borrow().ui;
            (
                ui.window_width.max(640),
                ui.window_height.max(480),
                ui.paned_position.max(200),
            )
        };
        let window = adw::ApplicationWindow::builder()
            .application(application)
            .title("Mailin")
            .default_width(window_width)
            .default_height(window_height)
            .build();
        window.set_size_request(640, 480);

        let title = adw::WindowTitle::new("Mailin", "No account");
        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&title));

        let sidebar_toggle = gtk::ToggleButton::builder()
            .icon_name("sidebar-show-symbolic")
            .tooltip_text("Toggle folders")
            .active(true)
            .build();
        sidebar_toggle.add_css_class("flat");
        // Icon-only toggle: give screen readers a name.
        {
            sidebar_toggle.update_property(&[Property::Label("Toggle folders")]);
        }
        header.pack_start(&sidebar_toggle);

        let select_button = gtk::ToggleButton::builder()
            .icon_name("edit-select-all-symbolic")
            .tooltip_text("Select messages")
            .build();
        select_button.add_css_class("flat");
        select_button.set_size_request(32, 32);
        select_button.update_property(&[Property::Label("Select messages")]);
        header.pack_start(&select_button);

        // The folder toggle above is the only sidebar control. AdwOverlaySplitView
        // supplies its own toggle when collapsed, so a second "Menu" button here
        // would just duplicate the same action with a misleading label.

        // Back button for mobile navigation (message reader -> message list)
        let back_button = gtk::Button::builder()
            .icon_name("go-previous-symbolic")
            .tooltip_text("Back")
            .build();
        back_button.add_css_class("flat");
        back_button.set_visible(false); // Hidden by default, shown on mobile when in reader view
        {
            use gtk::accessible::Property;
            back_button.update_property(&[Property::Label("Back")]);
        }
        header.pack_start(&back_button);

        let compose_button = icon_button("mail-message-new-symbolic", "New message (Ctrl+N)");
        header.pack_start(&compose_button);

        let search = gtk::SearchEntry::builder()
            .placeholder_text("Search mail")
            .width_chars(18)
            .build();
        let sync_button = icon_button("view-refresh-symbolic", "Synchronize now (F5)");

        // Sync status indicator (icon + colour per state; screen readers get
        // an accessible name, not just a tooltip)
        let sync_status = gtk::Image::from_icon_name("network-transmit-receive-symbolic");
        sync_status.set_pixel_size(16);
        sync_status.set_accessible_role(gtk::AccessibleRole::Status);
        sync_status.add_css_class("sync-status-idle");
        sync_status.set_tooltip_text(Some("Sync status: Idle"));
        {
            sync_status.update_property(&[Property::Label("Sync status: Idle")]);
        }

        // Search scope. E12: expose the toggle in the header as well as the
        // overflow menu, so switching between current-folder and all-mail
        // search is discoverable. The icon keeps the header compact at the
        // breakpoints where the search entry is narrow.
        let scope_button = gtk::ToggleButton::builder()
            .icon_name("folder-symbolic")
            .tooltip_text("Search this folder only")
            .build();
        scope_button.add_css_class("flat");
        scope_button.set_size_request(32, 32);
        scope_button.update_property(&[Property::Label("Search this folder only")]);

        // Search history button
        let history_button = icon_button("view-history-symbolic", "Search history");
        history_button.add_css_class("flat");

        // Overflow-menu actions. Always visible (GNOME-style app menu); the
        // search-specific toggles here stay in step with the toolbar via the
        // `search-all-mail` stateful action. View actions form one section;
        // the app-level items (Preferences / Shortcuts / About) form the final
        // section, per the GNOME primary-menu pattern (S3).
        let overflow_menu = gio::Menu::new();
        let view_section = gio::Menu::new();
        view_section.append(Some("Search in _all mail"), Some("win.search-all-mail"));
        view_section.append(Some("Search _history"), Some("win.search-history"));
        view_section.append(Some("_Synchronize now"), Some("win.sync"));
        view_section.append(Some("_New message"), Some("win.compose"));
        overflow_menu.append_section(None, &view_section);
        let app_section = gio::Menu::new();
        app_section.append(Some("_Preferences"), Some("win.preferences"));
        app_section.append(Some("_Keyboard shortcuts"), Some("win.show-help-overlay"));
        app_section.append(Some("_About Mailin"), Some("win.about"));
        app_section.append(Some("_Quit"), Some("app.quit"));
        overflow_menu.append_section(None, &app_section);
        let overflow_button = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text("More actions")
            .menu_model(&overflow_menu)
            .build();
        overflow_button.add_css_class("flat");
        {
            overflow_button.update_property(&[Property::Label("More actions")]);
        }

        // pack_end stacks right-to-left, so the primary menu is packed first
        // to sit at the far end of the header bar (S2).
        header.pack_end(&overflow_button);
        header.pack_end(&sync_button);
        header.pack_end(&sync_status);
        header.pack_end(&history_button);
        header.pack_end(&scope_button);
        header.pack_end(&search);

        // ---------------------------------------------------------- sidebar
        let account_dropdown = gtk::DropDown::new(
            Some(gtk::StringList::new(&[] as &[&str])),
            None::<gtk::Expression>,
        );
        account_dropdown.set_hexpand(true);
        account_dropdown.set_tooltip_text(Some("Switch account"));
        let add_button = icon_button("list-add-symbolic", "Add account (Ctrl+Shift+A)");

        // Account menu button with edit/remove options
        let account_menu = gtk::PopoverMenu::from_model(None::<&gio::MenuModel>);
        let account_menu_button = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text("Account options")
            .popover(&account_menu)
            .build();
        {
            account_menu_button.update_property(&[Property::Label("Account options")]);
        }

        let account_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        account_bar.set_margin_top(8);
        account_bar.set_margin_bottom(8);
        account_bar.set_margin_start(12);
        account_bar.set_margin_end(12);
        account_bar.append(&account_dropdown);
        account_bar.append(&add_button);
        account_bar.append(&account_menu_button);

        let folder_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .build();
        folder_list.add_css_class("navigation-sidebar");
        let folder_scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&folder_list)
            .build();

        let folder_empty = adw::StatusPage::builder()
            .icon_name("folder-symbolic")
            .title("No folders")
            .description("Folders appear after the first synchronization.")
            .build();
        let folder_syncing = adw::StatusPage::builder()
            .title("Syncing folders…")
            .description("Folders appear after the first synchronization.")
            .build();
        let sync_spinner = gtk::Spinner::new();
        sync_spinner.set_spinning(true);
        sync_spinner.set_size_request(48, 48);
        folder_syncing.set_child(Some(&sync_spinner));
        let folder_stack = gtk::Stack::new();
        folder_stack.set_vexpand(true);
        folder_stack.add_named(&folder_scroller, Some("list"));
        folder_stack.add_named(&folder_empty, Some("empty"));
        folder_stack.add_named(&folder_syncing, Some("syncing"));
        folder_stack.set_visible_child_name("empty");

        let folders_label = gtk::Label::builder()
            .label("Folders")
            .xalign(0.0)
            .hexpand(true)
            .build();
        folders_label.add_css_class("heading");
        // Styled as a heading; give screen readers the same structure.
        folders_label.set_accessible_role(gtk::AccessibleRole::Heading);
        folders_label.update_property(&[Property::Level(2)]);
        let new_folder_button = icon_button("list-add-symbolic", "New folder (Ctrl+Shift+N)");
        new_folder_button.set_action_name(Some("win.new-folder"));
        let folders_header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        folders_header.set_margin_top(8);
        folders_header.set_margin_bottom(4);
        folders_header.set_margin_start(12);
        folders_header.set_margin_end(12);
        folders_header.append(&folders_label);
        folders_header.append(&new_folder_button);

        let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 0);
        sidebar.set_width_request(250);
        sidebar.append(&account_bar);
        sidebar.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        sidebar.append(&folders_header);
        sidebar.append(&folder_stack);

        // ------------------------------------------------------ message list
        let list_title = gtk::Label::new(Some("Inbox"));
        list_title.set_xalign(0.0);
        list_title.set_hexpand(true);
        list_title.set_ellipsize(pango::EllipsizeMode::End);
        list_title.add_css_class("heading");
        list_title.set_accessible_role(gtk::AccessibleRole::Heading);
        list_title.update_property(&[Property::Level(2)]);
        let list_header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        list_header.set_margin_top(10);
        list_header.set_margin_bottom(10);
        list_header.set_margin_start(14);
        list_header.set_margin_end(14);
        list_header.append(&list_title);

        let archive_button = icon_button(
            "package-x-generic-symbolic",
            "Archive selected (Ctrl+Shift+E)",
        );
        let junk_button = icon_button("dialog-warning-symbolic", "Mark as Junk (Ctrl+Shift+J)");
        let trash_button = icon_button("user-trash-symbolic", "Move to Trash (Delete)");
        let message_menu_button = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text("Message actions")
            .build();
        {
            message_menu_button.update_property(&[Property::Label("Message actions")]);
        }
        list_header.append(&archive_button);
        list_header.append(&junk_button);
        list_header.append(&trash_button);
        list_header.append(&message_menu_button);

        // Bulk action bar: revealed while rows are selected in the list.
        let bulk_count = gtk::Label::new(Some("0 selected"));
        bulk_count.add_css_class("dim-label");
        let bulk_select_all = gtk::Button::with_label("Select all");
        bulk_select_all.add_css_class("flat");
        bulk_select_all.set_tooltip_text(Some("Select every message in the list (Ctrl+A)"));
        let bulk_select_none = gtk::Button::with_label("Select none");
        bulk_select_none.add_css_class("flat");
        bulk_select_none.set_tooltip_text(Some("Clear the selection"));
        let bulk_read = icon_button("mail-mark-read-symbolic", "Mark selected as read");
        let bulk_unread = icon_button("mail-mark-unread-symbolic", "Mark selected as unread");
        let bulk_flag = icon_button("starred-symbolic", "Star selected");
        let bulk_unflag = icon_button("non-starred-symbolic", "Unstar selected");
        let bulk_move = gtk::Button::with_label("Move…");
        bulk_move.add_css_class("flat");
        bulk_move.set_tooltip_text(Some("Move selected messages to a folder (Ctrl+M)"));
        let bulk_clear = icon_button("edit-clear-symbolic", "Done — clear selection (Escape)");
        let bulk_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        bulk_row.set_margin_top(4);
        bulk_row.set_margin_bottom(4);
        bulk_row.set_margin_start(14);
        bulk_row.set_margin_end(8);
        bulk_row.append(&bulk_count);
        bulk_row.append(&bulk_select_all);
        bulk_row.append(&bulk_select_none);
        let bulk_spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        bulk_spacer.set_hexpand(true);
        bulk_row.append(&bulk_spacer);
        bulk_row.append(&bulk_read);
        bulk_row.append(&bulk_unread);
        bulk_row.append(&bulk_flag);
        bulk_row.append(&bulk_unflag);
        bulk_row.append(&bulk_move);
        bulk_row.append(&bulk_clear);
        let bulk_bar = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .reveal_child(false)
            .child(&bulk_row)
            .build();

        let message_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Multiple)
            // Clicks must select first and activate on the second press so
            // that GTK's Ctrl/Shift+click toggle and extend handling applies.
            .activate_on_single_click(false)
            .build();
        message_list.add_css_class("navigation-sidebar");
        let message_scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&message_list)
            .build();
        // A single StatusPage whose title, description and action are switched
        // by `set_message_empty_state` (C2). This keeps one stack page while
        // giving each situation its own copy and one relevant action.
        let message_empty_action = gtk::Button::with_label("Retry");
        message_empty_action.add_css_class("suggested-action");
        message_empty_action.add_css_class("pill");
        message_empty_action.set_visible(false);
        let message_empty = adw::StatusPage::builder()
            .icon_name("mail-unread-symbolic")
            .title("No messages")
            .description("This folder is empty.")
            .child(&message_empty_action)
            .build();
        let list_stack = gtk::Stack::new();
        list_stack.set_vexpand(true);
        list_stack.add_named(&message_scroller, Some("list"));
        list_stack.add_named(&message_empty, Some("empty"));
        list_stack.set_visible_child_name("empty");

        let load_more = gtk::Button::with_label("Load more");
        load_more.add_css_class("flat");
        load_more.set_margin_top(6);
        load_more.set_margin_bottom(6);
        load_more.set_visible(false);

        let list_pane = gtk::Box::new(gtk::Orientation::Vertical, 0);
        list_pane.set_size_request(300, -1);
        list_pane.append(&list_header);
        list_pane.append(&bulk_bar);
        list_pane.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        list_pane.append(&list_stack);
        list_pane.append(&load_more);

        // ------------------------------------------------------------ reader
        let reader_subject = gtk::Label::new(None);
        reader_subject.set_wrap(true);
        reader_subject.set_xalign(0.0);
        reader_subject.add_css_class("title-2");
        reader_subject.set_accessible_role(gtk::AccessibleRole::Heading);
        reader_subject.update_property(&[Property::Level(1)]);

        let reader_avatar = adw::Avatar::builder()
            .size(40)
            .show_initials(true)
            .text("?")
            .build();
        reader_avatar.set_valign(gtk::Align::Start);

        let reader_from = gtk::Label::new(None);
        reader_from.set_wrap(true);
        reader_from.set_xalign(0.0);
        reader_from.add_css_class("heading");

        let reader_to = gtk::Label::new(None);
        reader_to.set_wrap(true);
        reader_to.set_xalign(0.0);
        reader_to.add_css_class("dim-label");
        reader_to.add_css_class("caption");

        let reader_cc = gtk::Label::new(None);
        reader_cc.set_wrap(true);
        reader_cc.set_xalign(0.0);
        reader_cc.add_css_class("dim-label");
        reader_cc.add_css_class("caption");

        let reader_date = gtk::Label::new(None);
        reader_date.set_xalign(0.0);
        reader_date.add_css_class("dim-label");
        reader_date.add_css_class("caption");

        let reader_attachments = gtk::Box::new(gtk::Orientation::Vertical, 6);
        reader_attachments.set_visible(false);

        // Remote-content banner: "Load once" keeps the session behaviour of the
        // old adw::Banner; the second action trusts the sender's domain on the
        // account, which is why the banner is a plain two-button box.
        let remote_text =
            gtk::Label::new(Some("Remote content is blocked to protect your privacy."));
        remote_text.set_xalign(0.0);
        remote_text.set_hexpand(true);
        remote_text.set_wrap(true);
        // Announce the block when the prompt is revealed: a privacy condition
        // the user must know about, not just see (R2).
        remote_text.set_accessible_role(gtk::AccessibleRole::Alert);
        let remote_once = gtk::Button::with_label("Load once");
        remote_once.add_css_class("flat");
        let remote_trust = gtk::Button::with_label("Always allow sender");
        remote_trust.add_css_class("flat");
        let remote_manage = gtk::Button::with_label("Manage trusted senders");
        remote_manage.add_css_class("flat");
        remote_manage.add_css_class("link");
        remote_manage.set_tooltip_text(Some("Open the account settings to review allowed domains"));
        let remote_dismiss = gtk::Button::from_icon_name("window-close-symbolic");
        remote_dismiss.add_css_class("flat");
        remote_dismiss.set_size_request(32, 32);
        remote_dismiss.set_tooltip_text(Some("Not now"));
        remote_dismiss.update_property(&[gtk::accessible::Property::Label(
            "Dismiss remote content prompt",
        )]);
        // Two rows: the explanation wraps on its own, and the actions below
        // wrap into additional lines instead of clipping a narrow reader.
        let remote_actions = gtk::FlowBox::builder()
            .orientation(gtk::Orientation::Horizontal)
            .row_spacing(4)
            .column_spacing(6)
            .build();
        remote_actions.append(&remote_once);
        remote_actions.append(&remote_trust);
        remote_actions.append(&remote_manage);
        remote_actions.append(&remote_dismiss);
        let remote_row = gtk::Box::new(gtk::Orientation::Vertical, 4);
        remote_row.add_css_class("remote-banner");
        remote_row.append(&remote_text);
        remote_row.append(&remote_actions);
        let remote_panel = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .reveal_child(false)
            .child(&remote_row)
            .build();

        // Find-in-message bar (for HTML reader)
        let reader_find_entry = gtk::SearchEntry::builder()
            .placeholder_text("Find in message")
            .hexpand(true)
            .build();
        let reader_find_prev = icon_button("go-up-symbolic", "Previous match");
        let reader_find_next = icon_button("go-down-symbolic", "Next match");
        let reader_find_close = icon_button("window-close-symbolic", "Close find");
        let reader_find_status = gtk::Label::new(None);
        reader_find_status.add_css_class("dim-label");
        reader_find_status.add_css_class("caption");
        let reader_find_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        reader_find_bar.append(&reader_find_entry);
        reader_find_bar.append(&reader_find_prev);
        reader_find_bar.append(&reader_find_next);
        reader_find_bar.append(&reader_find_status);
        reader_find_bar.append(&reader_find_close);
        let reader_find_revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .reveal_child(false)
            .child(&reader_find_bar)
            .build();

        let reader_body = gtk::Box::new(gtk::Orientation::Vertical, 8);
        reader_body.set_margin_top(6);
        reader_body.set_margin_bottom(24);

        let flag_button = gtk::ToggleButton::builder()
            .icon_name("non-starred-symbolic")
            .tooltip_text("Star message")
            .build();
        flag_button.add_css_class("flat");
        {
            flag_button.update_property(&[Property::Label("Star message")]);
        }
        let read_button = icon_button("mail-mark-read-symbolic", "Mark as read");
        let html_button = gtk::ToggleButton::builder()
            .label("HTML")
            .tooltip_text("Show the original HTML body")
            .build();
        html_button.add_css_class("flat");

        let reply_button = icon_button("mail-reply-sender-symbolic", "Reply (Ctrl+R)");
        let reply_all_button =
            icon_button("mail-reply-all-symbolic", "Reply to all (Ctrl+Shift+R)");
        let forward_button = icon_button("mail-forward-symbolic", "Forward");

        let reader_actions = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        reader_actions.append(&html_button);
        reader_actions.append(&reply_button);
        reader_actions.append(&reply_all_button);
        reader_actions.append(&forward_button);
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        reader_actions.append(&spacer);
        reader_actions.append(&flag_button);
        reader_actions.append(&read_button);

        let reader_content = gtk::Box::new(gtk::Orientation::Vertical, 10);
        reader_content.set_margin_top(18);
        reader_content.set_margin_bottom(18);
        reader_content.set_margin_start(18);
        reader_content.set_margin_end(18);
        let reader_from_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        reader_from_row.set_valign(gtk::Align::Start);
        reader_from_row.append(&reader_avatar);
        reader_from_row.append(&reader_from);
        reader_from.set_hexpand(true);

        reader_content.append(&reader_subject);
        reader_content.append(&reader_from_row);
        reader_content.append(&reader_to);
        reader_content.append(&reader_cc);
        reader_content.append(&reader_date);
        reader_content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        // Actions belong below the message header: read who it is from before
        // being invited to act on it.
        reader_content.append(&reader_actions);
        reader_content.append(&remote_panel);
        reader_content.append(&reader_attachments);
        reader_content.append(&reader_find_revealer);
        reader_content.append(&reader_body);

        let clamp = adw::Clamp::builder()
            .maximum_size(900)
            .tightening_threshold(700)
            .child(&reader_content)
            .build();
        let reader_scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&clamp)
            .build();

        let reader_empty = adw::StatusPage::builder()
            .icon_name("mail-unread-symbolic")
            .title("Select a message")
            .description("Pick a message from the list to read it here.")
            .build();
        let reader_stack = gtk::Stack::new();
        reader_stack.set_vexpand(true);
        reader_stack.set_hexpand(true);
        reader_stack.set_size_request(360, -1);
        reader_stack.add_named(&reader_empty, Some("empty"));
        reader_stack.add_named(&reader_scroller, Some("message"));
        reader_stack.set_visible_child_name("empty");

        // ------------------------------------------------------------- panes
        let paned = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .start_child(&list_pane)
            .end_child(&reader_stack)
            .resize_start_child(true)
            .shrink_start_child(false)
            .resize_end_child(true)
            .shrink_end_child(false)
            .build();
        paned.set_position(paned_position);

        let split = adw::OverlaySplitView::builder()
            .sidebar(&sidebar)
            .content(&paned)
            .show_sidebar(true)
            .min_sidebar_width(220.0)
            .max_sidebar_width(320.0)
            .sidebar_position(gtk::PackType::Start)
            .build();
        split
            .bind_property("show-sidebar", &sidebar_toggle, "active")
            .flags(glib::BindingFlags::SYNC_CREATE | glib::BindingFlags::BIDIRECTIONAL)
            .build();

        // ------------------------------------------------------- empty state
        // Onboarding card: one primary action and nothing else (C1).
        let empty_add = gtk::Button::with_label("Add account…");
        empty_add.add_css_class("suggested-action");
        empty_add.add_css_class("pill");
        empty_add.set_halign(gtk::Align::Center);
        let empty_page = adw::StatusPage::builder()
            .icon_name("mail-unread-symbolic")
            .title("Welcome to Mailin")
            .description("Add a mail account to read and send mail.")
            .child(&empty_add)
            .build();

        // First-account progress view. The stage label advances as the engine
        // reports connection and sync progress; "Skip and open mail" always
        // dismisses it (C1).
        let progress_label = gtk::Label::new(Some("Connecting to IMAP…"));
        progress_label.add_css_class("dim-label");
        let progress_spinner = gtk::Spinner::new();
        progress_spinner.set_spinning(true);
        progress_spinner.set_size_request(48, 48);
        let progress_skip = gtk::Button::with_label("Skip and open mail");
        progress_skip.add_css_class("flat");
        progress_skip.add_css_class("link");
        let progress_details = gtk::Box::new(gtk::Orientation::Vertical, 12);
        progress_details.set_halign(gtk::Align::Center);
        progress_details.append(&progress_spinner);
        progress_details.append(&progress_label);
        progress_details.append(&progress_skip);
        let progress_page = adw::StatusPage::builder()
            .title("Setting up your account")
            .description("This usually takes a few seconds.")
            .child(&progress_details)
            .build();

        let stack = gtk::Stack::new();
        stack.set_vexpand(true);
        stack.add_named(&empty_page, Some("empty"));
        stack.add_named(&progress_page, Some("progress"));
        stack.add_named(&split, Some("mail"));
        stack.set_visible_child_name("empty");

        let banner = adw::Banner::new("");
        // A persistent condition stays until the user dismisses it (S5): the
        // banner keeps its Retry/Details action, and a separate close button
        // hides the row. AdwBanner has only one button slot, so the dismiss
        // control lives beside it.
        let banner_dismiss = gtk::Button::from_icon_name("window-close-symbolic");
        banner_dismiss.add_css_class("flat");
        banner_dismiss.set_tooltip_text(Some("Dismiss"));
        banner_dismiss.update_property(&[Property::Label("Dismiss error")]);
        let banner_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        banner.set_hexpand(true);
        banner_box.append(&banner);
        banner_box.append(&banner_dismiss);
        let banner_row = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .reveal_child(false)
            .child(&banner_box)
            .build();
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&banner_row);
        content.append(&stack);

        let toast = adw::ToastOverlay::new();
        toast.set_child(Some(&content));

        // E15: AdwToast is not announced by screen readers; a status role
        // mirrors the text so short confirmations are still heard. The label
        // must stay visible to remain in the accessibility tree, so it is
        // transparent and one pixel tall rather than hidden.
        let live_region = gtk::Label::new(None);
        live_region.set_accessible_role(gtk::AccessibleRole::Status);
        live_region.set_opacity(0.0);
        live_region.set_size_request(1, 1);
        content.append(&live_region);

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&toast));
        window.set_content(Some(&toolbar));

        let this = Rc::new(Self {
            app,
            selection: RefCell::new(Selection::default()),
            accounts: RefCell::new(Vec::new()),
            folders: RefCell::new(Vec::new()),
            messages: RefCell::new(Vec::new()),
            message_rows: RefCell::new(std::collections::HashMap::new()),
            programmatic: Cell::new(false),
            selection_mode: Cell::new(false),
            search_generation: Cell::new(0),
            closed: Rc::new(Cell::new(false)),
            window_id: Cell::new(NEXT_WINDOW_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)),
            html_view: RefCell::new(None),
            find_target_view: Rc::new(RefCell::new(None)),
            html_modes: RefCell::new(std::collections::HashMap::new()),
            first_run: Cell::new(false),
            onboarding_stage: Cell::new(0),
            empty_state: Cell::new(EmptyState::Normal),
            reset_scroll: Cell::new(true),
            remote_allowed: Cell::new(None),
            pending_attachment: Rc::new(RefCell::new(Vec::new())),
            attachment_dir: Rc::new(RefCell::new(None)),
            folders_generation: Cell::new(0),
            folders_inflight: Cell::new(false),
            folders_pending: Cell::new(false),
            messages_generation: Cell::new(0),
            messages_inflight: Cell::new(false),
            messages_pending: Cell::new(false),
            reader_generation: Cell::new(0),
            attachment_generation: Cell::new(0),
            preview_cache: Rc::new(RefCell::new(std::collections::HashMap::new())),
            preview_inflight: Rc::new(RefCell::new(std::collections::HashSet::new())),
            last_draft: RefCell::new(None),
            expanded_threads: RefCell::new(std::collections::HashSet::new()),
            sync_status: RefCell::new(std::collections::HashMap::new()),
            error_details: RefCell::new(String::new()),
            error_button_is_retry: Cell::new(false),
            widgets: Widgets {
                window,
                title,
                sidebar_toggle,
                stack,
                toast,
                live_region,
                banner,
                banner_row,
                banner_dismiss,
                account_dropdown,
                add_button,
                account_menu_button,
                compose_button,
                empty_add,
                sync_button,
                progress_label,
                progress_skip,
                folder_list,
                folder_stack,
                list_title,
                archive_button,
                junk_button,
                trash_button,
                message_menu_button,
                select_button,
                bulk_bar,
                bulk_count,
                bulk_select_all,
                bulk_select_none,
                bulk_read,
                bulk_unread,
                bulk_flag,
                bulk_unflag,
                bulk_move,
                bulk_clear,
                message_list,
                message_scroller,
                message_empty,
                message_empty_action,
                list_stack,
                load_more,
                search,
                scope_button,
                history_button,
                overflow_button,
                reader_stack,
                reader_subject,
                reader_avatar,
                reader_from,
                reader_to,
                reader_cc,
                reader_date,
                remote_panel,
                remote_once,
                remote_trust,
                remote_manage,
                remote_dismiss,
                reader_attachments,
                reader_find_revealer,
                reader_find_entry,
                reader_find_prev,
                reader_find_next,
                reader_find_close,
                reader_find_status,
                reader_body,
                read_button,
                flag_button,
                html_button,
                reply_button,
                reply_all_button,
                forward_button,
                sync_status,
                back_button,
                list_pane,
                split,
                paned,
            },
        });

        // Remember the window before the first refresh: background method
        // fetches resolve `live_window()` from this slot on completion.
        MAIN_WINDOW.with(|slot| *slot.borrow_mut() = Some(Rc::downgrade(&this)));

        Self::connect(&this);
        this.refresh_accounts();

        // A broken preferences file was reset to defaults at startup; say
        // so once the window is up.
        if let Some(warning) = this.app.config_warning.clone() {
            this.show_error(&warning);
        }
        // D3: a panic in the previous run leaves a one-shot notice.
        if let Some(notice) = crate::app::take_startup_notice() {
            this.show_error(&format!("Mailin recovered from a crash last run. {notice}"));
        }

        // A mailto: draft or a "compose" request that arrived before the
        // window was created is handled once the accounts are loaded and an
        // account is selected (see `apply_accounts`).

        this
    }

    pub fn present(&self) {
        self.widgets.window.present();
    }

    /// The reader's HTML/plain choice for one message (E4).
    fn html_mode_for(&self, message_id: MessageId) -> bool {
        self.html_modes
            .borrow()
            .get(&message_id)
            .copied()
            .unwrap_or_else(|| self.app.config.borrow().ui.html_enabled)
    }

    /// Show the first-account onboarding progress view (C1).
    fn begin_first_run(&self) {
        if self.first_run.get() {
            return;
        }
        self.first_run.set(true);
        self.onboarding_stage.set(0);
        self.widgets.progress_label.set_label("Connecting to IMAP…");
        self.widgets.stack.set_visible_child_name("progress");
        // An account with no mail, or a server that never reports progress,
        // must not trap the user behind onboarding.
        glib::timeout_add_local_once(Duration::from_secs(20), || {
            if let Some(window) = live_window()
                && window.first_run.get()
            {
                window.finish_first_run();
            }
        });
    }

    /// Advance the onboarding stage, but never backwards.
    fn advance_first_run(&self, stage: u8, label: &'static str) {
        if !self.first_run.get() || stage <= self.onboarding_stage.get() {
            return;
        }
        self.onboarding_stage.set(stage);
        self.widgets.progress_label.set_label(label);
    }

    /// Leave onboarding and reveal the mail window.
    fn finish_first_run(&self) {
        if !self.first_run.get() {
            return;
        }
        self.first_run.set(false);
        self.widgets.stack.set_visible_child_name("mail");
    }

    /// Set the message list's empty-state copy and contextual action (C2).
    fn set_message_empty_state(&self, state: EmptyState, detail: Option<&str>) {
        let (title, description, action): (String, String, Option<&str>) = match state {
            EmptyState::Normal => (
                "No messages".to_owned(),
                "This folder is empty.".to_owned(),
                Some("Sync now"),
            ),
            EmptyState::Preparing => (
                "Preparing your mailbox…".to_owned(),
                "Folders appear after the first synchronization.".to_owned(),
                Some("Sync now"),
            ),
            EmptyState::NoResults => {
                // E11: name the query so a typo is obvious at a glance.
                let query = self.selection.borrow().query.clone();
                let title = if query.trim().is_empty() {
                    "No results".to_owned()
                } else {
                    format!("No results for “{}”", query.trim())
                };
                (
                    title,
                    detail
                        .unwrap_or("Try a different search term, or clear the search.")
                        .to_owned(),
                    Some("Clear search"),
                )
            }
            EmptyState::Offline => (
                "You're offline".to_owned(),
                "Reconnect and sync to see your messages.".to_owned(),
                Some("Retry"),
            ),
            EmptyState::Error => (
                "Couldn't load messages".to_owned(),
                detail
                    .unwrap_or("Something went wrong while loading this folder.")
                    .to_owned(),
                Some("Retry"),
            ),
        };
        self.widgets.message_empty.set_title(&title);
        self.widgets
            .message_empty
            .set_description(Some(&description));
        if let Some(label) = action {
            self.widgets.message_empty_action.set_label(label);
            self.widgets.message_empty_action.set_visible(true);
        } else {
            self.widgets.message_empty_action.set_visible(false);
        }
        self.empty_state.set(state);
    }

    /// Persist the in-memory preferences. UI state (last folder, window
    /// geometry) is kept in the same config file so it survives restarts.
    ///
    /// The write itself is a worker task: this is called on every folder
    /// click, and a synchronous disk write there could stall the UI behind
    /// a slow filesystem. The snapshot is taken on the main thread so the
    /// worker never touches the `Rc<RefCell<Config>>`.
    fn save_config(&self) {
        let config = self.app.config.borrow().clone();
        background::spawn_result(
            move || mailin_core::Paths::discover().and_then(|paths| config.save(&paths)),
            |result| {
                if let Err(error) = result {
                    tracing::warn!("could not save preferences: {}", error.message);
                }
            },
        );
    }

    /// Synchronous save for the close path: the process may exit before a
    /// worker task gets to run, so the final geometry must be written here.
    fn save_config_blocking(&self) {
        let config = self.app.config.borrow();
        if let Err(error) = mailin_core::Paths::discover().and_then(|paths| config.save(&paths)) {
            tracing::warn!("could not save preferences: {error}");
        }
    }

    /// Wire signals and the event pump. The handlers hold an `Rc<Self>`, which
    /// keeps the window alive for the (single, process length) window
    /// lifetime; the event pump stops as soon as the window is closed.
    fn connect(this: &Rc<Self>) {
        // Keep the header buttons' sensitivity in step with their actions so
        // they grey out exactly when the menu items do (S4).
        for (button, action) in [
            (&this.widgets.archive_button, "archive"),
            (&this.widgets.junk_button, "junk"),
            (&this.widgets.trash_button, "delete"),
        ] {
            if let Some(action) = this.widgets.window.lookup_action(action) {
                action.bind_property("enabled", button, "sensitive").build();
            }
        }

        this.widgets.window.connect_close_request({
            let closed = Rc::clone(&this.closed);
            let this = Rc::clone(this);
            move |_| {
                closed.set(true);
                // Persist window geometry and the list/reader split (C5).
                {
                    let mut config = this.app.config.borrow_mut();
                    config.ui.window_width = this.widgets.window.width();
                    config.ui.window_height = this.widgets.window.height();
                    config.ui.paned_position = this.widgets.paned.position();
                }
                this.save_config_blocking();
                glib::Propagation::Proceed
            }
        });

        // Empty-state action: Clear search or Retry, depending on the state.
        this.widgets.message_empty_action.connect_clicked({
            let this = Rc::clone(this);
            move |_| match this.empty_state.get() {
                EmptyState::NoResults => this.clear_search(),
                EmptyState::Normal
                | EmptyState::Preparing
                | EmptyState::Offline
                | EmptyState::Error => this.sync_now(),
            }
        });

        // Dismiss the first-run progress view at any time.
        this.widgets.progress_skip.connect_clicked({
            let this = Rc::clone(this);
            move |_| this.finish_first_run()
        });

        // Shortcuts dialog (F1 / Ctrl+?). AdwDialog replaces the deprecated
        // GtkShortcutsWindow. The menu item and the key controller both go
        // through the same `win.show-help-overlay` action.
        let shortcuts = build_shortcuts_dialog();
        let show_shortcuts = gio::SimpleAction::new("show-help-overlay", None);
        show_shortcuts.connect_activate({
            let dialog = shortcuts.clone();
            let window = this.widgets.window.clone();
            move |_, _| dialog.present(Some(&window))
        });
        this.widgets.window.add_action(&show_shortcuts);
        let key_controller = gtk::EventControllerKey::new();
        key_controller.connect_key_pressed({
            let window = this.widgets.window.clone();
            let this = Rc::clone(this);
            move |_, keyval, _, state| {
                let ctrl = state.contains(ModifierType::CONTROL_MASK);
                if keyval == Key::F1 || (ctrl && (keyval == Key::question || keyval == Key::slash))
                {
                    let _ = gtk::prelude::WidgetExt::activate_action(
                        &window,
                        "win.show-help-overlay",
                        None,
                    );
                    glib::Propagation::Stop
                } else if keyval == Key::Escape && this.selection_mode.get() {
                    // Escape leaves multi-select from anywhere in the window,
                    // not only when the list itself has focus (M2).
                    this.exit_selection_mode();
                    glib::Propagation::Stop
                } else if ctrl
                    && (keyval == Key::plus || keyval == Key::equal || keyval == Key::KP_Add)
                {
                    // Reader text zoom (R3): Ctrl+Plus / Ctrl+Minus / Ctrl+0.
                    let view = this.html_view();
                    crate::html::step_zoom(&view, 0.1);
                    glib::Propagation::Stop
                } else if ctrl && (keyval == Key::minus || keyval == Key::KP_Subtract) {
                    let view = this.html_view();
                    crate::html::step_zoom(&view, -0.1);
                    glib::Propagation::Stop
                } else if ctrl && (keyval == Key::_0 || keyval == Key::KP_0) {
                    let view = this.html_view();
                    crate::html::reset_zoom(&view);
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
        });
        this.widgets.window.add_controller(key_controller);

        // Responsive layout update via AdwBreakpoint (M3a-2): event-driven at
        // boundary crossings, no polling. Logic is identical for all modes.
        let apply_breakpoints = {
            let this = Rc::clone(this);
            move |width: f64| {
                let mode = layout_for_width(width);
                let is_mobile = mode == LayoutMode::Mobile;
                let is_tablet = mode == LayoutMode::Tablet;

                let mut selection = this.selection.borrow_mut();
                selection.window_width = width;
                selection.is_mobile = is_mobile;
                drop(selection);

                // Secondary header actions follow the same desktop-only rule
                // in update_account_chrome; the overflow menu always stays.
                this.widgets.overflow_button.set_visible(true);
                // E16: at 640×480 (and 200% zoom) the search entry keeps a
                // usable width without pushing the header past the edge.
                this.widgets
                    .search
                    .set_width_chars(search_width_chars(width));
                // Header visibility also depends on whether any account
                // exists, so keep it in one place for both triggers.
                this.update_account_chrome();

                if is_mobile {
                    this.widgets.split.set_collapsed(true);
                    this.widgets.split.set_show_sidebar(false);
                    // Single-pane: the fixed 300/360 pane minimums would clip
                    // at the 640px window minimum, so drop them and let the
                    // visible pane take the full width (P1-G3).
                    this.widgets.list_pane.set_size_request(-1, -1);
                    this.widgets.reader_stack.set_size_request(-1, -1);
                    this.widgets.paned.set_shrink_start_child(true);
                    this.widgets.paned.set_shrink_end_child(true);
                    // Show the reader only while a message is open; otherwise
                    // the list owns the pane.
                    let reading = matches!(
                        this.selection.borrow().nav_stack.last(),
                        Some(NavTarget::MessageReader)
                    );
                    this.widgets.list_pane.set_visible(!reading);
                    this.widgets.reader_stack.set_visible(reading);
                    this.widgets.back_button.set_visible(reading);
                } else {
                    this.widgets.split.set_collapsed(false);
                    this.widgets.split.set_show_sidebar(true);
                    if is_tablet {
                        this.widgets.split.set_min_sidebar_width(200.0);
                        this.widgets.split.set_max_sidebar_width(280.0);
                    } else {
                        this.widgets.split.set_min_sidebar_width(220.0);
                        this.widgets.split.set_max_sidebar_width(320.0);
                    }
                    // Restore the side-by-side minimums and show both panes.
                    this.widgets.list_pane.set_size_request(300, -1);
                    this.widgets.reader_stack.set_size_request(360, -1);
                    this.widgets.paned.set_shrink_start_child(false);
                    this.widgets.paned.set_shrink_end_child(false);
                    this.widgets.reader_stack.set_visible(true);
                    this.reset_mobile_nav();
                }
            }
        };

        let current_width = {
            let this = Rc::clone(this);
            move || {
                let allocated = this.widgets.window.width();
                if allocated > 0 {
                    allocated as f64
                } else {
                    this.widgets.window.default_width() as f64
                }
            }
        };

        apply_breakpoints(current_width());
        let on_breakpoint = {
            let apply_breakpoints = apply_breakpoints.clone();
            let current_width = current_width.clone();
            Rc::new(move || apply_breakpoints(current_width()))
        };
        if let Ok(cond) = adw::BreakpointCondition::parse(&format!(
            "max-width: {}px",
            BREAKPOINT_MOBILE as i32 - 1
        )) {
            let bp = adw::Breakpoint::new(cond);
            let f = Rc::clone(&on_breakpoint);
            bp.connect_apply(move |_| f());
            let f = Rc::clone(&on_breakpoint);
            bp.connect_unapply(move |_| f());
            this.widgets.window.add_breakpoint(bp);
        }
        if let Ok(cond) = adw::BreakpointCondition::parse(&format!(
            "max-width: {}px",
            BREAKPOINT_TABLET as i32 - 1
        )) {
            let bp = adw::Breakpoint::new(cond);
            let f = Rc::clone(&on_breakpoint);
            bp.connect_apply(move |_| f());
            let f = Rc::clone(&on_breakpoint);
            bp.connect_unapply(move |_| f());
            this.widgets.window.add_breakpoint(bp);
        }
        // Header-only breakpoint: the search entry switches between its
        // compact and full width without changing the pane layout.
        if let Ok(cond) = adw::BreakpointCondition::parse("max-width: 1279px") {
            let bp = adw::Breakpoint::new(cond);
            let f = Rc::clone(&on_breakpoint);
            bp.connect_apply(move |_| f());
            let f = Rc::clone(&on_breakpoint);
            bp.connect_unapply(move |_| f());
            this.widgets.window.add_breakpoint(bp);
        }

        // Account menu (edit/remove)
        let menu = gio::Menu::new();
        let edit_action = gio::SimpleAction::new("account-edit", None);
        edit_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| MainWindow::edit_account(&this)
        });
        this.widgets.window.add_action(&edit_action);
        menu.append(Some("Edit"), Some("win.account-edit"));

        let remove_action = gio::SimpleAction::new("account-remove", None);
        remove_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| MainWindow::remove_account(&this)
        });
        this.widgets.window.add_action(&remove_action);
        menu.append(Some("Remove"), Some("win.account-remove"));

        let account_menu_model = gio::Menu::new();
        account_menu_model.append_section(None, &menu);
        this.widgets
            .account_menu_button
            .set_menu_model(Some(&account_menu_model));

        // Message actions: toolbar buttons and the overflow menu share the
        // same window actions so accelerators and menus never drift apart.
        let archive_action = gio::SimpleAction::new("archive", None);
        archive_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| this.archive_selected()
        });
        this.widgets.window.add_action(&archive_action);

        // Transient feedback from surfaces without their own toast overlay
        // (e.g. Preferences): `win.toast` with a string payload. Goes through
        // the same helper as every other toast so the live region mirrors it.
        let toast_action = gio::SimpleAction::new("toast", Some(glib::VariantTy::STRING));
        toast_action.connect_activate({
            let this = Rc::clone(this);
            move |_, parameter| {
                if let Some(text) = parameter.and_then(|value| value.str()) {
                    this.toast(text);
                }
            }
        });
        this.widgets.window.add_action(&toast_action);

        let delete_action = gio::SimpleAction::new("delete", None);
        delete_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| this.delete_selected(false)
        });
        this.widgets.window.add_action(&delete_action);

        let delete_permanent_action = gio::SimpleAction::new("delete-permanent", None);
        delete_permanent_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| this.delete_selected(true)
        });
        this.widgets.window.add_action(&delete_permanent_action);

        let junk_action = gio::SimpleAction::new("junk", None);
        junk_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| this.mark_selected_junk(true)
        });
        this.widgets.window.add_action(&junk_action);

        let not_junk_action = gio::SimpleAction::new("not-junk", None);
        not_junk_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| this.mark_selected_junk(false)
        });
        this.widgets.window.add_action(&not_junk_action);

        let empty_trash_action = gio::SimpleAction::new("empty-trash", None);
        empty_trash_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| this.empty_trash()
        });
        this.widgets.window.add_action(&empty_trash_action);

        let outbox_retry_action = gio::SimpleAction::new("outbox-retry", None);
        outbox_retry_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| this.outbox_retry_selected()
        });
        this.widgets.window.add_action(&outbox_retry_action);

        let outbox_discard_action = gio::SimpleAction::new("outbox-discard", None);
        outbox_discard_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| this.outbox_discard_selected()
        });
        this.widgets.window.add_action(&outbox_discard_action);

        let outbox_edit_action = gio::SimpleAction::new("outbox-edit", None);
        outbox_edit_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| MainWindow::outbox_edit_selected(&this)
        });
        this.widgets.window.add_action(&outbox_edit_action);

        // Notification actions belong to the *application*: the buttons on a
        // desktop notification activate `app.notification-mark-read` /
        // `app.notification-archive` (see `notify_new_mail`), which never
        // reach a window-scoped action group. The handlers resolve the live
        // window instead of capturing this one, so the application never
        // keeps a closed window alive.
        if let Some(application) = this.widgets.window.application() {
            let mark_read =
                gio::SimpleAction::new("notification-mark-read", Some(glib::VariantTy::STRING));
            mark_read.connect_activate(move |_, parameter| {
                let Some(param) = parameter.and_then(|v| v.str()) else {
                    return;
                };
                let Some(this) = live_window() else {
                    return;
                };
                this.notification_mark_read(param);
            });
            application.add_action(&mark_read);

            let archive =
                gio::SimpleAction::new("notification-archive", Some(glib::VariantTy::STRING));
            archive.connect_activate(move |_, parameter| {
                let Some(param) = parameter.and_then(|v| v.str()) else {
                    return;
                };
                let Some(this) = live_window() else {
                    return;
                };
                this.notification_archive(param);
            });
            application.add_action(&archive);
        }

        // Route through the window actions so the buttons honor the same
        // context-sensitivity as the menu items (e.g. Archive is disabled
        // inside Archive/Trash) — S4. A direct method call would stay
        // clickable even when the action is greyed out.
        this.widgets.archive_button.connect_clicked({
            let this = Rc::clone(this);
            move |_| {
                let _ =
                    gtk::prelude::WidgetExt::activate_action(&this.widgets.window, "archive", None);
            }
        });
        this.widgets.junk_button.connect_clicked({
            let this = Rc::clone(this);
            move |_| {
                let _ =
                    gtk::prelude::WidgetExt::activate_action(&this.widgets.window, "junk", None);
            }
        });
        this.widgets.trash_button.connect_clicked({
            let this = Rc::clone(this);
            move |_| {
                let _ =
                    gtk::prelude::WidgetExt::activate_action(&this.widgets.window, "delete", None);
            }
        });

        this.widgets.bulk_read.connect_clicked({
            let this = Rc::clone(this);
            move |_| this.mark_selected_seen(true)
        });
        this.widgets.bulk_unread.connect_clicked({
            let this = Rc::clone(this);
            move |_| this.mark_selected_seen(false)
        });
        this.widgets.bulk_flag.connect_clicked({
            let this = Rc::clone(this);
            move |_| this.mark_selected_flagged(true)
        });
        this.widgets.bulk_unflag.connect_clicked({
            let this = Rc::clone(this);
            move |_| this.mark_selected_flagged(false)
        });
        this.widgets.bulk_move.connect_clicked({
            let this = Rc::clone(this);
            move |_| Self::move_selected(&this)
        });
        this.widgets.bulk_clear.connect_clicked({
            let this = Rc::clone(this);
            move |_| this.exit_selection_mode()
        });
        this.widgets.bulk_select_all.connect_clicked({
            let this = Rc::clone(this);
            move |_| {
                this.widgets.message_list.select_all();
                this.update_bulk_bar();
            }
        });
        this.widgets.bulk_select_none.connect_clicked({
            let this = Rc::clone(this);
            move |_| {
                this.widgets.message_list.unselect_all();
                this.update_bulk_bar();
            }
        });
        this.widgets.select_button.connect_clicked({
            let this = Rc::clone(this);
            move |button| {
                // Drive the mode from the toggle's pressed state so the button
                // and the mode never disagree (M2).
                let active = button.is_active();
                if active != this.selection_mode.get() {
                    this.toggle_selection_mode();
                }
            }
        });

        // The message menu is rebuilt whenever the view switches between
        // the outbox and the message list: it cannot hide a section.
        this.rebuild_message_menu();

        // Back button click handler (mobile navigation: reader -> message list)
        this.widgets.back_button.connect_clicked({
            let this = Rc::clone(this);
            move |_| {
                let mut selection = this.selection.borrow_mut();
                if let Some(NavTarget::MessageReader) = selection.nav_stack.pop() {
                    // Back to the list: show it, hide the back button
                    this.widgets.list_pane.set_visible(true);
                    this.widgets.back_button.set_visible(false);
                    drop(selection);
                    // On mobile the reader shares the pane: hide it and reset
                    // to its empty state (P1-G3).
                    if this.selection.borrow().is_mobile {
                        this.widgets.reader_stack.set_visible(false);
                        this.widgets.reader_stack.set_visible_child_name("empty");
                    }
                }
            }
        });

        this.widgets.account_dropdown.connect_selected_notify({
            let this = Rc::clone(this);
            move |dropdown| {
                if this.programmatic.get() {
                    return;
                }
                let index = dropdown.selected();
                let show_unified = this.unified_inbox_visible();
                if show_unified && index == 0 {
                    // "All Accounts" selected - enter unified inbox mode
                    this.enter_unified_inbox();
                } else {
                    // With the unified entry present, accounts start at 1.
                    let account_index = index
                        .checked_sub(u32::from(show_unified))
                        .unwrap_or(u32::MAX) as usize;
                    let account = this.accounts.borrow().get(account_index).map(|a| a.id);
                    if let Some(account) = account {
                        this.select_account(account);
                    }
                }
            }
        });

        this.widgets.folder_list.connect_row_selected({
            let this = Rc::clone(this);
            move |_, row| {
                if this.programmatic.get() {
                    return;
                }
                let Some(row) = row else {
                    return;
                };
                let folder = this.folders.borrow().get(row.index() as usize).cloned();
                if let Some(folder) = folder {
                    let _ = this.select_folder(&folder);
                }
            }
        });

        this.widgets.message_list.connect_row_activated({
            let this = Rc::clone(this);
            move |_, row| {
                if this.programmatic.get() {
                    return;
                }
                let message = this.messages.borrow().get(row.index() as usize).cloned();
                if let Some(message) = message {
                    this.open_message(&message);
                }
            }
        });

        // Thread expand/collapse on chevron click. Restrict to the primary
        // button and to the left-hand chevron region so a normal row click still
        // opens the message, and claim the gesture so activation is suppressed.
        let click_gesture = gtk::GestureClick::new();
        click_gesture.set_button(gtk::gdk::BUTTON_PRIMARY);
        click_gesture.connect_pressed({
            let this = Rc::clone(this);
            move |gesture, n_press, x, y| {
                if this.programmatic.get() || n_press != 1 {
                    return;
                }
                // The chevron sits at the very start of the row (after a small
                // margin); only treat clicks there as expand/collapse.
                if x > 32.0 {
                    return;
                }
                let list_box = &this.widgets.message_list;
                if let Some(row) = list_box.row_at_y(y as i32) {
                    let index = row.index() as usize;
                    if let Some(message) = this.messages.borrow().get(index).cloned() {
                        let is_thread_root = message.thread_reply_count > 0
                            || (message
                                .thread_root_key
                                .as_ref()
                                .is_some_and(|k| k == message.message_id.as_deref().unwrap_or("")));
                        if is_thread_root {
                            let root_key = message
                                .thread_root_key
                                .as_ref()
                                .or(message.message_id.as_ref())
                                .cloned()
                                .unwrap_or_default();
                            let mut expanded = this.expanded_threads.borrow_mut();
                            if expanded.contains(&root_key) {
                                expanded.remove(&root_key);
                            } else {
                                expanded.insert(root_key);
                            }
                            drop(expanded);
                            this.refresh_messages();
                            // Consume the click so the row is not also activated.
                            gesture.set_state(gtk::EventSequenceState::Claimed);
                        }
                    }
                }
            }
        });
        this.widgets.message_list.add_controller(click_gesture);

        // Selection changes drive the bulk bar and the reader: once the
        // selection settles on exactly one row, that message is shown.
        this.widgets.message_list.connect_selected_rows_changed({
            let this = Rc::clone(this);
            move |list_box| {
                if this.programmatic.get() {
                    return;
                }
                this.update_bulk_bar();
                if list_box.selected_rows().len() != 1 {
                    return;
                }
                let message = list_box.selected_rows().first().and_then(|row| {
                    usize::try_from(row.index())
                        .ok()
                        .and_then(|index| this.messages.borrow().get(index).cloned())
                });
                if let Some(message) = message {
                    this.open_message(&message);
                }
            }
        });

        // Extra keys for the message list. Native GTK already provides
        // Up/Down, Shift+Up/Down (extend), Ctrl+A (select all) and
        // Ctrl+Space (toggle row); Escape, plain Space and starting the
        // navigation from an empty selection are handled here.
        let list_key_controller = gtk::EventControllerKey::new();
        list_key_controller.connect_key_pressed({
            let this = Rc::clone(this);
            let list_box = this.widgets.message_list.clone();
            move |_, keyval, _, state| {
                if keyval == Key::Escape {
                    this.exit_selection_mode();
                    glib::Propagation::Stop
                } else if keyval == Key::Delete && !state.contains(ModifierType::CONTROL_MASK) {
                    // Bare Delete trashes the selection only while the list is
                    // active (M3); the shortcut overlay documents this scope.
                    this.delete_selected(false);
                    glib::Propagation::Stop
                } else if keyval == Key::space && !state.contains(ModifierType::CONTROL_MASK) {
                    if let Some(row) = list_box.selected_row() {
                        if row.is_selected() {
                            list_box.unselect_row(&row);
                        } else {
                            list_box.select_row(Some(&row));
                        }
                    }
                    glib::Propagation::Stop
                } else if list_box.selected_row().is_none() {
                    // Nothing selected yet: start browsing instead of letting
                    // focus escape the list.
                    let row = match keyval {
                        Key::Down => list_box.row_at_index(0),
                        Key::Up => list_box
                            .observe_children()
                            .n_items()
                            .checked_sub(1)
                            .and_then(|last| list_box.row_at_index(i32::try_from(last).ok()?)),
                        _ => None,
                    };
                    if let Some(row) = row {
                        list_box.select_row(Some(&row));
                        glib::Propagation::Stop
                    } else {
                        glib::Propagation::Proceed
                    }
                } else {
                    glib::Propagation::Proceed
                }
            }
        });
        this.widgets
            .message_list
            .add_controller(list_key_controller);

        this.widgets.load_more.connect_clicked({
            let this = Rc::clone(this);
            move |_| this.request_more()
        });

        // Fetch the next page automatically when the user scrolls close to
        // the bottom of a large folder. `load_more`'s visibility is the
        // "has more" flag, and a short debounce stops a burst of
        // value-changed signals from starting overlapping refreshes. The
        // button remains as an explicit fallback.
        {
            let adjustment = this.widgets.message_scroller.vadjustment();
            let loading = Rc::new(Cell::new(false));
            adjustment.connect_value_changed({
                let this = Rc::clone(this);
                let loading = Rc::clone(&loading);
                move |adjustment| {
                    if loading.get() || !this.widgets.load_more.is_visible() {
                        return;
                    }
                    let Some(remaining) = mailin_core::remaining_viewports(
                        adjustment.value(),
                        adjustment.page_size(),
                        adjustment.upper(),
                    ) else {
                        return;
                    };
                    if !mailin_core::should_load_next_page(remaining, 0.5, true) {
                        return;
                    }
                    loading.set(true);
                    this.request_more();
                    let loading = Rc::clone(&loading);
                    glib::timeout_add_local_once(Duration::from_millis(400), move || {
                        loading.set(false);
                    });
                }
            });
        }

        this.widgets.read_button.connect_clicked({
            let this = Rc::clone(this);
            move |_| this.toggle_seen()
        });

        this.widgets.html_button.connect_toggled({
            let this = Rc::clone(this);
            move |button| {
                if this.programmatic.get() {
                    return;
                }
                if let Some(message_id) = this.selection.borrow().message {
                    this.html_modes
                        .borrow_mut()
                        .insert(message_id, button.is_active());
                    this.render_body(message_id);
                }
            }
        });

        this.widgets.remote_manage.connect_clicked({
            let this = Rc::clone(this);
            move |_| Self::edit_account(&this)
        });

        this.widgets.remote_once.connect_clicked({
            let this = Rc::clone(this);
            move |_| {
                let Some(message_id) = this.selection.borrow().message else {
                    return;
                };
                this.remote_allowed.set(Some(message_id));
                this.widgets.remote_panel.set_reveal_child(false);
                this.render_body(message_id);
            }
        });

        this.widgets.remote_trust.connect_clicked({
            let this = Rc::clone(this);
            move |_| this.trust_current_sender()
        });

        this.widgets.remote_dismiss.connect_clicked({
            let this = Rc::clone(this);
            move |_| {
                this.widgets.remote_panel.set_reveal_child(false);
            }
        });

        this.widgets.compose_button.connect_clicked({
            let this = Rc::clone(this);
            move |_| {
                this.open_compose_new();
            }
        });

        this.widgets.reply_button.connect_clicked({
            let this = Rc::clone(this);
            move |_| Self::compose_reply(&this, false)
        });
        this.widgets.reply_all_button.connect_clicked({
            let this = Rc::clone(this);
            move |_| Self::compose_reply(&this, true)
        });
        this.widgets.forward_button.connect_clicked({
            let this = Rc::clone(this);
            move |_| Self::compose_forward(&this)
        });

        this.widgets.flag_button.connect_toggled({
            let this = Rc::clone(this);
            move |button| {
                if this.programmatic.get() {
                    return;
                }
                this.toggle_flagged(button.is_active());
            }
        });

        this.widgets.search.connect_search_changed({
            let this = Rc::clone(this);
            move |entry| {
                if this.programmatic.get() {
                    return;
                }
                let query = entry.text().trim().to_owned();
                if query.is_empty() {
                    this.search_generation
                        .set(this.search_generation.get().wrapping_add(1));
                    this.clear_search();
                } else {
                    Self::schedule_search(&this);
                }
            }
        });

        this.widgets.search.connect_activate({
            let this = Rc::clone(this);
            move |_| this.run_search(true)
        });

        // E11: Escape (or the entry's clear affordance) stops the search and
        // returns to the folder list.
        this.widgets.search.connect_stop_search({
            let this = Rc::clone(this);
            move |_| {
                this.search_generation
                    .set(this.search_generation.get().wrapping_add(1));
                this.programmatic.set(true);
                this.widgets.search.set_text("");
                this.programmatic.set(false);
                this.clear_search();
            }
        });

        // M4-D: find in message (HTML reader)
        {
            let entry = this.widgets.reader_find_entry.clone();
            let status = this.widgets.reader_find_status.clone();
            let find_target = Rc::clone(&this.find_target_view);
            entry.connect_search_changed(move |entry| {
                let text = entry.text().to_string();
                let view_opt = find_target.borrow().clone();
                if let Some(view) = view_opt
                    && let Some(fc) = view.find_controller()
                {
                    if text.is_empty() {
                        fc.search_finish();
                        status.set_text("");
                    } else {
                        let opts = webkit6::FindOptions::CASE_INSENSITIVE
                            | webkit6::FindOptions::WRAP_AROUND;
                        fc.search(&text, opts.bits(), u32::MAX);
                        fc.count_matches(&text, opts.bits(), u32::MAX);
                        status.set_text("");
                    }
                }
            });
            let entry = this.widgets.reader_find_entry.clone();
            let find_target = Rc::clone(&this.find_target_view);
            entry.connect_activate(move |_| {
                if let Some(view) = find_target.borrow().as_ref()
                    && let Some(fc) = view.find_controller()
                {
                    fc.search_next();
                }
            });
            let entry = this.widgets.reader_find_entry.clone();
            let this_stop = Rc::clone(this);
            entry.connect_stop_search(move |e| {
                e.set_text("");
                this_stop.widgets.reader_find_status.set_text("");
                this_stop
                    .widgets
                    .reader_find_revealer
                    .set_reveal_child(false);
                if let Some(view) = this_stop.find_target_view.borrow().as_ref()
                    && let Some(fc) = view.find_controller()
                {
                    fc.search_finish();
                }
            });
            let find_target = Rc::clone(&this.find_target_view);
            this.widgets.reader_find_next.connect_clicked(move |_| {
                if let Some(view) = find_target.borrow().as_ref()
                    && let Some(fc) = view.find_controller()
                {
                    fc.search_next();
                }
            });
            let find_target = Rc::clone(&this.find_target_view);
            this.widgets.reader_find_prev.connect_clicked(move |_| {
                if let Some(view) = find_target.borrow().as_ref()
                    && let Some(fc) = view.find_controller()
                {
                    fc.search_previous();
                }
            });
            let this_close = Rc::clone(this);
            this.widgets.reader_find_close.connect_clicked(move |_| {
                this_close
                    .widgets
                    .reader_find_revealer
                    .set_reveal_child(false);
                if let Some(view) = this_close.find_target_view.borrow().as_ref()
                    && let Some(fc) = view.find_controller()
                {
                    fc.search_finish();
                }
                this_close.widgets.reader_find_entry.set_text("");
                this_close.widgets.reader_find_status.set_text("");
            });
        }

        // Overflow-menu counterparts of the secondary search controls. They
        // drive the same widgets, so state never diverges between the toolbar
        // and the narrow-window menu.
        let search_all_action =
            gio::SimpleAction::new_stateful("search-all-mail", None, &false.to_variant());
        search_all_action.connect_activate({
            let this = Rc::clone(this);
            move |action, _| {
                let active = !this.widgets.scope_button.is_active();
                this.widgets.scope_button.set_active(active);
                action.set_state(&active.to_variant());
                if this.selection.borrow().search {
                    this.run_search(false);
                }
            }
        });
        this.widgets.window.add_action(&search_all_action);

        // The history popover is shared by the toolbar button and the overflow
        // menu item. Its parent must be a visible widget, so when the toolbar
        // button is hidden at narrow widths the menu item anchors it to the
        // overflow button instead.
        let history_popover = gtk::Popover::builder().has_arrow(true).build();
        let history_list = gtk::ListBox::new();
        history_list.set_selection_mode(gtk::SelectionMode::None);
        history_popover.set_child(Some(&history_list));
        history_popover.set_parent(&this.widgets.history_button);

        let search_history_action = gio::SimpleAction::new("search-history", None);
        search_history_action.connect_activate({
            let this = Rc::clone(this);
            let popover = history_popover.clone();
            move |_, _| {
                let anchor = if this.widgets.history_button.is_visible() {
                    this.widgets.history_button.clone().upcast::<gtk::Widget>()
                } else {
                    this.widgets.overflow_button.clone().upcast::<gtk::Widget>()
                };
                popover.set_parent(&anchor);
                this.widgets.history_button.emit_clicked();
            }
        });
        this.widgets.window.add_action(&search_history_action);

        // Keep the checkable overflow item in step with the toolbar toggle,
        // and make the button's own state visible to sighted and screen-reader
        // users alike (icon state alone is not enough).
        this.widgets.scope_button.connect_toggled({
            let this = Rc::clone(this);
            move |button| {
                let (label, icon) = if button.is_active() {
                    ("Search all mail", "mail-unread-symbolic")
                } else {
                    ("Search this folder only", "folder-symbolic")
                };
                button.set_tooltip_text(Some(label));
                button.set_icon_name(icon);
                button.update_property(&[Property::Label(label)]);
                if let Some(action) = this.widgets.window.lookup_action("search-all-mail")
                    && let Some(action) = action.downcast_ref::<gio::SimpleAction>()
                {
                    action.set_state(&button.is_active().to_variant());
                }
            }
        });

        this.widgets.history_button.connect_clicked({
            let this = Rc::clone(this);
            let history_popover = history_popover.clone();
            let history_list = history_list.clone();
            move |_| {
                // Always answer the click: an empty or unavailable history
                // is shown as a placeholder row, not as no response at all.
                while let Some(child) = history_list.first_child() {
                    history_list.remove(&child);
                }
                // E12: the search scope lives here rather than in the header,
                // so the search entry keeps its room in narrow windows. The
                // hidden toolbar toggle remains the single source of truth.
                let scope_row = adw::SwitchRow::builder()
                    .title("Search all mail")
                    .subtitle("Search every folder instead of the current one")
                    .active(this.widgets.scope_button.is_active())
                    .build();
                {
                    let this = Rc::clone(&this);
                    scope_row.connect_active_notify(move |row| {
                        if this.widgets.scope_button.is_active() != row.is_active() {
                            this.widgets.scope_button.set_active(row.is_active());
                            // Re-run an active search under the new scope.
                            if this.selection.borrow().search {
                                this.run_search(false);
                            }
                        }
                    });
                }
                history_list.append(&scope_row);
                history_list.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
                let Some(account) = this.selection.borrow().account else {
                    let row = adw::ActionRow::builder()
                        .title("Search history is stored per account")
                        .subtitle("Open an account to see its recent searches.")
                        .build();
                    history_list.append(&row);
                    history_popover.popup();
                    return;
                };
                // The history comes from the store: read it on a worker.
                let mailin = std::sync::Arc::clone(&this.app.mailin);
                let history_list = history_list.clone();
                let history_popover = history_popover.clone();
                let this = Rc::clone(&this);
                background::spawn_result(
                    move || mailin.search_history(&account),
                    move |result| {
                        let Ok(history) = result else {
                            return;
                        };
                        if history.is_empty() {
                            let row = adw::ActionRow::builder()
                                .title("No recent searches")
                                .subtitle("Searches you run will appear here.")
                                .build();
                            history_list.append(&row);
                            history_popover.popup();
                            return;
                        }
                        let now = format::now_unix();
                        // E11: the history can be curated — remove a single
                        // query or clear the account's whole list. The scope
                        // switch (row + separator) stays pinned at the top.
                        let show_placeholder: Rc<dyn Fn()> = {
                            let list = history_list.clone();
                            Rc::new(move || {
                                while list.observe_children().n_items() > 2 {
                                    let Some(last) = list.last_child() else {
                                        break;
                                    };
                                    list.remove(&last);
                                }
                                list.append(
                                    &adw::ActionRow::builder()
                                        .title("No recent searches")
                                        .subtitle("Searches you run will appear here.")
                                        .build(),
                                );
                            })
                        };
                        {
                            let this = Rc::clone(&this);
                            let list = history_list.clone();
                            let show_placeholder = Rc::clone(&show_placeholder);
                            let clear_row = adw::ActionRow::builder()
                                .title("Clear all history")
                                .activatable(true)
                                .build();
                            clear_row.add_prefix(&gtk::Image::from_icon_name(
                                "edit-clear-all-symbolic",
                            ));
                            clear_row.connect_activated(move |_| {
                                let mailin = std::sync::Arc::clone(&this.app.mailin);
                                let show_placeholder = Rc::clone(&show_placeholder);
                                background::spawn_result(
                                    move || {
                                        mailin
                                            .clear_search_history(&account)
                                            .map_err(|error| error.to_string())
                                    },
                                    move |result| {
                                        if let Ok(Err(error)) = result {
                                            tracing::warn!(
                                                "could not clear the search history: {error}"
                                            );
                                            return;
                                        }
                                        show_placeholder();
                                    },
                                );
                            });
                            list.append(&clear_row);
                        }
                        history_list.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
                        for entry in history {
                            let row = adw::ActionRow::builder()
                                .title(&entry.query)
                                .subtitle(format!(
                                    "{} ago",
                                    format::list_time(now, entry.timestamp)
                                ))
                                .build();
                            let delete = gtk::Button::builder()
                                .icon_name("user-trash-symbolic")
                                .tooltip_text("Remove this search from history")
                                .build();
                            delete.add_css_class("flat");
                            {
                                use gtk::accessible::Property;
                                delete.update_property(&[Property::Label("Remove from history")]);
                            }
                            row.add_suffix(&delete);
                            row.connect_activated({
                                let this = Rc::clone(&this);
                                let query = entry.query.clone();
                                let folder_id = entry.folder_id;
                                let history_popover = history_popover.clone();
                                move |_| {
                                    history_popover.popdown();
                                    this.widgets.search.set_text(&query);
                                    if let Some(folder_id) = folder_id {
                                        this.select_folder_by_id(folder_id);
                                    }
                                    this.run_search(true);
                                }
                            });
                            {
                                let this = Rc::clone(&this);
                                let list = history_list.clone();
                                let show_placeholder = Rc::clone(&show_placeholder);
                                let row_for_remove = row.clone();
                                let query = entry.query.clone();
                                delete.connect_clicked(move |_| {
                                    let mailin = std::sync::Arc::clone(&this.app.mailin);
                                    let query = query.clone();
                                    let list = list.clone();
                                    let row_for_remove = row_for_remove.clone();
                                    let show_placeholder = Rc::clone(&show_placeholder);
                                    background::spawn_result(
                                        move || {
                                            mailin
                                                .remove_search_history(&account, &query)
                                                .map_err(|error| error.to_string())
                                        },
                                        move |result| {
                                            if let Ok(Err(error)) = result {
                                                tracing::warn!(
                                                    "could not remove the search history entry: {error}"
                                                );
                                                return;
                                            }
                                            list.remove(&row_for_remove);
                                            // Scope row + separator, clear-all
                                            // row + separator: nothing else
                                            // means the history is empty.
                                            if list.observe_children().n_items() <= 4 {
                                                show_placeholder();
                                            }
                                        },
                                    );
                                });
                            }
                            history_list.append(&row);
                        }
                        history_popover.popup();
                    },
                );
            }
        });

        this.widgets.add_button.connect_clicked({
            let this = Rc::clone(this);
            move |_| Self::add_account(&this)
        });
        this.widgets.empty_add.connect_clicked({
            let this = Rc::clone(this);
            move |_| Self::add_account(&this)
        });

        let add_action = gio::SimpleAction::new("add-account", None);
        add_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| Self::add_account(&this)
        });
        this.widgets.window.add_action(&add_action);

        // Folder management actions. Folder-specific actions take the folder id
        // as a string parameter so every menu button can target its own row.
        let new_folder_action = gio::SimpleAction::new("new-folder", None);
        new_folder_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| Self::create_folder(this.clone())
        });
        this.widgets.window.add_action(&new_folder_action);

        let rename_folder_action =
            gio::SimpleAction::new("rename-folder", Some(glib::VariantTy::STRING));
        rename_folder_action.connect_activate({
            let this = Rc::clone(this);
            move |_, param| {
                let Some(param) = param.and_then(|v| v.str()) else {
                    return;
                };
                Self::rename_folder(this.clone(), param.to_string())
            }
        });
        this.widgets.window.add_action(&rename_folder_action);

        let delete_folder_action =
            gio::SimpleAction::new("delete-folder", Some(glib::VariantTy::STRING));
        delete_folder_action.connect_activate({
            let this = Rc::clone(this);
            move |_, param| {
                let Some(param) = param.and_then(|v| v.str()) else {
                    return;
                };
                Self::delete_folder(this.clone(), param.to_string())
            }
        });
        this.widgets.window.add_action(&delete_folder_action);

        let subscribe_folder_action =
            gio::SimpleAction::new("subscribe-folder", Some(glib::VariantTy::STRING));
        subscribe_folder_action.connect_activate({
            let this = Rc::clone(this);
            move |_, param| {
                let Some(param) = param.and_then(|v| v.str()) else {
                    return;
                };
                Self::subscribe_folder(this.clone(), param.to_string(), true)
            }
        });
        this.widgets.window.add_action(&subscribe_folder_action);

        let unsubscribe_folder_action =
            gio::SimpleAction::new("unsubscribe-folder", Some(glib::VariantTy::STRING));
        unsubscribe_folder_action.connect_activate({
            let this = Rc::clone(this);
            move |_, param| {
                let Some(param) = param.and_then(|v| v.str()) else {
                    return;
                };
                Self::subscribe_folder(this.clone(), param.to_string(), false)
            }
        });
        this.widgets.window.add_action(&unsubscribe_folder_action);

        let folder_properties_action =
            gio::SimpleAction::new("folder-properties", Some(glib::VariantTy::STRING));
        folder_properties_action.connect_activate({
            let this = Rc::clone(this);
            move |_, param| {
                let Some(param) = param.and_then(|v| v.str()) else {
                    return;
                };
                Self::folder_properties(Rc::clone(&this), param.to_string())
            }
        });
        this.widgets.window.add_action(&folder_properties_action);

        let move_action = gio::SimpleAction::new("move", None);
        move_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| Self::move_selected(&this)
        });
        this.widgets.window.add_action(&move_action);

        if let Some(application) = this.widgets.window.application() {
            for entry in SHORTCUT_ENTRIES {
                // app.quit is registered once at startup so it also works
                // before the first main window exists.
                if let Some(action) = entry.action
                    && action != "app.quit"
                {
                    application.set_accels_for_action(action, &[entry.accel]);
                }
            }
        }

        let compose_action = gio::SimpleAction::new("compose", None);
        compose_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| {
                this.open_compose_new();
            }
        });
        this.widgets.window.add_action(&compose_action);

        let reply_action = gio::SimpleAction::new("reply", None);
        reply_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| Self::compose_reply(&this, false)
        });
        this.widgets.window.add_action(&reply_action);

        let reply_all_action = gio::SimpleAction::new("reply-all", None);
        reply_all_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| Self::compose_reply(&this, true)
        });
        this.widgets.window.add_action(&reply_all_action);

        let forward_action = gio::SimpleAction::new("forward", None);
        forward_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| Self::compose_forward(&this)
        });
        this.widgets.window.add_action(&forward_action);

        let search_action = gio::SimpleAction::new("search", None);
        search_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| {
                // M4-D: find in HTML message when available, else focus mail search.
                if this.widgets.html_button.is_sensitive()
                    && this.widgets.reader_find_revealer.child().is_some()
                {
                    this.widgets.reader_find_revealer.set_reveal_child(true);
                    this.widgets.reader_find_entry.grab_focus();
                } else {
                    this.widgets.search.grab_focus();
                }
            }
        });
        this.widgets.window.add_action(&search_action);

        let find_message_action = gio::SimpleAction::new("find-message", None);
        find_message_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| {
                this.widgets.reader_find_revealer.set_reveal_child(true);
                this.widgets.reader_find_entry.grab_focus();
            }
        });
        this.widgets.window.add_action(&find_message_action);

        let sync_action = gio::SimpleAction::new("sync", None);
        sync_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| this.sync_now()
        });
        this.widgets.window.add_action(&sync_action);

        let move_to_folder_action =
            gio::SimpleAction::new("move-messages-to-folder", Some(glib::VariantTy::STRING));
        move_to_folder_action.connect_activate({
            let this = Rc::clone(this);
            move |_, parameter| {
                let Some(param) = parameter.and_then(|v| v.str()) else {
                    return;
                };
                let mut parts = param.splitn(2, ':');
                let (Some(folder_str), Some(msg_str)) = (parts.next(), parts.next()) else {
                    return;
                };
                let Ok(folder_id) = folder_str.parse::<i64>() else {
                    return;
                };
                if folder_id <= 0 {
                    return;
                }
                let Ok(msg_id) = msg_str.parse::<i64>() else {
                    return;
                };
                this.move_message_to_folder(MessageId(msg_id), FolderId(folder_id));
            }
        });
        this.widgets.window.add_action(&move_to_folder_action);

        let undo_move_action =
            gio::SimpleAction::new("undo-move-multi", Some(glib::VariantTy::STRING));
        undo_move_action.connect_activate({
            let this = Rc::clone(this);
            move |_, parameter| {
                let Some(param) = parameter.and_then(|v| v.str()) else {
                    return;
                };
                this.undo_move_multi(param);
            }
        });
        this.widgets.window.add_action(&undo_move_action);

        // The error banner's action button is contextual: "Retry" (re-sync)
        // while a retryable error is showing, "Details" otherwise. It is set
        // by `show_errors` and stays hidden for informational banners.
        this.widgets.banner.connect_button_clicked({
            let this = Rc::clone(this);
            move |_| {
                if this.error_button_is_retry.get() {
                    this.sync_now();
                } else {
                    this.show_error_details();
                }
            }
        });
        this.widgets.banner_dismiss.connect_clicked({
            let this = Rc::clone(this);
            move |_| this.widgets.banner_row.set_reveal_child(false)
        });

        let preferences_action = gio::SimpleAction::new("preferences", None);
        preferences_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| {
                let window = Rc::clone(&this);
                crate::preferences::show_preferences(&this.widgets.window, &this.app, move || {
                    window.apply_config();
                });
            }
        });
        this.widgets.window.add_action(&preferences_action);

        let about_action = gio::SimpleAction::new("about", None);
        about_action.connect_activate({
            let this = Rc::clone(this);
            move |_, _| {
                let about = adw::AboutDialog::builder()
                    .application_name("Mailin")
                    .application_icon("dev.mailin.Mailin")
                    .version(env!("CARGO_PKG_VERSION"))
                    .developer_name("Mailin contributors")
                    .developers(["Mailin contributors"])
                    .license_type(gtk::License::Custom)
                    .license("Licensed under either the MIT license or the Apache License, Version 2.0, at your option. See LICENSE-MIT and LICENSE-APACHE in the source repository.")
                    .comments("Native desktop email client for IMAP and SMTP. Keeps a local SQLite cache for offline reading and stores passwords in the system keyring.")
                    .copyright("© 2026 Mailin contributors")
                    .website("https://github.com/ibro-3/mailin")
                    .issue_url("https://github.com/ibro-3/mailin/issues")
                    .build();
                about.present(Some(&this.widgets.window));
            }
        });
        this.widgets.window.add_action(&about_action);

        // Event pump. Polling the tokio broadcast channel keeps every store
        // read on the GTK main thread without an extra bridge thread.
        let mut events = this.app.mailin.subscribe();
        let pump = Rc::clone(this);
        let closed = Rc::clone(&this.closed);
        glib::timeout_add_local(EVENT_POLL, move || {
            if closed.get() {
                return glib::ControlFlow::Break;
            }
            pump.drain_events(&mut events);
            glib::ControlFlow::Continue
        });
    }
}

/// Add a toast and mirror its title to the window's Status live region.
///
/// `AdwToast` is not announced by screen readers on its own; every toast —
/// especially the undo toasts after destructive actions — must go through
/// here so the feedback is heard, not just seen (X2).
pub(crate) fn add_announced_toast(
    overlay: &adw::ToastOverlay,
    live_region: &gtk::Label,
    toast: adw::Toast,
) {
    use gtk::accessible::Property;
    if let Some(title) = toast.title() {
        live_region.update_property(&[Property::Label(title.as_str())]);
    }
    overlay.add_toast(toast);
}

mod accounts;
mod actions;
mod compose_actions;
mod events;
mod folders;
mod messages;
mod reader;

mod attachments;
use attachments::BatchSave;
use attachments::{request_save_attachment, save_attachment_to_dir, save_attachments_to_dir};

mod rows;
use rows::SHORTCUT_ENTRIES;
use rows::{
    attach_message_context_menu, attach_quick_actions, build_shortcuts_dialog, clear_box,
    clear_list, failure_body, folder_row, icon_button, loading_body, message_row, notice_body,
    notice_with_action_body, outbox_entry_row, signature_label, skeleton_body, text_body,
};
pub(crate) use rows::{folder_title, role_icon};

#[cfg(test)]
mod tests {
    use super::rows::highlight_terms;
    use super::{
        BREAKPOINT_MOBILE, BREAKPOINT_TABLET, LayoutMode, layout_for_width, search_width_chars,
        show_secondary_header_actions,
    };

    #[test]
    fn layout_matches_shared_breakpoints() {
        assert_eq!(layout_for_width(0.0), LayoutMode::Mobile);
        assert_eq!(
            layout_for_width(BREAKPOINT_MOBILE - 1.0),
            LayoutMode::Mobile
        );
        assert_eq!(layout_for_width(BREAKPOINT_MOBILE), LayoutMode::Tablet);
        assert_eq!(
            layout_for_width(BREAKPOINT_TABLET - 0.5),
            LayoutMode::Tablet
        );
        assert_eq!(layout_for_width(BREAKPOINT_TABLET), LayoutMode::Desktop);
        assert_eq!(layout_for_width(2560.0), LayoutMode::Desktop);
    }

    #[test]
    fn search_stays_compact_until_the_header_has_room() {
        assert_eq!(search_width_chars(640.0), 12);
        assert_eq!(search_width_chars(1180.0), 12);
        assert_eq!(search_width_chars(1279.0), 12);
        assert_eq!(search_width_chars(1280.0), 18);
        assert_eq!(search_width_chars(1920.0), 18);
    }

    #[test]
    fn secondary_header_actions_are_desktop_only() {
        assert!(!show_secondary_header_actions(640.0));
        assert!(!show_secondary_header_actions(899.0));
        assert!(!show_secondary_header_actions(BREAKPOINT_MOBILE));
        assert!(!show_secondary_header_actions(BREAKPOINT_TABLET - 0.5));
        assert!(show_secondary_header_actions(BREAKPOINT_TABLET));
        assert!(show_secondary_header_actions(1440.0));
    }

    #[test]
    fn highlight_marks_free_text_terms_only() {
        let markup = highlight_terms("Quarterly Invoice is ready", "invoice");
        assert_eq!(markup, "Quarterly <b>Invoice</b> is ready");
        // Structured filters are not part of the snippet.
        let markup = highlight_terms("Quarterly Invoice", "from:alice invoice");
        assert_eq!(markup, "Quarterly <b>Invoice</b>");
    }

    #[test]
    fn highlight_escapes_markup_and_marks_every_occurrence() {
        let markup = highlight_terms("a < b & budget", "budget");
        assert_eq!(markup, "a &lt; b &amp; <b>budget</b>");
        let markup = highlight_terms("invoice, invoice", "invoice");
        assert_eq!(markup, "<b>invoice</b>, <b>invoice</b>");
    }

    #[test]
    fn highlight_leaves_plain_text_without_terms() {
        assert_eq!(highlight_terms("hello", ""), "hello");
        assert_eq!(highlight_terms("hello", "from:alice"), "hello");
    }
}
