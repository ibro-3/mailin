//! Row builders, role glyphs and the keyboard-shortcuts dialog for the WinUI
//! shell, plus the control-resources bootstrap.
//!
//! Split out of `window.rs` (move-only). The row builders receive the window
//! handle to wire their event handlers; everything else is a free function.

use super::*;

/// Add the WinUI default styles. Without `XamlControlsResources` the templated
/// controls (including WebView2) have no style and render as empty rectangles.
pub(super) fn install_control_resources() -> Result<()> {
    let application = Application::Current().context("no current XAML application")?;
    let resources =
        ResourceDictionary::new().context("could not create the resource dictionary")?;
    let controls: ResourceDictionary = ui::load(
        "<XamlControlsResources xmlns=\"http://schemas.microsoft.com/winfx/2006/xaml/presentation\" />",
    )
    .context("could not create XamlControlsResources; is the Windows App SDK runtime installed?")?;
    resources
        .MergedDictionaries()
        .context("could not read the merged dictionaries")?
        .Append(&controls)
        .context("could not add XamlControlsResources")?;
    application
        .SetResources(&resources)
        .context("could not install the application resources")
}

// ---------------------------------------------------------------- widgets

pub(super) fn signature_label(status: mailin_core::SignatureStatus) -> &'static str {
    status.label()
}

pub(super) fn role_marker(role: FolderRole) -> &'static str {
    use design_tokens::glyph;
    match role {
        FolderRole::Inbox => glyph::INBOX,
        FolderRole::Sent => glyph::SENT,
        FolderRole::Drafts => glyph::DRAFTS,
        FolderRole::Trash => glyph::TRASH,
        FolderRole::Junk => glyph::JUNK,
        FolderRole::Archive => glyph::ARCHIVE,
        FolderRole::Snoozed => glyph::SENT,
        FolderRole::Other => glyph::FOLDER,
    }
}

/// The spoken name of a folder role, used for the accessibility name of the
/// role glyph.
pub(super) fn role_name(role: FolderRole) -> &'static str {
    match role {
        FolderRole::Inbox => "Inbox",
        FolderRole::Sent => "Sent",
        FolderRole::Drafts => "Drafts",
        FolderRole::Trash => "Trash",
        FolderRole::Junk => "Junk",
        FolderRole::Archive => "Archive",
        FolderRole::Snoozed => "Snoozed",
        FolderRole::Other => "Folder",
    }
}

pub(crate) fn folder_title(folder: &Folder) -> String {
    mailin_core::format::folder_title(folder)
}

