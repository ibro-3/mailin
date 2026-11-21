//! Small helpers for composing WinUI controls from Rust.
//!
//! There is no XAML compiler in a plain Cargo build, so the window is built from
//! constructor calls and a handful of declarative fragments parsed by
//! `XamlReader::Load`. Every helper returns `anyhow::Result` because WinRT
//! activation can fail (for example when the Windows App SDK runtime is
//! missing); callers can then decide whether to abort window creation.

// The helpers form a small design-system API: some of them are not used by
// every screen, but they belong together.
#![allow(dead_code)]

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use mailin_winui_sys::{
    AutomationProperties, Button, ColumnDefinition, ComboBox, ComboBoxItem, ContentDialog,
    FontWeight, FrameworkElement, Grid, GridLength, GridUnitType, HorizontalAlignment, IButtonBase,
    IContentControl, IControl, IItemsControl, IPanel, ISelector, ITextBox, IUIElement,
    KeyboardAccelerator, Orientation, RowDefinition, ScrollBarVisibility, ScrollViewer,
    SolidColorBrush, StackPanel, TextBlock, TextBox, TextWrapping, Thickness, VerticalAlignment,
    Visibility, Window, XamlReader, XamlRoot,
};
use windows_core::{EventRevoker, Interface};

use crate::design_tokens;

/// The default namespace used by every runtime XAML fragment.
const XMLNS: &str = "http://schemas.microsoft.com/winfx/2006/xaml/presentation";

/// XAML keeps event handlers and the window alive in a cycle. Keep an explicit
/// reference as well so a top-level window cannot be collected while the XAML
/// message loop is still running.
static WINDOWS: Mutex<Vec<(u64, Window)>> = Mutex::new(Vec::new());
static NEXT_WINDOW: AtomicU64 = AtomicU64::new(1);

/// Remember a top-level window while it is open. Returns a key for [`release`]
/// so dialog windows can be dropped once they close; the main window keeps its
/// key for the process lifetime.
pub fn keep_alive(window: &Window) -> u64 {
    let id = NEXT_WINDOW.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut windows) = WINDOWS.lock() {
        windows.push((id, window.clone()));
    }
    id
}

/// Drop the strong reference taken by [`keep_alive`].
pub fn release(id: u64) {
    if let Ok(mut windows) = WINDOWS.lock() {
        windows.retain(|(key, _)| *key != id);
    }
    design_tokens::untrack_theme_root(id);
    crate::platform::untrack_title_bar(id);
}

/// Keep a modal dialog and its event subscriptions alive until the host
/// window closes.
///
/// A `ContentDialog` shown with `ShowAsync` must outlive the call that shows
/// it, and its `EventRevoker`s must not be dropped while a handler runs. The
/// holder is released from the window's `Closed` handler — after every dialog
/// handler has returned — so nothing is freed underneath a running callback.
pub fn hold_dialog_until_closed(window: &Window, dialog: ContentDialog, revokers: Revokers) {
    let holder = RefCell::new(Some(Rc::new((dialog, revokers))));
    // Same self-owned subscription pattern as the top-level windows: the
    // Closed handler keeps its own revoker set alive while it runs.
    let closed_revokers = Revokers::default();
    let closed_keepalive = closed_revokers.clone();
    if let Ok(revoker) = window.Closed(move |_, _| {
        holder.borrow_mut().take();
        let _keepalive = &closed_keepalive;
    }) {
        closed_revokers.keep(revoker);
    }
}

/// Event subscriptions that live as long as their window.
///
/// `EventRevoker::drop` unsubscribes, so the tokens must be stored somewhere
/// owned by the same UI object. Lists that are rebuilt replace their
/// [`Revokers`] first; dialogs clear theirs from the `Closed` callback.
///
/// A subscription must never be released while its handler is running: the
/// WinRT delegate would be freed underneath the running callback. A rebuild
/// therefore *replaces* the subscriptions — the old ones are retired and
/// only dropped by a later replace, once their handlers have returned.
#[derive(Clone, Default)]
pub struct Revokers(Rc<RevokerSet>);

#[derive(Default)]
struct RevokerSet {
    /// The subscriptions that are in use.
    current: RefCell<Vec<EventRevoker>>,
    /// Subscriptions that a rebuild replaced. They are dropped by the next
    /// replace, by which time their handlers have returned.
    retired: RefCell<Vec<EventRevoker>>,
}

impl Revokers {
    pub fn keep(&self, revoker: EventRevoker) {
        self.0.current.borrow_mut().push(revoker);
    }

    /// Replace the subscriptions with a new set.
    ///
    /// The previous ones are retired instead of dropped: the caller may be a
    /// handler whose own subscription is about to be released.
    pub fn replace(&self) {
        let previous = std::mem::take(&mut *self.0.current.borrow_mut());
        // The subscriptions retired by the last replace are safe to drop
        // now: their handlers have returned by then.
        let older = std::mem::take(&mut *self.0.retired.borrow_mut());
        drop(older);
        *self.0.retired.borrow_mut() = previous;
    }

    /// Drop every subscription.
    pub fn clear(&self) {
        self.0.current.borrow_mut().clear();
        self.0.retired.borrow_mut().clear();
    }
}

/// Parse a small XAML fragment and cast it to the expected WinRT type.
pub fn load<T: Interface>(xaml: &str) -> Result<T> {
    let value = XamlReader::Load(xaml).context("could not parse an inline XAML fragment")?;
    value
        .cast()
        .context("the inline XAML fragment has an unexpected type")
}

/// A plain text block, wrapped by default so labels survive narrow panes.
pub fn text(value: &str) -> Result<TextBlock> {
    let block: TextBlock = load(&format!(
        "<TextBlock xmlns=\"{XMLNS}\" Text=\"\" TextWrapping=\"Wrap\" />"
    ))?;
    block.SetText(value)?;
    Ok(block)
}

