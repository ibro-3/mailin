//! Account list, switching and the account menu.
//!
//! Split out of `window.rs` (move-only): these methods belong to
//! [`MainWindow`] and reach its widgets and state through `self`.

use super::*;

impl MainWindow {
    // ------------------------------------------------------------- accounts

    pub(super) fn refresh_accounts(&self) {
        // Listing the accounts reads the store and asks the keyring for every
        // account: run it on a worker and fill the dropdown when it arrives.
        let mailin = std::sync::Arc::clone(&self.app.mailin);
        let window_id = self.window_id.get();
        background::spawn_result(
            move || mailin.list_accounts().map_err(|error| error.to_string()),
            move |result| {
                let Some(this) = live_window() else {
                    return;
                };
                if this.window_id.get() != window_id {
                    // A newer window replaced this one.
                    return;
                }
                let accounts = match result {
                    Ok(Ok(accounts)) => accounts,
                    Ok(Err(error)) => {
                        this.show_error(&error);
                        return;
                    }
                    Err(failed) => {
                        tracing::error!("the account refresh worker failed: {}", failed.message);
                        return;
                    }
                };
                this.apply_accounts(accounts);
            },
        );
    }

    /// Whether the "All Accounts (Unified Inbox)" entry is shown. With a
    /// single account it would be a redundant mode, so it is hidden (C7).
    pub(super) fn unified_inbox_visible(&self) -> bool {
        self.accounts.borrow().len() >= 2
    }

    /// Dropdown index of an account, accounting for the optional unified entry.
    pub(super) fn account_dropdown_index(&self, account_index: usize) -> u32 {
        (account_index + usize::from(self.unified_inbox_visible())) as u32
    }

    /// Fill the account dropdown from a freshly loaded account list.
    pub(super) fn apply_accounts(&self, accounts: Vec<mailin_core::Account>) {
        let had_accounts = !self.accounts.borrow().is_empty();
        let current = self.selection.borrow().account;
        let keep = current.filter(|id| accounts.iter().any(|account| account.id == *id));

        self.programmatic.set(true);
        let mut names: Vec<String> = accounts
            .iter()
            .map(|account| format!("{} <{}>", account.display_name, account.email))
            .collect();
        // Add "All Accounts" only when there is more than one account: with
        // a single account the unified inbox is a redundant mode (C7).
        let show_unified = accounts.len() >= 2;
        if show_unified {
            names.insert(0, "All Accounts (Unified Inbox)".to_string());
        }
        let model = gtk::StringList::new(&names.iter().map(String::as_str).collect::<Vec<_>>());
        self.widgets.account_dropdown.set_model(Some(&model));
        if let Some(index) =
            keep.and_then(|id| accounts.iter().position(|account| account.id == id))
        {
            self.widgets
                .account_dropdown
                .set_selected((index + usize::from(show_unified)) as u32);
        } else if accounts.is_empty() {
            self.widgets.account_dropdown.set_selected(0);
        }
        self.programmatic.set(false);
        *self.accounts.borrow_mut() = accounts;
        self.update_account_chrome();
        // Seed the per-account status map so the header chip is accurate
        // from the start, not only after the first sync event. The engine
        // keeps the last known status in memory, so this is cheap.
        {
            let mut map = self.sync_status.borrow_mut();
            map.retain(|id, _| self.accounts.borrow().iter().any(|a| a.id == *id));
            for account in self.accounts.borrow().iter() {
                map.insert(account.id, self.app.engine.sync_status(&account.id));
            }
        }
        self.update_sync_status_chip();

        if self.accounts.borrow().is_empty() {
            {
                let mut selection = self.selection.borrow_mut();
                selection.account = None;
                selection.folder = None;
                selection.message = None;
                selection.search = false;
                selection.query.clear();
            }
            self.widgets.stack.set_visible_child_name("empty");
            self.widgets.title.set_subtitle("No account");
            self.clear_messages();
            self.widgets.list_title.set_text("No messages");
            self.update_account_menu_enabled();
            return;
        }

        self.widgets.stack.set_visible_child_name("mail");
        // The moment the first account appears, show the onboarding progress
        // view instead of dropping the user straight into an empty mailbox (C1).
        if !had_accounts {
            self.begin_first_run();
        }
        match keep {
            Some(_) => {
                self.update_subtitle();
                self.refresh_folders();
                self.update_account_menu_enabled();
            }
            None => {
                let first = self.accounts.borrow()[0].id;
                self.select_account(first);
            }
        }

        // A mailto: draft or a "compose" request that arrived before the
        // window was created is handled now that an account is selected.
        if let Some(draft) = take_mailto_draft() {
            self.open_compose_loading(draft);
        } else if take_compose_requested() {
            self.open_compose_new();
        }
    }

