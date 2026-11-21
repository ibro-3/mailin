//! Compose window: build a message, attach files and queue it in the outbox.
//!
//! The behaviour matches the GTK composer: new messages, reply, reply-all and
//! forward, files up to 50 MB, and queueing through `Engine::queue_and_send`.
//!
//! Rich text editing is provided by WebView2 hosting a `contenteditable` div
//! with a JS bridge for formatting, paste sanitization and inline images.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use base64::Engine as _;
use mailin_core::compose::{
    PgpOptions, new_draft_key, recipient_addresses, with_html_signature_prefix,
};
use mailin_core::html::sanitize_html;
use mailin_core::{Account, AccountId, ComposeAttachment, MessageHeader, OutgoingMessage};
use mailin_winui_sys::{
    AutomationLiveSetting, AutomationProperties, DispatcherQueue, Grid, IControl,
    IFrameworkElement, IPanel, IUIElement, Orientation, StackPanel, TextBlock, ToggleSwitch,
    WebView2, Window,
};
use windows_core::Interface;

use crate::app::AppState;
use crate::format;
use crate::platform;
use crate::ui;

/// Maximum size of a single attached file, shared with the GTK client.
const MAX_ATTACHMENT_BYTES: u64 = mailin_core::ui_constants::MAX_ATTACHMENT_BYTES;

/// The callback that receives the captured editor content: the HTML body
/// (when it was requested) and the plain-text body.
type CaptureDone = Box<dyn FnOnce(Option<String>, String)>;

