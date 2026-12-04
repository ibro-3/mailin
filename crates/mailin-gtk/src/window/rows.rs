//! Row builders and small widget helpers for the folder, message and outbox
//! lists, plus the keyboard-shortcuts overlay.
//!
//! Split out of `window.rs` (move-only). These are free functions: they build
//! widgets from model rows and never touch `MainWindow` state.

use super::*;

pub(super) fn icon_button(icon: &str, tooltip: &str) -> gtk::Button {
    let button = gtk::Button::builder()
        .icon_name(icon)
        .tooltip_text(tooltip)
        .build();
    button.add_css_class("flat");
    // M3a-8: maintain a comfortable touch/click target.
    button.set_size_request(32, 32);
    // Icon-only buttons have no text content, so screen readers have nothing
    // to announce. `Property::Label` is the accessible *name*; the tooltip
    // remains as the accessible *description* (GTK maps tooltip-text to it).
    // The name is the tooltip text without the trailing accelerator hint.
    let name = tooltip.split(" (").next().unwrap_or(tooltip);
    button.update_property(&[Property::Label(name), Property::Description(tooltip)]);
    button
}

/// Every keyboard shortcut the app exposes: accelerator registration and the
/// help overlay both render from this table so they cannot drift apart.
///
/// `accel` uses GTK's accelerator syntax (as consumed by
/// `set_accels_for_action` and `gtk::ShortcutsShortcut`). `action` is the
/// application action the accelerator triggers (`win.*`); entries handled by
/// a widget-level key controller, or by native GTK behavior, carry `None`.
pub(super) const SHORTCUT_ENTRIES: &[ShortcutEntry] = &[
    ShortcutEntry::action("<Control>n", "New message", "win.compose"),
    ShortcutEntry::action("<Control>r", "Reply", "win.reply"),
    ShortcutEntry::action("<Control><Shift>r", "Reply all", "win.reply-all"),
    ShortcutEntry::action("<Control><Shift>f", "Forward", "win.forward"),
    ShortcutEntry::action(
        "<Control>f",
        "Search mail / find in an HTML message",
        "win.search",
    ),
    ShortcutEntry::action("F3", "Open find bar (find in message)", "win.find-message"),
    ShortcutEntry::action("F5", "Synchronize", "win.sync"),
    ShortcutEntry::action("<Control><Shift>a", "Add account", "win.add-account"),
    ShortcutEntry::action("<Control><Shift>n", "New folder", "win.new-folder"),
    ShortcutEntry::action("<Control>comma", "Preferences", "win.preferences"),
    ShortcutEntry::action("<Control>q", "Quit", "app.quit"),
    ShortcutEntry::native(
        "Delete",
        "Move selected messages to Trash (when the message list is active)",
    ),
    ShortcutEntry::action(
        "<Control>Delete",
        "Delete selected messages permanently",
        "win.delete-permanent",
    ),
    ShortcutEntry::action(
        "<Control><Shift>e",
        "Archive selected messages",
        "win.archive",
    ),
    ShortcutEntry::action(
        "<Control><Shift>j",
        "Mark selected messages as Junk",
        "win.junk",
    ),
    ShortcutEntry::action(
        "<Control><Shift>k",
        "Mark selected messages as not Junk",
        "win.not-junk",
    ),
    ShortcutEntry::action(
        "<Control>m",
        "Move selected messages to a folder",
        "win.move",
    ),
    // Handler-based / native GTK behavior (no application action).
    ShortcutEntry::native("<Control>Return", "Send message (in composer)"),
    ShortcutEntry::native("<Control>s", "Save draft (in composer)"),
    ShortcutEntry::native(
        "Escape",
        "Close the composer (asks when there are unsaved changes)",
    ),
    ShortcutEntry::native("<Control>a", "Select all messages"),
    ShortcutEntry::native("Escape", "Clear message selection"),
    ShortcutEntry::native(
        "space",
        "Toggle selection of the current message (message list)",
    ),
    ShortcutEntry::native("<Shift>Down", "Extend selection downwards"),
    ShortcutEntry::native("<Shift>Up", "Extend selection upwards"),
    ShortcutEntry::native("Down", "Navigate message list (down)"),
    ShortcutEntry::native("Up", "Navigate message list (up)"),
    ShortcutEntry::native(
        "Return",
        "Open selected message; activates the focused control (find bar: find next)",
    ),
    ShortcutEntry::native("F1", "Show this help"),
    ShortcutEntry::native("<Control>slash", "Show this help (alternate)"),
    ShortcutEntry::native("<Control>question", "Show this help (alternate)"),
    ShortcutEntry::native("<Control>plus", "Zoom the message text in"),
    ShortcutEntry::native("<Control>minus", "Zoom the message text out"),
    ShortcutEntry::native("<Control>0", "Reset the message text zoom"),
];

