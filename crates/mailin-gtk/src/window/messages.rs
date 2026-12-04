//! Message list rendering, selection and paging.
//!
//! Split out of `window.rs` (move-only): these methods belong to
//! [`MainWindow`] and reach its widgets and state through `self`.

use super::*;
use mailin_core::config::QuickAction;

/// Everything a message row renders or reacts to. Rows are kept across
/// refreshes while this signature matches; only changed rows are rebuilt.
///
/// The whole header is compared rather than a hand-picked list of fields: the
/// context menu captures a clone of it, so any change must invalidate the row.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct RowSignature {
    message: MessageHeader,
    /// Only the displayed time is stored, not `now`: that string changes at
    /// minute/day boundaries, while a raw timestamp would rebuild every row on
    /// every refresh.
    time: String,
    density: MessageListDensity,
    highlight: Option<String>,
    quick_actions: bool,
    quick_action_items: Vec<QuickAction>,
}

fn row_signature(
    message: &MessageHeader,
    now: i64,
    density: MessageListDensity,
    highlight: Option<&str>,
    quick_actions: bool,
    quick_action_items: &[QuickAction],
) -> RowSignature {
    RowSignature {
        message: message.clone(),
        time: format::list_time(now, message.sent_at.unwrap_or(message.received_at)),
        density,
        highlight: highlight.map(str::to_owned),
        quick_actions,
        quick_action_items: quick_action_items.to_vec(),
    }
}

impl MainWindow {
    /// Replace the visible rows, reusing the widgets (and their gesture,
    /// context-menu and drag controllers) for messages whose signature did
    /// not change. This keeps a 200 ms sync event from re-creating a page of
    /// up to 1000 rows on the UI thread.
    fn render_message_rows(
        &self,
        messages: &[MessageHeader],
        now: i64,
        density: MessageListDensity,
        highlight_query: Option<&str>,
        quick_actions_enabled: bool,
        quick_action_items: Vec<QuickAction>,
    ) {
        let list = &self.widgets.message_list;
        clear_list(list);
        let mut cache = self.message_rows.borrow_mut();
        let mut next = std::collections::HashMap::with_capacity(messages.len());

        for message in messages {
            let signature = row_signature(
                message,
                now,
                density,
                highlight_query,
                quick_actions_enabled,
                &quick_action_items,
            );
            let row = match cache.remove(&message.id) {
                Some((previous, row)) if previous == signature => row,
                _ => {
                    let row = message_row(message, now, density, highlight_query);
                    if quick_actions_enabled {
                        attach_quick_actions(
                            &row,
                            quick_action_items.clone(),
                            message.id,
                            message.folder_id,
                        );
                    }
                    attach_message_context_menu(&row, message, message.folder_id);
                    let drag_source = gtk::DragSource::new();
                    drag_source.set_actions(gdk::DragAction::MOVE);
                    let payload = message.id.to_string();
                    drag_source.connect_prepare(move |_, _, _| {
                        Some(gdk::ContentProvider::for_value(&glib::Value::from(
                            payload.clone(),
                        )))
                    });
                    row.add_controller(drag_source);
                    row
                }
            };
            list.append(&row);
            next.insert(message.id, (signature, row));
        }
        *cache = next;
    }

    // ------------------------------------------------------------- messages

    /// Apply a freshly saved configuration to the widgets that cache values
    /// from it: the reader (HTML preference) and the message list (density,
    /// page size).
    pub(super) fn apply_config(&self) {
        self.refresh_messages();
        let message_id = self.selection.borrow().message;
        if let Some(message_id) = message_id {
            self.render_body(message_id);
        }
    }

    pub(super) fn page_size(&self) -> u32 {
        self.app.config.borrow().ui.page_size.clamp(1, MAX_PAGE)
    }