/// A heading-sized text block. `weight` follows the OpenType scale (400, 600,
/// 700); `heading_level` sets the accessibility heading level (Level1-Level9).
pub fn heading(
    value: &str,
    size: Option<f64>,
    weight: Option<u16>,
    heading_level: Option<i32>,
) -> Result<TextBlock> {
    let block = text(value)?;
    if let Some(size) = size {
        block.SetFontSize(size)?;
    }
    if let Some(weight) = weight {
        block.SetFontWeight(FontWeight { weight })?;
    }
    if let Some(level) = heading_level {
        AutomationProperties::SetHeadingLevel(
            &block,
            mailin_winui_sys::AutomationHeadingLevel(level),
        )?;
    }
    Ok(block)
}

/// Heading 1 — page title (Title 24pt, semibold, Level1)
pub fn heading1(value: &str) -> Result<TextBlock> {
    let tokens = design_tokens::tokens();
    heading(
        value,
        Some(tokens.typography.h1_size),
        Some(tokens.typography.weight_semibold),
        Some(1),
    )
}

/// Heading 2 — page section (20pt, semibold, Level2)
pub fn heading2(value: &str) -> Result<TextBlock> {
    let tokens = design_tokens::tokens();
    heading(
        value,
        Some(tokens.typography.h2_size),
        Some(tokens.typography.weight_semibold),
        Some(2),
    )
}

/// Heading 3 — dialog section (BodyLarge 16pt, semibold, Level3)
pub fn heading3(value: &str) -> Result<TextBlock> {
    let tokens = design_tokens::tokens();
    heading(
        value,
        Some(tokens.typography.h3_size),
        Some(tokens.typography.weight_semibold),
        Some(3),
    )
}

/// Subheading — list section (16pt, semibold, Level4)
pub fn subheading(value: &str) -> Result<TextBlock> {
    let tokens = design_tokens::tokens();
    heading(
        value,
        Some(tokens.typography.subheading_size),
        Some(tokens.typography.weight_semibold),
        Some(4),
    )
}

/// Caption / small label (Caption 12pt, regular — Fluent captions are not bold)
pub fn caption(value: &str) -> Result<TextBlock> {
    let tokens = design_tokens::tokens();
    heading(value, Some(tokens.typography.caption_size), None, None)
}

/// Body text (14pt, normal)
pub fn body_text(value: &str) -> Result<TextBlock> {
    let tokens = design_tokens::tokens();
    heading(value, Some(tokens.typography.body_size), None, None)
}

/// A button whose content is a text block, so the label wraps and can be styled.
/// `accessible_name` sets the AutomationProperties.Name (for icon-only buttons).
/// `accessible_description` sets the AutomationProperties.HelpText.
pub fn button(
    label: &str,
    accessible_name: Option<&str>,
    accessible_description: Option<&str>,
) -> Result<Button> {
    let button = Button::new().context("could not create a button")?;
    let content = text(label)?;
    content.SetTextWrapping(TextWrapping::NoWrap)?;
    set_content(&button, &content)?;
    let control: IControl = button.cast()?;
    control.SetHorizontalContentAlignment(HorizontalAlignment::Left)?;
    control.SetVerticalContentAlignment(VerticalAlignment::Center)?;
    if let Some(name) = accessible_name {
        AutomationProperties::SetName(&button, name)?;
    }
    if let Some(desc) = accessible_description {
        AutomationProperties::SetHelpText(&button, desc)?;
    }
    Ok(button)
}

/// A Segoe Fluent Icons glyph. Icon-only controls must still pass an
/// `accessible_name`; the glyph itself is never used as the spoken label.
pub fn icon(glyph: &str) -> Result<TextBlock> {
    let block: TextBlock = load(&format!(
        "<TextBlock xmlns=\"{XMLNS}\" Text=\"\" FontFamily=\"{family}\" \
         FontSize=\"{size}\" TextAlignment=\"Center\" />",
        family = design_tokens::ICON_FONT,
        size = design_tokens::tokens().typography.icon_size,
    ))?;
    block.SetText(glyph)?;
    Ok(block)
}

/// A Segoe Fluent Icons FontIcon for menu items and command bars (the icon
/// slot takes an IconElement, not a TextBlock). Built from XAML because
/// FontFamily has no activation factory in the filtered projection.
pub fn font_icon(glyph: &str) -> Result<mailin_winui_sys::FontIcon> {
    let escaped = mailin_core::html::escape(glyph);
    load(&format!(
        "<FontIcon xmlns=\"{XMLNS}\" Glyph=\"{escaped}\" FontFamily=\"{family}\" />",
        family = design_tokens::ICON_FONT,
    ))
}

/// An AppBarButton for a CommandBar: a Fluent icon plus a label that shows in
/// the overflow menu. Returns it as a `Button` (AppBarButton derives from
/// Button) so the existing click/automation wiring applies unchanged; the
/// CommandBar hosts it via ICommandBarElement.
pub fn app_bar_button(
    glyph: &str,
    label: &str,
    help_text: &str,
) -> Result<mailin_winui_sys::Button> {
    let app_bar =
        mailin_winui_sys::AppBarButton::new().context("could not create an app bar button")?;
    app_bar.SetLabel(label)?;
    let icon: mailin_winui_sys::IconElement = font_icon(glyph)?.cast()?;
    app_bar.SetIcon(&icon)?;
    AutomationProperties::SetName(&app_bar, label)?;
    AutomationProperties::SetHelpText(&app_bar, help_text)?;
    set_tooltip(&app_bar, help_text)?;
    // AppBarButton's required interface hierarchy includes Button, so the QI
    // cast succeeds and the caller can wire it like any other button.
    app_bar
        .cast::<mailin_winui_sys::Button>()
        .context("app bar button is not a Button")
}

/// Update an app bar button's visible label (and accessible name). The button
/// is held as a `Button`; cast back to AppBarButton to set its Label property
/// (setting Content would replace the icon).
pub fn set_app_bar_label(button: &mailin_winui_sys::Button, label: &str) -> Result<()> {
    let app_bar: mailin_winui_sys::AppBarButton = button.cast()?;
    app_bar.SetLabel(label)?;
    AutomationProperties::SetName(button, label)?;
    Ok(())
}

