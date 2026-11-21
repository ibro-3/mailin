//! Message list rendering, selection and paging.
//!
//! Split out of `window.rs` (move-only): these methods belong to
//! [`MainWindow`] and reach its widgets and state through `self`.

use super::*;

impl MainWindow {
    // ------------------------------------------------------------- messages

    /// Apply a freshly saved configuration to the widgets that cache values
    /// from it: the reader (HTML preference) and the message list (density,
    /// page size).
    pub(super) fn apply_config(self: &Rc<Self>) {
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

    pub(super) fn page_size(&self) -> u32 {
        self.app.config().ui.page_size.clamp(1, MAX_PAGE)
    }

    /// Write one UI-state change to the config file immediately (C4/C5).
    /// Preferences are shared with the core, so workers observe the new values
    /// on their next read too.
    pub(super) fn persist_ui(&self, edit: impl FnOnce(&mut mailin_core::Config)) {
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

    pub(super) fn refresh_messages(self: &Rc<Self>) {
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

        // A sync storm must not start a thread per event: remember that
        // another refresh is needed and run it once the current fetch ends
        // (the GTK client uses the same coalescing).
        if self.messages_inflight.get() {
            self.messages_pending.set(true);
            return;
        }
        self.messages_inflight.set(true);
        let generation = self.messages_generation.get().wrapping_add(1);
        self.messages_generation.set(generation);

        let limit = limit.max(self.page_size());
        let thread_mode = self.app.config().ui.thread_mode;
        let account_ids: Vec<mailin_core::AccountId> = self
            .state()
            .accounts
            .iter()
            .map(|account| account.id)
            .collect();
        let expanded_threads = self.state().expanded_threads.clone();
        let mailin = Arc::clone(&self.app.mailin);
        let this = Rc::downgrade(self);
        crate::background::spawn_result(
            move || {
                fetch_messages(
                    &mailin,
                    &FetchParams {
                        search,
                        query,
                        folder_id,
                        limit,
                        show_outbox,
                        account_id,
                        unified,
                        search_all,
                        account_ids,
                        thread_mode,
                        expanded_threads,
                    },
                )
            },
            move |result| {
                let Some(this) = this.upgrade() else {
                    return;
                };
                this.messages_inflight.set(false);
                if this.messages_pending.get() {
                    // The selection changed while this fetch was running:
                    // run one more refresh with the current state.
                    this.messages_pending.set(false);
                    this.refresh_messages();
                    return;
                }
                if this.messages_generation.get() != generation {
                    return;
                }
                let Ok(fetch) = result else {
                    tracing::error!("the message list worker failed");
                    return;
                };
                this.apply_message_fetch(fetch);
            },
        );
    }

    /// Apply the message-list fetch the worker prepared.
    fn apply_message_fetch(self: &Rc<Self>, fetch: MessageFetch) {
        match fetch {
            MessageFetch::NoChange => {}
            MessageFetch::Clear => self.clear_messages(),
            MessageFetch::Failed(error) => self.show_error(&error),
            MessageFetch::UnifiedSearch { results, failure } => {
                if let Some(error) = failure {
                    self.show_error(&error);
                }
                let count = results.len();
                let query = self.state().selection.query.clone();
                self.show_messages(results, format!("Results for “{query}” ({count})"), false);
            }
            MessageFetch::Search { results, query } => {
                let count = results.len();
                self.show_messages(results, format!("Results for “{query}” ({count})"), false);
            }
            MessageFetch::Unified { messages, more } => {
                self.show_messages(messages, "Unified Inbox".to_owned(), more);
            }
            MessageFetch::Outbox { entries } => {
                let title = format!("Outbox ({})", entries.len());
                self.show_outbox_entries(entries, title);
            }
            MessageFetch::Flat {
                messages,
                title,
                more,
            } => {
                self.show_messages(messages, title, more);
            }
            MessageFetch::Threaded {
                flat_messages,
                title,
            } => {
                self.show_threaded_rows(flat_messages, title);
            }
        }
    }

    pub(super) fn show_outbox_entries(self: &Rc<Self>, entries: Vec<OutboxEntry>, title: String) {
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
        self.state().has_more = false;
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

    pub(super) fn show_messages(
        self: &Rc<Self>,
        messages: Vec<MessageHeader>,
        title: String,
        more: bool,
    ) {
        let now = format::now_unix();
        let empty = messages.is_empty();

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
                self.attach_message_context_menu(&button, message);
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
        self.state().has_more = more;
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
    /// Render a threaded list that the worker already flattened (roots plus
    /// the replies of every expanded thread).
    pub(super) fn show_threaded_rows(
        self: &Rc<Self>,
        flat_messages: Vec<MessageHeader>,
        title: String,
    ) {
        let now = format::now_unix();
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
            let thread_expanded = root_key
                .as_ref()
                .is_some_and(|key| self.state().expanded_threads.contains(key));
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
                self.attach_message_context_menu(&button, message);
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
        // The threaded view loads the whole flattened list; there is no
        // separate "load more" page behind it.
        self.state().has_more = false;
        let _ = self.widgets.list_title.SetText(&title);
        self.set_message_empty_for_list(empty);
        let _ = ui::set_visible(&self.widgets.load_more, false);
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

    pub(super) fn clear_messages(self: &Rc<Self>) {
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
        self.state().has_more = false;
        self.show_reader_empty();
    }

    pub(super) fn request_more(self: &Rc<Self>) {
        {
            let mut state = self.state();
            if state.selection.search {
                return;
            }
            state.selection.limit = (state.selection.limit + self.page_size()).min(MAX_PAGE);
        }
        self.refresh_messages();
    }

    pub(super) fn refresh_search_history(&self, account: mailin_core::AccountId) {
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

    pub(super) fn run_search(self: &Rc<Self>) {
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

    pub(super) fn clear_search(self: &Rc<Self>) {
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

    /// Right-click / Shift+F10 context menu for a message row (M1). The quick
    /// actions are hover-only; this gives the same per-message actions a
    /// pointer- and keyboard-reachable surface. `ContextFlyout` supplies the
    /// right-click and Menu-key triggers; actions reuse `run_quick_action`.
    pub(super) fn attach_message_context_menu(
        self: &Rc<Self>,
        button: &Button,
        message: &MessageHeader,
    ) {
        let Ok(flyout) = MenuFlyout::new() else {
            return;
        };
        let id = message.id;
        let seen = message.is_seen();
        let flagged = message.is_flagged();

        // (label, handler) pairs; each becomes a MenuFlyoutItem. Handlers hold
        // a strong Rc so the window outlives the flyout (message_events keeps
        // the subscriptions alive for the window's lifetime).
        type ContextItem = (&'static str, Box<dyn Fn()>);
        let mut items: Vec<ContextItem> = Vec::new();
        let this = Rc::clone(self);
        let reply_msg = message.clone();
        items.push((
            "Reply",
            Box::new(move || {
                this.open_message(reply_msg.clone());
                this.compose_reply(false);
            }),
        ));
        let this = Rc::clone(self);
        let reply_all_msg = message.clone();
        items.push((
            "Reply all",
            Box::new(move || {
                this.open_message(reply_all_msg.clone());
                this.compose_reply(true);
            }),
        ));
        let this = Rc::clone(self);
        let forward_msg = message.clone();
        items.push((
            "Forward",
            Box::new(move || {
                this.open_message(forward_msg.clone());
                this.compose_forward();
            }),
        ));
        for (label, action) in [
            ("Archive", mailin_core::config::QuickAction::Archive),
            ("Mark as junk", mailin_core::config::QuickAction::Junk),
            (
                if seen {
                    "Mark as unread"
                } else {
                    "Mark as read"
                },
                if seen {
                    mailin_core::config::QuickAction::MarkUnread
                } else {
                    mailin_core::config::QuickAction::MarkRead
                },
            ),
            (
                if flagged { "Remove star" } else { "Star" },
                if flagged {
                    mailin_core::config::QuickAction::Unflag
                } else {
                    mailin_core::config::QuickAction::Flag
                },
            ),
            ("Delete", mailin_core::config::QuickAction::Delete),
        ] {
            let this = Rc::clone(self);
            items.push((
                label,
                Box::new(move || {
                    this.run_quick_action(action, id);
                }),
            ));
        }
        let this = Rc::clone(self);
        let move_msg = message.clone();
        items.push((
            "Move to folder…",
            Box::new(move || {
                this.open_message(move_msg.clone());
                this.move_ids(vec![id]);
            }),
        ));

        for (label, handler) in items {
            let Ok(item) = MenuFlyoutItem::new() else {
                continue;
            };
            let _ = item.SetText(label);
            if let Ok(revoker) = item.Click(move |_, _| handler()) {
                self.message_events.keep(revoker);
            }
            if let Ok(base) = item.cast::<mailin_winui_sys::MenuFlyoutItemBase>() {
                let _ = flyout.Items().and_then(|items| items.Append(&base));
            }
        }

        if let Ok(element) = button.cast::<mailin_winui_sys::UIElement>()
            && let Ok(base) = flyout.cast::<mailin_winui_sys::FlyoutBase>()
        {
            let _ = element.SetContextFlyout(&base);
        }
    }
}

/// Everything the message-list worker needs, captured on the UI thread.
struct FetchParams {
    search: bool,
    query: String,
    folder_id: Option<FolderId>,
    limit: u32,
    show_outbox: bool,
    account_id: Option<mailin_core::AccountId>,
    unified: bool,
    search_all: bool,
    account_ids: Vec<mailin_core::AccountId>,
    thread_mode: mailin_core::config::ThreadMode,
    expanded_threads: BTreeSet<String>,
}

/// What the message-list worker prepared. Building it runs the SQLite/FTS
/// queries off the UI thread; only the widgets are touched afterwards.
enum MessageFetch {
    /// Nothing to do (e.g. search requested but no account): keep the list.
    NoChange,
    /// No folder/outbox selected: clear the list.
    Clear,
    Failed(String),
    UnifiedSearch {
        results: Vec<MessageHeader>,
        failure: Option<String>,
    },
    Search {
        results: Vec<MessageHeader>,
        query: String,
    },
    Unified {
        messages: Vec<MessageHeader>,
        more: bool,
    },
    Outbox {
        entries: Vec<mailin_core::OutboxEntry>,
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

/// Run the message-list queries on a worker thread. Mirrors the GTK client's
/// fetch closure: no widget or `Rc` access, only `Send` core handles.
fn fetch_messages(mailin: &Arc<mailin_core::client::Mailin>, p: &FetchParams) -> MessageFetch {
    if p.search {
        if p.unified {
            // Unified search has no single folder scope: search every account
            // and merge by date, as the GTK client does.
            let mut results = Vec::new();
            let mut failure = None;
            for account in &p.account_ids {
                match mailin.search_messages(account, None, &p.query, SEARCH_LIMIT) {
                    Ok(mut found) => results.append(&mut found),
                    Err(error) => failure = Some(error.to_string()),
                }
            }
            results.sort_by_key(|message| std::cmp::Reverse(message.received_at));
            results.truncate(SEARCH_LIMIT as usize);
            return MessageFetch::UnifiedSearch { results, failure };
        }
        let Some(account_id) = p.account_id else {
            return MessageFetch::NoChange;
        };
        let result = if p.search_all {
            mailin.search(&account_id, &p.query, SEARCH_LIMIT)
        } else {
            mailin.search_messages(&account_id, p.folder_id, &p.query, SEARCH_LIMIT)
        };
        return match result {
            Ok(results) => MessageFetch::Search {
                results,
                query: p.query.clone(),
            },
            Err(error) => MessageFetch::Failed(error.to_string()),
        };
    }

    if p.unified {
        let limit = p.limit.min(MAX_PAGE);
        return match mailin.list_messages_virtual(
            mailin_core::model::VirtualFolderKind::UnifiedInbox,
            &p.account_ids,
            limit,
            0,
        ) {
            Ok(rows) => {
                let more = rows.len() as u32 >= limit && limit < MAX_PAGE;
                let messages = rows.into_iter().map(|(message, _, _)| message).collect();
                MessageFetch::Unified { messages, more }
            }
            Err(error) => MessageFetch::Failed(error.to_string()),
        };
    }

    if p.show_outbox {
        let Some(account_id) = p.account_id else {
            return MessageFetch::Clear;
        };
        return match mailin.list_outbox(&account_id) {
            Ok(entries) => MessageFetch::Outbox { entries },
            Err(error) => MessageFetch::Failed(error.to_string()),
        };
    }

    let Some(folder_id) = p.folder_id else {
        return MessageFetch::Clear;
    };
    let title = mailin
        .folder(folder_id)
        .ok()
        .flatten()
        .map(|folder| folder_title(&folder))
        .unwrap_or_else(|| "Messages".to_owned());
    if p.thread_mode != mailin_core::config::ThreadMode::Off {
        // Build the flat list (roots + expanded replies) on the worker so the
        // expanded-thread reply queries stay off the UI thread.
        let roots = match mailin.store().get_thread_roots(folder_id, p.limit) {
            Ok(roots) => roots,
            Err(error) => return MessageFetch::Failed(error.to_string()),
        };
        let mut flat_messages = Vec::new();
        for root in &roots {
            flat_messages.push(root.clone());
            let root_key = root.thread_root_key.as_ref().or(root.message_id.as_ref());
            if let Some(key) = root_key
                && p.expanded_threads.contains(key)
                && let Ok(replies) = mailin.store().list_thread_replies(key)
            {
                for mut reply in replies {
                    reply.thread_depth = 1; // All replies at depth 1 for flat view
                    flat_messages.push(reply);
                }
            }
        }
        return MessageFetch::Threaded {
            flat_messages,
            title,
        };
    }
    match mailin.list_messages(folder_id, 0, p.limit) {
        Ok(messages) => {
            let more = messages.len() as u32 >= p.limit && p.limit < MAX_PAGE;
            MessageFetch::Flat {
                messages,
                title,
                more,
            }
        }
        Err(error) => MessageFetch::Failed(error.to_string()),
    }
}