    pub(super) fn refresh_messages(&self) {
        let (search, query, folder_id, limit, show_outbox, account_id, unified_inbox) = {
            let selection = self.selection.borrow();
            (
                selection.search,
                selection.query.clone(),
                selection.folder,
                selection.limit,
                selection.show_outbox,
                selection.account,
                selection.unified_inbox,
            )
        };
        let limit = limit.max(self.page_size());
        let thread_mode = self.app.config.borrow().ui.thread_mode;
        let search_all_mail = self.selection.borrow().search_all_mail;
        let account_ids: Vec<AccountId> = self.accounts.borrow().iter().map(|a| a.id).collect();
        let expanded_threads = self.expanded_threads.borrow().clone();

        // A sync storm must not start a thread per event: remember that
        // another refresh is needed and run it once the current fetch ends.
        if self.messages_inflight.get() {
            self.messages_pending.set(true);
            return;
        }
        self.messages_inflight.set(true);
        let generation = self.messages_generation.get().wrapping_add(1);
        self.messages_generation.set(generation);

        // Search history keeps the query around for the apply step.
        let query_for_apply = query.clone();
        let window_id = self.window_id.get();

        let mailin = std::sync::Arc::clone(&self.app.mailin);
        background::spawn_result(
            move || -> MessageFetch {
                if unified_inbox {
                    if search {
                        // Search across every account (unified inbox has no
                        // single folder to scope to, so use the all-mail scope).
                        let mut results = Vec::new();
                        let mut failure: Option<String> = None;
                        for account_id in &account_ids {
                            match mailin.search_messages(account_id, None, &query, SEARCH_LIMIT) {
                                Ok(mut found) => results.append(&mut found),
                                Err(error) => failure = Some(error.to_string()),
                            }
                        }
                        results.sort_by_key(|a| std::cmp::Reverse(a.received_at));
                        results.truncate(SEARCH_LIMIT as usize);
                        MessageFetch::UnifiedSearch { results, failure }
                    } else {
                        match mailin.list_messages_virtual(
                            mailin_core::model::VirtualFolderKind::UnifiedInbox,
                            &account_ids,
                            limit,
                            0,
                        ) {
                            Ok(messages) => {
                                let headers: Vec<MessageHeader> =
                                    messages.into_iter().map(|(header, _, _)| header).collect();
                                MessageFetch::Unified(headers)
                            }
                            Err(error) => MessageFetch::Failed(error.to_string()),
                        }
                    }
                    // The outbox has no folder to scope the query to, so fall
                    // back to the account search above.
                } else if search {
                    let Some(account_id) = account_id else {
                        return MessageFetch::NoChange;
                    };
                    let scope_folder = if search_all_mail { None } else { folder_id };
                    match mailin.search_messages(&account_id, scope_folder, &query, SEARCH_LIMIT) {
                        Ok(results) => MessageFetch::Search {
                            results,
                            scope: if search_all_mail {
                                SearchScope::AllMail
                            } else {
                                SearchScope::CurrentFolder
                            },
                        },
                        Err(error) => MessageFetch::Failed(error.to_string()),
                    }
                } else if show_outbox {
                    match account_id {
                        Some(account_id) => match mailin.list_outbox(&account_id) {
                            Ok(entries) => MessageFetch::Outbox { entries },
                            Err(error) => MessageFetch::Failed(error.to_string()),
                        },
                        None => MessageFetch::Clear,
                    }
                } else {
                    let Some(folder_id) = folder_id else {
                        return MessageFetch::Clear;
                    };
                    let folder_title = mailin
                        .folder(folder_id)
                        .ok()
                        .flatten()
                        .map(|folder| folder_title(&folder))
                        .unwrap_or_else(|| "Messages".to_owned());
                    if thread_mode != mailin_core::config::ThreadMode::Off {
                        // Build the flat list (roots + expanded replies) on the
                        // worker to keep the expanded-thread reply queries off
                        // the main thread.
                        let roots = match mailin.store().get_thread_roots(folder_id, limit) {
                            Ok(roots) => roots,
                            Err(error) => return MessageFetch::Failed(error.to_string()),
                        };
                        let mut flat_messages = Vec::new();
                        for root in &roots {
                            flat_messages.push(root.clone());
                            let root_key =
                                root.thread_root_key.as_ref().or(root.message_id.as_ref());
                            if let Some(key) = root_key
                                && expanded_threads.contains(key)
                                && let Ok(replies) = mailin.store().list_thread_replies(key)
                            {
                                for mut reply in replies {
                                    // All replies at depth 1 for flat view
                                    reply.thread_depth = 1;
                                    flat_messages.push(reply);
                                }
                            }
                        }
                        MessageFetch::Threaded {
                            flat_messages,
                            title: folder_title,
                        }
                    } else {
                        match mailin.list_messages(folder_id, 0, limit) {
                            Ok(messages) => {
                                let more = messages.len() as u32 >= limit && limit < MAX_PAGE;
                                MessageFetch::Flat {
                                    messages,
                                    title: folder_title,
                                    more,
                                }
                            }
                            Err(error) => MessageFetch::Failed(error.to_string()),
                        }
                    }
                }
            },
            move |result| {
                let Some(this) = live_window() else {
                    return;
                };
                if this.window_id.get() != window_id {
                    // A newer window replaced this one; its own refresh wins.
                    return;
                }
                this.messages_inflight.set(false);
                if this.messages_pending.get() {
                    // The selection changed while this fetch was running: run
                    // one more refresh with the current state.
                    this.messages_pending.set(false);
                    this.refresh_messages();
                    return;
                }
                if this.closed.get() || this.messages_generation.get() != generation {
                    return;
                }
                let Ok(fetch) = result else {
                    tracing::error!("the message list worker failed");
                    return;
                };
                match fetch {
                    MessageFetch::NoChange => {}
                    MessageFetch::Clear => this.clear_messages(),
                    MessageFetch::Failed(error) => this.show_error(&error),
                    MessageFetch::Unified(messages) => {
                        let title =
                            format!("Unified Inbox ({} accounts)", this.accounts.borrow().len());
                        let more = messages.len() as u32 >= limit && limit < MAX_PAGE;
                        this.show_messages(messages, title, more);
                    }
                    MessageFetch::UnifiedSearch { results, failure } => {
                        this.show_messages(
                            results,
                            format!("Results for “{query_for_apply}” (All mail)"),
                            false,
                        );
                        if let Some(error) = failure {
                            this.show_error(&format!(
                                "Some accounts could not be searched: {error}"
                            ));
                        }
                    }
                    MessageFetch::Search { results, scope } => {
                        let scope_label = match scope {
                            SearchScope::AllMail => "All mail",
                            SearchScope::CurrentFolder => "Current folder",
                        };
                        let count = results.len();
                        this.show_messages(
                            results,
                            format!("Results for “{query_for_apply}” ({scope_label}, {count})"),
                            false,
                        );
                    }
                    MessageFetch::Outbox { entries } => {
                        let title = format!("Outbox ({})", entries.len());
                        this.show_outbox_entries(entries, title);
                    }
                    MessageFetch::Flat {
                        messages,
                        title,
                        more,
                    } => this.show_messages(messages, title, more),
                    MessageFetch::Threaded {
                        flat_messages,
                        title,
                    } => this.show_threaded_list(flat_messages, title),
                }
            },
        );
    }