/// A settings card: an Expander with a titled header wrapping a section's
/// controls (P2-4). This is the native WASDK approximation of the Windows 11
/// SettingsCard/SettingsExpander pattern (those are CommunityToolkit controls,
/// not in the App SDK). `expanded` sets the initial disclosure state.
pub fn settings_card(
    title: &str,
    content: &impl Interface,
    expanded: bool,
) -> Result<mailin_winui_sys::Expander> {
    let expander = mailin_winui_sys::Expander::new().context("could not create a settings card")?;
    let header: windows_core::IInspectable = heading3(title)?.cast()?;
    expander.SetHeader(&header)?;
    expander.SetIsExpanded(expanded)?;
    set_content(&expander, content)?;
    // Stretch so the card fills the dialog width like a SettingsCard.
    let element: mailin_winui_sys::FrameworkElement = expander.cast()?;
    element.SetHorizontalAlignment(HorizontalAlignment::Stretch)?;
    Ok(expander)
}

/// Mark an element as a UIA landmark so screen-reader users can jump between
/// the app's regions (12.1). `landmark` is an AutomationLandmarkType value.
pub fn set_landmark(
    element: &impl Interface,
    landmark: mailin_winui_sys::AutomationLandmarkType,
) -> Result<()> {
    let dependency: mailin_winui_sys::DependencyObject = element.cast()?;
    mailin_winui_sys::AutomationProperties::SetLandmarkType(&dependency, landmark)?;
    Ok(())
}

/// Announce an item's position within a set ("item X of Y") to screen readers
/// (12.2). `position` is 1-based; `size` is the total count.
pub fn set_position_in_set(element: &impl Interface, position: i32, size: i32) -> Result<()> {
    let dependency: mailin_winui_sys::DependencyObject = element.cast()?;
    mailin_winui_sys::AutomationProperties::SetPositionInSet(&dependency, position)?;
    mailin_winui_sys::AutomationProperties::SetSizeOfSet(&dependency, size)?;
    Ok(())
}

/// An icon button with a label beside it. Used for the toolbar, where text
/// keeps the action discoverable while the glyph speeds up recognition.
pub fn icon_button(
    glyph: &str,
    label: &str,
    accessible_name: &str,
    accessible_description: Option<&str>,
) -> Result<Button> {
    let row = stack_sm(Orientation::Horizontal)?;
    vertical_alignment_center(&row)?;
    append(&row, &icon(glyph)?)?;
    let text = text(label)?;
    text.SetTextWrapping(TextWrapping::NoWrap)?;
    margin_left(&text, design_tokens::tokens().spacing.xs)?;
    append(&row, &text)?;
    let button = content_button(&row, Some(accessible_name), accessible_description)?;
    horizontal_alignment_center(&button)?;
    Ok(button)
}

/// Tint a button with the semantic accent color. Used for the single primary
/// action in a toolbar so the eye has one obvious starting point.
pub fn accent_button(button: &Button) -> Result<()> {
    let control: IControl = button.cast()?;
    let background = design_tokens::tokens().accent_brush()?;
    control.SetBackground(&background)?;
    let on_accent = design_tokens::tokens().on_accent_brush()?;
    let content: IContentControl = button.cast()?;
    if let Ok(content) = content.Content() {
        tint_text(&content.cast()?, &on_accent);
    }
    Ok(())
}

fn tint_text(element: &windows_core::IInspectable, brush: &SolidColorBrush) {
    if let Ok(text) = element.cast::<TextBlock>() {
        let _ = set_foreground(&text, brush);
        return;
    }
    if let Ok(panel) = element.cast::<IPanel>()
        && let Ok(children) = panel.Children()
    {
        for index in 0..children.Size().unwrap_or(0) {
            if let Ok(child) = children.GetAt(index) {
                tint_text(&child.cast().unwrap_or(element.clone()), brush);
            }
        }
    }
}

/// An icon-only button for compact chrome. `accessible_name` is required and
/// doubles as the hover tooltip (icon-only buttons must be discoverable).
pub fn icon_only_button(glyph: &str, accessible_name: &str) -> Result<Button> {
    let button = content_button(&icon(glyph)?, Some(accessible_name), None)?;
    set_tooltip(&button, accessible_name)?;
    horizontal_alignment_center(&button)?;
    Ok(button)
}

/// A button whose content is an arbitrary element, used for rich list rows.
/// `accessible_name` sets the AutomationProperties.Name (required for icon-only buttons).
/// `accessible_description` sets the AutomationProperties.HelpText.
pub fn content_button(
    content: &impl Interface,
    accessible_name: Option<&str>,
    accessible_description: Option<&str>,
) -> Result<Button> {
    let button = Button::new().context("could not create a button")?;
    set_content(&button, content)?;
    let control: IControl = button.cast()?;
    control.SetHorizontalContentAlignment(HorizontalAlignment::Stretch)?;
    control.SetVerticalContentAlignment(VerticalAlignment::Center)?;
    if let Some(name) = accessible_name {
        AutomationProperties::SetName(&button, name)?;
    }
    if let Some(desc) = accessible_description {
        AutomationProperties::SetHelpText(&button, desc)?;
        // HelpText is not a tooltip: mouse users need a real ToolTip to
        // discover the action and its shortcut (4.2).
        set_tooltip(&button, desc)?;
    }
    Ok(button)
}

/// Attach a hover tooltip to an element. WinUI renders the content in the
/// themed tooltip popup; a TextBlock keeps it simple and theme-aware.
pub fn set_tooltip(element: &impl Interface, tooltip_text: &str) -> Result<()> {
    let element: mailin_winui_sys::DependencyObject = element.cast()?;
    let tooltip = mailin_winui_sys::ToolTip::new().context("could not create a tooltip")?;
    let content: windows_core::IInspectable = text(tooltip_text)?.cast()?;
    tooltip
        .cast::<mailin_winui_sys::IContentControl>()?
        .SetContent(&content)?;
    let value: windows_core::IInspectable = tooltip.cast()?;
    mailin_winui_sys::ToolTipService::SetToolTip(&element, &value)?;
    Ok(())
}