pub(super) fn folder_row(folder: &Folder, this: &Rc<MainWindow>) -> Result<Button> {
    // A star column makes the name (and the unread badge after it) extend to
    // the end of the row. A horizontal StackPanel cannot do this, and a Panel
    // has no Padding property, so the spacing lives on its Margin.
    let row = ui::grid_row(&[
        (GridUnitType::Auto, 0.0),
        (GridUnitType::Star, 1.0),
        (GridUnitType::Auto, 0.0),
    ])?;
    ui::margin_all(&row, 6.0)?;
    let marker = role_marker(folder.role);
    let marker_block = ui::icon(marker)?;
    // The role glyph is decoration; name it so it is announced as the
    // folder kind instead of a meaningless icon name.
    AutomationProperties::SetName(&marker_block, role_name(folder.role))?;
    ui::append(&row, &marker_block)?;
    let name = ui::text(&folder_title(folder))?;
    ui::set_column(&name, 1)?;
    ui::append(&row, &name)?;
    let is_outbox = folder.id.is_outbox();
    // The Outbox badge counts queued messages, not unread ones.
    let badge_count = if is_outbox {
        (folder.message_count > 0).then_some(folder.message_count)
    } else if folder.unread_count > 0 {
        Some(folder.unread_count)
    } else {
        None
    };
    let badge_words = |count: u32| {
        if is_outbox {
            mailin_core::plural(count, "queued message", "queued messages")
        } else {
            mailin_core::plural(count, "unread message", "unread messages")
        }
    };
    if let Some(count) = badge_count {
        let badge = ui::text(&count.to_string())?;
        AutomationProperties::SetName(&badge, &badge_words(count))?;
        ui::set_column(&badge, 2)?;
        ui::append(&row, &badge)?;
    }
    let button_label = match badge_count {
        Some(count) => format!("{}, {}", folder_title(folder), badge_words(count)),
        None => folder_title(folder),
    };
    let button = ui::content_button(&row, Some(&button_label), None)?;
    ui::padding(&button, 0.0, 0.0, 0.0, 0.0)?;
    // Folder rows are Buttons, not a ListView with built-in selection state,
    // so tint the current folder explicitly. Without this the only clue is
    // the list title.
    let selected = {
        let state = this.state();
        state.selection.folder == Some(folder.id) && !state.selection.search
    };
    if selected {
        // Brush.Opacity is not exposed by the projection, so build the
        // translucent selection brush from the active token colour in XAML.
        let brush: mailin_winui_sys::SolidColorBrush = ui::load(&format!(
            "<SolidColorBrush xmlns=\"http://schemas.microsoft.com/winfx/2006/xaml/presentation\" \
             Color=\"{}\" Opacity=\"0.16\" />",
            design_tokens::tokens().colors.accent
        ))?;
        let control: IControl = button.cast()?;
        control.SetBackground(&brush)?;
    }

    // Right-click context menu for folder operations
    let flyout = MenuFlyout::new()?;
    let folder_id = folder.id.0.to_string();

    // Every action row needs both a `MenuFlyoutItemBase` for `Items()` and the
    // concrete item to wire `Click`, so keep the pair around.
    let item_base = |item: MenuFlyoutItem| -> Result<mailin_winui_sys::MenuFlyoutItemBase> {
        item.cast().context("could not cast a menu item")
    };

    // New Folder
    let new_folder_item = MenuFlyoutItem::new()?;
    new_folder_item.SetText("New folder")?;
    let this_clone = this.clone();
    let new_folder_revoker = new_folder_item.Click(move |_, _| {
        this_clone.new_folder_action();
    })?;
    this.folder_events.keep(new_folder_revoker);
    flyout.Items()?.Append(&item_base(new_folder_item)?)?;

    // Rename/Delete only for user-created folders: system roles (Inbox,
    // Sent, Trash, …) and virtual rows (Unified Inbox, Outbox) are managed
    // by the server or the front-end, matching the GTK menu (M3a-4).
    if mailin_core::folder_is_user_managed(folder) {
        // Rename Folder
        let rename_item = MenuFlyoutItem::new()?;
        rename_item.SetText("Rename folder")?;
        let this_clone = this.clone();
        let folder_id_clone = folder_id.clone();
        let rename_revoker = rename_item.Click(move |_, _| {
            this_clone.rename_folder_action(&folder_id_clone);
        })?;
        this.folder_events.keep(rename_revoker);
        flyout.Items()?.Append(&item_base(rename_item)?)?;

        // Delete Folder
        let delete_item = MenuFlyoutItem::new()?;
        delete_item.SetText("Delete folder")?;
        let this_clone = this.clone();
        let folder_id_clone = folder_id.clone();
        let delete_revoker = delete_item.Click(move |_, _| {
            this_clone.delete_folder_action(&folder_id_clone);
        })?;
        this.folder_events.keep(delete_revoker);
        flyout.Items()?.Append(&item_base(delete_item)?)?;
    }

    // Empty Trash — only for the Trash folder.
    if folder.role == FolderRole::Trash {
        let empty_trash_item = MenuFlyoutItem::new()?;
        empty_trash_item.SetText("Empty Trash…")?;
        let this_clone = this.clone();
        let empty_trash_revoker = empty_trash_item.Click(move |_, _| {
            this_clone.empty_trash_action();
        })?;
        this.folder_events.keep(empty_trash_revoker);
        flyout.Items()?.Append(&item_base(empty_trash_item)?)?;
    }

    // Subscribe/Unsubscribe
    let sub_text = if folder.subscribed {
        "Unsubscribe"
    } else {
        "Subscribe"
    };
    let sub_item = MenuFlyoutItem::new()?;
    sub_item.SetText(sub_text)?;
    let this_clone = this.clone();
    let folder_id_clone = folder_id.clone();
    let sub_scribed = folder.subscribed;
    let sub_revoker = sub_item.Click(move |_, _| {
        this_clone.subscribe_folder_action(&folder_id_clone, !sub_scribed);
    })?;
    this.folder_events.keep(sub_revoker);
    flyout.Items()?.Append(&item_base(sub_item)?)?;

    // Properties
    let props_item = MenuFlyoutItem::new()?;
    props_item.SetText("Properties")?;
    let this_clone = this.clone();
    let folder_id_clone = folder_id.clone();
    let props_revoker = props_item.Click(move |_, _| {
        this_clone.folder_properties_action(&folder_id_clone);
    })?;
    this.folder_events.keep(props_revoker);
    flyout.Items()?.Append(&item_base(props_item)?)?;

    // ContextFlyout gives pointer right-click and Shift+F10/Menu key for free.
    let button_element: mailin_winui_sys::UIElement = button.cast()?;
    let flyout_base: mailin_winui_sys::FlyoutBase = flyout.cast()?;
    let _ = button_element.SetContextFlyout(&flyout_base);

    Ok(button)
}

