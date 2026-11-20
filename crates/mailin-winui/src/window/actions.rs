//! Toolbar/menu actions: sync, flags, moves and deletes.
//!
//! Split out of `window.rs` (move-only): these methods belong to
//! [`MainWindow`] and reach its widgets and state through `self`.

use super::*;

impl MainWindow {
    // -------------------------------------------------------------- actions

    pub(super) fn sync_now(&self) {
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
    pub(super) fn set_syncing(&self, syncing: bool) {
        let _ = ui::set_enabled(&self.widgets.sync, !syncing);
        if syncing {
            let _ = self.widgets.sync_status.SetText("Syncing…");
        }
    }

    /// Track which accounts are syncing so the button is only re-enabled
    /// when no account is running a sync.
    pub(super) fn update_syncing_accounts(&self, account_id: AccountId, syncing: bool) {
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
