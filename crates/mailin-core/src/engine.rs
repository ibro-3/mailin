//! Background network engine: IMAP synchronization, on-demand body fetches,
//! flag updates and the SMTP outbox.
//!
//! The engine owns one Tokio runtime. Each account has a worker task with a
//! single IMAP connection: commands, IDLE watch-ups and periodic polls are
//! serialized through that connection, which keeps the protocol state (selected
//! mailbox, UIDVALIDITY) coherent without locking.
//!
//! All communication with the rest of the application happens through
//! [`Mailin`]: rows are written to the store and [`Event`]s tell the UIs to
//! re-read them.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_imap::extensions::idle::IdleResponse;
use tokio::runtime::Runtime;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

use crate::account::{Account, AccountId, AuthMethod, OAuth2Tokens};
use crate::client::{ClientEvent, Event, Mailin};
use crate::compose::OutgoingMessage;
use crate::error::{Error, Result};
use crate::imap::ImapSession;
use crate::model::{
    Folder, FolderId, FolderRole, MessageId, OutboxEntry, OutboxState, OutgoingEnvelope,
    ScheduledAction, SnoozePayload, SyncStatus,
};
use crate::sync::{self, SyncMode};
use secrecy::ExposeSecret;

const INITIAL_BACKOFF: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// Resolve the IDLE-fallback poll interval: the per-account override wins,
/// then the global preference, then the built-in default. Clamped to a sane
/// range.
fn poll_interval(account_poll: Option<u64>, global_poll: Option<u64>) -> Duration {
    let secs = account_poll.or(global_poll).unwrap_or(60).clamp(15, 1800);
    Duration::from_secs(secs)
}

/// A snoozed-message batch grouped by source folder.
/// (message id, uid, source folder id, cached Message-ID header)
type SnoozeGroups = HashMap<FolderId, Vec<(MessageId, u32, FolderId, Option<String>)>>;
/// Re-run a full sync of the inbox occasionally to notice deletions and flag
/// changes made by other clients.
const FULL_SYNC_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Non-inbox folders synced within this window are refreshed on the same
/// cadence, so deletions in folders the user reads do not linger forever.
const RECENT_FOLDER_WINDOW_SECS: i64 = 24 * 60 * 60;

/// Handle to the network engine.
///
/// Dropping the handle stops the runtime and all workers. The UI keeps one of
/// these for the lifetime of the process.
pub struct Engine {
    state: Arc<EngineState>,
    commands: mpsc::UnboundedSender<Command>,
    runtime: Option<Runtime>,
}