/// Set both the screen-reader help text and the mouse tooltip to `text`.
/// Icon-only buttons need both: HelpText for assistive tech, ToolTip for
/// pointer discovery of the action and its shortcut.
pub fn set_help_and_tooltip(element: &impl Interface, text: &str) -> Result<()> {
    let dependency: mailin_winui_sys::DependencyObject = element.cast()?;
    AutomationProperties::SetHelpText(&dependency, text)?;
    set_tooltip(element, text)?;
    Ok(())
}

/// Open or close an InfoBar. InfoBars use `IsOpen` rather than `Visibility`.
pub fn set_info_bar_open(bar: &mailin_winui_sys::InfoBar, open: bool) -> Result<()> {
    Ok(bar.SetIsOpen(open)?)
}

/// Replace a text button's label, keeping its wrapping text block.
pub fn set_button_label(button: &Button, label: &str) -> Result<()> {
    let content = text(label)?;
    content.SetTextWrapping(TextWrapping::NoWrap)?;
    set_content(button, &content)
}

/// Update an icon-only button's glyph, accessible name and help text together.
///
/// State-toggling actions (read/unread, star/unstar) must keep their icon —
/// replacing the content with a text label both overflows compact chrome and
/// leaves the automation name announcing the opposite action.
pub fn set_icon_button(
    button: &Button,
    glyph: &str,
    accessible_name: &str,
    help_text: &str,
) -> Result<()> {
    set_content(button, &icon(glyph)?)?;
    AutomationProperties::SetName(button, accessible_name)?;
    AutomationProperties::SetHelpText(button, help_text)?;
    set_tooltip(button, help_text)?;
    Ok(())
}

/// A text button tinted with the platform destructive colour, used for
/// actions like removing an account.
/// `accessible_name` sets the AutomationProperties.Name.
/// `accessible_description` sets the AutomationProperties.HelpText.
pub fn destructive_button(
    label: &str,
    accessible_name: Option<&str>,
    accessible_description: Option<&str>,
) -> Result<Button> {
    let button = button(label, accessible_name, accessible_description)?;
    let content: IContentControl = button.cast()?;
    let content: TextBlock = content.Content()?.cast()?;
    let brush = design_tokens::tokens().destructive_brush()?;
    set_foreground(&content, &brush)?;
    Ok(button)
}

/// Attach a click handler. The closure runs on the UI thread; the button's
/// lifetime keeps it alive for as long as the control exists.
pub fn on_click(button: &Button, handler: impl Fn() + 'static) -> Result<EventRevoker> {
    let base: IButtonBase = button.cast()?;
    Ok(base.Click(move |_, _| handler())?)
}

/// Attach a `TextChanged` handler to a text box.
pub fn on_text_changed(textbox: &TextBox, handler: impl Fn() + 'static) -> Result<EventRevoker> {
    let textbox: ITextBox = textbox.cast()?;
    Ok(textbox.TextChanged(move |_, _| handler())?)
}

/// Validate a recipient field's addresses and highlight it when invalid (5.5).
/// An empty field is valid (no recipients required yet). Returns whether the
/// current text parses; the field gets an error border + tooltip when not.
pub fn validate_recipient_field(textbox: &TextBox) -> bool {
    let text = text_value(textbox);
    if text.trim().is_empty() {
        let _ = clear_recipient_error(textbox);
        return true;
    }
    match mailin_core::compose::recipient_addresses(&text) {
        Ok(_) => {
            let _ = clear_recipient_error(textbox);
            true
        }
        Err(error) => {
            if let Ok(control) = textbox.cast::<IControl>() {
                if let Ok(brush) = solid_brush(design_tokens::tokens().colors.error) {
                    let _ = control.SetBorderBrush(&brush);
                    let _ = control.SetBorderThickness(Thickness {
                        left: 1.0,
                        top: 1.0,
                        right: 1.0,
                        bottom: 1.0,
                    });
                }
            }
            let _ = set_tooltip(textbox, &error.to_string());
            false
        }
    }
}

/// Remove the error highlight from a recipient field.
fn clear_recipient_error(textbox: &TextBox) -> Result<()> {
    let control: IControl = textbox.cast()?;
    control.SetBorderThickness(Thickness {
        left: 0.0,
        top: 0.0,
        right: 0.0,
        bottom: 0.0,
    })?;
    // Restore the default tooltip (the field's accessible description).
    let name = AutomationProperties::GetName(textbox).unwrap_or_default();
    if !name.is_empty() {
        let _ = set_tooltip(textbox, &name);
    }
    Ok(())
}

/// Attach a `SelectionChanged` handler to a selector (for example a combo box).
pub fn on_selection_changed(
    selector: &impl Interface,
    handler: impl Fn() + 'static,
) -> Result<EventRevoker> {
    let selector: ISelector = selector.cast()?;
    Ok(selector.SelectionChanged(move |_, _| handler())?)
}

/// Attach a `Toggled` handler to a ToggleSwitch.
pub fn on_toggle(
    toggle: &mailin_winui_sys::ToggleSwitch,
    handler: impl Fn(bool) + 'static,
) -> Result<EventRevoker> {
    let toggle: mailin_winui_sys::IToggleSwitch = toggle.cast()?;
    // The `Toggled` sender is a plain `IInspectable`; read the new state from
    // the switch itself instead.
    let switch = toggle.clone();
    Ok(toggle.Toggled(move |_, _| {
        handler(switch.IsOn().unwrap_or(false));
    })?)
}

/// Create a vertically or horizontally stacked panel with a uniform gap.
pub fn stack(orientation: Orientation, spacing: f64) -> Result<StackPanel> {
    let panel = StackPanel::new().context("could not create a stack panel")?;
    panel.SetOrientation(orientation)?;
    panel.SetSpacing(spacing)?;
    Ok(panel)
}