    pub(super) fn show_outbox_entries(&self, entries: Vec<OutboxEntry>, title: String) {
        let now = format::now_unix();
        let empty = entries.is_empty();

        self.programmatic.set(true);
        clear_list(&self.widgets.message_list);
        // Outbox rows have no message id; drop cached message rows so a later
        // folder refresh cannot re-attach stale widgets.
        self.message_rows.borrow_mut().clear();
        for entry in &entries {
            self.widgets
                .message_list
                .append(&outbox_entry_row(entry, now));
        }
        self.programmatic.set(false);

        self.widgets.list_title.set_text(&title);
        if empty {
            // The shared empty page doubles as the outbox's empty state.
            self.widgets.message_empty.set_title("Outbox is empty");
            self.widgets
                .message_empty
                .set_description(Some("Queued mail will appear here."));
            self.widgets.message_empty_action.set_visible(false);
            self.empty_state.set(EmptyState::Normal);
        }
        self.finish_first_run();
        self.widgets
            .list_stack
            .set_visible_child_name(if empty { "empty" } else { "list" });
        self.widgets.load_more.set_visible(false);
        self.show_reader_empty();

        // Store entries for selection tracking.
        self.selection.borrow_mut().outbox_entries = entries;
        // Outbox rows are not messages: drop the stale mapping so the
        // selection helpers can never address the wrong rows.
        self.messages.borrow_mut().clear();
        self.update_bulk_bar();
    }