/// One row of [`SHORTCUT_ENTRIES`].
pub(super) struct ShortcutEntry {
    pub(super) accel: &'static str,
    pub(super) description: &'static str,
    /// Application action the accelerator triggers (`win.*`), when any.
    pub(super) action: Option<&'static str>,
}

impl ShortcutEntry {
    const fn action(accel: &'static str, description: &'static str, action: &'static str) -> Self {
        Self {
            accel,
            description,
            action: Some(action),
        }
    }

    const fn native(accel: &'static str, description: &'static str) -> Self {
        Self {
            accel,
            description,
            action: None,
        }
    }
}

/// Render a GTK accelerator string the way the old `ShortcutsWindow` did:
/// `<Control><Shift>r` becomes `Ctrl+Shift+R`. `AdwShortcutLabel` would do
/// this too, but its bindings require libadwaita 1.8 and this build supports
/// 1.5, so use the equivalent GTK functions available at 4.10.
fn shortcut_label(accel: &str) -> String {
    match gtk::accelerator_parse(accel) {
        Some((key, modifiers)) => gtk::accelerator_get_label(key, modifiers).to_string(),
        None => accel.to_string(),
    }
}

/// Build the keyboard shortcuts dialog for the help overlay.
///
/// `AdwDialog` (libadwaita 1.5) replaces `GtkShortcutsWindow`, which was
/// deprecated in GTK 4.18 and is scheduled for removal in GTK 5. Rows render
/// from [`SHORTCUT_ENTRIES`], the same table the accelerators are registered
/// from, so the overlay and the key bindings cannot drift apart.
pub(super) fn build_shortcuts_dialog() -> adw::Dialog {
    let dialog = adw::Dialog::builder()
        .title("Keyboard shortcuts")
        .content_width(520)
        .content_height(560)
        .build();

    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .build();
    list.add_css_class("boxed-list");
    for entry in SHORTCUT_ENTRIES {
        let row = adw::ActionRow::builder().title(entry.description).build();
        let accel = gtk::Label::builder()
            .label(shortcut_label(entry.accel))
            .css_classes(["dim-label"])
            .build();
        row.add_suffix(&accel);
        list.append(&row);
    }

    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&list)
        .build();
    let toolbar = adw::ToolbarView::new();
    // Inside an AdwDialog the header bar shows the dialog title and a close
    // button automatically.
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&scroller));
    dialog.set_child(Some(&toolbar));
    dialog
}

pub(super) fn clear_list(list: &gtk::ListBox) {
    while let Some(child) = list.first_child() {
        list.remove(&child);
    }
}

pub(super) fn clear_box(container: &gtk::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

pub(crate) fn role_icon(role: FolderRole) -> &'static str {
    match role {
        FolderRole::Inbox => "mail-unread-symbolic",
        FolderRole::Sent => "mail-sent-symbolic",
        FolderRole::Drafts => "document-edit-symbolic",
        FolderRole::Trash => "user-trash-symbolic",
        FolderRole::Junk => "dialog-warning-symbolic",
        FolderRole::Archive => "mail-archive-symbolic",
        FolderRole::Snoozed => "alarm-symbolic",
        FolderRole::Other => "folder-symbolic",
    }
}

pub(crate) fn folder_title(folder: &Folder) -> String {
    mailin_core::format::folder_title(folder)
}