/// The parts of a rendered message row: the row grid, the content button,
/// the selection checkbox, the quick-action bar and the thread toggle.
type MessageRowParts = (
    Grid,
    Button,
    CheckBox,
    Option<StackPanel>,
    Option<ToggleButton>,
);

/// Build one message row: a selection checkbox beside the content button.
///
/// Returns the row grid, the content button (single click opens the message)
/// and the checkbox, so the caller can wire the selection handlers.
pub(super) fn message_row(
    message: &MessageHeader,
    now: i64,
    density: MessageListDensity,
    selected: bool,
    thread_expanded: bool,
    selection_mode: bool,
) -> Result<MessageRowParts> {
    use MessageListDensity::{Compact, Cozy};
    let seen = message.is_seen();
    let is_thread_root = message.thread_reply_count > 0
        || (message
            .thread_root_key
            .as_ref()
            .is_some_and(|k| k == message.message_id.as_deref().unwrap_or("")));
    let depth = message.thread_depth;

    let (vertical_padding, horizontal_padding, spacing, show_snippet) = match density {
        MessageListDensity::Comfortable => (8.0, 12.0, 3.0, true),
        Cozy => (5.0, 10.0, 2.0, true),
        Compact => (2.0, 8.0, 1.0, false),
    };

    let column = ui::stack(Orientation::Vertical, spacing)?;

    // Leading column: an unread dot and initials avatar, matching the GTK
    // row anatomy so both clients read the same way at a glance.
    let content = ui::stack_sm(Orientation::Horizontal)?;
    let leading = ui::stack_xs(Orientation::Horizontal)?;
    ui::vertical_alignment_center(&leading)?;
    let dot = ui::text("●")?;
    ui::set_visible(&dot, !seen)?;
    if let Ok(brush) = design_tokens::tokens().accent_brush() {
        let _ = ui::set_foreground(&dot, &brush);
    }
    ui::append(&leading, &dot)?;
    if density != MessageListDensity::Compact {
        let raw = message
            .from_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .or(message.from_addr.as_deref())
            .unwrap_or("?");
        let initials: String = raw
            .split_whitespace()
            .take(2)
            .filter_map(|part| part.chars().next())
            .collect();
        let avatar = ui::text(if initials.is_empty() { "?" } else { &initials })?;
        avatar.SetFontWeight(design_tokens::tokens().semibold_weight())?;
        ui::horizontal_alignment_center(&avatar)?;
        let avatar_element: mailin_winui_sys::FrameworkElement = avatar.cast()?;
        avatar_element.SetWidth(28.0)?;
        if let Ok(brush) = design_tokens::tokens().accent_brush() {
            let _ = ui::set_foreground(&avatar, &brush);
        }
        ui::append(&leading, &avatar)?;
    }
    ui::append(&content, &leading)?;

    // Indent by depth for threaded view. `content` is a StackPanel, so it
    // has no Padding property — set its Margin instead. Thickness is
    // (left, top, right, bottom): horizontal padding (plus the thread indent)
    // belongs on the sides, vertical padding above and below.
    let indent = (depth as f64) * 20.0;
    ui::margin(
        &content,
        horizontal_padding + indent,
        vertical_padding,
        horizontal_padding,
        vertical_padding,
    )?;

    // Auto / star / auto ... columns: the sender consumes the spare width so
    // the timestamp stays at the right edge, while optional badges occupy
    // zero-width auto columns when absent.
    let line = ui::grid_row(&[
        (GridUnitType::Auto, 0.0),
        (GridUnitType::Star, 1.0),
        (GridUnitType::Auto, 0.0),
        (GridUnitType::Auto, 0.0),
        (GridUnitType::Auto, 0.0),
        (GridUnitType::Auto, 0.0),
    ])?;

    // Thread expand/collapse control for thread roots. It is a real toggle
    // (not a decorative glyph), so assistive technology reports its state.
    let mut chevron_toggle: Option<ToggleButton> = None;
    if is_thread_root {
        let chevron = ToggleButton::new().context("could not create the thread toggle")?;
        let content: windows_core::IInspectable =
            ui::icon(design_tokens::glyph::CHEVRON_DOWN)?.cast()?;
        chevron
            .cast::<mailin_winui_sys::IContentControl>()
            .context("could not cast the thread toggle")?
            .SetContent(&content)?;
        let toggle: IToggleButton = chevron.cast()?;
        toggle.SetIsChecked(Some(thread_expanded))?;
        AutomationProperties::SetName(
            &chevron,
            if thread_expanded {
                "Collapse thread"
            } else {
                "Expand thread"
            },
        )?;
        ui::append(&line, &chevron)?; // column 0
        chevron_toggle = Some(chevron);
    } else {
        // Placeholder keeps the sender aligned with thread roots.
        let spacer = ui::text("  ")?;
        ui::append(&line, &spacer)?;
    }

    let sender = ui::text(&format::sender_label(message))?;
    if !seen {
        sender.SetFontWeight(mailin_winui_sys::FontWeight { weight: 600 })?;
    }
    ui::set_column(&sender, 1)?;
    ui::append(&line, &sender)?;

    // Reply count badge for thread roots
    if is_thread_root && message.thread_reply_count > 0 {
        let badge = ui::text(&format!(" ({})", message.thread_reply_count))?;
        // The badge is a number in brackets; name it so it is announced as
        // the reply count instead of a stray "(3)".
        AutomationProperties::SetName(&badge, &format!("{} replies", message.thread_reply_count))?;
        ui::set_column(&badge, 2)?;
        ui::append(&line, &badge)?;
    }

    if message.is_flagged() {
        // A star glyph is read aloud as "black star"; name it instead.
        let star = ui::icon(design_tokens::glyph::STAR)?;
        AutomationProperties::SetName(&star, "Starred")?;
        ui::set_column(&star, 3)?;
        ui::append(&line, &star)?;
    }
    if message.has_attachments {
        let clip = ui::icon(design_tokens::glyph::ATTACH)?;
        AutomationProperties::SetName(&clip, "Has attachments")?;
        ui::set_column(&clip, 4)?;
        ui::append(&line, &clip)?;
    }
    let timestamp = message.sent_at.unwrap_or(message.received_at);
    let time = ui::text(&format::list_time(now, timestamp))?;
    ui::set_column(&time, 5)?;
    ui::append(&line, &time)?;
    ui::append(&column, &line)?;

    let subject = ui::text(&format::subject_label(message))?;
    if !seen {
        subject.SetFontWeight(mailin_winui_sys::FontWeight { weight: 600 })?;
    }
    ui::append(&column, &subject)?;

    if show_snippet && let Some(snippet) = message.snippet.as_deref() {
        let text = format::one_line(snippet, 140);
        if !text.is_empty() {
            ui::append(&column, &ui::text(&text)?)?;
        }
    }

    ui::append(&content, &column)?;
    let button = ui::content_button(
        &content,
        Some(&format!(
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
        )),
        None,
    )?;
    ui::padding(&button, 0.0, 0.0, 0.0, 0.0)?;

    // The checkbox is a sibling of the content button rather than its child:
    // ticking a box must not also open the message.
    let checkbox = CheckBox::new().context("could not create a selection checkbox")?;
    let toggle: IToggleButton = checkbox.cast()?;
    toggle.SetIsChecked(Some(selected))?;
    // The box only exists in the tab order while multi-select is active.
    ui::set_visible(&checkbox, selection_mode)?;
    let checkbox_element_for_tab: IUIElement = checkbox.cast()?;
    checkbox_element_for_tab.SetIsTabStop(selection_mode)?;
    // Accessible name for the checkbox (multi-select toggle)
    AutomationProperties::SetName(&checkbox, "Select message")?;
    let checkbox_element: FrameworkElement = checkbox.cast()?;
    checkbox_element.SetVerticalAlignment(VerticalAlignment::Center)?;

    // Quick-actions bar: hidden by default, revealed on hover.
    let actions_bar = ui::stack(Orientation::Horizontal, 4.0)?;
    ui::margin_all(&actions_bar, 4.0)?;
    ui::set_visible(&actions_bar, false)?;

    let row = Grid::new().context("could not create a message row")?;
    ui::add_column(&row, GridUnitType::Auto, 0.0)?;
    let _ = ui::star_column(&row)?;
    ui::add_column(&row, GridUnitType::Auto, 0.0)?;
    ui::set_column(&checkbox, 0)?;
    ui::append(&row, &checkbox)?;
    ui::set_column(&button, 1)?;
    ui::append(&row, &button)?;
    ui::set_column(&actions_bar, 2)?;
    ui::append(&row, &actions_bar)?;
    Ok((row, button, checkbox, Some(actions_bar), chevron_toggle))
}

