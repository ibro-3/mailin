//! Compose window: build a message, attach files and queue it in the outbox.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use libadwaita as adw;

use mailin_core::compose::{
    PgpOptions, new_draft_key, recipient_addresses, template_draft, with_html_signature_prefix,
};
use mailin_core::html::sanitize_html;
use mailin_core::{Account, AccountId, ComposeAttachment, MessageHeader, OutgoingMessage};

/// Drop the `<img>` elements whose `cid:` reference has no matching
/// attachment, so a broken inline image is never sent (M4-D).
fn prune_unresolved_cid_images(html: &str, attachments: &[ComposeAttachment]) -> String {
    let valid_cids: Vec<String> = attachments.iter().filter_map(|a| a.cid.clone()).collect();
    mailin_core::cid::prune_unresolved_images(html, &valid_cids)
}

/// Drop `{{…}}` placeholders from a template text. An unterminated
/// `{{` is kept literally as-is and scanning continues, so one malformed
/// placeholder does not swallow (or abort) the rest of the text. The first
/// `}}` terminates a placeholder; everything between it and its opener goes.
fn strip_template_placeholders(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some(open) = text[cursor..].find("{{") {
        let open = cursor + open;
        out.push_str(&text[cursor..open]);
        match text[open + 2..].find("}}") {
            Some(end) => {
                // A complete placeholder: skip over it.
                cursor = open + 2 + end + 2;
            }
            None => {
                // Unterminated placeholder: emit the opener literally and
                // keep scanning after it instead of dropping the remainder.
                out.push_str("{{");
                cursor = open + 2;
            }
        }
    }
    out.push_str(&text[cursor..]);
    out
}

use crate::app::AppState;
use crate::format;
use webkit6::javascriptcore::Value as JSValue;
use webkit6::prelude::*;
use webkit6::{UserContentManager, WebView};

/// Editor background matching the document's `light-dark()` palette, so the
/// WebView does not flash the wrong scheme before the document loads.
fn editor_background(dark: bool) -> gdk::RGBA {
    if dark {
        gdk::RGBA::new(0.117647, 0.117647, 0.117647, 1.0) // #1e1e1e
    } else {
        gdk::RGBA::new(1.0, 1.0, 1.0, 1.0) // #ffffff
    }
}

/// Maximum size of a single attached file, shared with the WinUI client.
/// Larger files would make the SQLite outbox and the SMTP submission
/// needlessly fragile.
const MAX_ATTACHMENT_BYTES: u64 = mailin_core::ui_constants::MAX_ATTACHMENT_BYTES;
/// Soft warning threshold (raw bytes). Base64 encoding adds ~4/3 on the wire (M3a-6).
const LARGE_ATTACHMENT_BYTES: u64 = mailin_core::ui_constants::LARGE_ATTACHMENT_BYTES;

/// A snapshot either yields the composed message or the reason the composer
/// state could not be read (a failed JavaScript evaluation must never be
/// mistaken for an empty document).
type SnapshotResult = std::result::Result<OutgoingMessage, String>;

/// Collects the composer state and hands a finished message to a one-shot callback.
type SnapshotFn = Rc<dyn Fn(Box<dyn FnOnce(SnapshotResult)>)>;

/// A reusable send action. The flag means "send despite the missing subject".
type SendAction = Rc<dyn Fn(bool)>;

/// A one-shot message callback shared behind a take-once slot.
type SnapshotCallback = Rc<RefCell<Option<Box<dyn FnOnce(SnapshotResult)>>>>;

/// Extract the Rust string from a JavaScript value returned by
/// `WebView::evaluate_javascript`. `Value::to_string` may render a JS string as
/// JSON (surrounded by quotes), so unwrap that form when present.
fn jsc_string(value: &JSValue) -> String {
    let raw = value.to_string();
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        serde_json::from_str::<String>(&raw).unwrap_or(raw)
    } else {
        raw
    }
}

/// One actionable row in the composer's Insert menu (E10).
fn insert_row(title: &str, subtitle: &str) -> adw::ActionRow {
    adw::ActionRow::builder()
        .title(title)
        .subtitle(subtitle)
        .activatable(true)
        .build()
}

/// A second-level page of the Insert menu: a Back button, a heading and a
/// scrollable body. The returned button switches back to the menu page.
fn insert_subpage(title: &str, content: &impl IsA<gtk::Widget>) -> (gtk::Box, gtk::Button) {
    let page = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let heading = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    heading.set_margin_top(6);
    heading.set_margin_start(6);
    heading.set_margin_end(6);
    let back = gtk::Button::builder()
        .icon_name("go-previous-symbolic")
        .tooltip_text("Back to the insert menu")
        .build();
    back.add_css_class("flat");
    {
        use gtk::accessible::Property;
        back.update_property(&[Property::Label("Back to the insert menu")]);
    }
    let label = gtk::Label::builder().label(title).xalign(0.0).build();
    label.add_css_class("heading");
    heading.append(&back);
    heading.append(&label);
    page.append(&heading);
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(360)
        .child(content)
        .build();
    page.append(&scroller);
    (page, back)
}

/// Validate one address-list field and reflect the result on the row, so a
/// malformed recipient is visible before the user presses Send (E8).
fn validate_recipient_row(row: &adw::EntryRow) -> bool {
    let text = row.text().to_string();
    if text.trim().is_empty() {
        row.remove_css_class("error");
        row.set_tooltip_text(None::<&str>);
        return true;
    }
    match recipient_addresses(&text) {
        Ok(_) => {
            row.remove_css_class("error");
            row.set_tooltip_text(None::<&str>);
            true
        }
        Err(error) => {
            let message = error.to_string();
            row.add_css_class("error");
            row.set_tooltip_text(Some(&message));
            false
        }
    }
}

/// Current local time as `HH:MM`, used by the "Draft saved" confirmation (E9).
fn now_hh_mm() -> String {
    match glib::DateTime::now_local() {
        Ok(now) => now
            .format("%H:%M")
            .map(|text| text.to_string())
            .unwrap_or_default(),
        Err(_) => String::new(),
    }
}

/// Ask for a link URL in an Adw dialog and apply it to the editor's saved
/// selection. The selection is saved before the dialog steals focus; the
/// insert script restores it. Only web/mail addresses are accepted.
fn link_dialog(parent: &adw::Window, webview: &WebView) {
    // Remember the selection before the dialog takes focus.
    webview.evaluate_javascript(
        "__mailinSaveRange();",
        None,
        None,
        None::<&gio::Cancellable>,
        |_| {},
    );

    let dialog = adw::AlertDialog::builder()
        .heading("Insert link")
        .body("The link is applied to the selected text, or inserted at the cursor.")
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("insert", "Insert");
    dialog.set_response_appearance("insert", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("insert"));
    dialog.set_close_response("cancel");

    let entry = adw::EntryRow::builder().title("Address").build();
    entry.set_input_purpose(gtk::InputPurpose::Url);
    dialog.set_extra_child(Some(&entry));

    let webview = webview.clone();
    let prior_focus = gtk::prelude::RootExt::focus(parent);
    let parent_for_focus = parent.clone();
    let parent_for_present = parent.clone();
    let entry_for_response = entry.clone();
    dialog.connect_response(None, move |_dialog, response| {
        if response == "insert" {
            let url = entry_for_response.text().trim().to_owned();
            if url.starts_with("https://")
                || url.starts_with("http://")
                || url.starts_with("mailto:")
            {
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
                webview.evaluate_javascript(&script, None, None, None::<&gio::Cancellable>, |_| {});
            } else {
                entry_for_response.add_css_class("error");
                entry_for_response.set_tooltip_text(Some(
                    "Enter an address starting with https://, http:// or mailto:",
                ));
            }
        }
        if let Some(focus) = prior_focus.clone() {
            let _ = focus.grab_focus();
        } else {
            let _ = parent_for_focus.grab_focus();
        }
    });
    dialog.present(Some(&parent_for_present));
    entry.grab_focus();
}