    pub(super) fn select_account(&self, id: AccountId) {
        {
            let mut selection = self.selection.borrow_mut();
            if selection.account != Some(id) {
                // Restore where the user left off in this account (C4). A
                // stale id falls back to Inbox in `resolve_folder_index`.
                selection.folder = self.app.config.borrow().ui.last_folders.get(&id).copied();
                selection.message = None;
                selection.search = false;
                selection.query.clear();
            }
            selection.account = Some(id);
            selection.unified_inbox = false;
            self.reset_scroll.set(true);
            if selection.limit == 0 {
                selection.limit = self.page_size();
            }
        }
        self.programmatic.set(true);
        if let Some(index) = self
            .accounts
            .borrow()
            .iter()
            .position(|account| account.id == id)
        {
            self.widgets
                .account_dropdown
                .set_selected(self.account_dropdown_index(index));
        }
        self.programmatic.set(false);
        self.update_subtitle();
        self.refresh_folders();
        self.update_account_menu_enabled();
    }

    pub(super) fn enter_unified_inbox(&self) {
        {
            let mut selection = self.selection.borrow_mut();
            selection.folder = None;
            selection.message = None;
            selection.search = false;
            selection.query.clear();
            selection.unified_inbox = true;
            selection.account = None;
            self.reset_scroll.set(true);
            if selection.limit == 0 {
                selection.limit = self.page_size();
            }
        }
        self.programmatic.set(true);
        if self.unified_inbox_visible() {
            self.widgets.account_dropdown.set_selected(0); // "All Accounts"
        }
        self.programmatic.set(false);
        self.update_subtitle();
        self.refresh_folders();
        self.update_account_menu_enabled();
    }

    /// The welcome view has nothing to search, compose, refresh or report on.
    /// Keep the mail-only header controls out of it, and stop the matching
    /// actions (including keyboard shortcuts and overflow-menu items) from
    /// doing anything until an account exists.
    pub(super) fn update_account_chrome(&self) {
        let has_accounts = !self.accounts.borrow().is_empty();
        let window_width = self.selection.borrow().window_width;
        let widgets = &self.widgets;
        let show_secondary = show_secondary_header_actions(window_width);

        widgets.sidebar_toggle.set_visible(has_accounts);
        widgets.select_button.set_visible(has_accounts);
        widgets.compose_button.set_visible(has_accounts);
        widgets.search.set_visible(has_accounts);
        widgets.sync_status.set_visible(has_accounts);
        // Each of these duplicates an overflow-menu item, so they are the
        // first to go when the header needs room on a narrow window.
        widgets
            .scope_button
            .set_visible(has_accounts && show_secondary);
        widgets
            .history_button
            .set_visible(has_accounts && show_secondary);
        widgets
            .sync_button
            .set_visible(has_accounts && show_secondary);
        if !has_accounts {
            widgets.back_button.set_visible(false);
        }

        for name in [
            "compose",
            "sync",
            "search",
            "search-all-mail",
            "search-history",
        ] {
            if let Some(action) = widgets.window.lookup_action(name)
                && let Ok(simple) = action.downcast::<gio::SimpleAction>()
            {
                simple.set_enabled(has_accounts);
            }
        }
    }

    /// Grey out the account-menu edit/remove actions when there is no
    /// account to target (the unified inbox, or zero accounts).
    pub(super) fn update_account_menu_enabled(&self) {
        let enabled = self.selection.borrow().account.is_some();
        for name in ["account-edit", "account-remove"] {
            if let Some(action) = self.widgets.window.lookup_action(name)
                && let Ok(simple) = action.downcast::<gio::SimpleAction>()
            {
                simple.set_enabled(enabled);
            }
        }
    }