    /// Pick the most relevant empty state for the current selection using the
    /// last known sync status (C2).
    pub(super) fn empty_state_for_selection(&self) -> EmptyState {
        let selection = self.selection.borrow();
        if selection.show_outbox {
            return EmptyState::Normal;
        }
        match selection
            .account
            .and_then(|id| self.sync_status.borrow().get(&id).copied())
        {
            Some(SyncStatus::Offline) => EmptyState::Offline,
            Some(SyncStatus::Error) => EmptyState::Error,
            _ => EmptyState::Normal,
        }
    }

    pub(super) fn show_messages(&self, messages: Vec<MessageHeader>, title: String, more: bool) {
        let selected = self.selection.borrow().message;
        // Keep the whole selection alive across refreshes so a background
        // sync does not collapse a multi-selection back to one row.
        let previous = self.selected_message_ids();
        let now = format::now_unix();
        let empty = messages.is_empty();
        let scroll = if self.reset_scroll.take() {
            0.0
        } else {
            self.widgets.message_scroller.vadjustment().value()
        };

        self.programmatic.set(true);
        let density = self.app.config.borrow().ui.message_list_density;
        let quick_actions_enabled = self.app.config.borrow().ui.quick_actions;
        let quick_action_items = self.app.config.borrow().ui.quick_action_items.clone();
        // E13: a search result's snippet bolds the query terms.
        let highlight_query = {
            let selection = self.selection.borrow();
            selection.search.then(|| selection.query.clone())
        };
        self.render_message_rows(
            &messages,
            now,
            density,
            highlight_query.as_deref(),
            quick_actions_enabled,
            quick_action_items,
        );
        for (index, message) in messages.iter().enumerate() {
            if Some(message.id) != selected && !previous.contains(&message.id) {
                continue;
            }
            if let Some(row) = self.widgets.message_list.row_at_index(index as i32) {
                self.widgets.message_list.select_row(Some(&row));
            }
        }
        self.programmatic.set(false);
        let scroller = self.widgets.message_scroller.clone();
        glib::idle_add_local_once(move || scroller.vadjustment().set_value(scroll));

        *self.messages.borrow_mut() = messages;
        self.widgets.list_title.set_text(&title);
        if empty {
            let state = if self.selection.borrow().search {
                EmptyState::NoResults
            } else {
                self.empty_state_for_selection()
            };
            self.set_message_empty_state(state, None);
        }
        // Headers have been fetched (even if the result was empty), so the
        // first-run progress view has served its purpose.
        self.finish_first_run();
        self.widgets
            .list_stack
            .set_visible_child_name(if empty { "empty" } else { "list" });
        self.widgets.load_more.set_visible(more);
        self.update_bulk_bar();
    }