pub fn present(
    parent: &gtk::Window,
    app: Rc<AppState>,
    account: Account,
    draft: OutgoingMessage,
    on_sent: impl Fn() + 'static,
    on_closed: impl Fn(bool /* draft save attempted */) + 'static,
) -> Option<adw::Window> {
    let on_sent: Rc<dyn Fn()> = Rc::new(on_sent);
    let on_closed: Rc<dyn Fn(bool)> = Rc::new(on_closed);
    // The account is passed in: loading it asks the keyring for the
    // credentials, which must not happen on the UI thread.
    let account_id = account.id;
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

    let base_title = if draft.in_reply_to.is_some() || !draft.references.is_empty() {
        if draft.subject.trim().is_empty() {
            "New message".to_owned()
        } else {
            draft.subject.trim().to_owned()
        }
    } else if draft.subject.trim().is_empty() {
        "New message".to_owned()
    } else {
        // Forward or edited draft with subject
        draft.subject.trim().to_owned()
    };
    let base_title = Rc::new(base_title);

    let window = adw::Window::builder()
        .title(base_title.as_str())
        .transient_for(parent)
        .modal(false)
        .default_width(760)
        .default_height(680)
        .build();

    let title = adw::WindowTitle::new(base_title.as_str(), &account.email);
    let title = Rc::new(title);
    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(title.as_ref()));

    let send = gtk::Button::with_label("Send");
    send.add_css_class("suggested-action");
    send.set_tooltip_text(Some("Send (Ctrl+Enter)"));
    header.pack_end(&send);

    let save = gtk::Button::with_label("Save draft");
    save.set_tooltip_text(Some("Save draft (Ctrl+S, auto-saves every 30 seconds)"));
    save.add_css_class("flat");
    header.pack_end(&save);

    // E10: one "Insert" menu (template, contact, signature, attachment)
    // instead of a header icon per item.
    let insert_btn = gtk::MenuButton::builder()
        .icon_name("list-add-symbolic")
        .tooltip_text("Insert a template, contact, signature or attachment")
        .build();
    insert_btn.add_css_class("flat");
    insert_btn.set_size_request(32, 32);
    {
        use gtk::accessible::Property;
        insert_btn.update_property(&[Property::Label("Insert")]);
    }
    header.pack_start(&insert_btn);

    // Rich text editor with WebKit WebView (create early so formatting buttons can use it)
    let user_content = UserContentManager::new();
    let webview = WebView::builder()
        .user_content_manager(&user_content)
        .build();
    webview.set_vexpand(true);
    webview.set_hexpand(true);
    // The editor follows the app color scheme like every other surface
    // (P1-G2): match the document's light-dark() palette so the view does not
    // flash white behind a dark window, and track scheme changes live.
    let style_manager = adw::StyleManager::default();
    webview.set_background_color(&editor_background(style_manager.is_dark()));
    {
        let webview = webview.clone();
        style_manager.connect_dark_notify(move |manager| {
            webview.set_background_color(&editor_background(manager.is_dark()));
        });
    }
    // Respect the desktop text-scaling factor, like the reader (P1-G2).
    crate::html::follow_text_scaling(&webview);

    // Initialize the contenteditable editor
    let initial_html = if draft.html_body.is_some() {
        draft.html_body.clone().unwrap_or_default()
    } else {
        // Convert plain text to simple HTML, escaping any markup in the
        // original message (the WebView runs JavaScript, so unescaped
        // markup from the quoted body would execute).
        mailin_core::html::escape(&draft.body).replace('\n', "<br>")
    };

    let editor_html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="utf-8">
    <meta name="color-scheme" content="light dark">
    <style>
        body {{
            font-family: system-ui, sans-serif;
            font-size: 14px;
            line-height: 1.5;
            padding: 12px;
            margin: 0;
            min-height: 200px;
            background: light-dark(#ffffff, #1e1e1e);
            color: light-dark(#1c1c1c, #eeeeee);
        }}
        img {{ max-width: 100%; height: auto; }}
        blockquote {{ margin-left: 1em; padding-left: 1em; border-left: 3px solid rgba(128, 128, 128, 0.4); }}
        ul, ol {{ padding-left: 2em; }}
        pre {{ background: light-dark(#f5f5f5, #2a2a2a); padding: 0.5em; overflow: auto; }}
        a {{ color: light-dark(#1c71d8, #78aeed); }}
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
        // M4-E: report body edits so the draft can be marked dirty.
        document.addEventListener('input', function() {{
            if (window.webkit && window.webkit.messageHandlers.inputHandler) {{
                window.webkit.messageHandlers.inputHandler.postMessage('input');
            }}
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
                            window.webkit.messageHandlers.imagePasteHandler.postMessage(JSON.stringify({{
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
                window.webkit.messageHandlers.pasteHandler.postMessage(html);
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
    webview.load_html(&editor_html, None::<&str>);

    // Format menu button with formatting options
    let format_btn = gtk::MenuButton::builder()
        .icon_name("format-text-symbolic")
        .tooltip_text("Formatting options")
        .build();
    format_btn.add_css_class("flat");
    format_btn.set_size_request(32, 32);
    {
        use gtk::accessible::Property;
        format_btn.update_property(&[Property::Label("Formatting options")]);
    }

    // Format popover
    let format_popover = gtk::Popover::builder()
        .has_arrow(true)
        .position(gtk::PositionType::Bottom)
        .build();
    let format_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
    format_box.set_margin_top(6);
    format_box.set_margin_bottom(6);
    format_box.set_margin_start(12);
    format_box.set_margin_end(12);
    format_popover.set_child(Some(&format_box));
    format_btn.set_popover(Some(&format_popover));
    header.pack_start(&format_btn);

    // Add formatting buttons to format popover
    let formatting_actions = [
        ("Bold", "format-text-bold-symbolic", "bold"),
        ("Italic", "format-text-italic-symbolic", "italic"),
        ("Underline", "format-text-underline-symbolic", "underline"),
        ("Link", "insert-link-symbolic", "link"),
        (
            "Bulleted list",
            "format-list-bulleted-symbolic",
            "insertUnorderedList",
        ),
        ("Quote", "format-quote-symbolic", "formatBlock"),
        ("Heading", "format-heading-symbolic", "formatBlock"),
    ];
    for (label, icon, cmd) in formatting_actions {
        let btn = gtk::Button::builder()
            .icon_name(icon)
            .tooltip_text(label)
            .build();
        btn.add_css_class("flat");
        btn.set_size_request(32, 32);
        {
            use gtk::accessible::Property;
            btn.update_property(&[Property::Label(label)]);
        }
        let cmd_str = cmd.to_string();
        let webview_clone = webview.clone();
        let window_for_link = window.clone();
        let popover_for_link = format_popover.clone();
        btn.connect_clicked(move |_| {
            if cmd_str == "link" {
                // A script prompt() is unstyled and cannot be validated; ask
                // for the URL in an Adw dialog instead (P1-G2).
                popover_for_link.popdown();
                link_dialog(&window_for_link, &webview_clone);
            } else if cmd_str == "formatBlock" && label == "Quote" {
                webview_clone.evaluate_javascript(
                    "document.execCommand('formatBlock', false, 'blockquote');",
                    None,
                    None,
                    None::<&gio::Cancellable>,
                    |_| {},
                );
            } else if cmd_str == "formatBlock" && label == "Heading" {
                webview_clone.evaluate_javascript(
                    "document.execCommand('formatBlock', false, 'h2');",
                    None,
                    None,
                    None::<&gio::Cancellable>,
                    |_| {},
                );
            } else {
                webview_clone.evaluate_javascript(
                    &format!("document.execCommand('{}', false);", cmd_str),
                    None,
                    None,
                    None::<&gio::Cancellable>,
                    |_| {},
                );
            }
        });
        format_box.append(&btn);
    }

    // HTML/Plain text mode state
    let is_html_mode = Rc::new(Cell::new(draft.html_body.is_some()));

    // HTML/Plain text toggle
    let html_toggle = gtk::ToggleButton::builder()
        .label("HTML")
        .tooltip_text("Toggle HTML/plain text mode")
        .active(draft.html_body.is_some())
        .build();
    html_toggle.add_css_class("flat");
    header.pack_start(&html_toggle);

    // PGP toggles
    let pgp_encrypt = Rc::new(Cell::new(false));
    let pgp_sign = Rc::new(Cell::new(false));
    let encrypt_toggle = gtk::ToggleButton::builder()
        .icon_name("channel-secure-symbolic")
        .tooltip_text("Encrypt this message (PGP)")
        .build();
    encrypt_toggle.add_css_class("flat");
    encrypt_toggle.set_size_request(32, 32);
    {
        use gtk::accessible::Property;
        encrypt_toggle.update_property(&[Property::Label("Encrypt message")]);
    }
    header.pack_start(&encrypt_toggle);
    let sign_toggle = gtk::ToggleButton::builder()
        .icon_name("application-certificate-symbolic")
        .tooltip_text("Sign this message (PGP)")
        .build();
    sign_toggle.add_css_class("flat");
    sign_toggle.set_size_request(32, 32);
    {
        use gtk::accessible::Property;
        sign_toggle.update_property(&[Property::Label("Sign message")]);
    }
    header.pack_start(&sign_toggle);

    let to_row = adw::EntryRow::builder().title("To").build();
    let cc_row = adw::EntryRow::builder().title("Cc").build();
    let bcc_row = adw::EntryRow::builder().title("Bcc").build();
    let subject_row = adw::EntryRow::builder().title("Subject").build();
    to_row.set_text(&draft.to);
    cc_row.set_text(&draft.cc);
    bcc_row.set_text(&draft.bcc);
    subject_row.set_text(&draft.subject);

    let recipients = adw::PreferencesGroup::builder().title("Recipients").build();
    recipients.add(&to_row);
    recipients.add(&cc_row);
    recipients.add(&bcc_row);
    recipients.add(&subject_row);

    // Connect HTML toggle. A full editor rebuild on mode switch would need a
    // reload of the WebView; the plain-text mirror is always captured on save.
    let is_html_mode_clone = is_html_mode.clone();
    html_toggle.connect_toggled(move |btn| {
        is_html_mode_clone.set(btn.is_active());
    });

    // Set up the paste bridge. The selection range was captured by the JS
    // listener before the asynchronous round-trip, so the sanitized fragment is
    // inserted at the caret instead of replacing the whole body.
    let user_content_for_paste = user_content.clone();
    user_content_for_paste.register_script_message_handler("pasteHandler", None);
    let webview_for_paste = webview.clone();
    user_content_for_paste.connect_script_message_received(
        Some("pasteHandler"),
        move |_, value: &JSValue| {
            let sanitized = sanitize_html(&value.to_string());
            let script = format!(
                "__mailinInsert({});",
                serde_json::to_string(&sanitized).unwrap_or_else(|_| "\"\"".to_owned())
            );
            webview_for_paste.evaluate_javascript(
                &script,
                None,
                None,
                None::<&gio::Cancellable>,
                |_| {},
            );
        },
    );

    let body_scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .min_content_height(220)
        .child(&webview)
        .build();
    body_scroller.add_css_class("card");

    let attachment_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .build();
    attachment_list.add_css_class("boxed-list");
    let attachments_group = adw::PreferencesGroup::builder()
        .title("Attachments")
        .build();
    attachments_group.add(&attachment_list);
    attachments_group.set_visible(false);

    let page = gtk::Box::new(gtk::Orientation::Vertical, 18);
    page.set_margin_top(18);
    page.set_margin_bottom(18);
    page.set_margin_start(18);
    page.set_margin_end(18);
    page.append(&recipients);
    page.append(&body_scroller);
    page.append(&attachments_group);
    let page_scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&page)
        .build();

    let banner = adw::Banner::new("");
    banner.set_revealed(false);
    // Banner button action: 0=none, 1=open key manager, 2=send without encryption,
    // 3=retry a failed send, 4=send without a subject (E8/E9). The send action
    // itself is installed once the composer is fully wired, below.
    let banner_action: Rc<Cell<u8>> = Rc::new(Cell::new(0));
    let send_action: Rc<RefCell<Option<SendAction>>> = Rc::new(RefCell::new(None));
    {
        let app = Rc::clone(&app);
        let window = window.clone();
        let account_for_keys = account.clone();
        let banner_action = Rc::clone(&banner_action);
        let encrypt_toggle = encrypt_toggle.clone();
        let pgp_encrypt = Rc::clone(&pgp_encrypt);
        let banner_for_btn = banner.clone();
        let send_action = Rc::clone(&send_action);
        banner.connect_button_clicked(move |_| match banner_action.get() {
            1 => crate::pgp_keys::present(
                window.upcast_ref::<gtk::Window>(),
                Rc::clone(&app),
                account_for_keys.clone(),
            ),
            2 => {
                encrypt_toggle.set_active(false);
                pgp_encrypt.set(false);
                encrypt_toggle.remove_css_class("suggested-action");
                banner_for_btn.set_revealed(false);
                banner_for_btn.set_button_label(None);
                banner_action.set(0);
            }
            // Retry a failed send, or send after the "no subject" warning.
            3 | 4 => {
                if let Some(send) = send_action.borrow().as_ref() {
                    send(true);
                }
            }
            _ => {}
        });
    }

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&banner);
    content.append(&page_scroller);
    // A Status live region mirrors toast titles so screen readers hear the
    // transient confirmations (AdwToast is not announced on its own).
    let live_region = gtk::Label::new(None);
    live_region.set_accessible_role(gtk::AccessibleRole::Status);
    live_region.set_visible(false);
    content.append(&live_region);
    // Transient confirmations (draft saved, template saved) are toasts; the
    // banner stays for persistent conditions the user must act on (P1-G2).
    let toast_overlay = adw::ToastOverlay::new();
    toast_overlay.set_child(Some(&content));
    toolbar.set_content(Some(&toast_overlay));
    window.set_content(Some(&toolbar));
    let compose_toast: Rc<dyn Fn(&str)> = {
        let toast_overlay = toast_overlay.clone();
        let live_region = live_region.clone();
        Rc::new(move |text: &str| {
            crate::window::add_announced_toast(&toast_overlay, &live_region, adw::Toast::new(text));
        })
    };

    // Validate key availability as soon as the user asks for PGP.
    // The key lookup reads the store (once per recipient), so it runs on a
    // background thread: the recipient fields call this on every keystroke.
    // `pgp_check_generation` discards results that a later keystroke made
    // obsolete.
    let pgp_check_generation = Rc::new(Cell::new(0u64));
    let update_encrypt_state: Rc<dyn Fn()> = {
        let app = Rc::clone(&app);
        let state = Rc::clone(&pgp_encrypt);
        let banner = banner.clone();
        let banner_action = Rc::clone(&banner_action);
        let encrypt_toggle = encrypt_toggle.clone();
        let to_row = to_row.clone();
        let cc_row = cc_row.clone();
        let bcc_row = bcc_row.clone();
        let account_id = account.id;
        let generation = Rc::clone(&pgp_check_generation);
        Rc::new(move || {
            if !encrypt_toggle.is_active() {
                state.set(false);
                encrypt_toggle.remove_css_class("suggested-action");
                banner.set_button_label(None::<&str>);
                banner_action.set(0);
                banner.set_revealed(false);
                return;
            }
            let mut recipients = Vec::new();
            for row in [&to_row, &cc_row, &bcc_row] {
                if let Ok(addresses) = recipient_addresses(&row.text()) {
                    recipients.extend(addresses);
                }
            }
            if recipients.is_empty() {
                encrypt_toggle.set_active(false);
                state.set(false);
                encrypt_toggle.remove_css_class("suggested-action");
                banner.set_button_label(None::<&str>);
                banner_action.set(0);
                banner.set_title("Add recipients before enabling encryption.");
                banner.set_revealed(true);
                return;
            }
            // A newer check supersedes this one.
            let check = generation.get().wrapping_add(1);
            generation.set(check);
            let mailin = std::sync::Arc::clone(&app.mailin);
            let recipients_for_check = recipients.clone();
            let state = Rc::clone(&state);
            let banner = banner.clone();
            let banner_action = Rc::clone(&banner_action);
            let encrypt_toggle = encrypt_toggle.clone();
            let generation = Rc::clone(&generation);
            crate::background::spawn_result(
                move || mailin.missing_pgp_keys(&account_id, &recipients_for_check),
                move |result| {
                    if generation.get() != check {
                        // The recipients changed while the lookup ran.
                        return;
                    }
                    let missing = match result {
                        Ok(Ok(missing)) => missing,
                        Ok(Err(error)) => {
                            encrypt_toggle.set_active(false);
                            state.set(false);
                            encrypt_toggle.remove_css_class("suggested-action");
                            banner.set_button_label(None::<&str>);
                            banner_action.set(0);
                            banner.set_title(&format!("Could not check PGP keys: {error}"));
                            banner.set_revealed(true);
                            return;
                        }
                        Err(failed) => {
                            encrypt_toggle.set_active(false);
                            state.set(false);
                            encrypt_toggle.remove_css_class("suggested-action");
                            banner.set_button_label(None::<&str>);
                            banner_action.set(0);
                            banner.set_title(&format!(
                                "Could not check PGP keys: {}",
                                failed.message
                            ));
                            banner.set_revealed(true);
                            return;
                        }
                    };
                    if !missing.is_empty() {
                        encrypt_toggle.set_active(false);
                        state.set(false);
                        encrypt_toggle.remove_css_class("suggested-action");
                        banner.set_button_label(None::<&str>);
                        banner.set_title(&format!(
                            "Missing public keys for: {}. Encryption turned off — add keys in Key Manager or send without encryption.",
                            missing.join(", ")
                        ));
                        banner.set_button_label(Some("Open Key Manager"));
                        banner_action.set(1);
                        banner.set_revealed(true);
                    } else {
                        state.set(true);
                        encrypt_toggle.add_css_class("suggested-action");
                        banner.set_button_label(None::<&str>);
                        banner_action.set(0);
                        banner.set_title(&format!(
                            "This message will be encrypted to {}.",
                            mailin_core::plural(recipients.len(), "recipient", "recipients")
                        ));
                        banner.set_revealed(true);
                    }
                },
            );
        })
    };
    {
        let update = Rc::clone(&update_encrypt_state);
        encrypt_toggle.connect_toggled(move |_| update());
    }
    // Re-check when recipients change (M4-E).
    for row in [&to_row, &cc_row, &bcc_row] {
        let update = Rc::clone(&update_encrypt_state);
        row.connect_changed(move |_| update());
    }
    {
        let app = app.clone();
        let state = Rc::clone(&pgp_sign);
        let banner = banner.clone();
        let sign_toggle_for_handler = sign_toggle.clone();
        sign_toggle.connect_toggled(move |button| {
            state.set(button.is_active());
            if !button.is_active() {
                return;
            }
            // The check reads the key list and asks the keyring for every
            // secret key: run it off the main thread.
            let mailin = std::sync::Arc::clone(&app.mailin);
            let state = Rc::clone(&state);
            let banner = banner.clone();
            let sign_toggle = sign_toggle_for_handler.clone();
            crate::background::spawn_result(
                move || mailin.has_signing_key(&account_id),
                move |result| match result {
                    Ok(true) => {}
                    Ok(false) => {
                        sign_toggle.set_active(false);
                        state.set(false);
                        banner.set_button_label(None::<&str>);
                        banner.set_title(
                            "No secret key available. Add one in Account Settings → Encryption.",
                        );
                        banner.set_revealed(true);
                    }
                    Err(failed) => {
                        sign_toggle.set_active(false);
                        state.set(false);
                        banner.set_button_label(None::<&str>);
                        banner.set_title(&format!(
                            "Could not check the signing key: {}",
                            failed.message
                        ));
                        banner.set_revealed(true);
                    }
                },
            );
        });
    }

    let attachments: Rc<RefCell<Vec<ComposeAttachment>>> =
        Rc::new(RefCell::new(draft.attachments.clone()));
    let dirty = Rc::new(Cell::new(false));
    // M4-E: one place flips the dirty flag and the title marker so every
    // edit path stays consistent.
    // M4-E: every edit bumps the generation. A draft save only clears the
    // dirty marker when the generation still matches the one it captured, so
    // edits made while the save was in flight are not lost.
    let dirty_generation = Rc::new(Cell::new(0u64));
    let mark_dirty: Rc<dyn Fn()> = {
        let dirty = Rc::clone(&dirty);
        let title = Rc::clone(&title);
        let base_title = Rc::clone(&base_title);
        let generation = Rc::clone(&dirty_generation);
        Rc::new(move || {
            generation.set(generation.get() + 1);
            if !dirty.get() {
                dirty.set(true);
                title.set_title(&format!("● {}", base_title.as_str()));
            }
        })
    };
    // M4-E: the mirror of `mark_dirty`, used once a draft is stored.
    let mark_clean: Rc<dyn Fn()> = {
        let dirty = Rc::clone(&dirty);
        let title = Rc::clone(&title);
        let base_title = Rc::clone(&base_title);
        Rc::new(move || {
            dirty.set(false);
            title.set_title(base_title.as_str());
        })
    };

    // M4-E: typing in the body marks the draft dirty, so the title marker
    // and the close warning stay accurate.
    {
        let user_content = user_content.clone();
        user_content.register_script_message_handler("inputHandler", None);
        let mark_dirty = Rc::clone(&mark_dirty);
        user_content.connect_script_message_received(
            Some("inputHandler"),
            move |_, _value: &JSValue| {
                mark_dirty();
            },
        );
    }
    // M4-E: mark dirty on header edits. E8: validate recipients as they are
    // typed so a bad address is highlighted before Send.
    for row in [&to_row, &cc_row, &bcc_row] {
        let mark_dirty = Rc::clone(&mark_dirty);
        row.connect_changed(move |row| {
            mark_dirty();
            validate_recipient_row(row);
        });
    }
    {
        let mark_dirty = Rc::clone(&mark_dirty);
        subject_row.connect_changed(move |_| mark_dirty());
    }
    rebuild_attachments(
        &attachment_list,
        &attachments_group,
        &attachments,
        Some(Rc::clone(&dirty)),
        Some(Rc::clone(&mark_dirty)),
        banner.clone(),
        Rc::clone(&banner_action),
    );

    // Clipboard images become inline attachments referenced from the HTML body
    // with `cid:`. The JS listener sends a data URL; we store the bytes and
    // insert an <img> element at the saved caret position.
    {
        let user_content = user_content.clone();
        user_content.register_script_message_handler("imagePasteHandler", None);
        let webview = webview.clone();
        let list = attachment_list.clone();
        let group = attachments_group.clone();
        let attachments = Rc::clone(&attachments);
        let dirty = Rc::clone(&dirty);
        let mark_dirty = Rc::clone(&mark_dirty);
        let banner = banner.clone();
        let banner_action = Rc::clone(&banner_action);
        user_content.connect_script_message_received(
            Some("imagePasteHandler"),
            move |_, value: &JSValue| {
                let raw = value.to_string();
                // A malformed paste (bad JSON, no data-URL comma, undecodable
                // base64) is reported on the banner instead of being dropped
                // silently; oversized payloads already surface from the worker.
                let Ok(payload) = serde_json::from_str::<serde_json::Value>(&raw) else {
                    banner.set_button_label(None::<&str>);
                    banner.set_title("Could not read the pasted image (malformed clipboard data).");
                    banner.set_revealed(true);
                    return;
                };
                let data_url = payload
                    .get("data")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let Some((_, encoded)) = data_url.split_once(',') else {
                    banner.set_button_label(None::<&str>);
                    banner.set_title("Could not read the pasted image (malformed clipboard data).");
                    banner.set_revealed(true);
                    return;
                };
                // Decoding a pasted image can move tens of megabytes: do it
                // on a background thread so the editor stays responsive.
                let encoded = encoded.to_owned();
                let mime = payload
                    .get("mime")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("image/png")
                    .to_owned();
                let name = payload
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("pasted-image.png")
                    .to_owned();
                let webview = webview.clone();
                let list = list.clone();
                let group = group.clone();
                let attachments = Rc::clone(&attachments);
                let dirty = Rc::clone(&dirty);
                let mark_dirty = Rc::clone(&mark_dirty);
                let banner = banner.clone();
                let banner_action = Rc::clone(&banner_action);
                crate::background::spawn_result(
                    move || {
                        let bytes = STANDARD
                            .decode(encoded)
                            .map_err(|error| error.to_string())?;
                        if bytes.len() as u64 > MAX_ATTACHMENT_BYTES {
                            return Err(format!(
                                "The pasted image is larger than {}",
                                format::file_size(MAX_ATTACHMENT_BYTES as u32)
                            ));
                        }
                        Ok::<ComposeAttachment, String>(ComposeAttachment::inline_image(
                            name, mime, bytes,
                        ))
                    },
                    move |result| {
                        let attachment = match result {
                            Ok(Ok(attachment)) => attachment,
                            Ok(Err(error)) => {
                                banner.set_button_label(None::<&str>);
                                banner.set_title(&error);
                                banner.set_revealed(true);
                                return;
                            }
                            Err(failed) => {
                                banner.set_button_label(None::<&str>);
                                banner.set_title(&format!(
                                    "Could not read the pasted image: {}",
                                    failed.message
                                ));
                                banner.set_revealed(true);
                                return;
                            }
                        };
                        let Some(cid) = attachment.cid.clone() else {
                            return;
                        };
                        attachments.borrow_mut().push(attachment);
                        mark_dirty();
                        rebuild_attachments(
                            &list,
                            &group,
                            &attachments,
                            Some(Rc::clone(&dirty)),
                            Some(Rc::clone(&mark_dirty)),
                            banner.clone(),
                            Rc::clone(&banner_action),
                        );
                        let html = format!("<img src=\"cid:{cid}\" alt=\"pasted image\">");
                        let script = format!(
                            "__mailinInsert({});",
                            serde_json::to_string(&html).unwrap_or_else(|_| "\"\"".to_owned())
                        );
                        webview.evaluate_javascript(
                            &script,
                            None,
                            None,
                            None::<&gio::Cancellable>,
                            |_| {},
                        );
                    },
                );
            },
        );
    }

    // Files dropped onto the editor are attached just like files chosen with
    // the attach button.
    {
        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let mark_dirty = Rc::clone(&mark_dirty);
        let list = attachment_list.clone();
        let group = attachments_group.clone();
        let attachments = Rc::clone(&attachments);
        let dirty = Rc::clone(&dirty);
        let banner = banner.clone();
        let banner_action = Rc::clone(&banner_action);
        drop.connect_drop(move |_, value, _, _| {
            let Some(files) = value.get::<gdk::FileList>().ok() else {
                return false;
            };
            attach_files(
                files.files(),
                Rc::clone(&attachments),
                list.clone(),
                group.clone(),
                Rc::clone(&dirty),
                Rc::clone(&mark_dirty),
                banner.clone(),
                Rc::clone(&banner_action),
            );
            true
        });
        webview.add_controller(drop);
    }

    // E10: the Insert menu is one popover with three pages — the menu, the
    // template list and the contact picker — so the header keeps one button.
    let insert_popover = gtk::Popover::builder()
        .has_arrow(true)
        .position(gtk::PositionType::Bottom)
        .build();
    let insert_stack = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::SlideLeftRight)
        .build();
    insert_popover.set_child(Some(&insert_stack));
    insert_btn.set_popover(Some(&insert_popover));

    let menu_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .build();
    menu_list.add_css_class("boxed-list");
    let insert_menu_page = gtk::Box::new(gtk::Orientation::Vertical, 0);
    insert_menu_page.append(&menu_list);
    let template_row = insert_row("Template", "Insert a saved message template");
    let contact_row = insert_row("Contact", "Insert an address from your contacts");
    let signature_row = insert_row("Signature", "Insert your signature at the cursor");
    let attachment_row = insert_row("Attachment", "Attach files to this message");
    for row in [&template_row, &contact_row, &signature_row, &attachment_row] {
        menu_list.append(row);
    }

    let templates_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .build();
    templates_list.add_css_class("boxed-list");
    let (templates_page, templates_back) = insert_subpage("Templates", &templates_list);

    // Contact picker: a local, account-scoped search over the contacts the
    // store seeded from mail. Activating a row appends it to "To".
    let contacts_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
    contacts_box.set_margin_start(6);
    contacts_box.set_margin_end(6);
    contacts_box.set_margin_bottom(6);
    let contact_search = gtk::SearchEntry::builder()
        .placeholder_text("Search contacts")
        .build();
    contacts_box.append(&contact_search);
    let contact_results = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .build();
    contact_results.add_css_class("boxed-list");
    contacts_box.append(&contact_results);
    let (contacts_page, contacts_back) = insert_subpage("Contacts", &contacts_box);

    insert_stack.add_named(&insert_menu_page, Some("menu"));
    insert_stack.add_named(&templates_page, Some("templates"));
    insert_stack.add_named(&contacts_page, Some("contacts"));
    insert_stack.set_visible_child_name("menu");
    for back in [templates_back, contacts_back] {
        let stack = insert_stack.clone();
        back.connect_clicked(move |_| stack.set_visible_child_name("menu"));
    }

    let contact_generation = Rc::new(Cell::new(0u64));
    let run_contact_search: Rc<dyn Fn()> = {
        let app = Rc::clone(&app);
        let account_id = account.id;
        let results = contact_results.clone();
        let search = contact_search.clone();
        let generation = Rc::clone(&contact_generation);
        let to_row = to_row.clone();
        let popover = insert_popover.clone();
        Rc::new(move || {
            let query = search.text().to_string();
            let current = generation.get().wrapping_add(1);
            generation.set(current);
            let mailin = std::sync::Arc::clone(&app.mailin);
            let results = results.clone();
            let generation = Rc::clone(&generation);
            let to_row = to_row.clone();
            let popover = popover.clone();
            crate::background::spawn_result(
                move || {
                    mailin
                        .store()
                        .search_contacts(&account_id, &query, 20)
                        .unwrap_or_default()
                },
                move |result| {
                    if generation.get() != current {
                        return;
                    }
                    let Ok(contacts) = result else {
                        return;
                    };
                    while let Some(child) = results.first_child() {
                        results.remove(&child);
                    }
                    if contacts.is_empty() {
                        results.append(
                            &adw::ActionRow::builder()
                                .title("No matching contacts")
                                .build(),
                        );
                        return;
                    }
                    for contact in contacts {
                        let name = contact.display_name.trim();
                        let (title, subtitle) = if name.is_empty() {
                            (contact.email.clone(), String::new())
                        } else {
                            (name.to_owned(), contact.email.clone())
                        };
                        let row = adw::ActionRow::builder()
                            .title(&title)
                            .subtitle(&subtitle)
                            .activatable(true)
                            .build();
                        let email = contact.email.clone();
                        let to_row = to_row.clone();
                        let popover = popover.clone();
                        row.connect_activated(move |_| {
                            let current = to_row.text().to_string();
                            let new_text = if current.trim().is_empty() {
                                email.clone()
                            } else {
                                format!("{}, {}", current.trim().trim_end_matches(','), email)
                            };
                            to_row.set_text(&new_text);
                            popover.popdown();
                        });
                        results.append(&row);
                    }
                },
            );
        })
    };
    {
        let run_search = Rc::clone(&run_contact_search);
        contact_search.connect_search_changed(move |_| run_search());
    }
    {
        let stack = insert_stack.clone();
        let search = contact_search.clone();
        let run_search = Rc::clone(&run_contact_search);
        contact_row.connect_activated(move |_| {
            stack.set_visible_child_name("contacts");
            // Seed the list with the most-used contacts before typing.
            run_search();
            search.grab_focus();
        });
    }
    {
        let stack = insert_stack.clone();
        template_row.connect_activated(move |_| stack.set_visible_child_name("templates"));
    }
    {
        let webview = webview.clone();
        let mark_dirty = Rc::clone(&mark_dirty);
        let popover = insert_popover.clone();
        let signature_html = account.signature_html.clone();
        let signature = account.signature.clone();
        signature_row.connect_activated(move |_| {
            popover.popdown();
            let block = if signature_html.trim().is_empty() {
                let plain = mailin_core::compose::signature_block(&signature);
                if plain.is_empty() {
                    String::new()
                } else {
                    let escaped = mailin_core::html::escape(&plain).replace('\n', "<br>");
                    format!("<div class=\"mailin-signature\">{escaped}</div>")
                }
            } else {
                mailin_core::compose::signature_html_block(&signature_html)
            };
            if block.is_empty() {
                return;
            }
            mark_dirty();
            let script = format!(
                "__mailinInsert({});",
                serde_json::to_string(&format!("<br>{block}"))
                    .unwrap_or_else(|_| "\"\"".to_owned())
            );
            webview.evaluate_javascript(&script, None, None, None::<&gio::Cancellable>, |_| {});
        });
    }

    // Clone widgets for use in populate_templates closure
    let to_row_for_populate = to_row.clone();
    let cc_row_for_populate = cc_row.clone();
    let bcc_row_for_populate = bcc_row.clone();
    let subject_row_for_populate = subject_row.clone();
    let webview_for_populate = webview.clone();
    let window_for_populate = window.clone();
    let banner_for_populate = banner.clone();
    let banner_action_for_populate = Rc::clone(&banner_action);
    let toast_for_populate = Rc::clone(&compose_toast);

    // Populate templates list
    // The template list comes from the store: it is read on a worker and
    // the rows are added when they arrive. `templates_generation` discards
    // the rows of a list that was replaced by a newer one.
    let templates_generation = Rc::new(Cell::new(0u64));
    let populate_templates: Rc<dyn Fn()> = {
        let app = Rc::clone(&app);
        let templates_list = templates_list.clone();
        let insert_popover = insert_popover.clone();
        let mark_dirty = Rc::clone(&mark_dirty);
        let banner_action = Rc::clone(&banner_action_for_populate);
        let generation = Rc::clone(&templates_generation);
        let compose_toast = Rc::clone(&toast_for_populate);
        Rc::new(move || {
            while let Some(child) = templates_list.first_child() {
                templates_list.remove(&child);
            }
            // The "Save as template…" row is always available, even before
            // the stored templates arrive.
            let separator = gtk::Separator::new(gtk::Orientation::Horizontal);
            templates_list.append(&separator);
            let save_row = adw::ActionRow::builder().title("Save as template…").build();
            let _to_row = to_row_for_populate.clone();
            let _cc_row = cc_row_for_populate.clone();
            let _bcc_row = bcc_row_for_populate.clone();
            let subject_row = subject_row_for_populate.clone();
            let webview = webview_for_populate.clone();
            let app_for_save = Rc::clone(&app);
            let account_id = account.id;
            let insert_popover_for_save = insert_popover.clone();
            let banner = banner_for_populate.clone();
            let window = window_for_populate.clone();
            let compose_toast = Rc::clone(&compose_toast);
            save_row.connect_activated(move |_| {
                insert_popover_for_save.popdown();
                save_as_template_dialog(
                    &window,
                    &app_for_save,
                    account_id,
                    &subject_row,
                    &webview,
                    &banner,
                    &compose_toast,
                );
            });
            templates_list.append(&save_row);

            // A newer population supersedes this one.
            let current = generation.get().wrapping_add(1);
            generation.set(current);
            let mailin = std::sync::Arc::clone(&app.mailin);
            let templates_list = templates_list.clone();
            let insert_popover = insert_popover.clone();
            let to_row_for_populate = to_row_for_populate.clone();
            let cc_row_for_populate = cc_row_for_populate.clone();
            let bcc_row_for_populate = bcc_row_for_populate.clone();
            let subject_row_for_populate = subject_row_for_populate.clone();
            let webview_for_populate = webview_for_populate.clone();
            let window_for_populate = window_for_populate.clone();
            let banner_for_populate = banner_for_populate.clone();
            let banner_action = Rc::clone(&banner_action);
            let mark_dirty = Rc::clone(&mark_dirty);
            let generation = Rc::clone(&generation);
            crate::background::spawn_result(
                move || {
                    mailin
                        .store()
                        .list_templates(&account_id)
                        .unwrap_or_default()
                },
                move |result| {
                    let Ok(templates) = result else {
                        return;
                    };
                    if generation.get() != current {
                        // The list was replaced while the store was read.
                        return;
                    }
                    if templates.is_empty() {
                        let empty_row = adw::ActionRow::builder()
                            .title("No templates yet")
                            .subtitle("Create templates from the account settings")
                            .activatable(false)
                            .build();
                        empty_row.add_css_class("dim-label");
                        templates_list.insert(&empty_row, 0);
                        return;
                    }
                    let mut rows: Vec<gtk::Widget> = Vec::with_capacity(templates.len());
                    for template in templates {
                        let row = adw::ActionRow::builder()
                            .title(&template.name)
                            .subtitle(&template.subject)
                            .activatable(true)
                            .build();
                        let template_clone = template.clone();
                        let to_row = to_row_for_populate.clone();
                        let cc_row = cc_row_for_populate.clone();
                        let bcc_row = bcc_row_for_populate.clone();
                        let subject_row = subject_row_for_populate.clone();
                        let webview = webview_for_populate.clone();
                        let window = window_for_populate.clone();
                        let insert_popover = insert_popover.clone();
                        let banner = banner_for_populate.clone();
                        let banner_action = Rc::clone(&banner_action);
                        let mark_dirty = Rc::clone(&mark_dirty);
                        row.connect_activated(move |_| {
                            let vars = std::collections::HashMap::new();
                            let base_draft = template_draft(&template_clone, &vars);
                            let has_placeholders = base_draft.subject.contains("{{")
                                || base_draft.body.contains("{{");

                            let to_row = to_row.clone();
                            let cc_row = cc_row.clone();
                            let bcc_row = bcc_row.clone();
                            let subject_row = subject_row.clone();
                            let webview = webview.clone();
                            let insert_popover = insert_popover.clone();
                            let banner = banner.clone();
                            let banner_action = Rc::clone(&banner_action);
                            let mark_dirty = Rc::clone(&mark_dirty);

                            let apply_draft =
                                Rc::new(move |draft: OutgoingMessage, removed: bool| {
                                    // Only prefill empty fields
                                    if to_row.text().is_empty() {
                                        to_row.set_text(&draft.to);
                                    }
                                    if cc_row.text().is_empty() {
                                        cc_row.set_text(&draft.cc);
                                    }
                                    if bcc_row.text().is_empty() {
                                        bcc_row.set_text(&draft.bcc);
                                    }
                                    if subject_row.text().is_empty() {
                                        subject_row.set_text(&draft.subject);
                                    }
                                    let draft_body = draft.body.clone();
                                    let webview_inner = webview.clone();
                                    webview.evaluate_javascript(
                                        "document.body.innerText",
                                        None,
                                        None,
                                        None::<&gio::Cancellable>,
                                        move |result| {
                                            let current_body = result
                                                .map(|value| jsc_string(&value))
                                                .unwrap_or_default();
                                            if !current_body.trim().is_empty() {
                                                return;
                                            }
                                            let draft_body = draft_body.clone();
                                            let webview_outer = webview_inner.clone();
                                            webview_inner.evaluate_javascript(
                                                "document.body.innerHTML",
                                                None,
                                                None,
                                                None::<&gio::Cancellable>,
                                                move |result| {
                                                    let current_html = result
                                                        .map(|value| jsc_string(&value))
                                                        .unwrap_or_default();
                                                    if current_html.trim().is_empty() {
                                                        let draft_body =
                                                            sanitize_html(&draft_body);
                                                        webview_outer.evaluate_javascript(
                                                            &format!(
                                                                "document.body.innerHTML = {}",
                                                                serde_json::to_string(&draft_body)
                                                                    .unwrap_or_else(|_| "\"\"".to_owned())
                                                            ),
                                                            None,
                                                            None,
                                                            None::<&gio::Cancellable>,
                                                            |_| {},
                                                        );
                                                    }
                                                },
                                            );
                                        },
                                    );
                                    mark_dirty();
                                    insert_popover.popdown();
                                    banner_action.set(0);
                                    banner.set_button_label(None::<&str>);
                                    banner.set_title(if removed {
                                        "Template applied (placeholders removed)"
                                    } else if has_placeholders {
                                        "Template applied — replace {{…}} placeholders before sending"
                                    } else {
                                        "Template applied"
                                    });
                                    banner.set_revealed(true);
                                });

                            if !has_placeholders {
                                apply_draft(base_draft, false);
                                return;
                            }

                            let dialog = adw::AlertDialog::builder()
                                .heading("Template placeholders")
                                .body("This template contains {{…}} placeholders. Insert them as-is and replace them before sending, or remove them now?")
                                .build();
                            dialog.add_response("cancel", "Cancel");
                            dialog.add_response("keep", "Insert as-is");
                            dialog.add_response("strip", "Remove placeholders");
                            dialog.set_response_appearance(
                                "strip",
                                adw::ResponseAppearance::Suggested,
                            );
                            dialog.set_default_response(Some("strip"));
                            dialog.set_close_response("cancel");
                            let apply_keep = Rc::clone(&apply_draft);
                            let apply_strip = Rc::clone(&apply_draft);
                            dialog.choose(
                                Some(&window),
                                None::<&gio::Cancellable>,
                                move |response| {
                                    match response.as_str() {
                                        "keep" => apply_keep(base_draft, false),
                                        "strip" => {
                                            let mut draft = base_draft;
                                            draft.subject =
                                                strip_template_placeholders(&draft.subject);
                                            draft.body = strip_template_placeholders(&draft.body);
                                            apply_strip(draft, true);
                                        }
                                        _ => {}
                                    }
                                },
                            );
                        });
                        rows.push(row.upcast());
                    }
                    // The rows go above the separator that precedes the
                    // "Save as template…" entry.
                    for (index, row) in rows.iter().enumerate() {
                        templates_list.insert(row, index as i32);
                    }
                },
            );
        })
    };
    // Re-populate every time the menu opens so a template saved during this
    // session (or from elsewhere) appears without reopening the composer. The
    // menu always opens on its first page.
    insert_popover.connect_show({
        let populate = Rc::clone(&populate_templates);
        let stack = insert_stack.clone();
        move |_| {
            stack.set_visible_child_name("menu");
            populate();
        }
    });
    insert_popover.set_autohide(true);

    // Contact autocomplete for recipient fields
    let setup_autocomplete = {
        let app = Rc::clone(&app);
        let account_id = account.id;
        move |entry_row: &adw::EntryRow| {
            let popover = gtk::Popover::builder()
                .has_arrow(true)
                .position(gtk::PositionType::Bottom)
                .build();
            let list_box = gtk::ListBox::builder()
                .selection_mode(gtk::SelectionMode::Single)
                .build();
            list_box.add_css_class("boxed-list");
            popover.set_child(Some(&list_box));
            entry_row.add_controller(gtk::EventControllerKey::new());
            // We'll use a key controller on the entry itself
            let entry = entry_row.clone();
            let popover_clone = popover.clone();
            let list_box_clone = list_box.clone();
            let app = Rc::clone(&app);
            let account_id = account_id;

            // Store the popover as data on the entry for later access
            let popover_ref = Rc::new(RefCell::new(Some(popover_clone)));
            let list_box_ref = Rc::new(RefCell::new(Some(list_box_clone)));

            // Connect to entry changes to show/filter suggestions. The
            // contact search is debounced: each keystroke cancels the
            // pending timer and re-arms it, so the store query only runs
            // once typing pauses. The generation counter still discards
            // results from searches that a later keystroke made obsolete.
            let debounce_source: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
            // Set by suggestion activation so the programmatic `set_text`
            // does not re-run the search and re-pop the popover.
            let suppress_search: Rc<Cell<bool>> = Rc::new(Cell::new(false));
            entry.connect_changed({
                let entry = entry.clone();
                let popover_ref = Rc::clone(&popover_ref);
                let list_box_ref = Rc::clone(&list_box_ref);
                let app = Rc::clone(&app);
                let search_generation = Rc::new(Cell::new(0u64));
                let debounce_source = Rc::clone(&debounce_source);
                let suppress_search = Rc::clone(&suppress_search);
                move |_| {
                    if suppress_search.replace(false) {
                        // A suggestion was picked: do not re-trigger the search.
                        return;
                    }
                    let full_text = entry.text();
                    let query = mailin_core::compose::active_recipient_token(&full_text);
                    if let Some(source) = debounce_source.borrow_mut().take() {
                        source.remove();
                    }
                    if query.is_empty() {
                        if let Some(p) = popover_ref.borrow().as_ref() {
                            p.popdown();
                        }
                        return;
                    }

                    let entry = entry.clone();
                    let popover_ref = Rc::clone(&popover_ref);
                    let list_box_ref = Rc::clone(&list_box_ref);
                    let app = Rc::clone(&app);
                    let search_generation = Rc::clone(&search_generation);
                    let suppress_search = Rc::clone(&suppress_search);
                    let account_id = account_id;
                    let source = glib::timeout_add_local_once(
                        std::time::Duration::from_millis(150),
                        move || {
                            // Read the text at fire time, not at keystroke time.
                            let full_text = entry.text();
                            let query = mailin_core::compose::active_recipient_token(&full_text);
                            if query.is_empty() {
                                return;
                            }
                            let generation = search_generation.get().wrapping_add(1);
                            search_generation.set(generation);
                            let mailin = std::sync::Arc::clone(&app.mailin);
                            let query = query.to_owned();
                            let entry = entry.clone();
                            let popover_ref = Rc::clone(&popover_ref);
                            let list_box_ref = Rc::clone(&list_box_ref);
                            let search_generation = Rc::clone(&search_generation);
                            let suppress_search = Rc::clone(&suppress_search);
                            crate::background::spawn_result(
                                move || {
                                    mailin
                                        .store()
                                        .search_contacts(&account_id, &query, 10)
                                        .unwrap_or_default()
                                },
                                move |result| {
                                    if !entry.has_focus() {
                                        // The user moved on; never pop the popover up
                                        // for a result they are no longer looking at.
                                        return;
                                    }
                                    let contacts = match result {
                                        Ok(contacts) => contacts,
                                        Err(failed) => {
                                            tracing::warn!(
                                                "the contact search worker failed: {}",
                                                failed.message
                                            );
                                            return;
                                        }
                                    };
                                    if search_generation.get() != generation {
                                        // The query changed while the search ran.
                                        return;
                                    }
                                    // Clear list
                                    if let Some(list) = list_box_ref.borrow().as_ref() {
                                        while let Some(child) = list.first_child() {
                                            list.remove(&child);
                                        }
                                        if contacts.is_empty() {
                                            if let Some(p) = popover_ref.borrow().as_ref() {
                                                p.popdown();
                                            }
                                        } else {
                                            for contact in contacts {
                                                let row = adw::ActionRow::builder()
                                                    .title(&contact.email)
                                                    .subtitle(if contact.display_name.is_empty() {
                                                        ""
                                                    } else {
                                                        &contact.display_name
                                                    })
                                                    .activatable(true)
                                                    .build();
                                                let email = contact.email.clone();
                                                let entry = entry.clone();
                                                let popover_ref = Rc::clone(&popover_ref);
                                                let suppress_search = Rc::clone(&suppress_search);
                                                row.connect_activated({
                                                    let email = email.clone();
                                                    let entry = entry.clone();
                                                    let popover_ref = Rc::clone(&popover_ref);
                                                    let suppress_search =
                                                        Rc::clone(&suppress_search);
                                                    move |_| {
                                                        // Setting the entry text is
                                                        // programmatic: it must not
                                                        // re-run the search popover.
                                                        suppress_search.set(true);
                                                        // Replace only the active token,
                                                        // preserving earlier recipients and
                                                        // the separator style.
                                                        let current = entry.text();
                                                        let new_text =
                                                            mailin_core::compose::complete_active_recipient(
                                                                &current, &email,
                                                            );
                                                        entry.set_text(&new_text);
                                                        if let Some(p) =
                                                            popover_ref.borrow().as_ref()
                                                        {
                                                            p.popdown();
                                                        }
                                                    }
                                                });
                                                if let Some(list) = list_box_ref.borrow().as_ref() {
                                                    list.append(&row);
                                                }
                                            }
                                            // Position popover under the entry
                                            if let Some(p) = popover_ref.borrow().as_ref() {
                                                p.set_pointing_to(Some(&gtk::gdk::Rectangle::new(
                                                    0,
                                                    entry.height(),
                                                    entry.width(),
                                                    1,
                                                )));
                                                p.popup();
                                            }
                                        }
                                    }
                                },
                            );
                        },
                    );
                    *debounce_source.borrow_mut() = Some(source);
                }
            });

            // Close the popover when the entry loses focus. The popdown is
            // deferred so a click on a suggestion row activates it first.
            let focus_controller = gtk::EventControllerFocus::new();
            {
                let popover_ref = Rc::clone(&popover_ref);
                let debounce_source = Rc::clone(&debounce_source);
                let entry = entry.clone();
                focus_controller.connect_leave(move |_| {
                    if let Some(source) = debounce_source.borrow_mut().take() {
                        source.remove();
                    }
                    let popover_ref = Rc::clone(&popover_ref);
                    let entry = entry.clone();
                    glib::timeout_add_local_once(
                        std::time::Duration::from_millis(100),
                        move || {
                            if entry.has_focus() {
                                return;
                            }
                            if let Some(p) = popover_ref.borrow().as_ref() {
                                p.popdown();
                            }
                        },
                    );
                });
            }
            entry.add_controller(focus_controller);

            // Handle key events for navigation
            let key_controller = gtk::EventControllerKey::new();
            let _entry_for_keys = entry.clone();
            let list_box_for_keys = Rc::clone(&list_box_ref);
            let popover_for_keys = Rc::clone(&popover_ref);
            key_controller.connect_key_pressed(move |_, key, _, _| {
                if let (Some(list), Some(popover)) = (
                    list_box_for_keys.borrow().as_ref(),
                    popover_for_keys.borrow().as_ref(),
                ) {
                    match key {
                        gtk::gdk::Key::Escape => {
                            popover.popdown();
                            return glib::Propagation::Stop;
                        }
                        gtk::gdk::Key::Up | gtk::gdk::Key::Down => {
                            let selected = list.selected_row();
                            let children: Vec<_> = list
                                .observe_children()
                                .snapshot()
                                .iter()
                                .filter_map(|o| o.downcast_ref::<gtk::ListBoxRow>().cloned())
                                .collect();
                            if children.is_empty() {
                                return glib::Propagation::Proceed;
                            }
                            let current_idx = selected
                                .as_ref()
                                .and_then(|r| {
                                    children.iter().position(|c| {
                                        c.upcast_ref::<glib::Object>()
                                            == r.upcast_ref::<glib::Object>()
                                    })
                                })
                                .unwrap_or(0);
                            let new_idx = match key {
                                gtk::gdk::Key::Up => current_idx.saturating_sub(1),
                                gtk::gdk::Key::Down => (current_idx + 1).min(children.len() - 1),
                                _ => current_idx,
                            };
                            list.select_row(Some(&children[new_idx]));
                            return glib::Propagation::Stop;
                        }
                        gtk::gdk::Key::Return => {
                            if let Some(row) = list.selected_row() {
                                row.emit_by_name::<()>("activated", &[]);
                                return glib::Propagation::Stop;
                            }
                        }
                        _ => {}
                    }
                }
                glib::Propagation::Proceed
            });
            entry.add_controller(key_controller);
        }
    };

    setup_autocomplete(&to_row);
    setup_autocomplete(&cc_row);
    setup_autocomplete(&bcc_row);

    rebuild_attachments(
        &attachment_list,
        &attachments_group,
        &attachments,
        Some(Rc::clone(&dirty)),
        Some(Rc::clone(&mark_dirty)),
        banner.clone(),
        Rc::clone(&banner_action),
    );

    // Drafts are server-side messages whose Message-ID acts as the identity
    // for replacing an earlier auto-save.
    let draft_key = Rc::new(RefCell::new(
        draft
            .draft_key
            .clone()
            .unwrap_or_else(|| new_draft_key(&account.email)),
    ));
    let closed = Rc::new(Cell::new(false));
    let sent = Rc::new(Cell::new(false));

    // `snapshot` gathers the composer state asynchronously. The body extraction
    // runs JavaScript in the WebView, whose result callback is delivered on the
    // GTK main loop. Blocking that thread with `recv_timeout` would deadlock the
    // result it waits for, so instead we query and invoke a callback once the
    // results are in.
    let snapshot: SnapshotFn = {
        let account = account.clone();
        let draft_key = Rc::clone(&draft_key);
        let to_row = to_row.clone();
        let cc_row = cc_row.clone();
        let bcc_row = bcc_row.clone();
        let subject_row = subject_row.clone();
        let webview = webview.clone();
        let attachments = Rc::clone(&attachments);
        let in_reply_to = draft.in_reply_to.clone();
        let references = draft.references.clone();
        let is_html = Rc::clone(&is_html_mode);
        Rc::new(move |callback: Box<dyn FnOnce(SnapshotResult)>| {
            let html_enabled = is_html.get();
            // Fields that can be read synchronously.
            let to = to_row.text().to_string();
            let cc = cc_row.text().to_string();
            let bcc = bcc_row.text().to_string();
            let subject = subject_row.text().to_string();
            let draft = draft_key.borrow().clone();
            let attachment_list = attachments.borrow().clone();
            let from_name = account.display_name.clone();
            let from_addr = account.email.clone();
            let in_reply_to = in_reply_to.clone();
            let references = references.clone();

            // Shared results from the two JS queries. Whichever of the two
            // callbacks completes last invokes the user callback.
            let html_result = Rc::new(RefCell::new(None::<String>));
            let text_result = Rc::new(RefCell::new(None::<String>));
            let remaining = Rc::new(Cell::new(if html_enabled { 2 } else { 1 }));
            // `FnOnce` cannot be cloned, so share it behind a slot that is
            // taken exactly once when both queries have completed.
            let callback: SnapshotCallback = Rc::new(RefCell::new(Some(callback)));
            // Set when a JS evaluation fails; propagated to the callback so a
            // capture failure is not silently sent/saved as an empty body.
            let capture_error = Rc::new(RefCell::new(None::<String>));

            let finish: Rc<dyn Fn()> = {
                let html_result = Rc::clone(&html_result);
                let text_result = Rc::clone(&text_result);
                let remaining = Rc::clone(&remaining);
                let callback = Rc::clone(&callback);
                let capture_error = Rc::clone(&capture_error);
                Rc::new(move || {
                    remaining.set(remaining.get() - 1);
                    if remaining.get() > 0 {
                        return;
                    }
                    let Some(callback) = callback.borrow_mut().take() else {
                        return;
                    };
                    if let Some(error) = capture_error.borrow().clone() {
                        callback(Err(error));
                        return;
                    }
                    let html_body = html_result.borrow().clone();
                    let text_body = text_result.borrow().clone().unwrap_or_default();
                    let html_body = if html_enabled {
                        let html = html_body.unwrap_or_default();
                        Some(prune_unresolved_cid_images(&html, &attachment_list))
                    } else {
                        None
                    };
                    callback(Ok(OutgoingMessage {
                        from_name: from_name.clone(),
                        from_addr: from_addr.clone(),
                        to: to.clone(),
                        cc: cc.clone(),
                        bcc: bcc.clone(),
                        subject: subject.clone(),
                        body: text_body,
                        html_body,
                        in_reply_to: in_reply_to.clone(),
                        references: references.clone(),
                        draft_key: Some(draft.clone()),
                        attachments: attachment_list.clone(),
                    }));
                })
            };

            // Plain-text mirror is always captured (used when HTML mode is off
            // and as the text alternative when it is on).
            {
                let finish = Rc::clone(&finish);
                let text_result = Rc::clone(&text_result);
                let capture_error = Rc::clone(&capture_error);
                webview.evaluate_javascript(
                    "document.body.innerText",
                    None,
                    None,
                    None::<&gio::Cancellable>,
                    move |result| {
                        match result {
                            Ok(value) => *text_result.borrow_mut() = Some(jsc_string(&value)),
                            Err(error) => {
                                *capture_error.borrow_mut() =
                                    Some(format!("reading the message body failed: {error}"))
                            }
                        }
                        finish();
                    },
                );
            }

            if html_enabled {
                let finish = Rc::clone(&finish);
                let html_result = Rc::clone(&html_result);
                let capture_error = Rc::clone(&capture_error);
                webview.evaluate_javascript(
                    "document.body.innerHTML",
                    None,
                    None,
                    None::<&gio::Cancellable>,
                    move |result| {
                        match result {
                            Ok(value) => *html_result.borrow_mut() = Some(jsc_string(&value)),
                            Err(error) => {
                                *capture_error.borrow_mut() =
                                    Some(format!("reading the message body failed: {error}"))
                            }
                        }
                        finish();
                    },
                );
            }
        })
    };

    let save_draft: Rc<dyn Fn(bool)> = {
        let snapshot = Rc::clone(&snapshot);
        let dirty = Rc::clone(&dirty);
        let app = Rc::clone(&app);
        let account_id = account.id;
        let banner = banner.clone();
        let banner_action = Rc::clone(&banner_action);
        let mark_clean = Rc::clone(&mark_clean);
        let mark_dirty = Rc::clone(&mark_dirty);
        let generation = Rc::clone(&dirty_generation);
        let compose_toast = Rc::clone(&compose_toast);
        Rc::new(move |force: bool| {
            if !force && !dirty.get() {
                return;
            }
            // Remember which revision this save captures.
            let captured = generation.get();
            let app = Rc::clone(&app);
            let banner = banner.clone();
            let banner_action = Rc::clone(&banner_action);
            let mark_clean = Rc::clone(&mark_clean);
            let mark_dirty = Rc::clone(&mark_dirty);
            let generation = Rc::clone(&generation);
            let compose_toast = Rc::clone(&compose_toast);
            snapshot(Box::new(move |result| match result {
                Ok(outgoing) => {
                    // Building the draft encodes the body and every
                    // attachment: the auto-save runs every 30 seconds, so the
                    // encoding must not happen on the UI thread.
                    crate::background::spawn_result(
                        move || {
                            let draft =
                                outgoing.build_draft().map_err(|error| error.to_string())?;
                            Ok::<_, String>((draft, outgoing))
                        },
                        move |result| match result {
                            Ok(Ok((_, outgoing))) => {
                                app.engine.save_draft(account_id, outgoing);
                                // M4-E: the title drops the dirty marker once the draft
                                // is stored — but only when nothing changed meanwhile.
                                if generation.get() == captured {
                                    mark_clean();
                                }
                                // E9: keep a send failure (or the no-subject
                                // warning) on screen; the 30-second auto-save
                                // must not replace an action the user still has
                                // to take.
                                if !matches!(banner_action.get(), 3 | 4) || !banner.is_revealed() {
                                    // Transient confirmation: a toast, not a
                                    // banner (GNOME HIG feedback patterns).
                                    let saved_title = format!("Draft saved {}", now_hh_mm())
                                        .trim_end()
                                        .to_owned();
                                    compose_toast(&saved_title);
                                }
                            }
                            Ok(Err(error)) => {
                                banner_action.set(0);
                                banner.set_button_label(None::<&str>);
                                banner.set_title(&format!("Could not save the draft: {error}"));
                                banner.set_revealed(true);
                                mark_dirty();
                            }
                            Err(failed) => {
                                banner_action.set(0);
                                banner.set_button_label(None::<&str>);
                                banner.set_title(&format!(
                                    "Could not save the draft: {}",
                                    failed.message
                                ));
                                banner.set_revealed(true);
                                mark_dirty();
                            }
                        },
                    );
                }
                // The body could not be read from the WebView: skip this save
                // instead of writing an empty body over the draft, and keep
                // the composer marked dirty.
                Err(error) => {
                    banner_action.set(0);
                    banner.set_button_label(None::<&str>);
                    banner.set_title(&format!("Could not save the draft: {error}"));
                    banner.set_revealed(true);
                    mark_dirty();
                }
            }));
        })
    };

    save.connect_clicked({
        let save_draft = Rc::clone(&save_draft);
        move |_| save_draft(true)
    });

    // Ctrl+S saves the draft (M4-E).
    {
        let save_draft = Rc::clone(&save_draft);
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(move |_, key, _, state| {
            if state.contains(gdk::ModifierType::CONTROL_MASK) && key == gdk::Key::s {
                save_draft(true);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        window.add_controller(keys);
    }

    // E14: Escape closes the composer through the same guarded path as the
    // window close button, so the unsaved-draft prompt still appears. Child
    // popovers handle their own Escape first.
    {
        let keys = gtk::EventControllerKey::new();
        let window_for_escape = window.clone();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                window_for_escape.close();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        window.add_controller(keys);
    }

    // Auto-save while the composer is open. The timeout is cancelled on close.
    {
        let save_draft = Rc::clone(&save_draft);
        let closed = Rc::clone(&closed);
        glib::timeout_add_seconds_local(30, move || {
            if closed.get() {
                return glib::ControlFlow::Break;
            }
            save_draft(false);
            glib::ControlFlow::Continue
        });
    }

    window.connect_close_request({
        let window = window.clone();
        let app = Rc::clone(&app);
        let account_id = account.id;
        let save_draft = Rc::clone(&save_draft);
        let dirty = Rc::clone(&dirty);
        let closed = Rc::clone(&closed);
        let sent = Rc::clone(&sent);
        let on_closed = Rc::clone(&on_closed);
        let draft_key = Rc::clone(&draft_key);
        let confirming = Rc::new(Cell::new(false));
        move |_| {
            if closed.get() || sent.get() {
                if !sent.get() {
                    on_closed(dirty.get());
                }
                closed.set(true);
                return glib::Propagation::Proceed;
            }
            if !dirty.get() {
                on_closed(false);
                closed.set(true);
                return glib::Propagation::Proceed;
            }
            if confirming.replace(true) {
                return glib::Propagation::Stop;
            }
            // M4-E: offer discard, save, and cancel for dirty composers.
            let dialog = adw::AlertDialog::builder()
                .heading("Save draft?")
                .body("This message has unsaved changes.")
                .build();
            dialog.add_response("cancel", "Cancel");
            dialog.add_response("discard", "Discard");
            dialog.add_response("save", "Save");
            dialog.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
            dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
            dialog.set_default_response(Some("save"));
            dialog.set_close_response("cancel");
            let window_c = window.clone();
            let app_c = Rc::clone(&app);
            let save_draft_c = Rc::clone(&save_draft);
            let closed_c = Rc::clone(&closed);
            let on_closed_c = Rc::clone(&on_closed);
            let draft_key_c = Rc::clone(&draft_key);
            let confirming_c = Rc::clone(&confirming);
            dialog.choose(Some(&window), None::<&gio::Cancellable>, move |response| {
                confirming_c.set(false);
                match response.as_str() {
                    "save" => {
                        save_draft_c(true);
                        on_closed_c(true);
                        closed_c.set(true);
                        window_c.close();
                    }
                    "discard" => {
                        let key = draft_key_c.borrow().clone();
                        app_c.engine.discard_draft(account_id, key);
                        on_closed_c(false);
                        closed_c.set(true);
                        window_c.close();
                    }
                    _ => {}
                }
            });
            glib::Propagation::Stop
        }
    });

    let picker_window = window.clone();
    let picker_list = attachment_list.clone();
    let picker_group = attachments_group.clone();
    let picker_attachments = Rc::clone(&attachments);
    let picker_banner = banner.clone();
    let picker_banner_action = Rc::clone(&banner_action);
    let picker_dirty = Rc::clone(&dirty);
    let mark_dirty_for_picker = Rc::clone(&mark_dirty);
    let pick_attachments: Rc<dyn Fn()> = Rc::new(move || {
        let dialog = gtk::FileDialog::builder().title("Attach files").build();
        let list = picker_list.clone();
        let group = picker_group.clone();
        let attachments = Rc::clone(&picker_attachments);
        let banner = picker_banner.clone();
        let banner_action = Rc::clone(&picker_banner_action);
        let dirty = Rc::clone(&picker_dirty);
        let mark_dirty_for_picker = Rc::clone(&mark_dirty_for_picker);
        dialog.open_multiple(
            Some(&picker_window),
            None::<&gio::Cancellable>,
            move |result| {
                let Ok(files) = result else { return };
                let mut picked = Vec::new();
                for index in 0..files.n_items() {
                    let Some(file) = files
                        .item(index)
                        .and_then(|object| object.downcast::<gio::File>().ok())
                    else {
                        continue;
                    };
                    picked.push(file);
                }
                attach_files(
                    picked,
                    Rc::clone(&attachments),
                    list.clone(),
                    group.clone(),
                    Rc::clone(&dirty),
                    Rc::clone(&mark_dirty_for_picker),
                    banner.clone(),
                    Rc::clone(&banner_action),
                );
            },
        );
    });
    // E10: the Insert menu's "Attachment" row replaces the header attach icon.
    {
        let pick = Rc::clone(&pick_attachments);
        attachment_row.connect_activated(move |_| pick());
    }

    // E8/E9: the send action is reusable so the banner can offer Retry after a
    // failure, or "Send without subject" after the empty-subject warning.
    let do_send: SendAction = {
        let app = Rc::clone(&app);
        let send_for_click = send.clone();
        let snapshot = Rc::clone(&snapshot);
        let banner = banner.clone();
        let banner_action = Rc::clone(&banner_action);
        let send_key = Rc::clone(&draft_key);
        let send_sent = Rc::clone(&sent);
        let send_closed = Rc::clone(&closed);
        let send_encrypt = Rc::clone(&pgp_encrypt);
        let send_sign = Rc::clone(&pgp_sign);
        let close_window = window.clone();
        let on_sent = on_sent.clone();
        let account_id = account.id;
        let to_row = to_row.clone();
        let cc_row = cc_row.clone();
        let bcc_row = bcc_row.clone();
        let subject_row = subject_row.clone();
        Rc::new(move |ignore_subject: bool| {
            // E8: reject malformed recipients before touching the network.
            let mut recipients_ok = true;
            for row in [&to_row, &cc_row, &bcc_row] {
                recipients_ok &= validate_recipient_row(row);
            }
            if !recipients_ok {
                banner.set_button_label(None::<&str>);
                banner_action.set(0);
                banner.set_title("Check the highlighted recipient addresses before sending.");
                banner.set_revealed(true);
                return;
            }
            // E8: a missing subject warns instead of blocking; the banner button
            // re-runs the send with the warning acknowledged.
            if !ignore_subject && subject_row.text().trim().is_empty() {
                banner.set_title("This message has no subject. Send it without one?");
                banner.set_button_label(Some("Send without subject"));
                banner_action.set(4);
                banner.set_revealed(true);
                return;
            }

            banner.set_button_label(None::<&str>);
            banner_action.set(0);
            banner.set_revealed(false);
            send_for_click.set_sensitive(false);
            let send_for_report = send_for_click.clone();
            let banner = banner.clone();
            let banner_action = Rc::clone(&banner_action);
            let send_key = Rc::clone(&send_key);
            let send_sent = Rc::clone(&send_sent);
            let send_closed = Rc::clone(&send_closed);
            let send_encrypt = Rc::clone(&send_encrypt);
            let send_sign = Rc::clone(&send_sign);
            let close_window = close_window.clone();
            let on_sent = on_sent.clone();
            let app = Rc::clone(&app);
            snapshot(Box::new(move |result| {
                let outgoing = match result {
                    Ok(outgoing) => outgoing,
                    // The body could not be read from the WebView: do not send a
                    // message whose content was never captured.
                    Err(error) => {
                        banner.set_title(&format!("Could not send: {error}"));
                        banner.set_button_label(Some("Retry"));
                        banner_action.set(3);
                        banner.set_revealed(true);
                        send_for_report.set_sensitive(true);
                        return;
                    }
                };
                // Envelope validation only covers sender and recipients; reject
                // an empty body here instead of silently sending it. A message
                // carrying attachments is still valid (E8).
                if outgoing.body.trim().is_empty()
                    && outgoing
                        .html_body
                        .as_deref()
                        .is_none_or(|html| html.trim().is_empty())
                    && outgoing.attachments.is_empty()
                {
                    banner.set_button_label(None::<&str>);
                    banner_action.set(0);
                    banner.set_title("The message body is empty");
                    banner.set_revealed(true);
                    send_for_report.set_sensitive(true);
                    return;
                }
                let pgp = PgpOptions {
                    encrypt: send_encrypt.get(),
                    sign: send_sign.get(),
                };
                // Building the message base64-encodes the body and every
                // attachment, the PGP step encrypts or signs it, and storing it
                // writes the whole raw message to the outbox: all of that runs on
                // a background thread so the composer stays responsive.
                let mailin = std::sync::Arc::clone(&app.mailin);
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
                            // The message is queued: wake the sender so it does
                            // not wait for its next poll.
                            app.engine.wake_outbox();
                            let key = send_key.borrow().clone();
                            if !key.is_empty() {
                                app.engine.discard_draft(account_id, key);
                            }
                            send_sent.set(true);
                            send_closed.set(true);
                            on_sent();
                            close_window.close();
                        }
                        Ok(Err(error)) => {
                            banner.set_title(&format!("Could not queue the message: {error}"));
                            banner.set_button_label(Some("Retry"));
                            banner_action.set(3);
                            banner.set_revealed(true);
                            send_for_report.set_sensitive(true);
                        }
                        Err(failed) => {
                            banner.set_title(&format!("Could not send: {}", failed.message));
                            banner.set_button_label(Some("Retry"));
                            banner_action.set(3);
                            banner.set_revealed(true);
                            send_for_report.set_sensitive(true);
                        }
                    },
                );
            }));
        })
    };
    *send_action.borrow_mut() = Some(Rc::clone(&do_send));
    send.connect_clicked(move |_| do_send(false));

    // Ctrl+Enter sends from anywhere in the composer.
    let controller = gtk::EventControllerKey::new();
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);
    let send_for_key = send.clone();
    controller.connect_key_pressed(move |_, key, _, state| {
        let control = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
        if control && matches!(key, gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter) {
            send_for_key.emit_clicked();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    window.add_controller(controller);

    to_row.grab_focus();
    window.present();
    Some(window)
}

/// Read the picked or dropped files on a background thread and add them to
/// the attachment list.
///
/// Reading a file moves its whole content into memory (up to 50 MB per
/// file), so it must not run on the UI thread.
#[allow(clippy::too_many_arguments)]
fn attach_files(
    files: Vec<gio::File>,
    attachments: Rc<RefCell<Vec<ComposeAttachment>>>,
    list: gtk::ListBox,
    group: adw::PreferencesGroup,
    dirty: Rc<Cell<bool>>,
    mark_dirty: Rc<dyn Fn()>,
    banner: adw::Banner,
    banner_action: Rc<Cell<u8>>,
) {
    crate::background::spawn_result(
        move || {
            let mut loaded = Vec::new();
            let mut failed = None;
            for file in &files {
                match load_attachment(file) {
                    Ok(attachment) => loaded.push(attachment),
                    Err(message) => failed = Some(message),
                }
            }
            (loaded, failed)
        },
        move |result| {
            let (loaded, failed) = match result {
                Ok(value) => value,
                Err(failed) => {
                    banner.set_button_label(None::<&str>);
                    banner.set_title(&format!("Could not read the files: {}", failed.message));
                    banner.set_revealed(true);
                    return;
                }
            };
            if !loaded.is_empty() {
                attachments.borrow_mut().extend(loaded);
                mark_dirty();
            }
            if let Some(message) = failed {
                banner.set_button_label(None::<&str>);
                banner.set_title(&message);
                banner.set_revealed(true);
            }
            rebuild_attachments(
                &list,
                &group,
                &attachments,
                Some(Rc::clone(&dirty)),
                Some(Rc::clone(&mark_dirty)),
                banner.clone(),
                Rc::clone(&banner_action),
            );
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn rebuild_attachments(
    list: &gtk::ListBox,
    group: &adw::PreferencesGroup,
    attachments: &Rc<RefCell<Vec<ComposeAttachment>>>,
    dirty: Option<Rc<Cell<bool>>>,
    mark_dirty: Option<Rc<dyn Fn()>>,
    banner: adw::Banner,
    banner_action: Rc<Cell<u8>>,
) {
    while let Some(child) = list.first_child() {
        list.remove(&child);
    }
    let items = attachments.borrow();
    group.set_visible(!items.is_empty());
    // M4-E: soft wire-size preflight warning (does not override key-manager actions).
    let total: usize = items.iter().map(|a| a.data.len()).sum();
    drop(items);
    if total as u64 >= LARGE_ATTACHMENT_BYTES
        && banner_action.get() != 1
        && banner_action.get() != 2
    {
        banner.set_button_label(None::<&str>);
        banner.set_title(&format!(
            "Attachments total ~{} (raw). On the wire this can be ~4/3 larger and may exceed server limits.",
            format::file_size(u32::try_from(total).unwrap_or(u32::MAX))
        ));
        banner.set_revealed(true);
    }
    let items = attachments.borrow();
    for (index, attachment) in items.iter().enumerate() {
        let row = adw::ActionRow::builder()
            .title(&attachment.filename)
            .subtitle(format!(
                "{} · {}",
                attachment.mime_type,
                format::file_size(u32::try_from(attachment.data.len()).unwrap_or(u32::MAX))
            ))
            .build();
        let remove = gtk::Button::builder()
            .icon_name("list-remove-symbolic")
            .tooltip_text("Remove attachment")
            .valign(gtk::Align::Center)
            .build();
        remove.add_css_class("flat");
        remove.set_size_request(32, 32);
        {
            use gtk::accessible::Property;
            let remove_name = format!("Remove attachment {}", attachment.filename);
            remove.update_property(&[Property::Label(&remove_name)]);
        }
        let attachments = Rc::clone(attachments);
        let remove_list = list.clone();
        let remove_group = group.clone();
        let remove_dirty = dirty.clone();
        let remove_banner = banner.clone();
        let remove_banner_action = Rc::clone(&banner_action);
        let remove_mark_dirty = mark_dirty.clone();
        remove.connect_clicked(move |_| {
            if index < attachments.borrow().len() {
                attachments.borrow_mut().remove(index);
            }
            if let Some(mark_dirty) = &remove_mark_dirty {
                mark_dirty();
            } else if let Some(dirty) = &remove_dirty {
                dirty.set(true);
            }
            rebuild_attachments(
                &remove_list,
                &remove_group,
                &attachments,
                remove_dirty.clone(),
                remove_mark_dirty.clone(),
                remove_banner.clone(),
                Rc::clone(&remove_banner_action),
            );
        });
        row.add_suffix(&remove);
        list.append(&row);
    }
}

fn load_attachment(file: &gio::File) -> std::result::Result<ComposeAttachment, String> {
    let name = file
        .basename()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "attachment".to_owned());
    let info = file
        .query_info(
            "standard::content-type,standard::size",
            gio::FileQueryInfoFlags::NONE,
            None::<&gio::Cancellable>,
        )
        .map_err(|error| format!("Could not read {name}: {error}"))?;
    if info.size() > 0 && info.size() as u64 > MAX_ATTACHMENT_BYTES {
        return Err(format!(
            "{name} is larger than {}",
            format::file_size(MAX_ATTACHMENT_BYTES as u32)
        ));
    }
    let (data, _) = file
        .load_contents(None::<&gio::Cancellable>)
        .map_err(|error| format!("Could not read {name}: {error}"))?;
    if data.len() as u64 > MAX_ATTACHMENT_BYTES {
        return Err(format!(
            "{name} is larger than {}",
            format::file_size(MAX_ATTACHMENT_BYTES as u32)
        ));
    }
    let mime_type = info
        .content_type()
        .map(|value| value.to_string())
        .unwrap_or_else(|| "application/octet-stream".to_owned());
    Ok(ComposeAttachment::new(name, mime_type, data.to_vec()))
}

// ------------------------------------------------------------------ prefill
//
// The draft builders live in `mailin_core::prefill` (shared with the WinUI
// front-end); these wrappers only supply the GTK date formatter.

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

/// Show a dialog to save the current compose content as a template.
fn save_as_template_dialog(
    parent: &adw::Window,
    app: &Rc<AppState>,
    account_id: AccountId,
    subject_row: &adw::EntryRow,
    webview: &WebView,
    banner: &adw::Banner,
    compose_toast: &Rc<dyn Fn(&str)>,
) {
    let dialog = adw::AlertDialog::builder()
        .heading("Save as template")
        .body("Enter a name for this template. Templates store plain text; formatting and attachments are not saved.")
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("save", "Save");
    dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("save"));
    dialog.set_close_response("cancel");

    let entry = adw::EntryRow::builder()
        .title("Template name")
        .show_apply_button(true)
        .build();
    dialog.set_extra_child(Some(&entry));

    let entry_clone = entry.clone();

    let app = Rc::clone(app);
    let banner = banner.clone();
    let webview = webview.clone();
    let subject_row = subject_row.clone();
    let compose_toast = Rc::clone(compose_toast);

    dialog.connect_response(None, move |_dialog: &adw::AlertDialog, response| {
        if response == "save" {
            let name = entry_clone.text().to_string().trim().to_owned();
            if !name.is_empty() {
                // Capture the subject and body at save time, not when the
                // dialog opened: the user may have edited either in the
                // meantime. The body is read asynchronously from the WebView
                // and the template is stored from within that callback, so
                // the saved template always carries the current content.
                // Blocking here with `recv_timeout` would deadlock the very
                // callback we await.
                let subject_text = subject_row.text().to_string();
                let mailin = std::sync::Arc::clone(&app.mailin);
                let banner = banner.clone();
                let webview = webview.clone();
                let compose_toast = Rc::clone(&compose_toast);
                webview.evaluate_javascript(
                    "document.body.innerText",
                    None,
                    None,
                    None::<&gio::Cancellable>,
                    move |result| {
                        let Ok(value) = result else {
                            banner.set_button_label(None::<&str>);
                            banner.set_title(
                                "Could not save template: the message body could not be read.",
                            );
                            banner.set_revealed(true);
                            return;
                        };
                        let body_text = jsc_string(&value);
                        // Writing to the store happens on a worker.
                        let mailin = std::sync::Arc::clone(&mailin);
                        let banner = banner.clone();
                        let compose_toast = Rc::clone(&compose_toast);
                        crate::background::spawn_result(
                            move || {
                                mailin
                                    .store()
                                    .upsert_template(&account_id, &name, &subject_text, &body_text)
                                    .map(|_| ())
                                    .map_err(|error| error.to_string())
                            },
                            move |result| match result {
                                Ok(Ok(())) => {
                                    // Transient confirmation: a toast (P1-G2).
                                    compose_toast("Template saved");
                                }
                                Ok(Err(error)) => {
                                    banner.set_button_label(None::<&str>);
                                    banner.set_title(&format!("Could not save template: {error}"));
                                    banner.set_revealed(true);
                                }
                                Err(failed) => {
                                    banner.set_button_label(None::<&str>);
                                    banner.set_title(&format!(
                                        "Could not save template: {}",
                                        failed.message
                                    ));
                                    banner.set_revealed(true);
                                }
                            },
                        );
                    },
                );
            }
        }
    });

    dialog.present(Some(parent));
    entry.grab_focus();
}

#[cfg(test)]
mod tests {
    use super::*;
    use mailin_core::{FolderId, MessageId};

    fn account() -> Account {
        Account::new(
            "Ada",
            "ada@example.com",
            mailin_core::ServerSettings::imap("imap.example.com", "ada@example.com"),
            mailin_core::ServerSettings::smtp("smtp.example.com", "ada@example.com"),
        )
    }

    fn message() -> MessageHeader {
        MessageHeader {
            id: MessageId(1),
            folder_id: FolderId(1),
            uid: 1,
            message_id: Some("parent@example.com".into()),
            thread_key: Some("root@example.com".into()),
            thread_root_key: Some("root@example.com".into()),
            thread_reply_count: 0,
            thread_depth: 0,
            subject: "Quarterly report".into(),
            from_name: Some("Grace Hopper".into()),
            from_addr: Some("grace@example.com".into()),
            to_addrs: "Ada <ada@example.com>, bob@example.com".into(),
            cc_addrs: "carol@example.com".into(),
            sent_at: Some(1_700_000_000),
            received_at: 1_700_000_000,
            snippet: None,
            size: None,
            flags: Vec::new(),
            has_attachments: false,
            body_fetched: true,
        }
    }

    #[test]
    fn reply_goes_to_the_sender_and_quotes_the_body() {
        let draft = reply(&account(), &message(), Some("Hello\nworld"));
        assert_eq!(draft.to, "grace@example.com");
        assert!(draft.cc.is_empty());
        assert_eq!(draft.subject, "Re: Quarterly report");
        assert!(draft.body.contains("> Hello\n> world"));
        assert_eq!(draft.in_reply_to.as_deref(), Some("parent@example.com"));
        assert_eq!(
            draft.references,
            vec!["root@example.com", "parent@example.com"]
        );
    }

    #[test]
    fn reply_all_keeps_other_recipients_but_not_the_account() {
        let draft = reply_all(&account(), &message(), None);
        assert_eq!(draft.to, "grace@example.com");
        assert_eq!(draft.cc, "bob@example.com, carol@example.com");
    }

    #[test]
    fn reply_all_keeps_every_sender_and_deduplicates_cc() {
        let mut original = message();
        original.from_addr = Some("grace@example.com, alan@example.com".into());
        original.to_addrs = "ada@example.com, bob@example.com, BOB@example.com".into();
        let draft = reply_all(&account(), &original, None);
        assert_eq!(draft.to, "grace@example.com, alan@example.com");
        assert_eq!(draft.cc, "bob@example.com, carol@example.com");
    }

    #[test]
    fn subjects_do_not_get_double_prefixes() {
        use mailin_core::prefill::{forward_subject, reply_subject};
        assert_eq!(reply_subject("Re: Hi"), "Re: Hi");
        assert_eq!(reply_subject(""), "Re:");
        assert_eq!(forward_subject("Fwd: Hi"), "Fwd: Hi");
        assert_eq!(forward_subject("Hi"), "Fwd: Hi");
    }

    #[test]
    fn forward_includes_the_original_headers() {
        let draft = forward(&account(), &message(), Some("Body text"));
        assert_eq!(draft.subject, "Fwd: Quarterly report");
        assert!(
            draft
                .body
                .contains("From: Grace Hopper <grace@example.com>")
        );
        assert!(draft.body.contains("Body text"));
        assert!(!draft.body.contains("root@example.com"));
    }

    #[test]
    fn signatures_sit_above_quotes_and_forwards() {
        let mut account = account();
        account.signature = "Ada\nhttps://ada.example".into();

        let reply_draft = reply(&account, &message(), Some("Hello"));
        assert!(
            reply_draft
                .body
                .starts_with("-- \nAda\nhttps://ada.example\n\nOn "),
            "signature missing from reply: {:?}",
            reply_draft.body
        );
        assert!(reply_draft.body.contains("> Hello"));

        let forward_draft = forward(&account, &message(), Some("Body text"));
        assert!(
            forward_draft.body.starts_with(
                "-- \nAda\nhttps://ada.example\n\n---------- Forwarded message ----------"
            ),
            "signature missing from forward: {:?}",
            forward_draft.body
        );
    }

    #[test]
    fn blank_signatures_leave_bodies_untouched() {
        let draft = reply(&account(), &message(), Some("Hello"));
        assert!(draft.body.starts_with("\n\nOn "));
        assert!(!draft.body.contains("-- \n"));
    }

    #[test]
    fn placeholders_are_stripped_from_subjects_and_bodies() {
        assert_eq!(
            strip_template_placeholders("Hello {{name}}, welcome"),
            "Hello , welcome"
        );
        assert_eq!(strip_template_placeholders("{{a}}{{b}} x"), " x");
        assert_eq!(
            strip_template_placeholders("before {{mid}} after"),
            "before  after"
        );
        assert_eq!(
            strip_template_placeholders("no placeholders"),
            "no placeholders"
        );
        assert_eq!(strip_template_placeholders(""), "");
        assert_eq!(strip_template_placeholders("}"), "}");
    }

    #[test]
    fn an_unterminated_placeholder_is_kept_verbatim() {
        assert_eq!(strip_template_placeholders("{{oops"), "{{oops");
        assert_eq!(
            strip_template_placeholders("prefix {{oops"),
            "prefix {{oops"
        );
        // An unterminated `{{` must not swallow the rest of the text: the
        // scan resumes after it and any further unterminated openers are
        // kept as literals too.
        assert_eq!(
            strip_template_placeholders("{{oops {{also_open"),
            "{{oops {{also_open"
        );
        assert_eq!(
            strip_template_placeholders("a {{broken } still open"),
            "a {{broken } still open"
        );
    }

    #[test]
    fn the_first_closing_brace_terminates_a_placeholder() {
        // Greedy to the first `}}`, matching the documented semantics.
        assert_eq!(strip_template_placeholders("{{a {{b}} c"), " c");
        assert_eq!(strip_template_placeholders("{{a}}b{{c}}"), "b");
    }
}