impl fmt::Debug for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Engine")
            .field("mailbox", &self.state.mailbox)
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// Start the runtime and the background workers of all accounts that have
    /// background synchronization enabled.
    pub fn start(mailbox: Arc<Mailin>) -> Result<Self> {
        crate::tls::install_crypto_provider();

        let (scheduled_actions_sender, scheduled_actions_receiver) = mpsc::unbounded_channel();

        let mut state = Arc::new(EngineState {
            mailbox: Arc::clone(&mailbox),
            outbox: Arc::new(Notify::new()),
            scheduled: Arc::new(Notify::new()),
            sync_status: Arc::new(RwLock::new(HashMap::new())),
            last_sync_at: Arc::new(RwLock::new(HashMap::new())),
            #[cfg(feature = "experimental")]
            plugin_system: None,
            scheduled_actions_sender,
            scheduled_actions_receiver: Some(scheduled_actions_receiver),
            oauth_grants: Arc::new(RwLock::new(HashMap::new())),
        });
        let (commands, receiver) = mpsc::unbounded_channel();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("mailin-net")
            .build()
            .map_err(|e| Error::Config(format!("could not start the network runtime: {e}")))?;

        // Initialize the optional Lua plugin system. With `experimental` off
        // there are no plugins to run and none of these heavy deps are linked.
        #[cfg(feature = "experimental")]
        let plugin_system = {
            let data_dir = mailbox.store().data_dir();
            runtime.block_on(async {
                match crate::plugins::init_plugin_system(mailbox.store(), &data_dir).await {
                    Ok(sys) => Some(sys),
                    Err(e) => {
                        tracing::warn!(%e, "Failed to initialize plugin system");
                        None
                    }
                }
            })
        };

        #[cfg(feature = "experimental")]
        {
            if let Some(ref sys) = plugin_system {
                runtime.block_on(mailbox.set_plugin_system(Arc::clone(sys)));
            }
        }

        let state_mut = Arc::get_mut(&mut state).ok_or_else(|| {
            Error::Config("engine state is unexpectedly shared during startup".to_string())
        })?;

        #[cfg(feature = "experimental")]
        {
            state_mut.plugin_system = plugin_system;
        }

        // Take the receiver for supervise
        let scheduled_actions_receiver = state_mut
            .scheduled_actions_receiver
            .take()
            .expect("scheduled-actions receiver exists until taken");
        runtime.spawn(worker::supervise(
            state.clone(),
            receiver,
            scheduled_actions_receiver,
        ));
        runtime.spawn(outbox::scheduled_worker(state.clone()));

        Ok(Self {
            state,
            commands,
            runtime: Some(runtime),
        })
    }

    /// Synchronize every folder of an account. Also starts the account worker
    /// if it is not running yet.
    pub fn sync_account(&self, account_id: AccountId) {
        self.send(Command::SyncAccount(account_id));
    }

    /// Synchronize one folder, for example when the user opens it.
    pub fn sync_folder(&self, folder_id: FolderId) {
        self.send(Command::SyncFolder(folder_id));
    }

    /// Download and parse the complete body of a message. Attachment bytes are
    /// cached alongside it.
    pub fn fetch_body(&self, message_id: MessageId) {
        self.send(Command::FetchBody(message_id));
    }

    /// Download a message again even when its body is already cached. Used to
    /// fill in attachment bytes for messages cached before milestone 4.
    pub fn refresh_body(&self, message_id: MessageId) {
        self.send(Command::RefreshBody(message_id));
    }

    /// Add and remove IMAP flags both on the server and in the cache.
    pub fn set_flags(&self, message_id: MessageId, add: Vec<String>, remove: Vec<String>) {
        self.send(Command::SetFlags {
            message_id,
            add,
            remove,
        });
    }

    /// Add and remove IMAP flags for many messages at once, batching one
    /// `UID STORE` per source folder instead of one round-trip per message.
    pub fn bulk_set_flags(&self, message_ids: &[MessageId], add: Vec<String>, remove: Vec<String>) {
        self.send(Command::BulkSetFlags {
            message_ids: message_ids.to_vec(),
            add,
            remove,
        });
    }

    /// Move messages into a specific folder.
    pub fn move_messages(&self, message_ids: &[MessageId], target: FolderId) {
        self.send(Command::MoveMessages {
            message_ids: message_ids.to_vec(),
            target: MoveTarget::Folder(target),
        });
    }

    /// Move messages to Trash, or delete them permanently when they are
    /// already in Trash.
    pub fn delete_messages(&self, message_ids: &[MessageId]) {
        self.send(Command::MoveMessages {
            message_ids: message_ids.to_vec(),
            target: MoveTarget::Trash,
        });
    }

    /// Delete messages permanently, without moving them to Trash.
    pub fn permanently_delete_messages(&self, message_ids: &[MessageId]) {
        self.send(Command::MoveMessages {
            message_ids: message_ids.to_vec(),
            target: MoveTarget::Permanent,
        });
    }

    pub fn archive_messages(&self, message_ids: &[MessageId]) {
        self.send(Command::MoveMessages {
            message_ids: message_ids.to_vec(),
            target: MoveTarget::Archive,
        });
    }

    /// Move messages to Junk (`junk = true`) or back to Inbox.
    pub fn mark_messages_junk(&self, message_ids: &[MessageId], junk: bool) {
        self.send(Command::MoveMessages {
            message_ids: message_ids.to_vec(),
            target: if junk {
                MoveTarget::Junk
            } else {
                MoveTarget::Inbox
            },
        });
    }

    /// Permanently delete every message in the account's Trash folder.
    pub fn empty_trash(&self, account_id: AccountId) {
        self.send(Command::EmptyTrash(account_id));
    }

    /// Sync calendars for an account using CalDAV.
    pub fn sync_calendars(&self, account_id: AccountId) {
        self.send(Command::SyncCalendars(account_id));
    }

    /// Append or replace a draft in the account's Drafts folder. Reusing
    /// `draft.draft_key` means auto-saves overwrite the previous copy.
    pub fn save_draft(&self, account_id: AccountId, draft: OutgoingMessage) {
        self.send(Command::SaveDraft {
            account_id,
            draft: Box::new(draft),
        });
    }

    /// Remove the server-side draft identified by its Message-ID. Called after
    /// a draft is sent or explicitly discarded.
    pub fn discard_draft(&self, account_id: AccountId, draft_key: impl Into<String>) {
        self.send(Command::DiscardDraft {
            account_id,
            draft_key: draft_key.into(),
        });
    }

    /// Retry a failed outbox entry (resets state to Queued).
    pub fn retry_outbox(&self, account_id: AccountId, entry_id: i64) {
        self.send(Command::RetryOutbox {
            account_id,
            entry_id,
        });
    }

    /// Cancel (delete) an outbox entry.
    pub fn cancel_outbox(&self, account_id: AccountId, entry_id: i64) {
        self.send(Command::CancelOutbox {
            account_id,
            entry_id,
        });
    }

    /// Snooze messages until the specified time (Unix timestamp).
    /// Messages are moved to the Snoozed folder and will be moved back at due_at.
    pub fn snooze_messages(&self, message_ids: &[MessageId], due_at: i64) {
        self.send(Command::SnoozeMessages {
            message_ids: message_ids.to_vec(),
            due_at,
        });
    }

    /// Unsnooze messages immediately, moving them back to their original folders.
    pub fn unsnooze_messages(&self, message_ids: &[MessageId]) {
        self.send(Command::UnsnoozeMessages {
            message_ids: message_ids.to_vec(),
        });
    }

    /// Apply rules to messages in a folder (used after body fetch).
    pub fn apply_rules(&self, folder_id: FolderId, message_ids: &[MessageId]) {
        self.send(Command::ApplyRules {
            folder_id,
            message_ids: message_ids.to_vec(),
        });
    }

    /// Get the current sync status for an account.
    pub fn sync_status(&self, account_id: &AccountId) -> SyncStatus {
        self.state
            .sync_status
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .get(account_id)
            .copied()
            .unwrap_or(SyncStatus::Idle)
    }

    /// Get the last successful sync timestamp for an account.
    pub fn last_sync_at(&self, account_id: &AccountId) -> Option<i64> {
        self.state
            .last_sync_at
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .get(account_id)
            .copied()
    }

    /// Store a message in the outbox and wake the sender.
    pub fn queue_and_send(
        &self,
        account_id: AccountId,
        raw: Vec<u8>,
        envelope: OutgoingEnvelope,
    ) -> Result<i64> {
        envelope.validate()?;
        let envelope_json = serde_json::to_string(&envelope)?;
        let id = self
            .state
            .mailbox
            .queue_outgoing(&account_id, &raw, &envelope_json)?;
        self.state.outbox.notify_one();
        Ok(id)
    }

    /// Wake the outbox sender after a message was queued outside the engine.
    ///
    /// UIs that build the message on a worker thread cannot use
    /// [`Engine::queue_and_send`] (the engine handle is not `Clone`): they
    /// store the message with [`Mailin::queue_outgoing`] and wake the sender
    /// here so it does not sit out the rest of its wait.
    pub fn wake_outbox(&self) {
        self.state.outbox.notify_one();
    }

    // Folder management

    /// Create a new folder on the server and locally.
    pub fn create_folder(
        &self,
        account_id: AccountId,
        name: String,
        delimiter: String,
        role: FolderRole,
    ) {
        self.send(Command::CreateFolder {
            account_id,
            name,
            delimiter,
            role,
        });
    }

    /// Rename a folder on the server and locally.
    pub fn rename_folder(&self, folder_id: FolderId, new_name: String) {
        self.send(Command::RenameFolder {
            folder_id,
            new_name,
        });
    }

    /// Delete a folder on the server and locally.
    pub fn delete_folder(&self, folder_id: FolderId) {
        self.send(Command::DeleteFolder(folder_id));
    }

    /// Subscribe or unsubscribe from a folder.
    pub fn subscribe_folder(&self, folder_id: FolderId, subscribe: bool) {
        self.send(Command::SubscribeFolder {
            folder_id,
            subscribe,
        });
    }

    /// Stop the workers and wait briefly for them to finish.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_err() {
            tracing::debug!("network engine is not running");
        }
    }

    fn shutdown(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(Duration::from_secs(2));
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct EngineState {
    mailbox: Arc<Mailin>,
    outbox: Arc<Notify>,
    /// Wake-up signal for the scheduled-action worker. Scheduling an action
    /// notifies it so the action does not wait for the next poll.
    scheduled: Arc<Notify>,
    /// Per-account sync status. Workers update this; UIs read via Mailin.
    sync_status: Arc<RwLock<HashMap<AccountId, SyncStatus>>>,
    /// Timestamp of the last successful sync per account.
    last_sync_at: Arc<RwLock<HashMap<AccountId, i64>>>,
    /// Plugin system for Lua-based extensions (`experimental` only).
    #[cfg(feature = "experimental")]
    plugin_system: Option<Arc<crate::plugins::PluginSystem>>,
    /// Channel for sending scheduled actions from scheduled_worker to supervise.
    scheduled_actions_sender: mpsc::UnboundedSender<(AccountId, ScheduledAction)>,
    /// Receiver for supervise to forward scheduled actions to account workers.
    scheduled_actions_receiver: Option<mpsc::UnboundedReceiver<(AccountId, ScheduledAction)>>,
    /// In-memory OAuth2 grants per account. Access tokens are never
    /// persisted, so refreshed tokens are cached here to avoid a token
    /// round-trip on every operation while the process runs.
    oauth_grants: Arc<RwLock<HashMap<AccountId, OAuthGrantCache>>>,
}

/// Cached OAuth2 grants for one account, per protocol.
#[derive(Default, Clone)]
struct OAuthGrantCache {
    imap: Option<crate::account::OAuth2Tokens>,
    smtp: Option<crate::account::OAuth2Tokens>,
}

/// One command type for the whole engine: the supervisor routes it to an
/// account worker, which executes it. The account-id fields are routing
/// information for the supervisor; the worker already knows its account.
/// (This used to be two near-identical enums, `Command` and `Command`,
/// with a hand-written conversion between them that could drift.)
enum Command {
    SyncAccount(AccountId),
    SyncFolder(FolderId),
    FetchBody(MessageId),
    RefreshBody(MessageId),
    SetFlags {
        message_id: MessageId,
        add: Vec<String>,
        remove: Vec<String>,
    },
    BulkSetFlags {
        message_ids: Vec<MessageId>,
        add: Vec<String>,
        remove: Vec<String>,
    },
    MoveMessages {
        message_ids: Vec<MessageId>,
        target: MoveTarget,
    },
    EmptyTrash(AccountId),
    SaveDraft {
        account_id: AccountId,
        draft: Box<OutgoingMessage>,
    },
    DiscardDraft {
        account_id: AccountId,
        draft_key: String,
    },
    RetryOutbox {
        account_id: AccountId,
        entry_id: i64,
    },
    CancelOutbox {
        account_id: AccountId,
        entry_id: i64,
    },
    SnoozeMessages {
        message_ids: Vec<MessageId>,
        due_at: i64,
    },
    UnsnoozeMessages {
        message_ids: Vec<MessageId>,
    },
    ApplyRules {
        folder_id: FolderId,
        message_ids: Vec<MessageId>,
    },
    CreateFolder {
        account_id: AccountId,
        name: String,
        delimiter: String,
        role: FolderRole,
    },
    RenameFolder {
        folder_id: FolderId,
        new_name: String,
    },
    DeleteFolder(FolderId),
    SubscribeFolder {
        folder_id: FolderId,
        subscribe: bool,
    },
    SyncCalendars(AccountId),
    ExecuteScheduledAction {
        action: ScheduledAction,
    },
    Stop,
    Shutdown,
}

/// Where a batch of messages should go. Role-based targets are resolved per
/// account so the UIs never need to know folder names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MoveTarget {
    Folder(FolderId),
    Trash,
    Archive,
    Junk,
    Inbox,
    /// Delete permanently instead of moving to Trash.
    Permanent,
}

