//! Core of the Mailin desktop mail client.
//!
//! The crate is UI agnostic and is shared by the GTK 4 (Linux) and WinUI 3
//! (Windows) front-ends. It owns accounts, credentials, the local SQLite cache
//! and, in later milestones, IMAP/SMTP synchronization.
//!
//! Two rules keep both front-ends simple:
//!
//! * everything is synchronous and cheap to call from a UI thread except
//!   network work, which lives behind the [`Mailin`] façade;
//! * accounts live in the local database, application preferences live in
//!   `config.toml`. Passwords never touch either: they are kept in the OS
//!   keyring through [`CredentialsStore`].

pub mod account;
pub mod account_draft;
pub mod autoconfig;
#[cfg(feature = "experimental")]
mod caldav;
pub mod cid;
pub mod client;
pub mod compose;
pub mod config;
pub mod credentials;
pub mod engine;
pub mod error;
mod folder_selection;
pub mod format;
pub mod html;
mod imap;
pub mod logging;
pub mod mailto;
pub mod model;
pub mod oauth;
pub mod paging;
pub mod pgp;
#[cfg(feature = "experimental")]
pub mod plugins;
pub mod prefill;
mod recovery;
#[cfg(feature = "experimental")]
pub mod rules;
pub mod search;
mod smtp;
pub mod store;
pub mod support;
mod sync;
pub mod text;
mod tls;
pub mod ui_constants;

pub use account::{
    Account, AccountId, AccountSyncSettings, AuthMethod, OAuth2Tokens, OAuthProvider, Security,
    ServerSettings,
};
pub use client::{
    ClientEvent, ConnectionStage, ConnectionTestReport, Event, Mailin, StageTestResult,
    test_connection_staged, test_imap_connection, test_smtp_connection,
};
pub use compose::{ComposeAttachment, OutgoingMessage};
pub use config::{
    Config, MessageListDensity, Paths, QuickAction, SyncPreferences, Theme, ThreadMode,
    UiPreferences, quick_action_restore_states, reconcile_quick_action_items,
};
pub use credentials::{CredentialsStore, MemoryCredentials};
pub use engine::Engine;
pub use error::{Error, Result};
pub use folder_selection::{
    delete_needs_permanent_confirm, folder_is_user_managed, has_real_folder, resolve_folder_index,
};
pub use imap::validate_flag;
pub use model::{
    AttachmentData, AttachmentMeta, Calendar, CalendarEvent, Contact, Folder, FolderId, FolderRole,
    FolderSyncState, MessageHeader, MessageId, NewMessage, OutboxEntry, OutboxState,
    OutgoingEnvelope, PgpKey, PgpMime, PgpMimeKind, Plugin, Rule, RuleAction, RuleCondition,
    ScheduledAction, SignatureStatus, SnoozePayload, SyncStatus, Template, UpsertedMessage,
    VirtualFolder, VirtualFolderKind,
};

pub use oauth::{PendingAuthorization, ProviderEndpoints, ResolvedEndpoints};
pub use paging::{remaining_viewports, should_load_next_page};
#[cfg(feature = "experimental")]
pub use plugins::PluginSystem;
pub use recovery::{SalvageReport, reset_local_cache};
pub use store::{FolderUpsert, Store};
pub use text::{plural, plural_noun, plural_suffix};

#[cfg(feature = "keyring")]
pub use credentials::KeyringCredentials;

/// Current Unix timestamp in seconds.
pub(crate) fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or_default()
}