    /// Show messages with threaded/conversation view from a background fetch.
    pub(super) fn show_threaded_list(&self, flat_messages: Vec<MessageHeader>, title: String) {
        let selected = self.selection.borrow().message;
        let previous = self.selected_message_ids();
        let now = format::now_unix();
        let empty = flat_messages.is_empty();
        let scroll = if self.reset_scroll.take() {
            0.0
        } else {
            self.widgets.message_scroller.vadjustment().value()
        };

        self.programmatic.set(true);
        let density = self.app.config.borrow().ui.message_list_density;
        let quick_actions_enabled = self.app.config.borrow().ui.quick_actions;
        let quick_action_items = self.app.config.borrow().ui.quick_action_items.clone();
        let highlight_query = {
            let selection = self.selection.borrow();
            selection.search.then(|| selection.query.clone())
        };

        self.render_message_rows(
            &flat_messages,
            now,
            density,
            highlight_query.as_deref(),
            quick_actions_enabled,
            quick_action_items,
        );

        // Restore selection
        for (index, message) in flat_messages.iter().enumerate() {
            if Some(message.id) != selected && !previous.contains(&message.id) {
                continue;
            }
            if let Some(row) = self.widgets.message_list.row_at_index(index as i32) {
                self.widgets.message_list.select_row(Some(&row));
            }
        }
        self.programmatic.set(false);
        let scroller = self.widgets.message_scroller.clone();
        glib::idle_add_local_once(move || scroller.vadjustment().set_value(scroll));

        *self.messages.borrow_mut() = flat_messages;
        self.widgets.list_title.set_text(&title);
        if empty {
            let state = if self.selection.borrow().search {
                EmptyState::NoResults
            } else {
                self.empty_state_for_selection()
            };
            self.set_message_empty_state(state, None);
        }
        self.finish_first_run();
        self.widgets
            .list_stack
            .set_visible_child_name(if empty { "empty" } else { "list" });
        // Threaded view loads roots, more is handled through the page limit.
        self.widgets.load_more.set_visible(false);
        self.update_bulk_bar();
    }

    pub(super) fn clear_messages(&self) {
        self.programmatic.set(true);
        clear_list(&self.widgets.message_list);
        self.message_rows.borrow_mut().clear();
        self.programmatic.set(false);
        self.messages.borrow_mut().clear();
        self.selection.borrow_mut().message = None;
        self.widgets.list_stack.set_visible_child_name("empty");
        self.widgets.load_more.set_visible(false);
        // Reset the shared empty page text in case the outbox reused it.
        self.set_message_empty_state(EmptyState::Normal, None);
        self.show_reader_empty();
        self.update_bulk_bar();
    }

    pub(super) fn request_more(&self) {
        {
            let mut selection = self.selection.borrow_mut();
            if selection.search {
                return;
            }
            selection.limit = (selection.limit + self.page_size()).min(MAX_PAGE);
        }
        self.refresh_messages();
    }

    pub(super) fn schedule_search(this: &Rc<Self>) {
        let generation = this.search_generation.get().wrapping_add(1);
        this.search_generation.set(generation);
        Self::schedule_search_tick(this, generation, 1);
    }

    /// One debounce tick. Tick 1 runs the search as usual; tick 2 only
    /// records the history entry, and only when no keystroke landed since
    /// tick 1. A half-typed query therefore never reaches the history —
    /// one stable, fully-typed query yields exactly one entry.
    pub(super) fn schedule_search_tick(this: &Rc<Self>, generation: u64, tick: u32) {
        let this = Rc::clone(this);
        glib::timeout_add_local_once(SEARCH_DELAY, move || {
            if this.search_generation.get() != generation {
                // The query changed; a newer chain owns the search.
                return;
            }
            if tick >= 2 {
                let query = this.widgets.search.text().trim().to_owned();
                if !query.is_empty() {
                    this.record_search_history(&query);
                }
                return;
            }
            this.execute_search(false);
            Self::schedule_search_tick(&this, generation, tick + 1);
        });
    }