pub(super) fn outbox_entry_row(entry: &OutboxEntry, _now: i64) -> Result<Button> {
    let column = ui::stack(Orientation::Vertical, 2.0)?;
    ui::margin_all(&column, 6.0)?;

    let line = ui::grid_row(&[(GridUnitType::Auto, 0.0), (GridUnitType::Star, 1.0)])?;

    let state_text = entry.state.label();
    let state_label = ui::text(state_text)?;
    // Use the active palette: the hardcoded light colors were unreadable
    // in the dark theme.
    let colors = design_tokens::tokens().colors;
    // Add color based on state
    match entry.state {
        OutboxState::Queued => state_label.SetForeground(&ui::solid_brush(colors.info)?)?,
        OutboxState::Sending => state_label.SetForeground(&ui::solid_brush(colors.warning)?)?,
        OutboxState::Failed => state_label.SetForeground(&ui::solid_brush(colors.error)?)?,
        OutboxState::Sent => state_label.SetForeground(&ui::solid_brush(colors.success)?)?,
    }
    ui::append(&line, &state_label)?;

    if let Some(error) = &entry.last_error {
        let error_label = ui::text(&format!("— {}", error))?;
        ui::set_column(&error_label, 1)?;
        ui::append(&line, &error_label)?;
    } else {
        let attempts_label = ui::text(&format!("attempt {}/5", entry.attempts.saturating_add(1)))?;
        ui::set_column(&attempts_label, 1)?;
        ui::append(&line, &attempts_label)?;
    }
    ui::append(&column, &line)?;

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
    let subject_label = ui::text(&subject)?;
    ui::append(&column, &subject_label)?;

    let button = ui::content_button(&column, Some(&format!("Outbox entry: {}", subject)), None)?;
    ui::padding(&button, 0.0, 0.0, 0.0, 0.0)?;
    Ok(button)
}