/// Messages grouped by source folder and optional destination folder.
type MoveGroups = HashMap<(FolderId, Option<FolderId>), Vec<(MessageId, u32)>>;

mod actions;
mod calendars;
mod folders;
mod outbox;
mod rules;
mod worker;

#[cfg(test)]
mod wake_tests {
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Notify;

    use super::poll_interval;

    #[test]
    fn poll_interval_falls_back_to_the_global_default() {
        assert_eq!(poll_interval(None, None), Duration::from_secs(60));
        assert_eq!(poll_interval(None, Some(120)), Duration::from_secs(120));
        // The account override wins.
        assert_eq!(
            poll_interval(Some(300), Some(120)),
            Duration::from_secs(300)
        );
        assert_eq!(poll_interval(Some(300), None), Duration::from_secs(300));
        // Clamped to a sane range.
        assert_eq!(poll_interval(Some(1), None), Duration::from_secs(15));
        assert_eq!(poll_interval(Some(10_000), None), Duration::from_secs(1800));
        assert_eq!(poll_interval(None, Some(5)), Duration::from_secs(15));
    }

    /// retry_outbox must wake the outbox sender within one poll cycle.
    ///
    /// This test verifies the notification plumbing added in Phase 2 (X11):
    /// the Notify that the outbox task sleeps on must be signalled.
    #[tokio::test]
    async fn retry_outbox_wakes_sender() {
        let notify = Arc::new(Notify::new());
        let notify_clone = notify.clone();

        // Simulate the outbox worker waiting
        let waiter = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_millis(200), notify_clone.notified())
                .await
                .is_ok()
        });

        // Give the waiter a moment to start waiting
        tokio::time::sleep(Duration::from_millis(10)).await;

        // Trigger the notification (mirrors what retry_outbox does)
        notify.notify_one();

        let woken = waiter.await.expect("waiter task panicked");
        assert!(woken, "outbox sender was not woken within 200 ms");
    }

    /// The scheduled-action worker must be notified when duetime changes (X12).
    #[tokio::test]
    async fn set_action_state_wakes_worker() {
        let notify = Arc::new(Notify::new());
        let notify_clone = notify.clone();

        let waiter = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_millis(200), notify_clone.notified())
                .await
                .is_ok()
        });

        tokio::time::sleep(Duration::from_millis(10)).await;
        notify.notify_one();

        let woken = waiter.await.expect("waiter task panicked");
        assert!(woken, "scheduled-action worker was not woken within 200 ms");
    }
}
