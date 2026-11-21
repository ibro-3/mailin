//! Bulk selection and bulk actions.
//!
//! Split out of `window.rs` (move-only): these methods belong to
//! [`MainWindow`] and reach its widgets and state through `self`.

use super::*;

impl MainWindow {
    // --------------------------------------------------------- bulk actions

    /// Record or drop a row's tick and refresh the bulk bar.
    ///
    /// Called from the row checkbox handlers; the state lock is released
    /// before the bar is updated because `update_bulk_bar` re-locks it.
    pub(super) fn set_selected(&self, id: MessageId, selected: bool) {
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
    pub(super) fn apply_selection_mode(&self) {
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

    pub(super) fn toggle_selection_mode(self: &Rc<Self>) {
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
    pub(super) fn update_bulk_bar(&self) {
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
    pub(super) fn selected_ids(&self) -> Vec<MessageId> {
        let state = self.state();
        state
            .messages
            .iter()
            .filter(|message| state.selected.contains(&message.id))
            .map(|message| message.id)
            .collect()
    }

    pub(super) fn bulk_mark_seen(&self, seen: bool) {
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

    pub(super) fn bulk_mark_flagged(&self, flagged: bool) {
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

    pub(super) fn bulk_archive(&self) {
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

    pub(super) fn bulk_delete(self: &Rc<Self>) {
        let ids = self.selected_ids();
        if ids.is_empty() {
            return;
        }
        let count = ids.len();
        if self.delete_is_permanent(&ids) {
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
    pub(super) fn move_ids(self: &Rc<Self>, ids: Vec<MessageId>) {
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
    pub(super) fn bulk_move(self: &Rc<Self>) {
        let ids = self.selected_ids();
        self.move_ids(ids);
    }

    /// Move a message to a folder without showing the undo banner (used for undo).
    /// Dispatch the action chosen in the bulk bar's dropdown.
    ///
    /// The dropdown is parked on its placeholder first; that fires
    /// `SelectionChanged` again, but the re-entrant call reads index 0 and
    /// returns immediately.
    pub(super) fn run_bulk_action(self: &Rc<Self>) {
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
    pub(super) fn select_all(&self) {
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
    pub(super) fn clear_bulk_selection(&self) {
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
    pub(super) fn reset_bulk_selection(&self) {
        // Drop any message-row bookkeeping the rows being torn down own:
        // the keyboard cursor, the focus visuals and the quick-action bars.
        {
            let mut state = self.state();
            state.selected.clear();
            state.focus = None;
        }
        self.checkboxes.borrow_mut().clear();
        self.rows_by_id.borrow_mut().clear();
        self.actions_by_id.borrow_mut().clear();
        self.update_bulk_bar();
    }

    /// The visible-list index of the keyboard cursor. Falls back to the
    /// last ticked row when the cursor has never been set, matching the
    /// behavior of the old ticked-set-driven navigation.
    pub(super) fn focused_index(state: &State) -> Option<usize> {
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
    pub(super) fn move_focus(&self, delta: i64) {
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
    pub(super) fn select_previous_message(&self) {
        self.move_focus(-1);
    }

    /// Move the cursor to the next message (Down arrow).
    pub(super) fn select_next_message(&self) {
        self.move_focus(1);
    }

    /// Move the cursor to the first message (Home).
    pub(super) fn select_first_message(&self) {
        self.move_focus(i64::MIN / 2);
    }

    /// Move the cursor to the last message (End).
    pub(super) fn select_last_message(&self) {
        self.move_focus(i64::MAX / 2);
    }

    /// Move the cursor up one page (PageUp).
    pub(super) fn select_page_up(&self) {
        self.move_focus(-10);
    }

    /// Move the cursor down one page (PageDown).
    pub(super) fn select_page_down(&self) {
        self.move_focus(10);
    }

    /// Toggle selection of the currently focused message (Space).
    pub(super) fn toggle_current_selection(&self) {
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
    pub(super) fn open_selected_message(self: &Rc<Self>) {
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
}