/// Create a vertical stack with default extra-small spacing (4).
pub fn stack_xs(orientation: Orientation) -> Result<StackPanel> {
    let tokens = design_tokens::tokens();
    stack(orientation, tokens.spacing.xs)
}

/// Create a vertical stack with default small spacing (8).
pub fn stack_sm(orientation: Orientation) -> Result<StackPanel> {
    let tokens = design_tokens::tokens();
    stack(orientation, tokens.spacing.sm)
}

/// Create a vertical stack with default medium spacing (12).
pub fn stack_md(orientation: Orientation) -> Result<StackPanel> {
    let tokens = design_tokens::tokens();
    stack(orientation, tokens.spacing.md)
}

/// Create a vertical stack with default large spacing (16).
pub fn stack_lg(orientation: Orientation) -> Result<StackPanel> {
    let tokens = design_tokens::tokens();
    stack(orientation, tokens.spacing.lg)
}

/// Create a vertical stack with default extra-large spacing (24).
pub fn stack_xl(orientation: Orientation) -> Result<StackPanel> {
    let tokens = design_tokens::tokens();
    stack(orientation, tokens.spacing.xl)
}

/// Append an element to a panel.
pub fn append(panel: &impl Interface, child: &impl Interface) -> Result<()> {
    let panel: IPanel = panel.cast()?;
    let child: mailin_winui_sys::UIElement = child.cast()?;
    panel
        .Children()
        .context("could not read a panel's children")?
        .Append(&child)?;
    Ok(())
}

/// Remove every child of a panel. Used to rebuild folder and message lists.
pub fn clear(panel: &impl Interface) -> Result<()> {
    let panel: IPanel = panel.cast()?;
    panel
        .Children()
        .context("could not read a panel's children")?
        .Clear()?;
    Ok(())
}

/// Remove every item from an items control such as a combo box.
pub fn clear_items(control: &impl Interface) -> Result<()> {
    let control: IItemsControl = control.cast()?;
    control
        .Items()
        .context("could not read an items control")?
        .Clear()?;
    Ok(())
}

/// Append a text item to a combo box.
pub fn add_combo_item(combo: &ComboBox, label: &str) -> Result<()> {
    let item = ComboBoxItem::new().context("could not create a combo box item")?;
    let content = text(label)?;
    set_content(&item, &content)?;
    let control: IItemsControl = combo.cast()?;
    control
        .Items()
        .context("could not read combo box items")?
        .Append(&item)?;
    Ok(())
}

/// Put an element inside a content control such as a button or scroll viewer.
pub fn set_content(control: &impl Interface, content: &impl Interface) -> Result<()> {
    let control: IContentControl = control.cast()?;
    let content: windows_core::IInspectable = content.cast()?;
    control.SetContent(&content)?;
    Ok(())
}

/// Wrap an element in a vertical scroll viewer.
pub fn scroll(content: &impl Interface) -> Result<ScrollViewer> {
    let viewer: ScrollViewer = load(&format!("<ScrollViewer xmlns=\"{XMLNS}\" />"))?;
    viewer.SetHorizontalScrollBarVisibility(ScrollBarVisibility::Disabled)?;
    viewer.SetVerticalScrollBarVisibility(ScrollBarVisibility::Auto)?;
    set_content(&viewer, content)?;
    Ok(viewer)
}

/// Create a combo box and fill it with text items.
/// `accessible_name` sets the AutomationProperties.Name.
pub fn combo(labels: &[&str], selected: usize, accessible_name: Option<&str>) -> Result<ComboBox> {
    let combo = ComboBox::new().context("could not create a combo box")?;
    let items: IItemsControl = combo.cast()?;
    let items = items.Items().context("could not read combo box items")?;
    for label in labels {
        let item = ComboBoxItem::new().context("could not create a combo box item")?;
        let content = text(label)?;
        set_content(&item, &content)?;
        items.Append(&item)?;
    }
    if !labels.is_empty() {
        let selector: ISelector = combo.cast()?;
        let index = selected.min(labels.len() - 1);
        selector.SetSelectedIndex(index as i32)?;
    }
    if let Some(name) = accessible_name {
        AutomationProperties::SetName(&combo, name)?;
    }
    Ok(combo)
}

/// Read the selected index of a selector.
/// The selected index of a selector, or **0 when nothing is selected**.
///
/// WinRT reports "no selection" as -1; this helper collapses it to 0 so
/// callers can treat it as "the first item". Callers that must distinguish
/// "no selection" from "first item" (action dispatchers, history pickers)
/// rely on index 0 being a placeholder/no-op row — keep that convention
/// when adding new selectors, or read `SelectedIndex()` directly.
pub fn selected_index(selector: &impl Interface) -> usize {
    selector
        .cast::<ISelector>()
        .and_then(|selector| selector.SelectedIndex())
        .map(|index| index.max(0) as usize)
        .unwrap_or_default()
}

/// Select an item by index, ignoring failures on a detached control.
pub fn select_index(selector: &impl Interface, index: usize) {
    if let Ok(selector) = selector.cast::<ISelector>() {
        let _ = selector.SetSelectedIndex(index as i32);
    }
}

/// Set a grid child's row.
pub fn set_row(element: &impl Interface, row: i32) -> Result<()> {
    let element: FrameworkElement = element.cast()?;
    Grid::SetRow(&element, row)?;
    Ok(())
}

/// Set a grid child's column.
pub fn set_column(element: &impl Interface, column: i32) -> Result<()> {
    let element: FrameworkElement = element.cast()?;
    Grid::SetColumn(&element, column)?;
    Ok(())
}

/// Append a row definition. `value` is ignored for auto rows.
pub fn add_row(grid: &Grid, unit: GridUnitType, value: f64) -> Result<()> {
    let row: RowDefinition = load(&format!("<RowDefinition xmlns=\"{XMLNS}\" />"))?;
    row.SetHeight(GridLength {
        value,
        grid_unit_type: unit,
    })?;
    grid.RowDefinitions()
        .context("could not read grid rows")?
        .Append(&row)?;
    Ok(())
}