    /// Disable bulk/header actions that cannot apply to the current folder
    /// (e.g. Archive while already in Archive or Trash) — E2.
    pub(super) fn update_context_actions(&self) {
        let (current_role, in_outbox) = {
            let selection = self.selection.borrow();
            let role = selection.folder.and_then(|id| {
                self.folders
                    .borrow()
                    .iter()
                    .find(|folder| folder.id == id)
                    .map(|folder| folder.role)
            });
            (role, selection.show_outbox)
        };
        let in_archive = current_role == Some(FolderRole::Archive);
        let in_junk = current_role == Some(FolderRole::Junk);
        let in_trash = current_role == Some(FolderRole::Trash);

        let set = |name: &str, enabled: bool| {
            if let Some(action) = self.widgets.window.lookup_action(name)
                && let Ok(simple) = action.downcast::<gio::SimpleAction>()
            {
                simple.set_enabled(enabled);
            }
        };
        set("archive", !in_outbox && !in_archive && !in_trash);
        set("junk", !in_outbox && !in_junk && !in_trash);
        set("delete", !in_outbox && !in_trash);
        set("empty-trash", in_trash);
    }

    pub(super) fn update_subtitle(&self) {
        let selection = self.selection.borrow();
        if selection.unified_inbox {
            let total_accounts = self.accounts.borrow().len();
            self.widgets
                .title
                .set_subtitle(&format!("Unified Inbox ({} accounts)", total_accounts));
        } else {
            let account = selection.account;
            let subtitle = account
                .and_then(|id| self.accounts.borrow().iter().find(|a| a.id == id).cloned())
                .map(|account| account.email)
                .unwrap_or_else(|| "No account".to_owned());
            self.widgets.title.set_subtitle(&subtitle);
        }
    }

    /// Recompute the header sync-status dot from everything we know.
    ///
    /// When nothing is wrong the dot reflects the selected account, exactly
    /// as before. But any offline or failed account is always reported,
    /// even when it is not the one being shown, so one unhealthy account is
    /// never invisible in the unified inbox.
    pub(super) fn update_sync_status_chip(&self) {
        use mailin_core::model::SyncStatus;

        let accounts = self.accounts.borrow().clone();
        let map = self.sync_status.borrow();
        let status_of = |id: &AccountId| map.get(id).copied();

        let mut problems: Vec<String> = Vec::new();
        let mut saw_error = false;
        for account in &accounts {
            match status_of(&account.id) {
                Some(SyncStatus::Error) => {
                    saw_error = true;
                    problems.push(format!("{} (error)", account.email));
                }
                Some(SyncStatus::Offline) => {
                    problems.push(format!("{} (offline)", account.email));
                }
                _ => {}
            }
        }

        let selected = self.selection.borrow().account;
        let selected_status = selected.and_then(|id| status_of(&id));
        drop(map);

        let sync_status = &self.widgets.sync_status;
        for class in [
            "sync-status-idle",
            "sync-status-syncing",
            "sync-status-connected",
            "sync-status-offline",
            "sync-status-error",
        ] {
            sync_status.remove_css_class(class);
        }

        // The icon differs per state as well as the color, so status is not
        // communicated by color alone (GNOME HIG: redundant coding).
        let (css_class, icon, summary): (&str, &str, String) = if !problems.is_empty() {
            if saw_error {
                (
                    "sync-status-error",
                    "dialog-warning-symbolic",
                    format!("Sync problem: {}", problems.join(", ")),
                )
            } else {
                (
                    "sync-status-offline",
                    "network-offline-symbolic",
                    format!("Offline: {}", problems.join(", ")),
                )
            }
        } else {
            match selected_status.unwrap_or(SyncStatus::Idle) {
                SyncStatus::Idle => (
                    "sync-status-idle",
                    "network-idle-symbolic",
                    "Sync status: Idle".to_string(),
                ),
                SyncStatus::Syncing => (
                    "sync-status-syncing",
                    "network-transmit-receive-symbolic",
                    "Sync status: Syncing…".to_string(),
                ),
                SyncStatus::Connected => (
                    "sync-status-connected",
                    "network-transmit-symbolic",
                    "Sync status: Connected".to_string(),
                ),
                SyncStatus::Offline => (
                    "sync-status-offline",
                    "network-offline-symbolic",
                    "Sync status: Offline".to_string(),
                ),
                SyncStatus::Error => (
                    "sync-status-error",
                    "dialog-warning-symbolic",
                    "Sync status: Error".to_string(),
                ),
            }
        };
        sync_status.add_css_class(css_class);
        sync_status.set_icon_name(Some(icon));
        let detailed = match selected.and_then(|id| self.app.engine.last_sync_at(&id)) {
            Some(at) => format!(
                "{summary} · Last synced {}",
                crate::format::list_time(crate::format::now_unix(), at)
            ),
            None => summary,
        };
        sync_status.set_tooltip_text(Some(&detailed));
        {
            sync_status.update_property(&[Property::Label(&detailed)]);
        }
    }
}