/// Open the composer for `account_id`, prefilled with `draft`.
pub fn present(
    app: Arc<AppState>,
    account_id: AccountId,
    draft: OutgoingMessage,
    on_sent: impl Fn() + 'static,
) -> Result<Window> {
    let Some(account) = app.mailin.account(&account_id).ok().flatten() else {
        anyhow::bail!("the selected account no longer exists");
    };
    let mut draft = OutgoingMessage {
        from_name: account.display_name.clone(),
        from_addr: account.email.clone(),
        ..draft
    };
    // Accounts with a rich signature compose in HTML: prepend the sanitized
    // HTML signature once, converting a plain reply/forward body so nothing is
    // lost in the process. The plain-text mirror keeps working for clients that
    // only understand text/plain.
    if !account.signature_html.trim().is_empty() {
        let html = match draft.html_body.take() {
            Some(html) => with_html_signature_prefix(&account.signature_html, &html),
            None => {
                let plain_block = mailin_core::compose::signature_block(&account.signature);
                let mut text = draft.body.as_str();
                if !plain_block.is_empty() {
                    text = text.trim_start();
                    if let Some(rest) = text.strip_prefix(&plain_block) {
                        text = rest.trim_start_matches('\n');
                    }
                }
                let escaped = mailin_core::html::escape(text).replace('\n', "<br>");
                with_html_signature_prefix(&account.signature_html, &escaped)
            }
        };
        draft.html_body = Some(html);
    }

    // ---------------------------------------------------------------- shared state
    // Create shared state early so WebMessageReceived handler can use it
    let attachments: Arc<Mutex<Vec<ComposeAttachment>>> =
        Arc::new(Mutex::new(draft.attachments.clone()));
    let draft_key: Arc<Mutex<String>> = Arc::new(Mutex::new(
        draft
            .draft_key
            .clone()
            .unwrap_or_else(|| new_draft_key(&account.email)),
    ));
    let dirty = Arc::new(AtomicBool::new(false));
    let sent = Arc::new(AtomicBool::new(false));
    let is_html_mode = Arc::new(AtomicBool::new(draft.html_body.is_some()));

    // M4-E: the window title carries the dirty marker. The window is created
    // after the editor, so it is kept in a slot that the dirty helper can
    // reach once it exists.
    let window_slot: Rc<RefCell<Option<Window>>> = Rc::new(RefCell::new(None));
    // The base title names the action (reply/forward/new) — 5.9.
    let base_title: String = if draft.in_reply_to.is_some() || !draft.references.is_empty() {
        "Reply".to_owned()
    } else if !draft.subject.trim().is_empty() {
        "Forward".to_owned()
    } else {
        "New message".to_owned()
    };
    let update_title: Rc<dyn Fn(bool)> = {
        let window_slot = Rc::clone(&window_slot);
        let base_title = base_title.clone();
        Rc::new(move |is_dirty: bool| {
            let title = if is_dirty {
                format!("● {base_title}")
            } else {
                base_title.clone()
            };
            if let Some(window) = window_slot.borrow().as_ref() {
                let _ = window.SetTitle(&title);
            }
        })
    };
    // M4-E: every edit bumps the generation. A draft save only clears the
    // dirty marker when the generation still matches the one it captured, so
    // edits made while the save was in flight are not lost.
    let dirty_generation = Arc::new(AtomicU64::new(0));
    let mark_dirty: Rc<dyn Fn()> = {
        let dirty = Arc::clone(&dirty);
        let update_title = Rc::clone(&update_title);
        let generation = Arc::clone(&dirty_generation);
        Rc::new(move || {
            generation.fetch_add(1, Ordering::Relaxed);
            dirty.store(true, Ordering::Relaxed);
            update_title(true);
        })
    };
    // Mark the draft clean again (used after a successful save).
    let mark_clean: Rc<dyn Fn()> = {
        let dirty = Arc::clone(&dirty);
        let update_title = Rc::clone(&update_title);
        Rc::new(move || {
            dirty.store(false, Ordering::Relaxed);
            update_title(false);
        })
    };

    // Shared state for one in-flight content capture (send or draft save).
    #[derive(Default)]
    struct PendingCapture {
        request_id: u64,
        want_html: bool,
        html: Option<String>,
        text: Option<String>,
        on_done: Option<CaptureDone>,
    }

    // Closing a dirty composer asks the user instead of losing the last
    // edits: Save closes once the draft is stored, Discard throws the draft
    // away and closes right away, and Cancel keeps the window open. The
    // decision is shared between the closing confirmation and the save
    // completion.
    let confirming = Rc::new(std::cell::Cell::new(false));
    let allow_close = Rc::new(std::cell::Cell::new(false));
    let close_after_save = Rc::new(std::cell::Cell::new(false));

    let pending_capture = Rc::new(RefCell::new(PendingCapture::default()));

    let revokers = ui::Revokers::default();
    let attachment_events = ui::Revokers::default();

    // ---------------------------------------------------------------- editor
    // Create WebView2 for rich text editing
    let webview = WebView2::new().context("could not create the WebView2 control")?;
    // The editor is a WebView, so it needs an explicit accessible name (5.8).
    mailin_winui_sys::AutomationProperties::SetName(&webview, "Message body")?;

    // Set up the WebMessageReceived bridge for paste sanitization, image paste, and content capture
    // This MUST be done before loading HTML so handlers are ready when the page loads
    let webview_for_messages = webview.clone();
    let pending_capture_clone = pending_capture.clone();
    let attachments_for_paste = attachments.clone();
    let mark_dirty_for_paste = Rc::clone(&mark_dirty);
    // The watchdog is created with the capture machinery below; the bridge
    // disarms it through this slot once a capture answers.
    let capture_guard_slot: Rc<RefCell<Option<Rc<crate::webview::CaptureGuard>>>> =
        Rc::new(RefCell::new(None));
    let capture_guard_for_bridge = Rc::clone(&capture_guard_slot);

    let message_token = webview.WebMessageReceived(move |_sender, args| {
        // Try to get the message as string
        // The handler argument is an `InRef`, which only hands out a
        // reference: `as_ref()` turns it into an `Option` to test.
        if let Some(message) = args
            .as_ref()
            .and_then(|args| args.TryGetWebMessageAsString().ok())
            && let Ok(payload) = serde_json::from_str::<serde_json::Value>(&message)
            && let Some(msg_type) = payload.get("type").and_then(|v| v.as_str())
        {
            match msg_type {
                // M4-E: body edits mark the draft dirty.
                "input" => {
                    mark_dirty_for_paste();
                }
                "pasteHtml" => {
                    if let Some(html) = payload.get("html").and_then(|v| v.as_str()) {
                        let sanitized = sanitize_html(html);
                        let script = format!(
                            "__mailinInsert({});",
                            serde_json::to_string(&sanitized).unwrap_or_else(|_| "\"\"".to_owned())
                        );
                        let _ = webview_for_messages.ExecuteScriptAsync(&script);
                    }
                }
                "imagePaste" => {
                    // We need to rebuild attachments list, but we don't have access to
                    // attachment_list and attachment_events here. They'll be set up later.
                    // For now, just handle the image data and store it.
                    // The actual attachment list rebuild will happen when the UI is ready.
                    if let (Some(name), Some(mime), Some(data_url)) = (
                        payload.get("name").and_then(|v| v.as_str()),
                        payload.get("mime").and_then(|v| v.as_str()),
                        payload.get("data").and_then(|v| v.as_str()),
                    ) && let Some((_, encoded)) = data_url.split_once(',')
                        && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded)
                        && bytes.len() as u64 <= MAX_ATTACHMENT_BYTES
                    {
                        let attachment = ComposeAttachment::inline_image(name, mime, bytes);
                        if let Some(cid) = attachment.cid.clone() {
                            if let Ok(mut items) = attachments_for_paste.lock() {
                                items.push(attachment);
                            }
                            mark_dirty_for_paste();
                            // Note: attachment list rebuild will be triggered by UI setup
                            let script = format!(
                                "__mailinInsert({});",
                                serde_json::to_string(&format!(
                                    "<img src=\"cid:{cid}\" alt=\"pasted image\">"
                                ))
                                .unwrap_or_else(|_| "\"\"".to_owned())
                            );
                            let _ = webview_for_messages.ExecuteScriptAsync(&script);
                        }
                    }
                }
                "contentResponse" => {
                    if let (Some(request_id), Some(content)) = (
                        payload.get("requestId").and_then(|v| v.as_u64()),
                        payload.get("content").and_then(|v| v.as_str()),
                    ) {
                        let want_html = payload
                            .get("wantHtml")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let mut cap = pending_capture_clone.borrow_mut();
                        if request_id == cap.request_id && cap.on_done.is_some() {
                            if want_html {
                                cap.html = Some(content.to_owned());
                            } else {
                                cap.text = Some(content.to_owned());
                            }
                            if cap.text.is_some() && (!cap.want_html || cap.html.is_some()) {
                                let done = cap.on_done.take();
                                let html = cap.html.take();
                                let text = cap.text.take().unwrap_or_default();
                                drop(cap);
                                // The capture answered: stop the watchdog.
                                if let Some(guard) = capture_guard_for_bridge.borrow().as_ref() {
                                    guard.disarm();
                                }
                                if let Some(done) = done {
                                    done(html, text);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    })?;
    revokers.keep(message_token);

    // Initialize the contenteditable editor
    let initial_html = if draft.html_body.is_some() {
        draft.html_body.clone().unwrap_or_default()
    } else {
        // Convert plain text to simple HTML, escaping markup from the
        // original message (the editor WebView runs JavaScript, so raw
        // markup from a quoted body would execute).
        mailin_core::html::escape(&draft.body).replace('\n', "<br>")
    };

    let editor_html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="utf-8">
    <style>
        body {{
            font-family: system-ui, sans-serif;
            font-size: 14px;
            line-height: 1.5;
            padding: 12px;
            margin: 0;
            min-height: 200px;
        }}
        img {{ max-width: 100%; height: auto; }}
        blockquote {{ margin-left: 1em; padding-left: 1em; border-left: 3px solid #ccc; }}
        ul, ol {{ padding-left: 2em; }}
        pre {{ background: #f5f5f5; padding: 0.5em; overflow: auto; }}
    </style>
    <script>
        window.__mailinRange = null;
        function __mailinSaveRange() {{
            var selection = window.getSelection();
            window.__mailinRange = selection && selection.rangeCount
                ? selection.getRangeAt(0).cloneRange()
                : null;
        }}
        function __mailinInsert(html) {{
            var selection = window.getSelection();
            if (window.__mailinRange) {{
                selection.removeAllRanges();
                selection.addRange(window.__mailinRange);
            }}
            document.execCommand('insertHTML', false, html);
        }}
        function __mailinGetContent(requestId, wantHtml) {{
            var content = wantHtml ? document.body.innerHTML : document.body.innerText;
            window.chrome.webview.postMessage(JSON.stringify({{
                type: 'contentResponse',
                requestId: requestId,
                wantHtml: wantHtml,
                content: content
            }}));
        }}
        // M4-E: report body edits so the draft can be marked dirty.
        document.addEventListener('input', function() {{
            window.chrome.webview.postMessage(JSON.stringify({{ type: 'input' }}));
        }});
        document.addEventListener('paste', function(e) {{
            var data = e.clipboardData || window.clipboardData;
            if (!data) {{
                return;
            }}
            // Images copied from a screenshot tool or another app become
            // inline attachments with a Content-ID.
            var items = data.items;
            if (items) {{
                for (var i = 0; i < items.length; i++) {{
                    var item = items[i];
                    if (item.kind === 'file' && item.type.indexOf('image/') === 0) {{
                        e.preventDefault();
                        __mailinSaveRange();
                        var file = item.getAsFile();
                        var reader = new FileReader();
                        reader.onload = function(event) {{
                            window.chrome.webview.postMessage(JSON.stringify({{
                                type: 'imagePaste',
                                name: file && file.name ? file.name : 'pasted-image.png',
                                mime: file && file.type ? file.type : 'image/png',
                                data: event.target.result
                            }}));
                        }};
                        reader.readAsDataURL(file);
                        return;
                    }}
                }}
            }}
            e.preventDefault();
            var html = data.getData('text/html');
            var text = data.getData('text/plain');
            if (html) {{
                __mailinSaveRange();
                // Sanitization happens in Rust before re-insertion.
                window.chrome.webview.postMessage(JSON.stringify({{
                    type: 'pasteHtml',
                    html: html
                }}));
            }} else if (text) {{
                document.execCommand('insertText', false, text);
            }}
        }});
    </script>
</head>
<body contenteditable="true" spellcheck="true">{}</body>
</html>"#,
        initial_html
    );

    // The editor HTML is loaded by the WebView2 readiness gate below, after
    // the window is activated and the CoreWebView2 environment exists.
    // Navigating here (before activation) fails silently and leaves the
    // editor — and every later Send/Save capture — dead.

    // ---------------------------------------------------------------- layout
    let root = Grid::new().context("could not create the compose layout")?;
    // Row 0: title, row 1: status, row 2: action bar, row 3: recipient
    // fields, row 4: the editor (which takes the remaining space).
    ui::auto_row(&root)?;
    ui::auto_row(&root)?;
    ui::auto_row(&root)?;
    ui::auto_row(&root)?;
    ui::star_row(&root)?;
    // M4-E: keep the recipient fields usable, but do not force a width the
    // user cannot provide on a snapped or small display. The action bar wraps
    // into the available space instead.
    root.cast::<IFrameworkElement>()?.SetMinWidth(520.0)?;

    // M4-E: the title gets its own row so the action bar can stay compact.
    // The title names the action (reply/forward/new) and the account (5.9).
    let compose_kind = if draft.in_reply_to.is_some() || !draft.references.is_empty() {
        "Reply"
    } else if !draft.subject.trim().is_empty() {
        "Forward"
    } else {
        "New message"
    };
    let title = ui::heading2(&format!("{compose_kind} — {}", account.email))?;
    ui::stretch_horizontal(&title)?;
    ui::margin_horizontal(&title, 16.0)?;
    ui::margin_vertical(&title, 8.0)?;
    ui::set_row(&title, 0)?;
    ui::append(&root, &title)?;

    let header = ui::stack_sm(Orientation::Horizontal)?;
    ui::margin_horizontal(&header, 16.0)?;
    ui::margin_vertical(&header, 8.0)?;

    // Place WebView2 in the last (star) row.
    ui::set_row(&webview, 4)?;
    ui::append(&root, &webview)?;

    let error: TextBlock = ui::text("")?;
    ui::margin_horizontal(&error, 16.0)?;
    ui::margin_vertical(&error, 4.0)?;
    // Live region for draft save/error announcements
    AutomationProperties::SetLiveSetting(&error, AutomationLiveSetting::Polite)?;
    ui::set_visible(&error, false)?;
    ui::set_row(&error, 1)?;
    ui::append(&root, &error)?;

    // -------------------------------------------------------- format toolbar
    let attach = ui::button(
        "Attach files",
        Some("Attach files"),
        Some("Attach files to this message"),
    )?;
    let save = ui::button(
        "Save draft",
        Some("Save draft"),
        Some("Save draft (Ctrl+S, auto-saves every 30 seconds)"),
    )?;
    let send = ui::button("Send", Some("Send"), Some("Send message (Ctrl+Enter)"))?;
    // Send is the composer's single primary action: accent styling (5.1).
    ui::accent_button(&send)?;
    ui::append(&header, &attach)?;
    ui::append(&header, &save)?;
    ui::append(&header, &send)?;

    // Format menu button with formatting options
    let format_btn = ui::button(
        "Format",
        Some("Formatting options"),
        Some("Text formatting options"),
    )?;
    ui::append(&header, &format_btn)?;

    // Formatting lives in a real MenuFlyout: themed, light-dismissable and
    // keyboard-navigable. The old StackPanel "popover" hardcoded a white
    // background (unreadable in dark theme) and shared the action bar's grid
    // row, overlapping the header.
    let format_flyout =
        mailin_winui_sys::MenuFlyout::new().context("could not create the formatting flyout")?;
    format_flyout
        .cast::<mailin_winui_sys::IFlyoutBase>()?
        .SetPlacement(mailin_winui_sys::FlyoutPlacementMode::Bottom)?;
    let mut link_item: Option<mailin_winui_sys::MenuFlyoutItem> = None;

    let formatting_actions = [
        ("Bold", "bold"),
        ("Italic", "italic"),
        ("Underline", "underline"),
        ("Link…", "link"),
        ("Bulleted list", "insertUnorderedList"),
        ("Numbered list", "insertOrderedList"),
        ("Quote", "blockquote"),
        ("Heading", "h2"),
        ("Code", "pre"),
    ];

    for (label, cmd) in formatting_actions {
        let item = mailin_winui_sys::MenuFlyoutItem::new()
            .context("could not create a formatting menu item")?;
        item.SetText(label)?;
        let item_base: mailin_winui_sys::MenuFlyoutItemBase = item
            .cast()
            .context("could not cast the formatting menu item")?;
        if cmd == "link" {
            // Script dialogs are disabled in the hardened WebView, so the old
            // prompt() silently did nothing. The Link item is wired to a
            // ContentDialog once the compose window exists (below).
            link_item = Some(item);
        } else {
            let cmd_str = cmd.to_string();
            let webview_clone = webview.clone();
            revokers.keep(item.Click(move |_, _| {
                let script = if cmd_str == "blockquote" {
                    "document.execCommand('formatBlock', false, 'blockquote');"
                } else if cmd_str == "h2" {
                    "document.execCommand('formatBlock', false, 'h2');"
                } else if cmd_str == "pre" {
                    "document.execCommand('formatBlock', false, 'pre');"
                } else {
                    &format!("document.execCommand('{}', false);", cmd_str)
                };
                let _ = webview_clone.ExecuteScriptAsync(script);
            })?);
        }
        format_flyout.Items()?.Append(&item_base)?;
    }

    // Show the flyout below the Format button.
    let format_flyout_for_btn = format_flyout.clone();
    let format_btn_for_show = format_btn.clone();
    revokers.keep(ui::on_click(&format_btn, move || {
        let _ = format_flyout_for_btn.ShowAt(
            &format_btn_for_show,
            mailin_winui_sys::Point { x: 0.0, y: 0.0 },
        );
    })?);

    // HTML/Plain text toggle
    let html_toggle = ToggleSwitch::new().context("could not create HTML toggle")?;
    html_toggle.SetIsOn(draft.html_body.is_some())?;
    html_toggle.SetOnContent(&ui::text("HTML")?)?;
    html_toggle.SetOffContent(&ui::text("Plain text")?)?;
    ui::margin_left(&html_toggle, 8.0)?;
    ui::vertical_alignment_center(&html_toggle)?;
    ui::append(&header, &html_toggle)?;

    // HTML toggle handler
    let is_html_mode_clone = is_html_mode.clone();
    let html_toggle_clone = html_toggle.clone();
    revokers.keep(html_toggle.Toggled(move |_, _| {
        is_html_mode_clone.store(html_toggle_clone.IsOn().unwrap_or(false), Ordering::Relaxed);
    })?);

    // PGP options live in a collapsible "Security" expander below the action
    // bar, not crammed into the toolbar (5.7). The toggles keep their names so
    // the send action reads them unchanged.
    let (encrypt_row, encrypt_toggle) = ui::switch_row(
        "Encrypt",
        "Encrypt and sign the message for every recipient",
        false,
        Some("Encrypt message"),
        Some("On"),
        Some("Off"),
    )?;
    let (sign_row, sign_toggle) = ui::switch_row(
        "Sign",
        "Attach a detached OpenPGP signature",
        false,
        Some("Sign message"),
        Some("On"),
        Some("Off"),
    )?;
    let security_panel = ui::stack_sm(Orientation::Vertical)?;
    ui::append(&security_panel, &encrypt_row)?;
    ui::append(&security_panel, &sign_row)?;
    let security_expander = ui::settings_card("Security", &security_panel, false)?;

    ui::set_row(&header, 2)?;
    ui::append(&root, &header)?;

    let form = ui::stack_md(Orientation::Vertical)?;
    ui::margin_lg(&form)?;
    ui::margin_vertical(&form, 8.0)?;

    let to = ui::text_box("Recipients", Some("To"))?;
    let cc = ui::text_box("Cc", Some("Cc"))?;
    let bcc = ui::text_box("Bcc", Some("Bcc"))?;
    let subject = ui::text_box("Subject", Some("Subject"))?;
    to.SetText(&draft.to)?;
    cc.SetText(&draft.cc)?;
    bcc.SetText(&draft.bcc)?;
    subject.SetText(&draft.subject)?;

    // Suggestion panels for contact autocomplete (one per recipient field)
    let to_suggestions = ui::stack_xs(Orientation::Vertical)?;
    ui::set_visible(&to_suggestions, false)?;
    let cc_suggestions = ui::stack_xs(Orientation::Vertical)?;
    ui::set_visible(&cc_suggestions, false)?;
    let bcc_suggestions = ui::stack_xs(Orientation::Vertical)?;
    ui::set_visible(&bcc_suggestions, false)?;

    ui::append(&form, &ui::field("To", &to)?)?;
    ui::append(&form, &to_suggestions)?;
    ui::append(&form, &ui::field("Cc", &cc)?)?;
    ui::append(&form, &cc_suggestions)?;
    ui::append(&form, &ui::field("Bcc", &bcc)?)?;
    ui::append(&form, &bcc_suggestions)?;
    ui::append(&form, &ui::field("Subject", &subject)?)?;
    // Collapsible PGP options (5.7).
    ui::append(&form, &security_expander)?;

    // Setup contact autocomplete for recipient fields
    setup_contact_autocomplete(&to, &to_suggestions, &app, account_id, &revokers)?;
    setup_contact_autocomplete(&cc, &cc_suggestions, &app, account_id, &revokers)?;
    setup_contact_autocomplete(&bcc, &bcc_suggestions, &app, account_id, &revokers)?;

    // Inline recipient validation: highlight a field as soon as its addresses
    // stop parsing, mirroring the GTK composer (5.5).
    for field in [&to, &cc, &bcc] {
        let field_for_validate = field.clone();
        revokers.keep(ui::on_text_changed(field, move || {
            ui::validate_recipient_field(&field_for_validate);
        })?);
    }

    // Attachments
    let attachments_title = ui::subheading("Attachments")?;
    ui::set_visible(&attachments_title, false)?;
    ui::append(&form, &attachments_title)?;
    let attachment_list = ui::stack_xs(Orientation::Vertical)?;
    ui::append(&form, &attachment_list)?;

    // The recipient fields live in a scroll viewer above the editor.
    let scroller = ui::scroll(&form)?;
    ui::set_row(&scroller, 3)?;
    ui::append(&root, &scroller)?;

    let window = Window::new().context("could not create the compose window")?;
    window.SetTitle(&base_title)?;
    window.SetContent(&root)?;
    crate::platform::apply_window_icon(&window);
    // Publish the window so the dirty-title helper can reach it.
    *window_slot.borrow_mut() = Some(window.clone());
    update_title(dirty.load(Ordering::Relaxed));

    // Wire the Link item now that the window (and its XamlRoot) exists.
    if let Some(link_item) = link_item {
        let window_for_link = window.clone();
        let webview_for_link = webview.clone();
        revokers.keep(link_item.Click(move |_, _| {
            if let Err(failure) = link_dialog(&window_for_link, &webview_for_link) {
                tracing::error!(%failure, "could not open the link dialog");
            }
        })?);
    }

    // Rebuild attachments now that UI is ready
    rebuild_attachments(
        &attachment_list,
        &attachments_title,
        &attachments,
        &attachment_events,
        Some(Rc::clone(&mark_dirty)),
    );

    // The editor answers captures only once its document has loaded. Until
    // then Send/Save report "preparing" instead of starting a capture that
    // could never complete; a failed initialization disables them outright.
    let editor_ready = Rc::new(std::cell::Cell::new(false));
    let editor_failed = Rc::new(std::cell::Cell::new(false));

    // Watchdog: a capture whose answer never arrives is abandoned after a
    // timeout, so a lost script response cannot wedge Send/Save forever.
    let capture_guard = {
        let pending_capture = pending_capture.clone();
        let banner = error.clone();
        let send_for_timeout = send.clone();
        let save_for_timeout = save.clone();
        Rc::new(crate::webview::CaptureGuard::new(move |request_id| {
            let abandoned = {
                let mut cap = pending_capture.borrow_mut();
                if cap.on_done.is_some() && cap.request_id == request_id {
                    cap.on_done = None;
                    cap.html = None;
                    cap.text = None;
                    true
                } else {
                    false
                }
            };
            if abandoned {
                let _ = banner.SetText(
                    "The editor did not respond in time. Try again, or close and reopen the composer.",
                );
                let _ = ui::set_visible(&banner, true);
                let _ = ui::set_enabled(&send_for_timeout, true);
                let _ = ui::set_enabled(&save_for_timeout, true);
            }
        })?)
    };
    // Publish the guard so the bridge handler can disarm it on completion.
    *capture_guard_slot.borrow_mut() = Some(Rc::clone(&capture_guard));

    // Start an asynchronous content capture. The WebView answers every
    // `__mailinGetContent` request with a `contentResponse` message on this
    // (UI) thread, where the handler finalizes the outgoing message.
    // Returns false when a capture is already in flight or the editor is
    // not ready.
    let start_capture = {
        let webview = webview.clone();
        let pending_capture = pending_capture.clone();
        let editor_ready = Rc::clone(&editor_ready);
        let editor_failed = Rc::clone(&editor_failed);
        let capture_guard = Rc::clone(&capture_guard);
        let banner = error.clone();
        move |want_html: bool, on_done: CaptureDone| -> bool {
            if editor_failed.get() {
                let _ = banner
                    .SetText("The message editor failed to load. Close this window and try again.");
                let _ = ui::set_visible(&banner, true);
                return false;
            }
            if !editor_ready.get() {
                let _ = banner.SetText("The editor is still preparing — try again in a moment.");
                let _ = ui::set_visible(&banner, true);
                return false;
            }
            let request_id = {
                let mut cap = pending_capture.borrow_mut();
                if cap.on_done.is_some() {
                    return false;
                }
                cap.request_id += 1;
                cap.want_html = want_html;
                cap.html = None;
                cap.text = None;
                cap.on_done = Some(on_done);
                cap.request_id
            };
            capture_guard.arm(request_id);
            if let Err(script_error) =
                webview.ExecuteScriptAsync(&format!("__mailinGetContent({request_id}, false);"))
            {
                // The script never ran: abandon the capture immediately
                // instead of waiting for the watchdog.
                capture_guard.disarm();
                pending_capture.borrow_mut().on_done = None;
                let _ = banner.SetText(&format!("Could not read the editor: {script_error}"));
                let _ = ui::set_visible(&banner, true);
                return false;
            }
            if want_html
                && let Err(script_error) =
                    webview.ExecuteScriptAsync(&format!("__mailinGetContent({request_id}, true);"))
            {
                capture_guard.disarm();
                pending_capture.borrow_mut().on_done = None;
                let _ = banner.SetText(&format!("Could not read the editor: {script_error}"));
                let _ = ui::set_visible(&banner, true);
                return false;
            }
            true
        }
    };

    let save_draft: Arc<dyn Fn(bool)> = {
        let app = Arc::clone(&app);
        let dirty = Arc::clone(&dirty);
        let sent = Arc::clone(&sent);
        let mark_clean = Rc::clone(&mark_clean);
        let close_after_save = Rc::clone(&close_after_save);
        let allow_close = Rc::clone(&allow_close);
        let window_for_save = window.clone();
        let mark_dirty = Rc::clone(&mark_dirty);
        let banner = error.clone();
        let account_id = account.id;
        // The account is copied in: the closure owns it, but the send action
        // below still needs the original.
        let account = account.clone();
        let draft_key = Arc::clone(&draft_key);
        let attachments = Arc::clone(&attachments);
        let to = to.clone();
        let cc = cc.clone();
        let bcc = bcc.clone();
        let subject = subject.clone();
        let in_reply_to = draft.in_reply_to.clone();
        let references = draft.references.clone();
        let is_html_mode = is_html_mode.clone();
        let start_capture = start_capture.clone();
        let generation = Arc::clone(&dirty_generation);
        Arc::new(move |force: bool| {
            if sent.load(Ordering::Relaxed) {
                return;
            }
            if !force && !dirty.load(Ordering::Relaxed) {
                return;
            }
            // Remember which revision this save captures.
            let captured = generation.load(Ordering::Relaxed);

            let want_html = is_html_mode.load(Ordering::Relaxed);
            // Clone everything the continuation needs.
            let app = Arc::clone(&app);
            let banner = banner.clone();
            let dirty = Arc::clone(&dirty);
            let mark_clean = Rc::clone(&mark_clean);
            let mark_dirty = Rc::clone(&mark_dirty);
            let generation = Arc::clone(&generation);
            let to = to.clone();
            let cc = cc.clone();
            let bcc = bcc.clone();
            let subject = subject.clone();
            let draft_key = Arc::clone(&draft_key);
            let attachments = Arc::clone(&attachments);
            let in_reply_to = in_reply_to.clone();
            let references = references.clone();
            let from_name = account.display_name.clone();
            let from_addr = account.email.clone();
            // The completion callback owns its own copies: the caller still
            // needs the dirty marker when the capture could not start.
            let dirty_for_done = Arc::clone(&dirty);
            let mark_dirty_for_done = Rc::clone(&mark_dirty);
            let close_after_save_for_done = Rc::clone(&close_after_save);
            let allow_close_for_done = Rc::clone(&allow_close);
            let window_for_done = window_for_save.clone();
            let on_done: CaptureDone = Box::new(move |html_body, body_text: String| {
                let snapshot = attachments
                    .lock()
                    .map(|items| items.clone())
                    .unwrap_or_default();
                let outgoing = OutgoingMessage {
                    from_name,
                    from_addr,
                    to: ui::text_value(&to),
                    cc: ui::text_value(&cc),
                    bcc: ui::text_value(&bcc),
                    subject: ui::text_value(&subject),
                    body: body_text,
                    html_body: prune_unresolved_cid_images(html_body, &snapshot),
                    in_reply_to,
                    references,
                    draft_key: draft_key.lock().map(|key| key.clone()).ok(),
                    attachments: snapshot,
                };

                // Building the draft MIME-encodes the body and base64s every
                // attachment: run it on a worker (the GTK client does the
                // same). The engine's save_draft is only a channel send, so
                // it stays on the UI thread.
                let app_for_done = Arc::clone(&app);
                let banner_for_build = banner.clone();
                crate::background::spawn_result(
                    move || {
                        outgoing
                            .build_draft()
                            .map(|_| outgoing)
                            .map_err(|error| error.to_string())
                    },
                    move |result| match result {
                        Ok(Ok(outgoing)) => {
                            app_for_done.engine.save_draft(account_id, outgoing);
                            let _ = banner.SetText("Draft saved");
                            let _ = ui::set_visible(&banner, true);
                            // M4-E: the title drops the dirty marker once the
                            // draft is stored — but only when nothing changed
                            // meanwhile.
                            if generation.load(Ordering::Relaxed) == captured {
                                mark_clean();
                            }
                            // A save requested by the closing confirmation
                            // closes the window once the draft is stored.
                            if close_after_save_for_done.replace(false) {
                                allow_close_for_done.set(true);
                                if let Ok(queue) = DispatcherQueue::GetForCurrentThread() {
                                    let window = window_for_done.clone();
                                    let handler =
                                        mailin_winui_sys::DispatcherQueueHandler::new(move || {
                                            let _ = window.Close();
                                        });
                                    let _ = queue.TryEnqueue(handler.to_ref());
                                }
                            }
                        }
                        Ok(Err(failure)) => {
                            dirty_for_done.store(true, Ordering::Relaxed);
                            mark_dirty_for_done();
                            let _ = banner.SetText(&format!("Could not save the draft: {failure}"));
                            let _ = ui::set_visible(&banner, true);
                            // A failed save must not close the window: the
                            // message would be lost.
                            close_after_save_for_done.set(false);
                        }
                        Err(failed) => {
                            dirty_for_done.store(true, Ordering::Relaxed);
                            mark_dirty_for_done();
                            let _ = banner_for_build
                                .SetText(&format!("Could not save the draft: {}", failed.message));
                            let _ = ui::set_visible(&banner_for_build, true);
                            close_after_save_for_done.set(false);
                        }
                    },
                );
            });
            if !start_capture(want_html, on_done) {
                // A capture is already in flight; restore the dirty marker so
                // the next autosave or close retries this save.
                dirty.store(true, Ordering::Relaxed);
                mark_dirty();
            }
        })
    };

    for textbox in [&to, &cc, &bcc, &subject] {
        let mark_dirty = Rc::clone(&mark_dirty);
        revokers.keep(ui::on_text_changed(textbox, move || {
            mark_dirty();
        })?);
    }
    revokers.keep(ui::on_click(&save, {
        let save_draft = Arc::clone(&save_draft);
        move || save_draft(true)
    })?);

    revokers.keep(ui::on_click(&attach, {
        let list = attachment_list.clone();
        let title = attachments_title.clone();
        let attachments = Arc::clone(&attachments);
        let events = attachment_events.clone();
        let banner = error.clone();
        let mark_dirty = Rc::clone(&mark_dirty);
        move || {
            let paths = platform::pick_files("Attach files");
            let mut failed = None;
            for path in paths {
                match platform::load_attachment(&path) {
                    Ok(attachment) => {
                        if let Ok(mut items) = attachments.lock() {
                            items.push(attachment);
                        }
                        mark_dirty();
                    }
                    Err(message) => failed = Some(message),
                }
            }
            match failed {
                Some(message) => {
                    let _ = banner.SetText(&message);
                    let _ = ui::set_visible(&banner, true);
                }
                None => {
                    let _ = ui::set_visible(&banner, false);
                }
            }
            rebuild_attachments(
                &list,
                &title,
                &attachments,
                &events,
                Some(Rc::clone(&mark_dirty)),
            );
        }
    })?);

    // Drag-and-drop files onto the composer to attach them (5.6), mirroring
    // the GTK composer's DropTarget.
    {
        let list = attachment_list.clone();
        let title = attachments_title.clone();
        let attachments = Arc::clone(&attachments);
        let events = attachment_events.clone();
        let banner = error.clone();
        let mark_dirty = Rc::clone(&mark_dirty);
        let root_element: mailin_winui_sys::UIElement = root.cast()?;
        let drop_revoker = platform::enable_file_drop(&root_element, move |paths| {
            let mut failed = None;
            for path in paths {
                match platform::load_attachment(&path) {
                    Ok(attachment) => {
                        if let Ok(mut items) = attachments.lock() {
                            items.push(attachment);
                        }
                        mark_dirty();
                    }
                    Err(message) => failed = Some(message),
                }
            }
            match failed {
                Some(message) => {
                    let _ = banner.SetText(&message);
                    let _ = ui::set_visible(&banner, true);
                }
                None => {
                    let _ = ui::set_visible(&banner, false);
                }
            }
            rebuild_attachments(
                &list,
                &title,
                &attachments,
                &events,
                Some(Rc::clone(&mark_dirty)),
            );
        })?;
        revokers.keep(drop_revoker);
    }

    let on_sent: Arc<dyn Fn() + 'static> = Arc::new(on_sent);
    let send_encrypt = encrypt_toggle.clone();
    let send_sign = sign_toggle.clone();
    let is_html_mode_for_send = is_html_mode.clone();
    let start_capture_for_send = start_capture.clone();
    // The send action is shared between the Send button and the Ctrl+Enter
    // accelerator: `IButtonBase::Click` is the event subscription, not a way
    // to invoke the button.
    let send_action: Rc<dyn Fn() + 'static> = Rc::new({
        let send = send.clone();
        let window = window.clone();
        let app = Arc::clone(&app);
        let on_sent = Arc::clone(&on_sent);
        let account = account.clone();
        let draft_key = Arc::clone(&draft_key);
        let sent = Arc::clone(&sent);
        let banner = error.clone();
        let attachments = Arc::clone(&attachments);
        let to = to.clone();
        let cc = cc.clone();
        let bcc = bcc.clone();
        let subject = subject.clone();
        let in_reply_to = draft.in_reply_to.clone();
        let references = draft.references.clone();
        move || {
            let _ = ui::set_enabled(&send, false);
            let want_html = is_html_mode_for_send.load(Ordering::Relaxed);
            let to_value = ui::text_value(&to);
            let cc_value = ui::text_value(&cc);
            let bcc_value = ui::text_value(&bcc);
            let subject_value = ui::text_value(&subject);

            // Inline recipient validation before sending (5.5): highlight any
            // field whose addresses do not parse and keep the draft open.
            let mut recipients_ok = true;
            for field in [&to, &cc, &bcc] {
                recipients_ok &= ui::validate_recipient_field(field);
            }
            if !recipients_ok {
                let _ = banner.SetText("Check the recipient addresses — one or more are invalid.");
                let _ = ui::set_visible(&banner, true);
                let _ = ui::set_enabled(&send, true);
                return;
            }

            let pgp = PgpOptions {
                encrypt: send_encrypt.IsOn().unwrap_or(false),
                sign: send_sign.IsOn().unwrap_or(false),
            };
            if pgp.encrypt {
                let mut recipients = Vec::new();
                for field in [&to_value, &cc_value, &bcc_value] {
                    if let Ok(addresses) = recipient_addresses(field) {
                        recipients.extend(addresses);
                    }
                }
                let report = app.mailin.missing_pgp_keys(&account.id, &recipients);
                let failure = match report {
                    Ok(missing) if !missing.is_empty() => {
                        Some(format!("No public key for: {}", missing.join(", ")))
                    }
                    Err(failure) => Some(format!("Could not check PGP keys: {failure}")),
                    _ => None,
                };
                if let Some(message) = failure {
                    let _ = banner.SetText(&message);
                    let _ = ui::set_visible(&banner, true);
                    let _ = ui::set_enabled(&send, true);
                    return;
                }
            }
            if pgp.sign && !app.mailin.has_signing_key(&account.id) {
                let _ = banner
                    .SetText("No secret key available. Add one in Account Settings → Encryption.");
                let _ = ui::set_visible(&banner, true);
                let _ = ui::set_enabled(&send, true);
                return;
            }
            let account_id = account.id;
            let from_name = account.display_name.clone();
            let from_addr = account.email.clone();
            let app = Arc::clone(&app);
            let on_sent = Arc::clone(&on_sent);
            let window = window.clone();
            let send_for_done = send.clone();
            let banner = banner.clone();
            // The completion callback owns its own copy of the banner: the
            // caller still needs it when the capture could not start.
            let banner_for_done = banner.clone();
            let draft_key = Arc::clone(&draft_key);
            let attachments = Arc::clone(&attachments);
            let sent = Arc::clone(&sent);
            let in_reply_to = in_reply_to.clone();
            let references = references.clone();
            let on_done: CaptureDone = Box::new(move |html_body, body_text: String| {
                let snapshot = attachments
                    .lock()
                    .map(|items| items.clone())
                    .unwrap_or_default();
                let outgoing = OutgoingMessage {
                    from_name,
                    from_addr,
                    to: to_value,
                    cc: cc_value,
                    bcc: bcc_value,
                    subject: subject_value,
                    body: body_text,
                    html_body: prune_unresolved_cid_images(html_body, &snapshot),
                    in_reply_to,
                    references,
                    draft_key: draft_key.lock().map(|key| key.clone()).ok(),
                    attachments: snapshot,
                };

                // Building the message base64-encodes every attachment, the
                // PGP step encrypts or signs it, and storing it writes the
                // whole raw message to the outbox: all of that runs on a
                // worker so the composer stays responsive (the GTK client
                // does the same). The engine handle is not Send, so the
                // worker queues through Mailin and the UI thread wakes the
                // sender afterwards.
                let mailin = Arc::clone(&app.mailin);
                let app_for_done = Arc::clone(&app);
                let draft_key_for_done = Arc::clone(&draft_key);
                let on_sent_for_done = Arc::clone(&on_sent);
                let window_for_done = window.clone();
                crate::background::spawn_result(
                    move || {
                        let (raw, envelope) = mailin
                            .build_outgoing(&account_id, &outgoing, pgp)
                            .map_err(|error| error.to_string())?;
                        let envelope_json =
                            serde_json::to_string(&envelope).map_err(|error| error.to_string())?;
                        mailin
                            .queue_outgoing(&account_id, &raw, &envelope_json)
                            .map_err(|error| error.to_string())
                    },
                    move |result| match result {
                        Ok(Ok(_)) => {
                            // The message is queued: wake the sender so it
                            // does not wait for its next poll.
                            app_for_done.engine.wake_outbox();
                            sent.store(true, Ordering::Relaxed);
                            if let Ok(key) = draft_key_for_done.lock()
                                && !key.is_empty()
                            {
                                app_for_done.engine.discard_draft(account_id, key.clone());
                            }
                            on_sent_for_done();
                            let _ = window_for_done.Close();
                        }
                        Ok(Err(error)) => {
                            let _ = banner_for_done
                                .SetText(&format!("Could not queue the message: {error}"));
                            let _ = ui::set_visible(&banner_for_done, true);
                            let _ = ui::set_enabled(&send_for_done, true);
                        }
                        Err(failed) => {
                            let _ = banner_for_done
                                .SetText(&format!("Could not send: {}", failed.message));
                            let _ = ui::set_visible(&banner_for_done, true);
                            let _ = ui::set_enabled(&send_for_done, true);
                        }
                    },
                );
            });
            if !start_capture_for_send(want_html, on_done) {
                let _ = banner.SetText("Still finishing the previous capture — try again.");
                let _ = ui::set_visible(&banner, true);
                let _ = ui::set_enabled(&send, true);
            }
        }
    });
    revokers.keep(ui::on_click(&send, {
        let send_action = send_action.clone();
        move || send_action()
    })?);

    // Ctrl+Enter to send message. A keyboard accelerator carries the
    // modifier, so the shortcut works no matter which control has focus.
    let window_element: mailin_winui_sys::UIElement = window.Content()?.cast()?;
    let accelerator = mailin_winui_sys::KeyboardAccelerator::new()
        .context("could not create the send accelerator")?;
    accelerator.SetKey(mailin_winui_sys::VirtualKey::Enter)?;
    accelerator.SetModifiers(mailin_winui_sys::VirtualKeyModifiers::Control)?;
    revokers.keep(accelerator.Invoked(move |_, _| {
        send_action();
    })?);
    ui::add_keyboard_accelerator(&window_element, &accelerator)?;

    // Ctrl+S saves the draft (parity with the GTK composer).
    let save_accelerator = mailin_winui_sys::KeyboardAccelerator::new()
        .context("could not create the save accelerator")?;
    save_accelerator.SetKey(mailin_winui_sys::VirtualKey::S)?;
    save_accelerator.SetModifiers(mailin_winui_sys::VirtualKeyModifiers::Control)?;
    let save_for_shortcut = Arc::clone(&save_draft);
    revokers.keep(save_accelerator.Invoked(move |_, _| {
        save_for_shortcut(true);
    })?);
    ui::add_keyboard_accelerator(&window_element, &save_accelerator)?;

    // Auto-save every 30 seconds while the composer is open.
    let queue =
        DispatcherQueue::GetForCurrentThread().context("the composer has no dispatcher queue")?;
    let timer = queue
        .CreateTimer()
        .context("could not create the draft auto-save timer")?;
    timer.SetInterval(windows_time::TimeSpan {
        duration: mailin_core::ui_constants::AUTOSAVE_SECS as i64 * 10_000_000,
    })?;
    timer.SetIsRepeating(true)?;
    let save_for_timer = Arc::clone(&save_draft);
    revokers.keep(timer.Tick(move |_, _| {
        save_for_timer(false);
    })?);
    timer
        .Start()
        .context("could not start the draft auto-save timer")?;

    // ----------------------------------------------------------- closing the window
    // The user closing a dirty composer gets the same choice the GTK client
    // offers: Save, Discard or stay. The close is cancelled until the user
    // decides, and the window only closes once a save that belongs to the
    // confirmation is stored — so the last edits are never lost.
    let dirty_for_closing = Arc::clone(&dirty);
    let sent_for_closing = Arc::clone(&sent);
    let closing_revokers = ui::Revokers::default();
    match window
        .cast::<mailin_winui_sys::IWindow2>()
        .and_then(|w2| w2.AppWindow())
    {
        Ok(app_window) => {
            // Subscriptions for the confirmation dialog. The set is owned by
            // the closing handler's scope, and the closing handler outlives
            // present() because it is registered on the AppWindow.
            let dialog_revokers = ui::Revokers::default();
            let closing = app_window.Closing({
                let dirty_for_closing = Arc::clone(&dirty_for_closing);
                let sent_for_closing = Arc::clone(&sent_for_closing);
                let allow_close = Rc::clone(&allow_close);
                let close_after_save = Rc::clone(&close_after_save);
                let window_for_dialog = window.clone();
                let app_for_dialog = Arc::clone(&app);
                let account_id = account.id;
                let draft_key = Arc::clone(&draft_key);
                let save_draft = Arc::clone(&save_draft);
                let dirty_for_discard = Arc::clone(&dirty_for_closing);
                let mark_clean = Rc::clone(&mark_clean);
                let confirming = Rc::clone(&confirming);
                move |_sender, args| {
                    // A send or an allowed close goes straight through.
                    if allow_close.get() || sent_for_closing.load(Ordering::Relaxed) {
                        return;
                    }
                    if !dirty_for_closing.load(Ordering::Relaxed) {
                        return;
                    }
                    // Cancel the close and ask instead.
                    if let Some(args) = args.as_ref() {
                        let _ = args.SetCancel(true);
                    }
                    if confirming.replace(true) {
                        // The confirmation is already open.
                        return;
                    }
                    let dialog_parts = (|| {
                        let xaml_root = ui::window_xaml_root(&window_for_dialog)?;
                        let dialog = mailin_winui_sys::ContentDialog::new()
                            .context("could not create the close confirmation")?;
                        let title = ui::text("Save draft?")
                            .context("could not build the confirmation title")?;
                        dialog.SetTitle(&title)?;
                        let body = ui::text("This message has unsaved changes.")
                            .context("could not build the confirmation body")?;
                        ui::set_content(&dialog, &body)?;
                        dialog.SetPrimaryButtonText("Save")?;
                        dialog.SetSecondaryButtonText("Discard")?;
                        dialog.SetCloseButtonText("Cancel")?;
                        dialog.SetDefaultButton(mailin_winui_sys::ContentDialogButton::Primary)?;
                        Ok::<_, anyhow::Error>((dialog, xaml_root))
                    })();
                    let (dialog, xaml_root) = match dialog_parts {
                        Ok(parts) => parts,
                        Err(error) => {
                            tracing::warn!(%error, "could not build the close confirmation; the window stays open");
                            confirming.set(false);
                            return;
                        }
                    };
                    let _ = ui::set_xaml_root(&dialog, &xaml_root);
                    // Any close (Escape, backdrop, any button) re-arms the
                    // prompt for the next attempt.
                    if let Ok(token) = dialog.Closed({
                        let confirming = Rc::clone(&confirming);
                        move |_, _| confirming.set(false)
                    }) {
                        dialog_revokers.keep(token);
                    }
                    // Save: close once the draft has been stored.
                    if let Ok(token) = dialog.PrimaryButtonClick({
                        let close_after_save = Rc::clone(&close_after_save);
                        let save_draft = Arc::clone(&save_draft);
                        let confirming = Rc::clone(&confirming);
                        move |_, _| {
                            confirming.set(false);
                            close_after_save.set(true);
                            save_draft(true);
                        }
                    }) {
                        dialog_revokers.keep(token);
                    }
                    // Discard: delete the queued draft and close now.
                    if let Ok(token) = dialog.SecondaryButtonClick({
                        let app = Arc::clone(&app_for_dialog);
                        let window = window_for_dialog.clone();
                        let draft_key = Arc::clone(&draft_key);
                        let dirty = Arc::clone(&dirty_for_discard);
                        let mark_clean = Rc::clone(&mark_clean);
                        let allow_close = Rc::clone(&allow_close);
                        let confirming = Rc::clone(&confirming);
                        move |_, _| {
                            confirming.set(false);
                            if let Ok(key) = draft_key.lock()
                                && !key.is_empty()
                            {
                                app.engine.discard_draft(account_id, key.clone());
                            }
                            dirty.store(false, Ordering::Relaxed);
                            mark_clean();
                            allow_close.set(true);
                            let _ = window.Close();
                        }
                    }) {
                        dialog_revokers.keep(token);
                    }
                    let _ = dialog.ShowAsync();
                }
            })?;
            closing_revokers.keep(closing);
        }
        Err(error) => {
            tracing::warn!(%error, "the composer window has no AppWindow; closing a dirty composer will not ask");
        }
    }

    let window_token = ui::keep_alive(&window);
    // Secondary windows follow the configured theme too: without this their
    // system-styled controls rendered in the OS theme while the token brushes
    // used the app theme (P1-W1).
    crate::design_tokens::theme_root(
        &root,
        crate::design_tokens::ThemeMode::from_config(app.config().ui.theme),
        window_token,
        &revokers,
    );
    // The Closed handler must not release its own subscription: dropping the
    // revoker from inside the callback frees the delegate while it is still
    // running. Keep it in a set of its own, which is never cleared.
    let cleanup = revokers.clone();
    let attachments_cleanup = attachment_events.clone();
    let timer_for_close = timer.clone();
    let queue_for_close = queue.clone();
    // The closing subscription ends with the window: the set lives inside
    // the Closed handler and is dropped when the window releases it.
    let closing_revokers_for_close = closing_revokers;
    let closed_revokers = ui::Revokers::default();
    let closed_keepalive = closed_revokers.clone();
    let closed = window.Closed(move |_, _| {
        let _ = timer_for_close.Stop();
        // Never clear the subscriptions from inside this callback: they are
        // released on a fresh turn of the queue, so a capture that is still
        // finishing keeps its response and its revoker until then.
        let cleanup = cleanup.clone();
        let attachments_cleanup = attachments_cleanup.clone();
        let deferred = mailin_winui_sys::DispatcherQueueHandler::new(move || {
            cleanup.clear();
            attachments_cleanup.clear();
            ui::release(window_token);
        });
        match queue_for_close.TryEnqueue(deferred.to_ref()) {
            Ok(true) => {}
            Ok(false) => tracing::warn!("the composer cleanup was not enqueued"),
            Err(error) => tracing::warn!(%error, "could not enqueue the composer cleanup"),
        }
        // Hold on to this handler's own subscriptions for as long as it runs.
        let _keepalive = &closed_keepalive;
        let _closing_alive = &closing_revokers_for_close;
    })?;
    closed_revokers.keep(closed);
    window.Activate()?;

    // Initialize the editor only after activation: the CoreWebView2
    // environment needs the control in a live visual tree. The document is
    // loaded in the readiness callback, and captures stay gated until then.
    {
        let webview_for_init = webview.clone();
        let editor_ready_for_init = Rc::clone(&editor_ready);
        let editor_failed_for_init = Rc::clone(&editor_failed);
        let banner_for_ready = error.clone();
        let editor_html_for_init = editor_html.clone();
        let banner_for_failure = error.clone();
        let send_for_failure = send.clone();
        let save_for_failure = save.clone();
        let editor_failed_for_failure = Rc::clone(&editor_failed);
        crate::webview::start(
            &webview,
            move || {
                match webview_for_init.NavigateToString(&editor_html_for_init) {
                    Ok(()) => {
                        editor_ready_for_init.set(true);
                        let _ = ui::set_visible(&banner_for_ready, false);
                    }
                    Err(nav_error) => {
                        // The document never loaded: captures must fail
                        // fast instead of waiting for the watchdog.
                        editor_failed_for_init.set(true);
                        let _ = banner_for_ready
                            .SetText(&format!("The message editor failed to load: {nav_error}"));
                        let _ = ui::set_visible(&banner_for_ready, true);
                    }
                }
            },
            move |message| {
                editor_failed_for_failure.set(true);
                let _ = banner_for_failure.SetText(&format!(
                    "The message editor could not start: {message}. \
                     Check that the WebView2 runtime is installed."
                ));
                let _ = ui::set_visible(&banner_for_failure, true);
                let _ = ui::set_enabled(&send_for_failure, false);
                let _ = ui::set_enabled(&save_for_failure, false);
            },
        )?;
    }
    Ok(window)
}

/// Ask for a link URL in a ContentDialog and insert it at the editor's saved
/// selection. The hardened WebView disables script dialogs, so `prompt()`
/// cannot be used; the selection is saved before the dialog steals focus and
/// restored by the insert script.
fn link_dialog(window: &Window, webview: &WebView2) -> Result<()> {
    let dialog =
        mailin_winui_sys::ContentDialog::new().context("could not create the link dialog")?;
    let title: windows_core::IInspectable = ui::text("Insert link")?.cast()?;
    dialog.SetTitle(&title)?;
    let url_entry = ui::text_box("https://example.com", Some("Link address"))?;
    let panel = ui::stack_md(Orientation::Vertical)?;
    ui::append(
        &panel,
        &ui::body_text("The link is applied to the selected text, or inserted at the cursor.")?,
    )?;
    ui::append(&panel, &ui::field("Address", &url_entry)?)?;
    let dialog_error = ui::text("")?;
    ui::set_visible(&dialog_error, false)?;
    ui::append(&panel, &dialog_error)?;
    ui::set_content(&dialog, &panel)?;
    dialog.SetPrimaryButtonText("Insert")?;
    dialog.SetCloseButtonText("Cancel")?;
    dialog.SetDefaultButton(mailin_winui_sys::ContentDialogButton::Primary)?;
    let root = ui::window_xaml_root(window)?;
    ui::set_xaml_root(&dialog, &root)?;

    // Remember the selection before the dialog takes focus.
    let _ = webview.ExecuteScriptAsync("__mailinSaveRange();");

    let webview = webview.clone();
    let dialog_revokers = ui::Revokers::default();
    dialog_revokers.keep(dialog.PrimaryButtonClick(move |sender, _| {
        let url = ui::text_value(&url_entry).trim().to_owned();
        // Only web links: javascript:, data: and friends have no place in mail.
        if !(url.starts_with("https://")
            || url.starts_with("http://")
            || url.starts_with("mailto:"))
        {
            let _ =
                dialog_error.SetText("Enter an address starting with https://, http:// or mailto:");
            let _ = ui::set_visible(&dialog_error, true);
            return;
        }
        let url_json = serde_json::to_string(&url).unwrap_or_else(|_| "\"\"".to_owned());
        let script = format!(
            "(function() {{ \
                var selection = window.getSelection(); \
                if (window.__mailinRange) {{ \
                    selection.removeAllRanges(); \
                    selection.addRange(window.__mailinRange); \
                }} \
                var url = {url_json}; \
                if (selection && !selection.isCollapsed) {{ \
                    document.execCommand('createLink', false, url); \
                }} else {{ \
                    var anchor = document.createElement('a'); \
                    anchor.href = url; \
                    anchor.textContent = url; \
                    document.execCommand('insertHTML', false, anchor.outerHTML); \
                }} \
            }})();"
        );
        let _ = webview.ExecuteScriptAsync(&script);
        if let Some(dialog) = sender.as_ref() {
            let _ = dialog.Hide();
        }
    })?);
    ui::hold_dialog_until_closed(window, dialog.clone(), dialog_revokers);
    let _ = dialog.ShowAsync()?;
    Ok(())
}

fn rebuild_attachments(
    list: &StackPanel,
    title: &TextBlock,
    attachments: &Arc<Mutex<Vec<ComposeAttachment>>>,
    events: &ui::Revokers,
    mark_dirty: Option<Rc<dyn Fn()>>,
) {
    events.replace();
    let _ = ui::set_visible(
        title,
        attachments.lock().map(|a| !a.is_empty()).unwrap_or(false),
    );
    let _ = ui::clear(list);
    let items = attachments
        .lock()
        .map(|items| items.clone())
        .unwrap_or_default();
    for (index, attachment) in items.iter().enumerate() {
        let row = ui::stack(Orientation::Horizontal, 8.0).ok();
        let Some(row) = row else { continue };
        if let Ok(name) = ui::text(&attachment.filename) {
            let _ = ui::stretch_horizontal(&name);
            let _ = ui::append(&row, &name);
        }
        if let Ok(details) = ui::text(&format!(
            "{} · {}",
            attachment.mime_type,
            format::file_size(u32::try_from(attachment.data.len()).unwrap_or(u32::MAX))
        )) {
            let _ = ui::append(&row, &details);
        }
        if let Ok(remove) = ui::button(
            "Remove",
            Some(&format!("Remove attachment {}", attachment.filename)),
            Some(&format!(
                "Remove attachment {} ({})",
                attachment.filename,
                format::file_size(u32::try_from(attachment.data.len()).unwrap_or(u32::MAX))
            )),
        ) {
            let attachments = Arc::clone(attachments);
            let list = list.clone();
            let title = title.clone();
            let events_for_row = events.clone();
            let events_for_remove = events.clone();
            let mark_dirty = mark_dirty.clone();
            if let Ok(revoker) = ui::on_click(&remove, move || {
                if let Ok(mut items) = attachments.lock()
                    && index < items.len()
                {
                    items.remove(index);
                }
                // M4-E: removing an attachment is an edit.
                if let Some(mark_dirty) = &mark_dirty {
                    mark_dirty();
                }
                rebuild_attachments(
                    &list,
                    &title,
                    &attachments,
                    &events_for_remove,
                    mark_dirty.clone(),
                );
            }) {
                events_for_row.keep(revoker);
            }
            let _ = ui::append(&row, &remove);
        }
        let _ = ui::append(list, &row);
    }
}

/// Drop the `<img>` elements whose `cid:` reference has no matching
/// attachment, so a broken inline image is never sent (M4-D).
fn prune_unresolved_cid_images(
    html: Option<String>,
    attachments: &[ComposeAttachment],
) -> Option<String> {
    let html = html?;
    let cids: Vec<String> = attachments.iter().filter_map(|a| a.cid.clone()).collect();
    Some(mailin_core::cid::prune_unresolved_images(&html, &cids))
}

// ------------------------------------------------------------------ prefill
//
// The draft builders live in `mailin_core::prefill` (shared with the GTK
// front-end); these wrappers only supply the WinUI date formatter.

/// Build a reply draft for `message`.
pub fn reply(account: &Account, message: &MessageHeader, body: Option<&str>) -> OutgoingMessage {
    mailin_core::prefill::reply(account, message, body, format::full_date)
}

/// Reply to the sender and keep everybody else from the original message in
/// `Cc`, excluding the account's own address.
pub fn reply_all(
    account: &Account,
    message: &MessageHeader,
    body: Option<&str>,
) -> OutgoingMessage {
    mailin_core::prefill::reply_all(account, message, body, format::full_date)
}

/// Build a forwarding draft with the original headers and body quoted below a
/// separator.
pub fn forward(account: &Account, message: &MessageHeader, body: Option<&str>) -> OutgoingMessage {
    mailin_core::prefill::forward(account, message, body, format::full_date)
}

/// Set up contact autocomplete for a recipient text box.
fn setup_contact_autocomplete(
    text_box: &mailin_winui_sys::TextBox,
    suggestions_panel: &mailin_winui_sys::StackPanel,
    app: &Arc<AppState>,
    account_id: AccountId,
    revokers: &ui::Revokers,
) -> Result<()> {
    use mailin_winui_sys::{Button, Orientation, VerticalAlignment};

    let text_box = text_box.clone();
    let suggestions_panel = suggestions_panel.clone();
    let app = Arc::clone(app);
    // The suggestion emails in display order, so Enter can insert the
    // highlighted one without invoking the button (5.8).
    let suggestion_emails: std::rc::Rc<std::cell::RefCell<Vec<String>>> =
        std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));

    // Hide the suggestion list shortly after the text box loses focus, so a
    // click on a suggestion still registers before the panel disappears. The
    // timer lives on the UI thread and fires exactly once.
    let hide_timer = DispatcherQueue::GetForCurrentThread()
        .and_then(|queue| queue.CreateTimer())
        .context("could not create the suggestion hide timer")?;
    hide_timer.SetInterval(windows_time::TimeSpan {
        duration: 150 * 10_000,
    })?;
    hide_timer.SetIsRepeating(false)?;
    {
        let suggestions_panel = suggestions_panel.clone();
        revokers.keep(hide_timer.Tick(move |_, _| {
            let _ = ui::set_visible(&suggestions_panel, false);
        })?);
    }

    // TextChanged event to show/filter suggestions. The handler owns its own
    // clone: the subscription borrows the text box for the call, and the
    // handler needs its own revoker set to keep the suggestion buttons.
    let text_box_for_event = text_box.clone();
    let text_box_for_handler = text_box.clone();
    let revokers_for_handler = revokers.clone();
    let emails_for_handler = std::rc::Rc::clone(&suggestion_emails);
    let suggestions_for_keys = suggestions_panel.clone();
    revokers.keep(text_box_for_event.TextChanged(move |_sender, _args| {
        let text_box = text_box_for_handler.clone();
        let suggestion_emails = std::rc::Rc::clone(&emails_for_handler);
        // The rebuild returns `Result` for the many UI builders it calls; a
        // failure just means no suggestions are shown for this keystroke.
        let rebuild = || -> Result<()> {
            let full_text = ui::text_value(&text_box);
            let query = mailin_core::compose::active_recipient_token(&full_text);
            if query.is_empty() {
                let _ = ui::set_visible(&suggestions_panel, false);
                return Ok(());
            }

            // Clear existing suggestions. `Children` lives on `IPanel`, one
            // interface up from the panel's primary interface.
            let children = match suggestions_panel
                .cast::<IPanel>()
                .and_then(|panel| panel.Children())
            {
                Ok(children) => children,
                Err(error) => {
                    tracing::warn!(%error, "could not read the suggestion list");
                    return Ok(());
                }
            };
            let _ = children.Clear();

            // Search contacts
            if let Ok(contacts) = app.mailin.store().search_contacts(&account_id, query, 10) {
                suggestion_emails.borrow_mut().clear();
                if contacts.is_empty() {
                    let _ = ui::set_visible(&suggestions_panel, false);
                    return Ok(());
                }

                for contact in contacts {
                    suggestion_emails.borrow_mut().push(contact.email.clone());
                    let labels = ui::stack_xs(Orientation::Vertical)?;
                    let email_label = ui::text(&contact.email)?;
                    ui::append(&labels, &email_label)?;
                    if !contact.display_name.is_empty() {
                        let name_label = ui::caption(&contact.display_name)?;
                        ui::append(&labels, &name_label)?;
                    }
                    ui::stretch_horizontal(&labels)?;

                    // Click handler to insert the email
                    let text_box = text_box.clone();
                    let suggestions_panel = suggestions_panel.clone();
                    let email = contact.email.clone();
                    let contact_name = contact.display_name.clone();
                    let button = Button::new()?;
                    ui::set_content(&button, &labels)?;
                    ui::stretch_horizontal(&button)?;
                    button
                        .cast::<IFrameworkElement>()?
                        .SetVerticalAlignment(VerticalAlignment::Stretch)?;
                    ui::padding(&button, 8.0, 4.0, 8.0, 4.0)?;

                    // Use a transparent background directly instead of a Style.
                    // `Background` is a `Control` member, so the button casts
                    // to `IControl` before setting it.
                    let brush = mailin_winui_sys::SolidColorBrush::CreateInstanceWithColor(
                        mailin_winui_sys::color_from_argb(0, 0, 0, 0),
                    )?;
                    button.cast::<IControl>()?.SetBackground(&brush)?;
                    AutomationProperties::SetName(
                        &button,
                        &if contact_name.is_empty() {
                            format!("Insert {email}")
                        } else {
                            format!("Insert {contact_name} <{email}>")
                        },
                    )?;
                    revokers_for_handler.keep(ui::on_click(&button, move || {
                        let current = ui::text_value(&text_box);
                        let new_text =
                            mailin_core::compose::complete_active_recipient(&current, &email);
                        let _ = text_box.SetText(&new_text);
                        let _ = ui::set_visible(&suggestions_panel, false);
                    })?);

                    children.Append(&button)?;
                }
                let _ = ui::set_visible(&suggestions_panel, true);
            }
            Ok(())
        };
        if let Err(error) = rebuild() {
            tracing::warn!(%error, "could not rebuild the contact suggestions");
        }
    })?);

    // Hide suggestions when the text box loses focus (the timer fires from
    // the UI thread, so the focused button's Click still gets to run first).
    // The focus events live on `IUIElement`.
    revokers.keep(text_box.cast::<IUIElement>()?.LostFocus({
        let hide_timer = hide_timer.clone();
        move |_sender, _args| {
            let _ = hide_timer.Start();
        }
    })?);

    // Keyboard navigation of the suggestion list (5.8): Down/Up move the
    // highlight, Enter inserts the highlighted contact, Escape hides the list.
    // The highlight is tracked by index into the panel's button children.
    let highlighted = std::rc::Rc::new(std::cell::Cell::new(-1i32));
    let text_box_for_keys = text_box.clone();
    let highlighted_for_keys = std::rc::Rc::clone(&highlighted);
    let emails_for_keys = std::rc::Rc::clone(&suggestion_emails);
    revokers.keep(text_box.cast::<IUIElement>()?.KeyDown(move |_, args| {
        let Some(args) = args.as_ref() else {
            return;
        };
        let Ok(key) = args.Key() else {
            return;
        };
        let visible = suggestions_for_keys
            .cast::<IUIElement>()
            .and_then(|element| element.Visibility())
            .map(|visibility| visibility == mailin_winui_sys::Visibility::Visible)
            .unwrap_or(false);
        if !visible {
            return;
        }
        let children = match suggestions_for_keys
            .cast::<IPanel>()
            .and_then(|panel| panel.Children())
        {
            Ok(children) => children,
            Err(_) => return,
        };
        let count = children.Size().unwrap_or(0) as i32;
        if count == 0 {
            return;
        }
        let repaint = |index: i32| {
            for i in 0..count {
                if let Ok(child) = children.GetAt(i as u32)
                    && let Ok(button) = child.cast::<Button>()
                    && let Ok(control) = button.cast::<IControl>()
                {
                    let brush = if i == index {
                        mailin_winui_sys::SolidColorBrush::CreateInstanceWithColor(
                            mailin_winui_sys::color_from_argb(40, 0, 120, 212),
                        )
                    } else {
                        mailin_winui_sys::SolidColorBrush::CreateInstanceWithColor(
                            mailin_winui_sys::color_from_argb(0, 0, 0, 0),
                        )
                    };
                    if let Ok(brush) = brush {
                        let _ = control.SetBackground(&brush);
                    }
                }
            }
        };
        match key {
            mailin_winui_sys::VirtualKey::Down => {
                let next = (highlighted_for_keys.get() + 1).min(count - 1);
                highlighted_for_keys.set(next);
                repaint(next);
                let _ = args.SetHandled(true);
            }
            mailin_winui_sys::VirtualKey::Up => {
                let next = (highlighted_for_keys.get() - 1).max(0);
                highlighted_for_keys.set(next);
                repaint(next);
                let _ = args.SetHandled(true);
            }
            mailin_winui_sys::VirtualKey::Enter => {
                let index = highlighted_for_keys.get();
                if index >= 0
                    && let Some(email) = emails_for_keys.borrow().get(index as usize).cloned()
                {
                    let current = ui::text_value(&text_box_for_keys);
                    let new_text =
                        mailin_core::compose::complete_active_recipient(&current, &email);
                    let _ = text_box_for_keys.SetText(&new_text);
                    let _ = ui::set_visible(&suggestions_for_keys, false);
                    highlighted_for_keys.set(-1);
                }
                let _ = args.SetHandled(true);
            }
            mailin_winui_sys::VirtualKey::Escape => {
                let _ = ui::set_visible(&suggestions_for_keys, false);
                highlighted_for_keys.set(-1);
                let _ = args.SetHandled(true);
            }
            _ => {
                // Any other key resets the highlight; TextChanged rebuilds.
                highlighted_for_keys.set(-1);
            }
        }
    })?);

    Ok(())
}

#[cfg(test)]
mod tests {
    use mailin_core::model::MessageHeader;

    // The tests drive the real draft builders: a stand-in would only prove
    // that the stand-in behaves like itself.
    use super::{forward, reply};

    fn account() -> mailin_core::Account {
        mailin_core::Account::new(
            "Ada",
            "ada@example.com",
            mailin_core::account::ServerSettings::imap("imap.example.com", "ada@example.com"),
            mailin_core::account::ServerSettings::smtp("smtp.example.com", "ada@example.com"),
        )
    }

    fn message() -> MessageHeader {
        MessageHeader {
            id: mailin_core::model::MessageId(1),
            folder_id: mailin_core::model::FolderId(1),
            uid: 1,
            message_id: Some("<test@example.com>".into()),
            thread_key: None,
            thread_root_key: None,
            thread_reply_count: 0,
            thread_depth: 0,
            subject: "Test".into(),
            from_name: Some("Bob".into()),
            from_addr: Some("bob@example.com".into()),
            to_addrs: "ada@example.com".into(),
            cc_addrs: "".into(),
            sent_at: Some(0),
            received_at: 0,
            snippet: Some("Hello".into()),
            size: Some(100),
            flags: vec![],
            has_attachments: false,
            body_fetched: false,
        }
    }

    #[test]
    fn reply_preserves_in_reply_to_and_references() {
        let acc = account();
        let msg = message();
        let draft = reply(&acc, &msg, Some("Hello"));
        assert_eq!(draft.in_reply_to, Some("<test@example.com>".into()));
        assert_eq!(draft.references, vec!["<test@example.com>".to_owned()]);
    }

    #[test]
    fn forward_sets_subject_prefix() {
        let acc = account();
        let msg = message();
        let draft = forward(&acc, &msg, Some("FYI"));
        assert!(draft.subject.starts_with("Fwd: "));
    }

    #[test]
    fn blank_signatures_leave_bodies_untouched() {
        let draft = reply(&account(), &message(), Some("Hello"));
        assert!(draft.body.starts_with("\n\nOn "));
        assert!(!draft.body.contains("-- \n"));
    }
}