/// Append a column definition. `value` is ignored for auto columns.
pub fn add_column(grid: &Grid, unit: GridUnitType, value: f64) -> Result<()> {
    let column: ColumnDefinition = load(&format!("<ColumnDefinition xmlns=\"{XMLNS}\" />"))?;
    column.SetWidth(GridLength {
        value,
        grid_unit_type: unit,
    })?;
    grid.ColumnDefinitions()
        .context("could not read grid columns")?
        .Append(&column)?;
    Ok(())
}

/// A single-row grid built from column definitions.
///
/// Horizontal `StackPanel`s measure their children at their desired width, so
/// `HorizontalAlignment::Stretch` has no effect along the stacking axis.
/// Rows that need one side to absorb the spare width use a Grid instead:
/// `[(Auto, 0.0), (Star, 1.0), (Auto, 0.0)]` keeps the outer controls at the
/// edges and lets the middle column grow.
pub fn grid_row(columns: &[(GridUnitType, f64)]) -> Result<Grid> {
    let grid = Grid::new().context("could not create a grid row")?;
    for (unit, value) in columns {
        add_column(&grid, *unit, *value)?;
    }
    Ok(grid)
}

/// Convenience wrappers for the three grid sizing modes.
pub fn auto_row(grid: &Grid) -> Result<()> {
    add_row(grid, GridUnitType::Auto, 0.0)
}

pub fn star_row(grid: &Grid) -> Result<()> {
    add_row(grid, GridUnitType::Star, 1.0)
}

pub fn star_column(grid: &Grid) -> Result<ColumnDefinition> {
    let column: ColumnDefinition = load(&format!("<ColumnDefinition xmlns=\"{XMLNS}\" />"))?;
    column.SetWidth(GridLength {
        value: 1.0,
        grid_unit_type: GridUnitType::Star,
    })?;
    grid.ColumnDefinitions()
        .context("could not read grid columns")?
        .Append(&column)?;
    Ok(column)
}

/// Pixel-sized column, used for the folder and message panes.
pub fn pixel_column(grid: &Grid, width: f64) -> Result<()> {
    add_column(grid, GridUnitType::Pixel, width)
}

/// Star-sized column with minimum width (responsive).
/// Uses GridUnitType::Star with a MinWidth constraint.
pub fn star_column_min(grid: &Grid, min_width: f64, max_width: f64) -> Result<ColumnDefinition> {
    let column: ColumnDefinition = load(&format!(
        "<ColumnDefinition xmlns=\"{XMLNS}\" MinWidth=\"{min_width}\" />"
    ))?;
    if max_width > 0.0 {
        column.SetMaxWidth(max_width)?;
    }
    column.SetWidth(GridLength {
        value: 1.0,
        grid_unit_type: GridUnitType::Star,
    })?;
    grid.ColumnDefinitions()
        .context("could not read grid columns")?
        .Append(&column)?;
    Ok(column)
}

/// Show or hide an element without removing it from its parent.
pub fn set_visible(element: &impl Interface, visible: bool) -> Result<()> {
    let element: IUIElement = element.cast()?;
    element.SetVisibility(if visible {
        Visibility::Visible
    } else {
        Visibility::Collapsed
    })?;
    Ok(())
}

/// Enable or disable an interactive control.
pub fn set_enabled(control: &impl Interface, enabled: bool) -> Result<()> {
    let control: IControl = control.cast()?;
    control.SetIsEnabled(enabled)?;
    Ok(())
}

/// Mark a text element as a polite live region so assistive technology
/// announces state changes (empty/error/sync) without interrupting the user.
pub fn set_live_region(element: &impl Interface) -> Result<()> {
    let element: mailin_winui_sys::DependencyObject = element.cast()?;
    Ok(AutomationProperties::SetLiveSetting(
        &element,
        mailin_winui_sys::AutomationLiveSetting::Polite,
    )?)
}

/// Apply a light/dark/system theme to a live element tree. Controls created
/// from system theme resources follow immediately; controls with an explicit
/// brush still need the token palette installed before creation.
pub fn set_requested_theme(
    element: &impl Interface,
    theme: mailin_winui_sys::ElementTheme,
) -> Result<()> {
    let element: FrameworkElement = element.cast()?;
    Ok(element.SetRequestedTheme(theme)?)
}

/// Set a uniform margin around a framework element.
pub fn margin(
    element: &impl Interface,
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
) -> Result<()> {
    let element: FrameworkElement = element.cast()?;
    element.SetMargin(Thickness {
        left,
        top,
        right,
        bottom,
    })?;
    Ok(())
}

/// Set only the left margin, preserving the other sides.
pub fn margin_left(element: &impl Interface, left: f64) -> Result<()> {
    let element: FrameworkElement = element.cast()?;
    let mut margin = element.Margin()?;
    margin.left = left;
    element.SetMargin(margin)?;
    Ok(())
}

/// Center an element vertically within its parent cell.
pub fn horizontal_alignment_center(element: &impl Interface) -> Result<()> {
    let element: FrameworkElement = element.cast()?;
    element.SetHorizontalAlignment(HorizontalAlignment::Center)?;
    Ok(())
}

pub fn vertical_alignment_center(element: &impl Interface) -> Result<()> {
    let element: FrameworkElement = element.cast()?;
    element.SetVerticalAlignment(VerticalAlignment::Center)?;
    Ok(())
}

/// Set margin using design token spacing (all sides same).
pub fn margin_all(element: &impl Interface, spacing: f64) -> Result<()> {
    margin(element, spacing, spacing, spacing, spacing)
}

/// Set margin using design token extra-small (4).
pub fn margin_xs(element: &impl Interface) -> Result<()> {
    let tokens = design_tokens::tokens();
    margin_all(element, tokens.spacing.xs)
}