    /// Immediate search, triggered by Enter or a history/scope change.
    /// Cancels any pending debounce chain. `record_history` controls whether
    /// the query is stored: Enter and the suggestions do, scope re-runs do not.
    pub(super) fn run_search(&self, record_history: bool) {
        self.search_generation
            .set(self.search_generation.get().wrapping_add(1));
        self.execute_search(record_history);
    }

    pub(super) fn execute_search(&self, record_history: bool) {
        let query = self.widgets.search.text().trim().to_owned();
        if query.is_empty() {
            self.clear_search();
            return;
        }
        let search_all_mail = self.widgets.scope_button.is_active();
        {
            let mut selection = self.selection.borrow_mut();
            selection.search = true;
            selection.query = query.clone();
            selection.search_all_mail = search_all_mail;
        }
        if record_history {
            self.record_search_history(&query);
        }
        self.refresh_messages();
    }

    /// Store a search-history entry for `query`. The write goes to the
    /// store, so it runs on a worker: the search itself must not wait for it.
    pub(super) fn record_search_history(&self, query: &str) {
        if let Some(account) = self.selection.borrow().account {
            let mailin = std::sync::Arc::clone(&self.app.mailin);
            let folder = self.selection.borrow().folder;
            let query = query.to_owned();
            background::spawn_result(
                move || {
                    mailin
                        .add_search_history(&account, query, folder)
                        .map_err(|error| error.to_string())
                },
                |result| {
                    if let Ok(Err(error)) = result {
                        tracing::warn!("could not store the search history: {error}");
                    }
                },
            );
        }
    }

    pub(super) fn clear_search(&self) {
        let was_searching = {
            let mut selection = self.selection.borrow_mut();
            let was_searching = selection.search;
            selection.search = false;
            selection.query.clear();
            was_searching
        };
        if was_searching {
            self.reset_scroll.set(true);
            self.refresh_messages();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message() -> MessageHeader {
        MessageHeader {
            id: MessageId(1),
            folder_id: FolderId(1),
            uid: 1,
            message_id: None,
            thread_key: None,
            thread_root_key: None,
            thread_reply_count: 0,
            thread_depth: 0,
            subject: "Invoice".into(),
            from_name: Some("Ada".into()),
            from_addr: Some("ada@example.com".into()),
            to_addrs: String::new(),
            cc_addrs: String::new(),
            sent_at: Some(100),
            received_at: 100,
            snippet: Some("Please find the attached invoice".into()),
            size: None,
            flags: Vec::new(),
            has_attachments: false,
            body_fetched: false,
        }
    }

    #[test]
    fn row_signature_is_stable_across_identical_refreshes() {
        let message = message();
        let signature = row_signature(
            &message,
            100,
            MessageListDensity::Comfortable,
            None,
            false,
            &[],
        );
        assert_eq!(
            signature,
            row_signature(
                &message,
                101,
                MessageListDensity::Comfortable,
                None,
                false,
                &[]
            )
        );
    }

    #[test]
    fn row_signature_tracks_every_visual_input() {
        let message = message();
        let base = row_signature(
            &message,
            100,
            MessageListDensity::Comfortable,
            None,
            false,
            &[],
        );

        let mut seen = message.clone();
        seen.flags.push("\\Seen".into());
        assert_ne!(
            base,
            row_signature(
                &seen,
                100,
                MessageListDensity::Comfortable,
                None,
                false,
                &[]
            )
        );

        assert_ne!(
            base,
            row_signature(&message, 100, MessageListDensity::Compact, None, false, &[])
        );
        assert_ne!(
            base,
            row_signature(
                &message,
                100,
                MessageListDensity::Comfortable,
                Some("invoice"),
                false,
                &[]
            )
        );
        assert_ne!(
            base,
            row_signature(
                &message,
                200,
                MessageListDensity::Comfortable,
                None,
                false,
                &[]
            )
        );
        assert_ne!(
            base,
            row_signature(
                &message,
                100,
                MessageListDensity::Comfortable,
                None,
                true,
                &[QuickAction::Archive]
            )
        );
    }
}
