//! Account list, switching and removal.
//!
//! Split out of `window.rs` (move-only): these methods belong to
//! [`MainWindow`] and reach its widgets and state through `self`.

use super::*;

impl MainWindow {
    // ------------------------------------------------------------- accounts

    /// Whether the account picker also offers a Unified Inbox entry. With a
    /// single account the entry would be a redundant mode (C7).
    pub(super) fn unified_inbox_visible(&self) -> bool {
        self.state().accounts.len() >= 2
    }

    /// Combo-box index of an account, accounting for the optional unified row.
    pub(super) fn account_combo_index(&self, account_index: usize) -> usize {
        account_index + usize::from(self.unified_inbox_visible())
    }

    pub(super) fn enter_unified_inbox(self: &Rc<Self>) {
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

    pub(super) fn refresh_accounts(self: &Rc<Self>) {
        // list_accounts hydrates OAuth grants from the keyring for every
        // account: a cold Credential Manager can take seconds. Run it on a
        // worker (the GTK client does the same) and apply on the UI thread.
        let mailin = Arc::clone(&self.app.mailin);
        let this = Rc::downgrade(self);
        crate::background::spawn_result(
            move || mailin.list_accounts(),
            move |result| {
                let Some(this) = this.upgrade() else {
                    return;
                };
                let accounts = match result {
                    Ok(Ok(accounts)) => accounts,
                    Ok(Err(error)) => {
                        this.show_error(&error.to_string());
                        return;
                    }
                    Err(failed) => {
                        this.show_error(&failed.message);
                        return;
                    }
                };
                this.apply_accounts(accounts);
            },
        );
    }

    /// Apply a freshly fetched account list to the widgets and selection.
    fn apply_accounts(self: &Rc<Self>, accounts: Vec<Account>) {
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

    pub(super) fn select_account(self: &Rc<Self>, id: AccountId) {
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

    pub(super) fn update_title(&self) {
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
    pub(super) fn update_sync_status_chip(&self) {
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
        // Mirror the full status to the persistent live region so it is
        // announced even when the visible chip is hidden in compact mode.
        let _ = self.widgets.sync_status_live.SetText(&detail_summary);
        // Spin the progress ring while any account is syncing. It stays hidden
        // in compact mode (the size handler owns visibility there).
        let syncing_now = !syncing.is_empty();
        let _ = self.widgets.sync_ring.SetIsActive(syncing_now);
        let _ = ui::set_visible(
            &self.widgets.sync_ring,
            syncing_now && !self.compact_toolbar.get(),
        );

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
    pub(super) fn update_account_controls(&self) {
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
    pub(super) fn fill_account_combo(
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
    pub(super) fn account_combo_selected(self: &Rc<Self>, index: usize) {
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
    pub(super) fn update_account_menu_enabled(&self) {
        let enabled = self.state().selection.account.is_some();
        let _ = ui::set_enabled(&self.widgets.edit_account, enabled);
    }
}