/// Set margin using design token small (8).
pub fn margin_sm(element: &impl Interface) -> Result<()> {
    let tokens = design_tokens::tokens();
    margin_all(element, tokens.spacing.sm)
}

/// Set margin using design token medium (12).
pub fn margin_md(element: &impl Interface) -> Result<()> {
    let tokens = design_tokens::tokens();
    margin_all(element, tokens.spacing.md)
}

/// Set margin using design token large (16).
pub fn margin_lg(element: &impl Interface) -> Result<()> {
    let tokens = design_tokens::tokens();
    margin_all(element, tokens.spacing.lg)
}

/// Set margin using design token extra-large (24).
pub fn margin_xl(element: &impl Interface) -> Result<()> {
    let tokens = design_tokens::tokens();
    margin_all(element, tokens.spacing.xl)
}

/// Set horizontal margin (left/right) using design token.
pub fn margin_horizontal(element: &impl Interface, spacing: f64) -> Result<()> {
    margin(element, spacing, 0.0, spacing, 0.0)
}

/// Set vertical margin (top/bottom) using design token.
pub fn margin_vertical(element: &impl Interface, spacing: f64) -> Result<()> {
    margin(element, 0.0, spacing, 0.0, spacing)
}

/// Give a framework element a minimum width.
pub fn min_width(element: &impl Interface, width: f64) -> Result<()> {
    let element: FrameworkElement = element.cast()?;
    element.SetMinWidth(width)?;
    Ok(())
}

/// Give a framework element a minimum height.
pub fn min_height(element: &impl Interface, height: f64) -> Result<()> {
    let element: FrameworkElement = element.cast()?;
    element.SetMinHeight(height)?;
    Ok(())
}

/// Set an explicit height on a framework element.
pub fn height(element: &impl Interface, height: f64) -> Result<()> {
    let element: FrameworkElement = element.cast()?;
    element.SetHeight(height)?;
    Ok(())
}

/// Stretch a framework element horizontally in its parent.
///
/// This only helps in parents that allocate width to children (a Grid cell or
/// a vertical StackPanel). It has no effect along a horizontal StackPanel's
/// stacking axis — use a Grid with a star column for those rows.
pub fn stretch_horizontal(element: &impl Interface) -> Result<()> {
    let element: FrameworkElement = element.cast()?;
    element.SetHorizontalAlignment(HorizontalAlignment::Stretch)?;
    Ok(())
}

/// Attach an element to a XAML root so dialogs and popups can find it.
pub fn set_xaml_root(element: &impl Interface, root: &XamlRoot) -> Result<()> {
    let element: IUIElement = element.cast()?;
    element.SetXamlRoot(root)?;
    Ok(())
}

/// Padding for Control-derived elements (buttons, text boxes, etc.).
///
/// Panels do not implement `IControl` and have no Padding property; put the
/// spacing on the panel's `Margin` instead.
pub fn padding(
    element: &impl Interface,
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
) -> Result<()> {
    let control: IControl = element.cast()?;
    control.SetPadding(Thickness {
        left,
        top,
        right,
        bottom,
    })?;
    Ok(())
}

/// Set padding using design token spacing (all sides same).
pub fn padding_all(element: &impl Interface, spacing: f64) -> Result<()> {
    padding(element, spacing, spacing, spacing, spacing)
}

/// Set padding using design token extra-small (4).
pub fn padding_xs(element: &impl Interface) -> Result<()> {
    let tokens = design_tokens::tokens();
    padding_all(element, tokens.spacing.xs)
}

/// Set padding using design token small (8).
pub fn padding_sm(element: &impl Interface) -> Result<()> {
    let tokens = design_tokens::tokens();
    padding_all(element, tokens.spacing.sm)
}

/// Set padding using design token medium (12).
pub fn padding_md(element: &impl Interface) -> Result<()> {
    let tokens = design_tokens::tokens();
    padding_all(element, tokens.spacing.md)
}

/// Set padding using design token large (16).
pub fn padding_lg(element: &impl Interface) -> Result<()> {
    let tokens = design_tokens::tokens();
    padding_all(element, tokens.spacing.lg)
}

/// Set padding using design token extra-large (24).
pub fn padding_xl(element: &impl Interface) -> Result<()> {
    let tokens = design_tokens::tokens();
    padding_all(element, tokens.spacing.xl)
}

/// Create a text box with a placeholder. The caller decides whether it accepts
/// newlines with [`TextBox::SetAcceptsReturn`].
/// `accessible_name` sets the AutomationProperties.Name.
pub fn text_box(
    placeholder: &str,
    accessible_name: Option<&str>,
) -> Result<mailin_winui_sys::TextBox> {
    let textbox = mailin_winui_sys::TextBox::new().context("could not create a text box")?;
    textbox.SetPlaceholderText(placeholder)?;
    if let Some(name) = accessible_name {
        AutomationProperties::SetName(&textbox, name)?;
    }
    Ok(textbox)
}

/// Create a password box. The type has no activation factory in the filtered
/// projection, so it comes from XAML.
pub fn password_box(placeholder: &str) -> Result<mailin_winui_sys::PasswordBox> {
    let password: mailin_winui_sys::PasswordBox =
        load(&format!("<PasswordBox xmlns=\"{XMLNS}\" />"))?;
    password.SetPlaceholderText(placeholder)?;
    Ok(password)
}

/// Stack a small caption above a control, the form layout used by the account
/// wizard and the composer. Associates the caption with the control via
/// AutomationProperties.LabeledBy so screen readers announce the label.
pub fn field(label: &str, control: &impl Interface) -> Result<StackPanel> {
    let tokens = design_tokens::tokens();
    let row = stack(Orientation::Vertical, tokens.spacing.xs)?;
    let caption = caption(label)?;
    append(&row, &caption)?;
    append(&row, control)?;
    // Associate the caption (label) with the control for accessibility.
    // `SetLabeledBy` takes a `DependencyObject`/`UIElement`; QI-cast the two
    // elements to the concrete classes the projection accepts.
    let control_element: mailin_winui_sys::UIElement = control.cast()?;
    let caption_element: mailin_winui_sys::UIElement = caption.cast()?;
    AutomationProperties::SetLabeledBy(&control_element, &caption_element)?;
    Ok(row)
}