/// The recipient of a queued message, used in the discard confirmation so
/// the user can see which message is about to go.
pub(super) fn outbox_entry_recipient(entry: &OutboxEntry) -> String {
    let Ok(env) = serde_json::from_str::<OutgoingEnvelope>(&entry.envelope_json) else {
        return "an unknown recipient".to_owned();
    };
    let recipients = env
        .recipients()
        .into_iter()
        .filter(|address| !address.trim().is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    if recipients.is_empty() {
        "an unknown recipient".to_owned()
    } else {
        recipients
    }
}

/// Build the keyboard shortcuts help dialog using XAML (ContentDialog for proper modality).
/// One row of the keyboard-shortcuts help. The same table is the source of
/// truth for the help dialog, so a shortcut cannot be registered without
/// being documented (the GTK front-end uses the same pattern with
/// `SHORTCUT_ENTRIES`).
struct ShortcutHelpEntry {
    keys: &'static str,
    description: &'static str,
}

const SHORTCUT_HELP: &[ShortcutHelpEntry] = &[
    ShortcutHelpEntry {
        keys: "Ctrl+N",
        description: "New message",
    },
    ShortcutHelpEntry {
        keys: "Ctrl+R",
        description: "Reply to selected message",
    },
    ShortcutHelpEntry {
        keys: "Ctrl+Shift+R",
        description: "Reply all",
    },
    ShortcutHelpEntry {
        keys: "Ctrl+Shift+F",
        description: "Forward",
    },
    ShortcutHelpEntry {
        keys: "Ctrl+F",
        description: "Search mail",
    },
    ShortcutHelpEntry {
        keys: "F3",
        description: "Find in message",
    },
    ShortcutHelpEntry {
        keys: "Ctrl+Plus / Ctrl+Minus",
        description: "Zoom the message text in / out",
    },
    ShortcutHelpEntry {
        keys: "Ctrl+0",
        description: "Reset the message text zoom",
    },
    ShortcutHelpEntry {
        keys: "F5",
        description: "Synchronize",
    },
    ShortcutHelpEntry {
        keys: "Ctrl+Shift+A",
        description: "Add account",
    },
    ShortcutHelpEntry {
        keys: "Ctrl+Shift+N",
        description: "New folder",
    },
    ShortcutHelpEntry {
        keys: "Ctrl+, / Ctrl+Shift+P",
        description: "Preferences",
    },
    ShortcutHelpEntry {
        keys: "Delete",
        description: "Move the focused message to Trash",
    },
    ShortcutHelpEntry {
        keys: "Ctrl+Del",
        description: "Delete the focused message permanently",
    },
    ShortcutHelpEntry {
        keys: "Ctrl+Shift+E",
        description: "Archive the focused message",
    },
    ShortcutHelpEntry {
        keys: "Ctrl+Shift+J",
        description: "Mark the focused message as junk",
    },
    ShortcutHelpEntry {
        keys: "Ctrl+Shift+K",
        description: "Move the focused message out of Junk",
    },
    ShortcutHelpEntry {
        keys: "Ctrl+M",
        description: "Move the focused message to a folder",
    },
    ShortcutHelpEntry {
        keys: "Ctrl+Enter",
        description: "Send message (in composer)",
    },
    ShortcutHelpEntry {
        keys: "Ctrl+S",
        description: "Save draft (in composer)",
    },
    ShortcutHelpEntry {
        keys: "Shift+Enter",
        description: "Find previous match (in the find bar)",
    },
    ShortcutHelpEntry {
        keys: "↑ / ↓",
        description: "Navigate message list",
    },
    ShortcutHelpEntry {
        keys: "Home / End",
        description: "Jump to the first / last message",
    },
    ShortcutHelpEntry {
        keys: "PgUp / PgDn",
        description: "Move the cursor by a page",
    },
    ShortcutHelpEntry {
        keys: "Space",
        description: "Tick or untick the focused message",
    },
    ShortcutHelpEntry {
        keys: "Ctrl+A",
        description: "Select all messages",
    },
    ShortcutHelpEntry {
        keys: "Esc",
        description: "Clear the selection",
    },
    ShortcutHelpEntry {
        keys: "Enter",
        description: "Open selected message",
    },
    ShortcutHelpEntry {
        keys: "F1 / Ctrl+/",
        description: "Show this help",
    },
];

pub(super) fn build_shortcuts_window(xaml_root: &XamlRoot) -> Result<ContentDialog> {
    let dialog = ContentDialog::new().context("could not create shortcuts dialog")?;
    dialog.SetTitle(&ui::text("Keyboard shortcuts")?)?;
    dialog.SetPrimaryButtonText("Close")?;
    dialog.SetDefaultButton(ContentDialogButton::Primary)?;
    ui::set_xaml_root(&dialog, xaml_root)?;

    // Generate one row per table entry so the help cannot drift from the
    // registered accelerators.
    let mut rows = String::new();
    for entry in SHORTCUT_HELP {
        rows.push_str(&format!(
            r#"<Grid>
                <Grid.ColumnDefinitions>
                    <ColumnDefinition Width="Auto"/>
                    <ColumnDefinition Width="24"/>
                    <ColumnDefinition Width="*"/>
                </Grid.ColumnDefinitions>
                <TextBlock Grid.Column="0" Text="{keys}" FontFamily="Consolas,Monospace" FontWeight="SemiBold"/>
                <TextBlock Grid.Column="2" Text="{description}"/>
            </Grid>"#,
            keys = mailin_core::html::escape(entry.keys),
            description = mailin_core::html::escape(entry.description),
        ));
    }
    let content = ui::load::<StackPanel>(&format!(
        r#"<StackPanel xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
                    Orientation="Vertical" Spacing="8" Margin="24,16,24,24">
            <StackPanel Orientation="Vertical" Spacing="4">
                {rows}
            </StackPanel>
        </StackPanel>"#
    ))?;

    // Give the content a floor so the shortcut list does not collapse.
    ui::min_width(&content, 420.0)?;
    ui::min_height(&content, 320.0)?;
    ui::set_content(&dialog, &content)?;

    Ok(dialog)
}