pub(super) fn folder_row(folder: &Folder) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    content.set_margin_top(8);
    content.set_margin_bottom(8);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let icon = gtk::Image::from_icon_name(role_icon(folder.role));
    icon.set_pixel_size(16);
    content.append(&icon);

    let is_outbox = folder.id.is_outbox();
    // The Outbox badge counts queued messages, not unread ones.
    let unread_count = if is_outbox { 0 } else { folder.unread_count };
    let badge_count = if is_outbox {
        (folder.message_count > 0).then_some(folder.message_count)
    } else if folder.unread_count > 0 {
        Some(folder.unread_count)
    } else {
        None
    };

    let label = gtk::Label::new(Some(&folder_title(folder)));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.set_ellipsize(pango::EllipsizeMode::End);
    if unread_count > 0 {
        label.add_css_class("heading");
    }
    content.append(&label);

    if let Some(count) = badge_count {
        let badge = gtk::Label::new(Some(&count.to_string()));
        badge.add_css_class("caption");
        badge.add_css_class("dim-label");
        content.append(&badge);
    }

    row.set_child(Some(&content));
    if folder_title(folder) != folder.name {
        row.set_tooltip_text(Some(&folder.name));
    }
    // Expose the count in words; the bare number badge alone reads as just a
    // digit with no context.
    match (is_outbox, badge_count) {
        (true, Some(count)) => {
            let name = format!(
                "{}, {}",
                folder_title(folder),
                mailin_core::plural(count, "queued message", "queued messages")
            );
            row.update_property(&[Property::Label(&name)]);
        }
        (false, Some(count)) => {
            let name = format!(
                "{}, {}",
                folder_title(folder),
                mailin_core::plural(count, "unread message", "unread messages")
            );
            row.update_property(&[Property::Label(&name)]);
        }
        _ => {}
    }

    // M3a-4: gio::Menu + PopoverMenu. System/virtual folders must not offer
    // Rename/Delete/Subscribe. Keyboard: Menu key / Shift+F10.
    let menu = gio::Menu::new();
    menu.append(Some("_New folder"), Some("win.new-folder"));
    let is_virtual = folder.id.is_virtual_ui();
    let is_system_role = folder.role != FolderRole::Other;
    let target = folder.id.0.to_string().to_variant();
    if !is_virtual && !is_system_role {
        let item = gio::MenuItem::new(Some("_Rename folder"), None);
        item.set_action_and_target_value(Some("win.rename-folder"), Some(&target));
        menu.append_item(&item);
        let item = gio::MenuItem::new(Some("_Delete folder"), None);
        item.set_action_and_target_value(Some("win.delete-folder"), Some(&target));
        menu.append_item(&item);
    }
    if !is_virtual {
        let item = gio::MenuItem::new(Some("_Properties"), None);
        item.set_action_and_target_value(Some("win.folder-properties"), Some(&target));
        menu.append_item(&item);
        if !is_system_role {
            // M3a-4: state-aware label (core `subscribed`).
            if folder.subscribed {
                let item = gio::MenuItem::new(Some("_Unsubscribe"), None);
                item.set_action_and_target_value(Some("win.unsubscribe-folder"), Some(&target));
                menu.append_item(&item);
            } else {
                let item = gio::MenuItem::new(Some("_Subscribe"), None);
                item.set_action_and_target_value(Some("win.subscribe-folder"), Some(&target));
                menu.append_item(&item);
            }
        }
    }
    let popover = gtk::PopoverMenu::from_model(Some(&menu));
    popover.set_has_arrow(true);
    popover.set_parent(&row);

    let gesture = gtk::GestureClick::new();
    gesture.set_button(0);
    let popover_for_gesture = popover.clone();
    gesture.connect_pressed(move |gesture, n_press, _x, _y| {
        if n_press == 1 && gesture.current_button() == gdk::BUTTON_SECONDARY {
            popover_for_gesture.set_pointing_to(None::<&gdk::Rectangle>);
            popover_for_gesture.present();
        }
    });
    row.add_controller(gesture);

    let key = gtk::EventControllerKey::new();
    let popover_for_key = popover.clone();
    key.connect_key_pressed(move |_, keyval, _, state| {
        if keyval == gtk::gdk::Key::Menu
            || (keyval == gtk::gdk::Key::F10 && state.contains(gtk::gdk::ModifierType::SHIFT_MASK))
        {
            popover_for_key.present();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    row.add_controller(key);

    // Accept messages dragged onto real folders only (not virtual/system views).
    if folder.id.0 > 0 {
        let drop_target = gtk::DropTarget::new(glib::Type::STRING, gdk::DragAction::MOVE);
        let folder_id = folder.id.0;
        drop_target.connect_drop(move |target, value, _, _| {
            let Ok(msg_id) = value.get::<String>() else {
                return false;
            };
            let Some(widget) = target.widget() else {
                return false;
            };
            let param = format!("{folder_id}:{msg_id}");
            let _ = widget.activate_action("move-messages-to-folder", Some(&param.to_variant()));
            true
        });
        row.add_controller(drop_target);
    }

    row
}

/// Escape a snippet for Pango markup and bold the free-text search terms it
/// contains (E13). Structured filters (`from:`, `is:`) are not shown in
/// snippets, so only `fts_terms` are marked.
pub(super) fn highlight_terms(text: &str, query: &str) -> String {
    let mut terms: Vec<String> = mailin_core::search::parse_search_query(query)
        .fts_terms
        .iter()
        .map(|term| term.to_lowercase())
        .filter(|term| !term.is_empty())
        .collect();
    terms.sort_by_key(|term| std::cmp::Reverse(term.len()));
    terms.dedup();

    let lower = text.to_lowercase();
    // Lowercasing can change byte lengths in a few scripts; only mark when
    // the indices are interchangeable.
    if terms.is_empty() || lower.len() != text.len() {
        return glib::markup_escape_text(text).to_string();
    }

    let mut out = String::with_capacity(text.len() + terms.len() * 7);
    let mut cursor = 0;
    while cursor < text.len() {
        let mut found: Option<(usize, usize)> = None;
        for term in &terms {
            if let Some(offset) = lower[cursor..].find(term.as_str()) {
                let start = cursor + offset;
                if found.is_none_or(|(best, _)| start < best) {
                    found = Some((start, start + term.len()));
                }
            }
        }
        let Some((start, end)) = found else { break };
        out.push_str(&glib::markup_escape_text(&text[cursor..start]));
        out.push_str("<b>");
        out.push_str(&glib::markup_escape_text(&text[start..end]));
        out.push_str("</b>");
        cursor = end;
    }
    out.push_str(&glib::markup_escape_text(&text[cursor..]));
    out
}

pub(super) fn message_row(
    message: &MessageHeader,
    now: i64,
    density: MessageListDensity,
    highlight_query: Option<&str>,
) -> gtk::ListBoxRow {
    use MessageListDensity::{Compact, Cozy};

    let seen = message.is_seen();
    let is_thread_root = message.thread_reply_count > 0
        || (message
            .thread_root_key
            .as_ref()
            .is_some_and(|k| k == message.message_id.as_deref().unwrap_or("")));
    let depth = message.thread_depth;

    let row = gtk::ListBoxRow::new();
    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let (margin_vertical, margin_horizontal, spacing, show_snippet) = match density {
        MessageListDensity::Comfortable => (8, 12, 3, true),
        Cozy => (5, 10, 2, true),
        Compact => (2, 8, 1, false),
    };
    outer.set_margin_top(margin_vertical);
    outer.set_margin_bottom(margin_vertical);
    outer.set_margin_start(margin_horizontal + (depth as i32 * 16)); // Indent by depth
    outer.set_margin_end(margin_horizontal);

    // Thread expand/collapse chevron for thread roots
    if is_thread_root {
        let chevron = gtk::Image::from_icon_name("pan-down-symbolic");
        chevron.set_pixel_size(12);
        chevron.add_css_class("dim-label");
        chevron.set_margin_start(4);
        outer.append(&chevron);
    } else if depth > 0 {
        // Placeholder for alignment with thread roots
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_size_request(20, 0);
        outer.append(&spacer);
    } else {
        // Regular message (not in thread view or flat mode)
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_size_request(20, 0);
        outer.append(&spacer);
    }

    let dot = gtk::Label::new(Some("●"));
    dot.add_css_class("accent");
    dot.set_valign(gtk::Align::Start);
    dot.set_margin_top(4);
    if seen {
        dot.set_opacity(0.0);
    }
    // The unread dot is a decorative indicator; its state is announced via the
    // row's accessible label instead, so hide it from the accessibility tree.
    {
        use gtk::accessible::State;
        dot.update_state(&[State::Hidden(true)]);
    }
    outer.append(&dot);

    // M4-A: sender avatar in list rows (hidden in compact density).
    if density != MessageListDensity::Compact {
        let avatar_text = message
            .from_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(message.from_addr.as_deref())
            .unwrap_or("?");
        let avatar = adw::Avatar::builder()
            .size(32)
            .text(avatar_text)
            .show_initials(true)
            .build();
        avatar.set_valign(gtk::Align::Start);
        avatar.set_margin_top(2);
        outer.append(&avatar);
    }

    let column = gtk::Box::new(gtk::Orientation::Vertical, spacing);
    column.set_hexpand(true);

    let line = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let sender = gtk::Label::new(Some(&format::sender_label(message)));
    sender.set_xalign(0.0);
    sender.set_hexpand(true);
    sender.set_ellipsize(pango::EllipsizeMode::End);
    if !seen {
        sender.add_css_class("heading");
    }
    line.append(&sender);

    // Reply count badge for thread roots
    if is_thread_root && message.thread_reply_count > 0 {
        let badge = gtk::Label::new(Some(&message.thread_reply_count.to_string()));
        badge.add_css_class("caption");
        badge.add_css_class("dim-label");
        line.append(&badge);
    }

    if message.is_flagged() {
        let star = gtk::Image::from_icon_name("starred-symbolic");
        star.set_pixel_size(12);
        // Decorative: flagged state is announced via the row's accessible label.
        {
            use gtk::accessible::State;
            star.update_state(&[State::Hidden(true)]);
        }
        line.append(&star);
    }
    if message.has_attachments {
        let clip = gtk::Image::from_icon_name("mail-attachment-symbolic");
        clip.set_pixel_size(12);
        clip.add_css_class("dim-label");
        {
            use gtk::accessible::State;
            clip.update_state(&[State::Hidden(true)]);
        }
        line.append(&clip);
    }

    let timestamp = message.sent_at.unwrap_or(message.received_at);
    let time = gtk::Label::new(Some(&format::list_time(now, timestamp)));
    time.add_css_class("caption");
    time.add_css_class("dim-label");
    line.append(&time);
    column.append(&line);

    let subject = gtk::Label::new(Some(&format::subject_label(message)));
    subject.set_xalign(0.0);
    subject.set_ellipsize(pango::EllipsizeMode::End);
    if !seen {
        subject.add_css_class("heading");
    }
    column.append(&subject);

    if show_snippet && let Some(snippet) = message.snippet.as_deref() {
        let text = format::one_line(snippet, 160);
        if !text.is_empty() {
            let label = gtk::Label::new(None);
            label.set_xalign(0.0);
            label.set_ellipsize(pango::EllipsizeMode::End);
            label.add_css_class("caption");
            label.add_css_class("dim-label");
            match highlight_query {
                Some(query) if !query.trim().is_empty() => {
                    label.set_markup(&highlight_terms(&text, query));
                }
                _ => label.set_text(&text),
            }
            column.append(&label);
        }
    }

    outer.append(&column);
    row.set_child(Some(&outer));
    let summary = format!(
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
    );
    row.set_tooltip_text(Some(&summary));
    // Expose unread/flagged/attachment state to screen readers; the visual
    // indicators (dot, star, clip) are decorative and hidden.
    {
        row.update_property(&[Property::Label(&summary)]);
    }
    row
}

/// Attach swipe-to-reveal quick actions to a message row.
///
/// A `GestureSwipe` on the row slides an overlay of action buttons into view:
/// swipe left reveals the "destructive" side (archive / delete), swipe right
/// reveals the "positive" side (flag / mark read). A second swipe in the same
/// direction, or tapping elsewhere, hides the overlay again.
///
/// `source_folder` is the folder the message lives in; it is what undo
/// restores moved messages to, which matters in the unified inbox.
pub(super) fn attach_quick_actions(
    row: &gtk::ListBoxRow,
    actions: Vec<mailin_core::config::QuickAction>,
    message_id: MessageId,
    source_folder: FolderId,
) {
    // The overlay lives inside the row's child box, aligned to the end.
    // It starts hidden; the swipe gesture toggles it.
    let row_child = match row.child() {
        Some(child) => child,
        None => return,
    };
    // The row child is the horizontal `outer` box built by `message_row`.
    // Wrap it in an overlay so actions can float on top without disturbing
    // the existing layout.
    let outer = match row_child.downcast::<gtk::Box>() {
        Ok(b) => b,
        Err(_) => return,
    };

    let overlay = gtk::Overlay::new();
    // Move every child of `outer` into the overlay's main child.
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    while let Some(child) = outer.first_child() {
        outer.remove(&child);
        content.append(&child);
    }
    content.set_hexpand(true);
    overlay.set_child(Some(&content));

    // Build the actions bar.
    let actions_bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    actions_bar.set_halign(gtk::Align::End);
    actions_bar.set_valign(gtk::Align::Fill);
    actions_bar.set_visible(false);

    for action in &actions {
        let button = gtk::Button::from_icon_name(action.icon());
        button.set_tooltip_text(Some(action.label()));
        button.add_css_class("flat");
        {
            let name = action.label();
            button.update_property(&[Property::Label(name)]);
        }
        button.set_margin_top(4);
        button.set_margin_bottom(4);
        button.set_margin_start(4);
        button.set_margin_end(4);
        match action {
            mailin_core::config::QuickAction::Archive => button.add_css_class("suggested-action"),
            mailin_core::config::QuickAction::Delete => button.add_css_class("destructive-action"),
            _ => {}
        }
        let action = *action;
        let id = message_id;
        button.connect_clicked(move |_| {
            if let Some(this) = live_window() {
                this.run_quick_action(action, id, source_folder);
            }
        });
        actions_bar.append(&button);
    }

    overlay.add_overlay(&actions_bar);

    // Replace the row's child with the overlay.
    row.set_child(Some(&overlay));

    // Swipe gesture: horizontal velocity above a threshold reveals actions.
    let swipe = gtk::GestureSwipe::new();
    let actions_bar_weak = actions_bar.downgrade();
    let revealed = std::rc::Rc::new(std::cell::Cell::new(false));
    swipe.connect_swipe({
        let actions_bar_weak = actions_bar_weak.clone();
        let revealed = revealed.clone();
        move |_, velocity_x, _velocity_y| {
            let bar = match actions_bar_weak.upgrade() {
                Some(bar) => bar,
                None => return,
            };
            let show = velocity_x.abs() > 200.0;
            if show {
                // Direction picks which end the bar sits on.
                if velocity_x < 0.0 {
                    bar.set_halign(gtk::Align::End);
                } else {
                    bar.set_halign(gtk::Align::Start);
                }
                bar.set_visible(true);
                revealed.set(true);
            } else if revealed.get() {
                bar.set_visible(false);
                revealed.set(false);
            }
        }
    });
    row.add_controller(swipe);

    // A click anywhere on the row hides the overlay again.
    let click = gtk::GestureClick::new();
    let actions_bar_weak = actions_bar.downgrade();
    click.connect_pressed({
        let revealed = std::rc::Rc::clone(&revealed);
        move |_, _, _, _| {
            if let Some(bar) = actions_bar_weak.upgrade()
                && revealed.get()
            {
                bar.set_visible(false);
                revealed.set(false);
            }
        }
    });
    row.add_controller(click);

    // Hover reveal with a short delay so a pointer merely crossing the row
    // never exposes a destructive button under the cursor (E3).
    let hover_timer = std::rc::Rc::new(std::cell::RefCell::new(None::<glib::SourceId>));
    let motion = gtk::EventControllerMotion::new();
    motion.connect_enter({
        let hover_timer = std::rc::Rc::clone(&hover_timer);
        let bar_weak = actions_bar.downgrade();
        let revealed = std::rc::Rc::clone(&revealed);
        move |_, _, _| {
            if let Some(id) = hover_timer.borrow_mut().take() {
                id.remove();
            }
            let bar_weak = bar_weak.clone();
            let revealed = revealed.clone();
            let id = glib::timeout_add_local_once(Duration::from_millis(500), move || {
                if let Some(bar) = bar_weak.upgrade() {
                    bar.set_visible(true);
                    revealed.set(true);
                }
            });
            *hover_timer.borrow_mut() = Some(id);
        }
    });
    motion.connect_leave({
        let hover_timer = std::rc::Rc::clone(&hover_timer);
        let bar_weak = actions_bar.downgrade();
        let revealed = std::rc::Rc::clone(&revealed);
        move |_| {
            if let Some(id) = hover_timer.borrow_mut().take() {
                id.remove();
            }
            if let Some(bar) = bar_weak.upgrade() {
                bar.set_visible(false);
                revealed.set(false);
            }
        }
    });
    row.add_controller(motion);
}

/// Right-click / long-press / Menu-key context menu for a message row (M1).
///
/// The quick actions are pointer-only (hover/swipe); this gives the same
/// per-message actions a keyboard- and touch-reachable surface, mirroring the
/// folder rows' menu. Actions dispatch through `run_quick_action` so they respect
/// the source folder's role; Reply/Forward open the message first.
pub(super) fn attach_message_context_menu(
    row: &gtk::ListBoxRow,
    message: &MessageHeader,
    source_folder: FolderId,
) {
    let message_id = message.id;
    let seen = message.is_seen();
    let flagged = message.is_flagged();

    let menu = gio::Menu::new();

    let respond = gio::Menu::new();
    respond.append(Some("_Reply"), Some("ctx.reply"));
    respond.append(Some("Reply _all"), Some("ctx.reply-all"));
    respond.append(Some("_Forward"), Some("ctx.forward"));
    menu.append_section(None, &respond);

    let organize = gio::Menu::new();
    organize.append(Some("_Archive"), Some("ctx.archive"));
    organize.append(Some("_Move to folder…"), Some("ctx.move"));
    organize.append(Some("Mark as _junk"), Some("ctx.junk"));
    menu.append_section(None, &organize);

    let state = gio::Menu::new();
    if seen {
        state.append(Some("Mark as _unread"), Some("ctx.unread"));
    } else {
        state.append(Some("Mark as _read"), Some("ctx.read"));
    }
    if flagged {
        state.append(Some("Remove _star"), Some("ctx.unflag"));
    } else {
        state.append(Some("_Star"), Some("ctx.flag"));
    }
    menu.append_section(None, &state);

    let destructive = gio::Menu::new();
    destructive.append(Some("_Delete"), Some("ctx.delete"));
    menu.append_section(None, &destructive);

    let group = gio::SimpleActionGroup::new();
    // Per-message quick actions reuse the quick-action dispatch (role checks,
    // undo toasts, permanent-delete confirmation).
    for (name, action) in [
        ("archive", mailin_core::config::QuickAction::Archive),
        ("junk", mailin_core::config::QuickAction::Junk),
        ("delete", mailin_core::config::QuickAction::Delete),
        ("read", mailin_core::config::QuickAction::MarkRead),
        ("unread", mailin_core::config::QuickAction::MarkUnread),
        ("flag", mailin_core::config::QuickAction::Flag),
        ("unflag", mailin_core::config::QuickAction::Unflag),
    ] {
        let simple = gio::SimpleAction::new(name, None);
        simple.connect_activate(move |_, _| {
            if let Some(this) = live_window() {
                this.run_quick_action(action, message_id, source_folder);
            }
        });
        group.add_action(&simple);
    }
    // Reply / Reply all / Forward act on the open message, so open this one first.
    for (name, all) in [("reply", false), ("reply-all", true)] {
        let simple = gio::SimpleAction::new(name, None);
        let message = message.clone();
        simple.connect_activate(move |_, _| {
            if let Some(this) = live_window() {
                this.open_message(&message);
                MainWindow::compose_reply(&this, all);
            }
        });
        group.add_action(&simple);
    }
    let forward = gio::SimpleAction::new("forward", None);
    let message_for_forward = message.clone();
    forward.connect_activate(move |_, _| {
        if let Some(this) = live_window() {
            this.open_message(&message_for_forward);
            MainWindow::compose_forward(&this);
        }
    });
    group.add_action(&forward);
    // Move uses the folder picker for this message.
    let move_action = gio::SimpleAction::new("move", None);
    let message_for_move = message.clone();
    move_action.connect_activate(move |_, _| {
        if let Some(this) = live_window() {
            this.open_message(&message_for_move);
            MainWindow::move_selected(&this);
        }
    });
    group.add_action(&move_action);
    row.insert_action_group("ctx", Some(&group));

    let popover = gtk::PopoverMenu::from_model(Some(&menu));
    popover.set_has_arrow(true);
    popover.set_parent(row);

    // Right-click.
    let gesture = gtk::GestureClick::new();
    gesture.set_button(0);
    let popover_for_gesture = popover.clone();
    gesture.connect_pressed(move |gesture, n_press, _x, _y| {
        if n_press == 1 && gesture.current_button() == gdk::BUTTON_SECONDARY {
            popover_for_gesture.set_pointing_to(None::<&gdk::Rectangle>);
            popover_for_gesture.present();
        }
    });
    row.add_controller(gesture);

    // Long-press (touch).
    let long_press = gtk::GestureLongPress::new();
    let popover_for_long_press = popover.clone();
    long_press.connect_pressed(move |_, _, _| {
        popover_for_long_press.set_pointing_to(None::<&gdk::Rectangle>);
        popover_for_long_press.present();
    });
    row.add_controller(long_press);

    // Menu key / Shift+F10 (keyboard).
    let key = gtk::EventControllerKey::new();
    let popover_for_key = popover.clone();
    key.connect_key_pressed(move |_, keyval, _, state| {
        if keyval == gtk::gdk::Key::Menu
            || (keyval == gtk::gdk::Key::F10 && state.contains(gtk::gdk::ModifierType::SHIFT_MASK))
        {
            popover_for_key.present();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    row.add_controller(key);
}

pub(super) fn outbox_entry_row(entry: &OutboxEntry, _now: i64) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    outer.set_margin_top(8);
    outer.set_margin_bottom(8);
    outer.set_margin_start(12);
    outer.set_margin_end(12);

    let column = gtk::Box::new(gtk::Orientation::Vertical, 3);
    column.set_hexpand(true);

    let line = gtk::Box::new(gtk::Orientation::Horizontal, 6);

    let state_text = entry.state.label();
    let state_label = gtk::Label::new(Some(state_text));
    state_label.add_css_class("caption");
    match entry.state {
        OutboxState::Queued => state_label.add_css_class("accent"),
        OutboxState::Sending => state_label.add_css_class("warning"),
        OutboxState::Failed => state_label.add_css_class("error"),
        OutboxState::Sent => state_label.add_css_class("success"),
    }
    line.append(&state_label);

    if let Some(error) = &entry.last_error {
        let error_label = gtk::Label::new(Some(&format!("— {}", error)));
        error_label.add_css_class("caption");
        error_label.add_css_class("dim-label");
        error_label.set_ellipsize(pango::EllipsizeMode::End);
        error_label.set_hexpand(true);
        line.append(&error_label);
    } else if entry.attempts > 0 {
        let attempts_label = gtk::Label::new(Some(&format!("Attempt {}", entry.attempts + 1)));
        attempts_label.add_css_class("caption");
        attempts_label.add_css_class("dim-label");
        line.append(&attempts_label);
    }
    column.append(&line);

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
    let subject_label = gtk::Label::new(Some(&subject));
    subject_label.set_xalign(0.0);
    subject_label.set_ellipsize(pango::EllipsizeMode::End);
    column.append(&subject_label);

    outer.append(&column);
    row.set_child(Some(&outer));
    let accessible = format!("Outbox: {}, {}", entry.state.label(), subject);
    row.update_property(&[Property::Label(&accessible)]);
    row.set_tooltip_text(Some(&subject));
    row
}

pub(super) fn signature_label(status: mailin_core::SignatureStatus) -> &'static str {
    status.label()
}

/// Plain-text body with `>`-quoted history collapsed behind a stub. A run of
/// consecutive quote lines renders as a single line — "N quoted lines" — with
/// a toggle that expands the quote inline.
pub(super) fn text_body(text: &str) -> gtk::Widget {
    fn plain_label(text: &str) -> gtk::Label {
        let label = gtk::Label::new(Some(text.trim_end()));
        label.set_wrap(true);
        label.set_wrap_mode(pango::WrapMode::WordChar);
        label.set_selectable(true);
        label.set_xalign(0.0);
        label.set_hexpand(true);
        label
    }

    fn quote_stub(quote: &str, count: usize) -> gtk::Widget {
        let expand_label = format!(
            "Show {}",
            mailin_core::plural(count, "quoted line", "quoted lines")
        );
        let collapse_label = format!(
            "Hide {}",
            mailin_core::plural(count, "quoted line", "quoted lines")
        );
        let row = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let button = gtk::Button::with_label(&expand_label);
        button.add_css_class("flat");
        button.set_halign(gtk::Align::Start);
        let revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .reveal_child(false)
            .build();
        let label = gtk::Label::new(Some(quote.trim_end()));
        label.set_wrap(true);
        label.set_wrap_mode(pango::WrapMode::WordChar);
        label.set_selectable(true);
        label.set_xalign(0.0);
        label.add_css_class("dim-label");
        revealer.set_child(Some(&label));
        let revealer_for_click = revealer.clone();
        button.connect_clicked(move |button| {
            let shown = revealer_for_click.reveals_child();
            revealer_for_click.set_reveal_child(!shown);
            button.set_label(if shown {
                &expand_label
            } else {
                &collapse_label
            });
        });
        row.append(&button);
        row.append(&revealer);
        row.upcast()
    }

    let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
    root.set_hexpand(true);
    root.set_margin_top(4);
    root.set_margin_bottom(4);

    let mut plain = String::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.trim_start().starts_with('>') {
            if !plain.trim().is_empty() {
                root.append(&plain_label(&plain));
            }
            plain.clear();
            let start = i;
            while i < lines.len() && lines[i].trim_start().starts_with('>') {
                i += 1;
            }
            let quote = lines[start..i].join("\n");
            root.append(&quote_stub(&quote, i - start));
        } else {
            plain.push_str(line);
            plain.push('\n');
            i += 1;
        }
    }
    if !plain.trim().is_empty() {
        root.append(&plain_label(&plain));
    }
    root.upcast()
}

pub(super) fn notice_body(text: &str) -> gtk::Widget {
    let label = gtk::Label::new(Some(text));
    label.set_wrap(true);
    label.set_xalign(0.0);
    label.add_css_class("dim-label");
    label.upcast()
}

/// A notice with one inline action (E6: "Show HTML" for text-less mail).
pub(super) fn notice_with_action_body(
    text: &str,
    action_label: &str,
    on_action: impl Fn() + 'static,
) -> gtk::Widget {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 10);
    row.set_margin_top(18);
    row.append(&notice_body(text));
    let button = gtk::Button::with_label(action_label);
    button.set_halign(gtk::Align::Start);
    button.add_css_class("flat");
    button.connect_clicked(move |_| on_action());
    row.append(&button);
    row.upcast()
}

/// Skeleton lines shown while a body is fetched (E6).
pub(super) fn skeleton_body() -> gtk::Widget {
    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 12);
    box_.set_margin_top(18);
    box_.set_margin_bottom(18);
    box_.set_hexpand(true);
    // Bars fill the reader width and never force a minimum: fixed 620px bars
    // overflowed the 360px-minimum reader (R4 / P1-G3). The mailin-skeleton
    // CSS class (registered app-wide) keeps them from collapsing to nothing.
    for _ in 0..5 {
        let bar = gtk::ProgressBar::new();
        bar.set_fraction(1.0);
        bar.add_css_class("mailin-skeleton");
        bar.set_hexpand(true);
        bar.set_halign(gtk::Align::Fill);
        box_.append(&bar);
    }
    box_.upcast()
}

/// Failure state with Retry and the technical detail behind a disclosure (E6).
pub(super) fn failure_body(details: &str, message_id: MessageId) -> gtk::Widget {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 10);
    row.set_margin_top(18);
    row.append(&notice_body("Could not read this message."));
    let retry = gtk::Button::with_label("Retry");
    retry.set_halign(gtk::Align::Start);
    retry.add_css_class("flat");
    retry.connect_clicked(move |_| {
        if let Some(window) = live_window() {
            window.render_body(message_id);
        }
    });
    row.append(&retry);
    let expander = gtk::Expander::new(Some("Technical details"));
    expander.set_child(Some(&notice_body(details)));
    row.append(&expander);
    row.upcast()
}

pub(super) fn loading_body(text: &str) -> gtk::Widget {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    row.set_halign(gtk::Align::Center);
    row.set_margin_top(24);
    let spinner = gtk::Spinner::new();
    spinner.start();
    row.append(&spinner);
    let label = gtk::Label::new(Some(text));
    label.add_css_class("dim-label");
    row.append(&label);
    row.upcast()
}