/// Read the current text of a text box.
/// Replace the contents of a text box.
pub fn set_text_value(textbox: &TextBox, value: &str) -> Result<()> {
    Ok(textbox.SetText(value)?)
}

/// A numeric entry with spin buttons and range validation (Fluent NumberBox).
/// Used for ports and intervals so the value is constrained and parseable
/// instead of free text (6.6).
pub fn number_box(
    value: f64,
    min: f64,
    max: f64,
    accessible_name: Option<&str>,
) -> Result<mailin_winui_sys::NumberBox> {
    let number = mailin_winui_sys::NumberBox::new().context("could not create a number box")?;
    number.SetMinimum(min)?;
    number.SetMaximum(max)?;
    number.SetValue(value)?;
    number.SetSmallChange(1.0)?;
    number
        .SetSpinButtonPlacementMode(mailin_winui_sys::NumberBoxSpinButtonPlacementMode::Compact)?;
    number.SetValidationMode(mailin_winui_sys::NumberBoxValidationMode::InvalidInputOverwritten)?;
    if let Some(name) = accessible_name {
        AutomationProperties::SetName(&number, name)?;
    }
    Ok(number)
}

/// Read a number box's value as an integer string for the draft parsers. An
/// unset/NaN value reads as empty so "use the default" stays expressible.
pub fn number_value(number: &mailin_winui_sys::NumberBox) -> String {
    match number.Value() {
        Ok(value) if value.is_finite() => format!("{}", value as i64),
        _ => String::new(),
    }
}

/// Set a number box's value from an integer (0 clears to the minimum).
pub fn set_number_value(number: &mailin_winui_sys::NumberBox, value: i64) -> Result<()> {
    Ok(number.SetValue(value as f64)?)
}

pub fn text_value(textbox: &impl Interface) -> String {
    textbox
        .cast::<ITextBox>()
        .and_then(|textbox| textbox.Text())
        .unwrap_or_default()
}

/// Read the current password of a password box.
pub fn password_value(password: &mailin_winui_sys::PasswordBox) -> String {
    password.Password().unwrap_or_default()
}

/// A labelled toggle row: title and subtitle on the left, the switch on the
/// right. Returns both the row (to append to a panel) and the switch (to read
/// the value back when saving).
/// `accessible_name` sets the AutomationProperties.Name on the toggle switch.
/// `accessible_on`/`accessible_off` set the On/Off labels for screen readers.
pub fn switch_row(
    title: &str,
    subtitle: &str,
    active: bool,
    accessible_name: Option<&str>,
    accessible_on: Option<&str>,
    accessible_off: Option<&str>,
) -> Result<(Grid, mailin_winui_sys::ToggleSwitch)> {
    let tokens = design_tokens::tokens();
    // A horizontal StackPanel would give the labels only their desired width,
    // leaving the switch next to the text instead of at the end of the row.
    // A star column absorbs the spare width at every pane size.
    let row = grid_row(&[(GridUnitType::Star, 1.0), (GridUnitType::Auto, 0.0)])?;
    let labels = stack(Orientation::Vertical, tokens.spacing.xs)?;
    let title_block = text(title)?;
    title_block.SetFontWeight(tokens.semibold_weight())?;
    let subtitle_block = text(subtitle)?;
    let subtitle_element: IUIElement = subtitle_block.cast()?;
    subtitle_element.SetOpacity(tokens.colors.subtitle_opacity)?;
    append(&labels, &title_block)?;
    append(&labels, &subtitle_block)?;
    append(&row, &labels)?;

    let toggle = mailin_winui_sys::ToggleSwitch::new().context("could not create a toggle")?;
    toggle.SetIsOn(active)?;
    // Set accessibility properties on the toggle switch
    if let Some(name) = accessible_name {
        AutomationProperties::SetName(&toggle, name)?;
    }
    if let Some(on_label) = accessible_on {
        toggle.SetOnContent(&text(on_label)?)?;
    }
    if let Some(off_label) = accessible_off {
        toggle.SetOffContent(&text(off_label)?)?;
    }
    let toggle_element: FrameworkElement = toggle.cast()?;
    toggle_element.SetVerticalAlignment(VerticalAlignment::Center)?;
    set_column(&toggle, 1)?;
    append(&row, &toggle)?;
    Ok((row, toggle))
}

/// A solid colour brush parsed from a `#RRGGBB` hex string, used for state
/// colours such as the outbox entry status.
pub fn solid_brush(hex: &str) -> Result<SolidColorBrush> {
    load(&format!(
        "<SolidColorBrush xmlns=\"{XMLNS}\" Color=\"{hex}\" />"
    ))
}

/// Colour a text block. Pair with [`solid_brush`].
pub fn set_foreground(block: &TextBlock, brush: &SolidColorBrush) -> Result<()> {
    block.SetForeground(brush)?;
    Ok(())
}

/// The XAML root of an open window. Dialogs (`ContentDialog`) need it before
/// they can be shown; it exists once the window's content is attached.
pub fn window_xaml_root(window: &Window) -> Result<XamlRoot> {
    // `XamlRoot` lives on `IUIElement`, which is what `Content()` returns
    // through the `UIElement` deref chain.
    let content: mailin_winui_sys::UIElement = window.Content()?;
    content
        .XamlRoot()
        .map_err(|error| anyhow::anyhow!("the window has no XAML root yet: {error}"))
}

/// Attach a keyboard accelerator to an element. Attach it to the window's
/// content root so the shortcut works wherever focus is inside the window.
pub fn add_keyboard_accelerator(
    element: &impl Interface,
    accelerator: &KeyboardAccelerator,
) -> Result<()> {
    let element: IUIElement = element.cast()?;
    element.KeyboardAccelerators()?.Append(accelerator)?;
    Ok(())
}
