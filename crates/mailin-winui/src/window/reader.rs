//! Reader: body rendering, PGP, remote content and find.
//!
//! Split out of `window.rs` (move-only): these methods belong to
//! [`MainWindow`] and reach its widgets and state through `self`.

use super::*;

impl MainWindow {
    // --------------------------------------------------------------- reader

    pub(super) fn open_message(self: &Rc<Self>, message: MessageHeader) {
        let is_draft = message.is_draft()
            || self
                .state()
                .folders
                .iter()
                .find(|folder| folder.id == message.folder_id)
                .is_some_and(|folder| folder.role == FolderRole::Drafts);
        if is_draft {
            let body = self
                .app
                .mailin
                .message_body(message.id)
                .ok()
                .flatten()
                .and_then(|(text, _)| text);
            let draft = mailin_core::compose::draft_from_header(&message, body.as_deref());
            self.open_compose(draft);
            return;
        }

        {
            let mut state = self.state();
            state.selection.message = Some(message.id);
            if state.remote_allowed != Some(message.id) {
                state.remote_allowed = None;
            }
        }
        // On a narrow window the reader replaces the list, so close the
        // folder overlay too and give the message the whole width.
        if self.window_width.get() < BREAKPOINT_MOBILE {
            self.sidebar_open.set(false);
        }
        let _ = ui::set_visible(&self.widgets.reader_empty, false);
        let _ = ui::set_visible(&self.widgets.reader_content, true);
        self.reader_open.set(true);
        self.apply_pane_layout();
        self.pgp_shown.store(false, Ordering::Relaxed);
        self.render_headers(&message);
        self.render_attachments(message.id);
        self.render_body(message.id);
        self.update_actions(&message);
        if self.app.config().ui.mark_read_on_open && !message.is_seen() {
            self.app
                .engine
                .set_flags(message.id, vec!["\\Seen".to_owned()], Vec::new());
        }
    }

    // ----------------------------------------------------------- outbox actions

    /// Remember the picked outbox entry and enable the actions that work on
    /// it. The entry id identifies the entry, so the selection survives a
    /// refresh as long as the entry is still in the list.
    pub(super) fn select_outbox_entry(self: &Rc<Self>, entry: OutboxEntry) {
        {
            let mut state = self.state();
            state.outbox_selected = Some(entry.id);
        }
        self.update_outbox_actions();
    }

    /// Enable or disable the outbox actions. They only make sense with a
    /// selected entry: acting on an arbitrary one would be a guess.
    pub(super) fn update_outbox_actions(&self) {
        let selected = self.state().outbox_selected.is_some();
        let _ = ui::set_enabled(&self.widgets.outbox_retry_button, selected);
        let _ = ui::set_enabled(&self.widgets.outbox_discard_button, selected);
        let _ = ui::set_enabled(&self.widgets.outbox_edit_button, selected);
    }

    /// The outbox entry the user picked, if it is still in the list.
    pub(super) fn selected_outbox_entry(&self) -> Option<OutboxEntry> {
        let id = self.state().outbox_selected?;
        self.state()
            .outbox_entries
            .iter()
            .find(|entry| entry.id == id)
            .cloned()
    }

    pub(super) fn outbox_retry_selected(self: &Rc<Self>) {
        let Some(account_id) = self.state().selection.account else {
            return;
        };
        let Some(entry) = self.selected_outbox_entry() else {
            return;
        };
        self.app.engine.retry_outbox(account_id, entry.id);
        self.show_banner("Retrying…");
    }

    /// Detail text shared by every permanent-delete confirmation.
    pub(super) const PERMANENT_DELETE_DETAIL: &'static str = "The selected messages will be deleted from the server and from local storage. This cannot be undone.";

    /// Show a modal confirmation before an irreversible deletion. Dismissing
    /// the dialog with Cancel/Esc/close never calls `on_confirm`; confirming
    /// calls it exactly once. Modelled on `outbox_discard_selected` so all
    /// delete paths share one lifetime pattern.
    pub(super) fn confirm_destructive(
        self: &Rc<Self>,
        title: &str,
        detail: &str,
        ok_label: &str,
        on_confirm: impl FnOnce() + 'static,
    ) {
        let Ok(xaml_root) = ui::window_xaml_root(&self.widgets.window) else {
            self.show_error("The window is not ready yet");
            return;
        };
        let Some(dialog) = self.require(ContentDialog::new(), "create the confirmation") else {
            return;
        };
        let Some(title_text) = self.require(ui::text(title), "write the confirmation title") else {
            return;
        };
        let _ = dialog.SetTitle(&title_text);
        let Some(body) = self.require(ui::text(detail), "write the confirmation text") else {
            return;
        };
        let _ = ui::set_content(&dialog, &body);
        let _ = dialog.SetPrimaryButtonText(ok_label);
        let _ = dialog.SetCloseButtonText("Cancel");
        let _ = dialog.SetDefaultButton(ContentDialogButton::Close);

        // Only one modal is open at a time; retire the previous subscriptions
        // before subscribing to this one.
        self.dialog_events.replace();
        let callback = std::cell::RefCell::new(Some(on_confirm));
        if let Ok(revoker) = dialog.PrimaryButtonClick(move |_, _| {
            if let Some(callback) = callback.borrow_mut().take() {
                callback();
            }
        }) {
            self.dialog_events.keep(revoker);
        }
        let _ = ui::set_xaml_root(&dialog, &xaml_root);
        // Keep the dialog alive for as long as it is shown.
        self.keep_dialog(dialog.clone());
        let _ = dialog.ShowAsync();
    }

    /// Discarding a queued message cannot be undone, so the user has to
    /// confirm it — and the confirmation names the entry that is about to go.
    pub(super) fn outbox_discard_selected(self: &Rc<Self>) {
        let Some(account_id) = self.state().selection.account else {
            return;
        };
        let Some(entry) = self.selected_outbox_entry() else {
            return;
        };
        let Ok(xaml_root) = ui::window_xaml_root(&self.widgets.window) else {
            self.show_error("The window is not ready yet");
            return;
        };
        let Some(dialog) = self.require(ContentDialog::new(), "create the confirmation") else {
            return;
        };
        let Some(title) = self.require(ui::text("Discard queued message?"), "write the title")
        else {
            return;
        };
        let _ = dialog.SetTitle(&title);
        let Some(body) = self.require(
            ui::text(&format!(
                "The queued message to {} will be removed from the outbox. This cannot be undone.",
                outbox_entry_recipient(&entry)
            )),
            "write the confirmation text",
        ) else {
            return;
        };
        let _ = ui::set_content(&dialog, &body);
        let _ = dialog.SetPrimaryButtonText("Discard");
        let _ = dialog.SetCloseButtonText("Cancel");
        let _ = dialog.SetDefaultButton(ContentDialogButton::Close);
        // The previous dialog is closed by now: its subscriptions can go.
        self.dialog_events.replace();
        let this = Rc::clone(self);
        let entry_id = entry.id;
        if let Ok(revoker) = dialog.PrimaryButtonClick(move |_, _| {
            this.app.engine.cancel_outbox(account_id, entry_id);
            this.show_banner("Discarding…");
            // The entry is gone, so the selection must not point at it any
            // more.
            this.clear_outbox_selection();
        }) {
            self.dialog_events.keep(revoker);
        }
        let _ = ui::set_xaml_root(&dialog, &xaml_root);
        // The dialog object is shared with the front-end after this call:
        // keep it alive until the next one replaces it.
        self.keep_dialog(dialog.clone());
        let _ = dialog.ShowAsync();
    }

    pub(super) fn outbox_edit_selected(self: &Rc<Self>) {
        let Some(account_id) = self.state().selection.account else {
            return;
        };
        let Some(entry) = self.selected_outbox_entry() else {
            return;
        };
        let Ok(env) = serde_json::from_str::<OutgoingEnvelope>(&entry.envelope_json) else {
            self.show_error("The queued message has no readable envelope");
            return;
        };
        let mut draft = OutgoingMessage {
            from_name: String::new(),
            from_addr: env.from,
            to: env.to.join(", "),
            cc: env.cc.join(", "),
            bcc: env.bcc.join(", "),
            subject: String::new(),
            body: String::new(),
            html_body: None,
            in_reply_to: None,
            references: Vec::new(),
            draft_key: None,
            attachments: Vec::new(),
        };
        // Parse the raw message to get subject and body
        if let Some(parsed) = mail_parser::MessageParser::default().parse(&entry.raw) {
            draft.subject = parsed.subject().unwrap_or_default().to_owned();
            if let Some(text) = parsed.body_text(0) {
                draft.body = text.to_string();
            }
        }
        // The composer is opened first: cancelling the queued entry before
        // the draft is on screen would destroy the message whenever opening
        // the composer fails.
        if self.open_compose_checked(draft) {
            self.app.engine.cancel_outbox(account_id, entry.id);
            self.clear_outbox_selection();
        }
    }

    /// Forget the picked outbox entry and disable the actions that need one.
    pub(super) fn clear_outbox_selection(&self) {
        {
            let mut state = self.state();
            state.outbox_selected = None;
        }
        self.update_outbox_actions();
    }

    pub(super) fn render_headers(&self, message: &MessageHeader) {
        let _ = self
            .widgets
            .reader_subject
            .SetText(&format::subject_label(message));
        let _ = self.widgets.reader_from.SetText(&message.from_display());

        if message.to_addrs.is_empty() {
            let _ = ui::set_visible(&self.widgets.reader_to, false);
        } else {
            let _ = self
                .widgets
                .reader_to
                .SetText(&format!("To: {}", message.to_addrs));
            let _ = ui::set_visible(&self.widgets.reader_to, true);
        }
        if message.cc_addrs.is_empty() {
            let _ = ui::set_visible(&self.widgets.reader_cc, false);
        } else {
            let _ = self
                .widgets
                .reader_cc
                .SetText(&format!("Cc: {}", message.cc_addrs));
            let _ = ui::set_visible(&self.widgets.reader_cc, true);
        }

        let timestamp = message.sent_at.unwrap_or(message.received_at);
        let _ = self
            .widgets
            .reader_date
            .SetText(&format::full_date(timestamp));
    }

    // Helper: find the header for a message, preferring cached list over store lookup
    pub(super) fn header_for(&self, message_id: MessageId) -> Option<MessageHeader> {
        // The cached lookup must not hold the state lock while the store is
        // read, so the list is searched in a scoped block.
        let cached = {
            let state = self.state();
            state
                .messages
                .iter()
                .find(|message| message.id == message_id)
                .cloned()
        };
        cached.or_else(|| self.app.mailin.message(message_id).ok().flatten())
    }

    /// Account that owns a message, derived from its folder rather than the
    /// current selection. This matters in the unified inbox and in search
    /// results, where the selected account may be none or a different one.
    pub(super) fn account_for_message(
        &self,
        message_id: MessageId,
    ) -> Option<mailin_core::AccountId> {
        let folder_id = self.header_for(message_id)?.folder_id;
        self.app
            .mailin
            .folder(folder_id)
            .ok()
            .flatten()
            .map(|folder| folder.account_id)
    }

    // Whether the account behind the open message trusts `domain` for remote
    // content. Reads from the store so changes via the account dialog or the
    // banner's trust button are picked up immediately.
    // Persist "always allow" for the sender's domain on the current account
    // and re-render the message with remote content enabled.
    pub(super) fn trust_current_sender(self: &Rc<Self>) {
        let Some(message_id) = self.state().selection.message else {
            return;
        };
        let Some(account_id) = self.account_for_message(message_id) else {
            return;
        };
        let Some(domain) = self
            .header_for(message_id)
            .and_then(|header| header.from_domain().map(str::to_owned))
        else {
            return;
        };
        // Reading the account asks the keyring for its credentials and saving
        // writes it back: run both on a worker so the click never stalls.
        let mailin = Arc::clone(&self.app.mailin);
        let this = Rc::downgrade(self);
        crate::background::spawn_result(
            move || -> Result<bool, String> {
                let Some(mut account) = mailin
                    .account(&account_id)
                    .map_err(|error| error.to_string())?
                else {
                    return Ok(false);
                };
                if account.allow_remote_domain(&domain) {
                    mailin
                        .save_account(&account, None)
                        .map_err(|error| error.to_string())?;
                }
                Ok(true)
            },
            move |result| {
                let Some(this) = this.upgrade() else {
                    return;
                };
                match result {
                    Ok(Ok(true)) => {}
                    Ok(Ok(false)) => return,
                    Ok(Err(error)) => {
                        tracing::error!(%error, "failed to save trusted domain");
                        return;
                    }
                    Err(failed) => {
                        tracing::error!("{}", failed.message);
                        return;
                    }
                }
                this.state().remote_allowed = Some(message_id);
                let _ = ui::set_info_bar_open(&this.widgets.remote_panel, false);
                this.render_body(message_id);
            },
        );
    }

    /// Show or hide the find bar (F3).
    pub(super) fn toggle_find_bar(self: &Rc<Self>) {
        if self.find_open.get() {
            self.hide_find_bar();
        } else {
            self.show_find_bar();
        }
    }

    /// Open the find bar. Only the HTML reader can be searched; the
    /// plain-text view has no search support.
    pub(super) fn show_find_bar(self: &Rc<Self>) {
        if !self.html_mode.load(Ordering::Relaxed) {
            self.show_banner("Find works in the HTML view of a message.");
            return;
        }
        self.find_open.set(true);
        let _ = ui::set_visible(&self.widgets.find_bar, true);
        if let Ok(element) = self.widgets.find_entry.cast::<IUIElement>() {
            let _ = element.Focus(mailin_winui_sys::FocusState::Programmatic);
        }
    }

    /// Close the find bar and drop the match highlights.
    pub(super) fn hide_find_bar(&self) {
        let was_open = self.find_open.replace(false);
        let _ = ui::set_visible(&self.widgets.find_bar, false);
        let _ = self.widgets.find_status.SetText("");
        if was_open {
            self.find_clear();
        }
    }

    /// Search the open message and highlight every match.
    pub(super) fn find_in_message(&self, query: &str) {
        if query.trim().is_empty() {
            self.find_clear();
            return;
        }
        let script = format!(
            "__mailinFind({});",
            serde_json::to_string(query).unwrap_or_else(|_| "\"\"".to_owned())
        );
        if let Err(error) = self.widgets.body_html.ExecuteScriptAsync(&script) {
            tracing::warn!(%error, "could not run the find script");
        }
    }

    /// Move to the next (delta = 1) or previous (delta = -1) match.
    pub(super) fn find_step(&self, delta: i32) {
        let script = format!("__mailinFindStep({delta});");
        if let Err(error) = self.widgets.body_html.ExecuteScriptAsync(&script) {
            tracing::warn!(%error, "could not run the find script");
        }
    }

    /// Remove the match highlights from the reader.
    pub(super) fn find_clear(&self) {
        if let Err(error) = self
            .widgets
            .body_html
            .ExecuteScriptAsync("__mailinFindClear();")
        {
            tracing::warn!(%error, "could not clear the find highlights");
        }
    }

    /// Hand a document to the reader WebView2.
    ///
    /// Navigation requires an initialized CoreWebView2; before that the
    /// document is parked and the initialization callback navigates the
    /// latest one. A failed environment surfaces an error instead of a
    /// silently blank reader.
    pub(super) fn navigate_reader(&self, document: String) {
        if self.reader_failed.get() {
            return;
        }
        if !self.reader_ready.get() {
            *self.pending_reader_document.borrow_mut() = Some(document);
            return;
        }
        if let Err(error) = self.widgets.body_html.NavigateToString(&document) {
            tracing::warn!(%error, "could not display the message body");
            self.show_error(&format!("Could not display the message: {error}"));
        }
    }

    /// Apply the current text zoom to the HTML body via CSS zoom (4.5). The
    /// WebView2 controller's ZoomFactor is not projected, so zoom is injected
    /// as a style; it survives navigation because it is re-applied on every
    /// NavigationCompleted.
    pub(super) fn apply_reader_zoom(&self) {
        let zoom = self.reader_zoom.get();
        let script = format!(
            "(function() {{ var s = document.getElementById('mailin-zoom'); \
             if (!s) {{ s = document.createElement('style'); s.id = 'mailin-zoom'; \
             document.head.appendChild(s); }} \
             s.textContent = 'html {{ zoom: {zoom:.2}; }}'; }})();"
        );
        let _ = self.widgets.body_html.ExecuteScriptAsync(&script);
    }

    /// Step the reader text zoom by `delta` (e.g. +0.1 / -0.1), clamped to a
    /// readable range, and re-apply it.
    pub(super) fn step_reader_zoom(&self, delta: f64) {
        let next = (self.reader_zoom.get() + delta).clamp(0.5, 3.0);
        self.reader_zoom.set(next);
        self.apply_reader_zoom();
    }

    /// Reset the reader text zoom to 100%.
    pub(super) fn reset_reader_zoom(&self) {
        self.reader_zoom.set(1.0);
        self.apply_reader_zoom();
    }

    pub(super) fn render_body(self: &Rc<Self>, message_id: MessageId) {
        let html_mode = self.html_mode.load(Ordering::Relaxed);
        // A new message replaces the reader content: the previous search
        // and its highlights belong to the old document.
        self.hide_find_bar();
        let _ = ui::set_visible(&self.widgets.body_plain, false);
        let _ = ui::set_visible(&self.widgets.body_html, false);
        let _ = ui::set_info_bar_open(&self.widgets.remote_panel, false);
        // M4-D: the inline-image notice is recomputed for every message.
        let _ = ui::set_visible(&self.widgets.body_notice, false);

        // Reading the body, the inline images, the trusted-sender account
        // (keyring) and rewriting the HTML are all expensive: they run on a
        // worker and only the widgets are touched on the UI thread (the GTK
        // client does the same). The generation guard drops results for a
        // message the user has already moved on from.
        let generation = self.reader_generation.get().wrapping_add(1);
        self.reader_generation.set(generation);
        let account_id = self.account_for_message(message_id);
        let sender_domain = self
            .header_for(message_id)
            .and_then(|header| header.from_domain().map(str::to_owned));
        let remote_content_enabled = self.app.config().ui.remote_content_enabled;
        let remote_allowed = self.state().remote_allowed == Some(message_id);
        let mailin = Arc::clone(&self.app.mailin);
        let this = Rc::downgrade(self);
        crate::background::spawn_result(
            move || {
                fetch_reader_content(
                    &mailin,
                    message_id,
                    account_id,
                    sender_domain,
                    html_mode,
                    remote_content_enabled,
                    remote_allowed,
                )
            },
            move |result| {
                let Some(this) = this.upgrade() else {
                    return;
                };
                if this.reader_generation.get() != generation
                    || this.state().selection.message != Some(message_id)
                {
                    return;
                }
                let Ok(content) = result else {
                    tracing::error!("the reader worker failed");
                    return;
                };
                this.apply_reader_content(message_id, content);
            },
        );
    }

    /// Show the content the reader worker prepared.
    fn apply_reader_content(self: &Rc<Self>, message_id: MessageId, content: ReaderContent) {
        match content {
            ReaderContent::Pgp(pgp) => {
                if self.pgp_shown.load(Ordering::Relaxed) {
                    self.decrypt_pgp_body(message_id);
                    return;
                }
                let encrypted = pgp.kind == mailin_core::PgpMimeKind::Encrypted;
                let _ = self.widgets.pgp_status.SetText(if encrypted {
                    "This message is encrypted with OpenPGP. Decrypt it to read the content."
                } else {
                    "This message is signed with OpenPGP. Verify it to check the signature and read the content."
                });
                let _ = ui::set_button_label(
                    &self.widgets.pgp_action,
                    if encrypted { "Decrypt" } else { "Verify" },
                );
                let _ = ui::set_enabled(&self.widgets.pgp_action, true);
                let _ = ui::set_visible(&self.widgets.pgp_panel, true);
                let _ = ui::set_enabled(&self.widgets.html_button, false);
            }
            ReaderContent::Failed(error) => {
                let _ = ui::set_visible(&self.widgets.pgp_panel, false);
                let _ = self
                    .widgets
                    .body_text
                    .SetText(&format!("Could not read this message: {error}"));
                let _ = ui::set_visible(&self.widgets.body_plain, true);
            }
            ReaderContent::Empty => {
                let _ = ui::set_visible(&self.widgets.pgp_panel, false);
                let _ = self
                    .widgets
                    .body_text
                    .SetText("This message has no readable body.");
                let _ = ui::set_visible(&self.widgets.body_plain, true);
            }
            ReaderContent::NotFetched => {
                let _ = ui::set_visible(&self.widgets.pgp_panel, false);
                let _ = self.widgets.body_text.SetText("Loading message…");
                self.app.engine.fetch_body(message_id);
                let _ = ui::set_visible(&self.widgets.body_plain, true);
            }
            ReaderContent::Text(text) => {
                let _ = ui::set_visible(&self.widgets.pgp_panel, false);
                let _ = ui::set_enabled(&self.widgets.html_button, false);
                let _ = self.widgets.body_text.SetText(&text);
                let _ = ui::set_visible(&self.widgets.body_plain, true);
            }
            ReaderContent::HtmlOnly => {
                let _ = ui::set_visible(&self.widgets.pgp_panel, false);
                let _ = ui::set_enabled(&self.widgets.html_button, true);
                let _ = ui::set_app_bar_label(&self.widgets.html_button, "Show HTML");
                let _ = self.widgets.body_text.SetText(
                    "This message only provides an HTML body. Use the HTML button to show it.",
                );
                let _ = ui::set_visible(&self.widgets.body_plain, true);
            }
            ReaderContent::Html {
                document,
                unresolved_cids,
                allow_remote,
                has_remote,
                sender_domain,
            } => {
                let _ = ui::set_visible(&self.widgets.pgp_panel, false);
                let _ = ui::set_enabled(&self.widgets.html_button, true);
                let _ = ui::set_app_bar_label(&self.widgets.html_button, "Show plain text");
                self.navigate_reader(document.clone());
                let _ = ui::set_visible(&self.widgets.body_html, true);
                // M4-D: report inline images whose `cid:` part is missing.
                if unresolved_cids > 0 {
                    let _ = self.widgets.body_notice.SetText(&format!(
                        "{} couldn't be loaded.",
                        mailin_core::plural(
                            unresolved_cids as u32,
                            "inline image",
                            "inline images"
                        )
                    ));
                    let _ = ui::set_visible(&self.widgets.body_notice, true);
                }
                if !allow_remote && has_remote {
                    match sender_domain {
                        Some(domain) => {
                            let _ = ui::set_button_label(
                                &self.widgets.remote_trust,
                                &format!("Always allow @{domain}"),
                            );
                            let _ = ui::set_visible(&self.widgets.remote_trust, true);
                        }
                        None => {
                            let _ = ui::set_visible(&self.widgets.remote_trust, false);
                        }
                    }
                    let _ = ui::set_info_bar_open(&self.widgets.remote_panel, true);
                }
            }
        }
    }

    /// Decrypt or verify the selected message and show the unwrapped body.
    pub(super) fn decrypt_pgp_body(self: &Rc<Self>, message_id: MessageId) {
        let html_mode = self.html_mode.load(Ordering::Relaxed);
        let _ = ui::set_enabled(&self.widgets.pgp_action, false);
        let _ = self.widgets.pgp_status.SetText("Decrypting…");
        // Decryption is sequoia work plus a keyring secret fetch: run it on a
        // worker (the GTK client does the same) so the reader stays live.
        let mailin = Arc::clone(&self.app.mailin);
        let this = Rc::downgrade(self);
        crate::background::spawn_result(
            move || mailin.decrypted_body(message_id),
            move |result| {
                let Some(this) = this.upgrade() else {
                    return;
                };
                // The user may have opened another message while the decrypt
                // was running: only apply the result to the message it was
                // started for.
                if this.state().selection.message != Some(message_id) {
                    return;
                }
                match result {
                    Ok(Ok((text, html, status))) => {
                        this.apply_decrypted_body(text, html, status, html_mode);
                    }
                    Ok(Err(error)) => {
                        let _ = this
                            .widgets
                            .pgp_status
                            .SetText(&format!("Could not open the message: {error}"));
                        let _ = ui::set_enabled(&this.widgets.pgp_action, true);
                    }
                    Err(failed) => {
                        let _ = this
                            .widgets
                            .pgp_status
                            .SetText(&format!("Could not open the message: {}", failed.message));
                        let _ = ui::set_enabled(&this.widgets.pgp_action, true);
                    }
                }
            },
        );
    }

    /// Render a decrypted body once the worker has produced it.
    fn apply_decrypted_body(
        self: &Rc<Self>,
        text: Option<String>,
        html: Option<String>,
        status: mailin_core::SignatureStatus,
        html_mode: bool,
    ) {
        self.pgp_shown.store(true, Ordering::Relaxed);
        let _ = self
            .widgets
            .pgp_status
            .SetText(&format!("OpenPGP signature: {}", signature_label(status)));
        let _ = ui::set_visible(&self.widgets.pgp_action, false);

        let has_text = text.as_deref().is_some_and(|text| !text.trim().is_empty());
        let has_html = html.as_deref().is_some_and(|html| !html.trim().is_empty());
        let want_html = has_html && html_mode;
        let _ = ui::set_enabled(&self.widgets.html_button, has_html);
        let _ = ui::set_app_bar_label(
            &self.widgets.html_button,
            if want_html {
                "Show plain text"
            } else {
                "Show HTML"
            },
        );

        if want_html {
            let html_body = html.as_deref().unwrap_or_default();
            let document = html::document(html_body, false, &[]);
            self.navigate_reader(document);
            let _ = ui::set_visible(&self.widgets.body_html, true);
        } else if has_text {
            let _ = self
                .widgets
                .body_text
                .SetText(text.as_deref().unwrap_or_default());
            let _ = ui::set_visible(&self.widgets.body_plain, true);
        } else if has_html {
            let _ = self.widgets.body_text.SetText(
                "This message only provides an HTML body. Use the HTML button to show it.",
            );
            let _ = ui::set_visible(&self.widgets.body_plain, true);
        } else {
            let _ = self
                .widgets
                .body_text
                .SetText("The decrypted message has no readable body.");
            let _ = ui::set_visible(&self.widgets.body_plain, true);
        }
    }

    pub(super) fn render_attachments(self: &Rc<Self>, message_id: MessageId) {
        self.attachment_events.replace();
        let _ = ui::clear(&self.widgets.attachments_panel);
        // The attachment list is a store read shared with the sync writers:
        // fetch it on a worker so opening a message never stalls behind a
        // bulk insert (the GTK client does the same).
        let mailin = Arc::clone(&self.app.mailin);
        let this = Rc::downgrade(self);
        crate::background::spawn_result(
            move || mailin.list_attachments(message_id).unwrap_or_default(),
            move |result| {
                let Some(this) = this.upgrade() else {
                    return;
                };
                if this.state().selection.message != Some(message_id) {
                    return;
                }
                let Ok(attachments) = result else {
                    tracing::error!("the attachment list worker failed");
                    return;
                };
                this.render_attachment_rows(message_id, attachments);
            },
        );
    }

    fn render_attachment_rows(
        self: &Rc<Self>,
        message_id: MessageId,
        attachments: Vec<AttachmentMeta>,
    ) {
        let visible: Vec<_> = attachments
            .into_iter()
            .filter(|attachment| !attachment.is_inline)
            .collect();

        // "Download all…" button when multiple attachments
        if visible.len() > 1
            && let Ok(download_all_row) = ui::stack(Orientation::Horizontal, 8.0)
        {
            let build_download_all = || -> anyhow::Result<()> {
                ui::margin_all(&download_all_row, 4.0)?;
                let download_all = ui::button(
                    "Download all…",
                    Some("Download all…"),
                    Some("Download all attachments"),
                )?;
                let this = Rc::clone(self);
                let mid = message_id;
                let visible_clone = visible.clone();
                let revoker = ui::on_click(&download_all, move || {
                    // One folder for the whole batch, like the GTK client:
                    // a dialog per attachment would be a wall of dialogs.
                    let Some(dir) = platform::pick_folder("Save attachments to…") else {
                        return;
                    };
                    this.download_all_to(mid, &visible_clone, dir);
                })?;
                self.attachment_events.keep(revoker);
                ui::append(&download_all_row, &download_all)?;
                let _ = ui::append(&self.widgets.attachments_panel, &download_all_row);
                Ok(())
            };
            if let Err(error) = build_download_all() {
                tracing::warn!(%error, "could not build the download-all attachment row");
            }
        }

        for attachment in &visible {
            if let Ok(row) = self.attachment_row(message_id, attachment.clone()) {
                let _ = ui::append(&self.widgets.attachments_panel, &row);
            }
        }
        let _ = ui::set_visible(&self.widgets.attachments_panel, !visible.is_empty());
    }

    pub(super) fn attachment_row(
        self: &Rc<Self>,
        message_id: MessageId,
        attachment: AttachmentMeta,
    ) -> Result<Grid> {
        let is_image = attachment.mime_type.starts_with("image/");
        let is_pdf = attachment.mime_type == "application/pdf";
        let is_large = attachment.size.map(|s| s > 40_000_000).unwrap_or(false);

        let row = ui::grid_row(&[
            (GridUnitType::Auto, 0.0),
            (GridUnitType::Star, 1.0),
            (GridUnitType::Auto, 0.0),
            (GridUnitType::Auto, 0.0),
            (GridUnitType::Auto, 0.0),
        ])?;
        ui::margin_all(&row, 4.0)?;

        // Preview for images and PDFs
        if (is_image || is_pdf)
            && let Ok(preview) = self.attachment_preview(message_id, attachment.clone())
        {
            ui::append(&row, &preview)?;
        }

        let name = ui::text(&attachment.display_name())?;
        ui::set_column(&name, 1)?;
        ui::append(&row, &name)?;

        if let Some(size) = attachment.size {
            let size_text = format::file_size(size);
            let size_block = ui::text(&size_text)?;
            if is_large {
                // Active palette, not the light default: the warning must stay
                // readable in dark and high-contrast themes.
                let _ = size_block.SetForeground(&design_tokens::tokens().error_brush()?);
            }
            ui::set_column(&size_block, 2)?;
            ui::append(&row, &size_block)?;
        }

        if is_large {
            let warning = ui::text("Large file")?;
            let _ = warning.SetForeground(&design_tokens::tokens().error_brush()?);
            ui::set_column(&warning, 3)?;
            ui::append(&row, &warning)?;
        }

        let save = ui::button(
            "Save",
            Some(&format!("Save {}", attachment.display_name())),
            Some(&format!("Save attachment {}", attachment.display_name())),
        )?;
        let this = Rc::clone(self);
        let attachment = attachment.clone();
        let revoker = ui::on_click(&save, move || {
            this.save_attachment(message_id, attachment.clone())
        })?;
        self.attachment_events.keep(revoker);
        ui::set_column(&save, 4)?;
        ui::append(&row, &save)?;
        Ok(row)
    }

    pub(super) fn attachment_preview(
        self: &Rc<Self>,
        message_id: MessageId,
        attachment: AttachmentMeta,
    ) -> Result<StackPanel> {
        let container = ui::stack(Orientation::Vertical, 2.0)?;
        ui::min_width(&container, 60.0)?;
        ui::min_height(&container, 60.0)?;

        let is_image = attachment.mime_type.starts_with("image/");
        let is_pdf = attachment.mime_type == "application/pdf";

        if is_image {
            // Image preview — the thumbnail arrives asynchronously once the
            // bytes are stored into the stream (DataWriter.StoreAsync).
            if let Ok(Some(data)) = self.app.mailin.attachment(message_id, &attachment.part_id)
                && let Some(bytes) = data.data
            {
                let container_for_preview = container.clone();
                if let Err(error) = Self::bytes_to_bitmap(&bytes, move |bitmap| {
                    let Ok(bitmap) = bitmap else {
                        return;
                    };
                    let image = mailin_winui_sys::activate::<
                        mailin_winui_sys::Image,
                        mailin_winui_sys::Image,
                    >()
                    .ok();
                    let Some(image) = image else {
                        return;
                    };
                    let _ = image.SetSource(&bitmap);
                    let _ = image.SetStretch(mailin_winui_sys::Stretch::Uniform);
                    // `MaxWidth`/`MaxHeight` live on `IFrameworkElement`,
                    // one interface up from the image's primary interface.
                    if let Ok(element) = image.cast::<IFrameworkElement>() {
                        let _ = element.SetMaxWidth(80.0);
                        let _ = element.SetMaxHeight(80.0);
                    }
                    let _ = ui::append(&container_for_preview, &image);
                }) {
                    tracing::warn!(%error, "could not start the attachment preview");
                }
            }
        } else if is_pdf {
            // PDF preview: a Fluent document glyph (not an emoji) with a
            // caption label, sized to the type ramp.
            let pdf_icon = ui::icon(design_tokens::glyph::DRAFTS)?;
            pdf_icon.SetFontSize(28.0)?;
            ui::append(&container, &pdf_icon)?;
            let pdf_label = ui::caption("PDF")?;
            ui::append(&container, &pdf_label)?;
        }

        Ok(container)
    }

    /// Decode image bytes into a bitmap, asynchronously.
    ///
    /// `DataWriter.WriteBytes` only fills an internal buffer: the bytes reach
    /// the stream when `StoreAsync` completes (`DetachStream` does *not*
    /// flush). The store operation completes on a thread-pool thread, so the
    /// bitmap is handed back through the UI queue.
    pub(super) fn bytes_to_bitmap(
        bytes: &[u8],
        on_done: impl FnOnce(Result<mailin_winui_sys::BitmapImage>) + 'static,
    ) -> Result<()> {
        use mailin_winui_sys::{
            BitmapImage, IBitmapSource, IOutputStream, InMemoryRandomAccessStream,
        };
        use windows_core::Interface;

        // The image bytes go straight into an in-memory stream: the write
        // side of `IRandomAccessStream` is `IOutputStream`.
        let stream =
            mailin_winui_sys::activate::<InMemoryRandomAccessStream, InMemoryRandomAccessStream>()?;
        let output: IOutputStream = stream.cast()?;
        let writer = mailin_winui_sys::DataWriter::CreateDataWriter(&output)?;
        writer.WriteBytes(bytes)?;
        let operation = writer.StoreAsync()?;
        // Capture the queue on the UI thread; the store completes on a
        // thread-pool thread.
        let queue = mailin_winui_sys::DispatcherQueue::GetForCurrentThread()
            .context("the UI thread has no dispatcher queue")?;
        // The callback captures non-Send UI state but only ever runs on the
        // UI thread. Park it in an Rc slot handed over as a raw pointer (the
        // same pattern as `enqueue_ui_boxed`); it is taken exactly once,
        // inside the UI-thread closure below.
        type PreviewCallback = Box<dyn FnOnce(Result<mailin_winui_sys::BitmapImage>)>;
        let slot: Rc<RefCell<Option<PreviewCallback>>> =
            Rc::new(RefCell::new(Some(Box::new(on_done))));
        let slot_addr = Rc::into_raw(slot) as usize;
        operation.when(move |result| {
            let outcome = result
                .map_err(|error| anyhow::anyhow!("could not store the image bytes: {error:#}"))
                .and_then(|_| {
                    // The bytes are in the stream now; release the writer
                    // without detaching ownership of the stream.
                    let _ = writer.DetachStream();
                    stream.Seek(0)?;
                    let bitmap = mailin_winui_sys::activate::<BitmapImage, BitmapImage>()?;
                    let source: IBitmapSource = bitmap.cast()?;
                    source.SetSource(&stream)?;
                    Ok(bitmap)
                });
            let delivered = crate::webview::enqueue_ui_boxed(
                &queue,
                Box::new(move || {
                    // SAFETY: reconstructing the exact Rc leaked above, once,
                    // on the UI thread — the only thread that touches it.
                    let slot = unsafe {
                        Rc::from_raw(slot_addr as *const RefCell<Option<PreviewCallback>>)
                    };
                    if let Some(on_done) = slot.borrow_mut().take() {
                        on_done(outcome);
                    }
                }),
            );
            if let Err(error) = delivered {
                // The callback will never run: reclaim the slot so neither
                // it nor the callback is leaked.
                // SAFETY: the enqueued handler never ran; the Rc is ours.
                let slot =
                    unsafe { Rc::from_raw(slot_addr as *const RefCell<Option<PreviewCallback>>) };
                drop(slot);
                tracing::warn!(%error, "could not deliver the attachment preview");
            }
        })?;
        Ok(())
    }

    pub(super) fn save_attachment(
        self: &Rc<Self>,
        message_id: MessageId,
        attachment: AttachmentMeta,
    ) {
        let result = self.app.mailin.attachment(message_id, &attachment.part_id);
        match result {
            Ok(Some(data)) => match data.data {
                Some(bytes) => self.write_attachment(&attachment, bytes),
                None => self.request_attachment(message_id, attachment),
            },
            Ok(None) => self.request_attachment(message_id, attachment),
            Err(error) => {
                self.show_error(&format!("Could not read the attachment: {error}"));
            }
        }
    }

    pub(super) fn request_attachment(&self, message_id: MessageId, attachment: AttachmentMeta) {
        self.state().pending_attachments.push(PendingAttachment {
            message_id,
            attachment,
            target_dir: None,
        });
        self.app.engine.refresh_body(message_id);
        self.show_banner("Downloading attachment…");
    }

    /// Queue an attachment whose bytes are not cached yet for a folder
    /// chosen by the user (the "Download all…" flow).
    pub(super) fn request_attachment_to(
        &self,
        message_id: MessageId,
        attachment: AttachmentMeta,
        dir: std::path::PathBuf,
    ) {
        self.state().pending_attachments.push(PendingAttachment {
            message_id,
            attachment,
            target_dir: Some(dir),
        });
        self.app.engine.refresh_body(message_id);
    }

    pub(super) fn resolve_pending_attachment(&self, message_id: MessageId) {
        // Every queued attachment of this message is written now; a batch
        // download queues one entry per attachment.
        let pending = {
            let mut state = self.state();
            let mut resolved = Vec::new();
            let mut rest = Vec::new();
            for entry in state.pending_attachments.drain(..) {
                if entry.message_id == message_id {
                    resolved.push(entry);
                } else {
                    rest.push(entry);
                }
            }
            state.pending_attachments = rest;
            resolved
        };
        for pending in pending {
            match self
                .app
                .mailin
                .attachment(message_id, &pending.attachment.part_id)
                .ok()
                .flatten()
                .and_then(|data| data.data)
            {
                Some(bytes) => match pending.target_dir {
                    Some(dir) => self.write_attachment_to(&pending.attachment, bytes, &dir),
                    None => self.write_attachment(&pending.attachment, bytes),
                },
                None => {
                    self.show_error("Could not load the attachment; it may no longer be available.")
                }
            }
        }
    }

    pub(super) fn write_attachment(&self, attachment: &AttachmentMeta, bytes: Vec<u8>) {
        let Some(path) = platform::save_file("Save attachment", &attachment.display_name()) else {
            return;
        };
        match platform::save_attachment(&path, &bytes) {
            Ok(()) => self.show_banner("Attachment saved"),
            Err(message) => self.show_error(&message),
        }
    }

    /// Write an attachment into a folder the user picked earlier.
    pub(super) fn write_attachment_to(
        &self,
        attachment: &AttachmentMeta,
        bytes: Vec<u8>,
        dir: &std::path::Path,
    ) {
        let path = dir.join(crate::platform::safe_file_name(&attachment.display_name()));
        match platform::save_attachment(&path, &bytes) {
            Ok(()) => self.show_banner(&format!(
                "Saved {}",
                crate::platform::safe_file_name(&attachment.display_name())
            )),
            Err(message) => self.show_error(&message),
        }
    }

    /// Save every attachment of a message into one folder. Attachments whose
    /// bytes are not cached yet are queued and written when they arrive;
    /// the failures are reported together.
    pub(super) fn download_all_to(
        self: &Rc<Self>,
        message_id: MessageId,
        attachments: &[AttachmentMeta],
        dir: std::path::PathBuf,
    ) {
        let total = attachments.len();
        let mut saved = 0usize;
        let mut queued = 0usize;
        let mut failures: Vec<String> = Vec::new();
        for attachment in attachments {
            let name = crate::platform::safe_file_name(&attachment.display_name());
            match self.app.mailin.attachment(message_id, &attachment.part_id) {
                Ok(Some(data)) => match data.data {
                    Some(bytes) => match platform::save_attachment(&dir.join(&name), &bytes) {
                        Ok(()) => saved += 1,
                        Err(error) => failures.push(format!("{name}: {error}")),
                    },
                    None => {
                        queued += 1;
                        self.request_attachment_to(message_id, attachment.clone(), dir.clone());
                    }
                },
                Ok(None) => {
                    queued += 1;
                    self.request_attachment_to(message_id, attachment.clone(), dir.clone());
                }
                Err(error) => failures.push(format!("{name}: {error}")),
            }
        }
        let mut message = if queued > 0 {
            format!("Saved {saved} of {total}; downloading {queued} more…")
        } else if failures.is_empty() {
            format!(
                "Saved {}",
                mailin_core::plural(saved, "attachment", "attachments")
            )
        } else {
            format!(
                "Saved {saved}, couldn't save {}",
                mailin_core::plural(failures.len(), "attachment", "attachments")
            )
        };
        if let Some(first) = failures.first() {
            message.push_str(&format!(" ({first})"));
        }
        self.show_banner(&message);
    }

    pub(super) fn update_actions(&self, message: &MessageHeader) {
        let seen = message.is_seen();
        let flagged = message.is_flagged();
        // Glyph, accessible name and help text change together: the button
        // keeps its icon and screen readers hear the action it will perform.
        let _ = ui::set_icon_button(
            &self.widgets.read_button,
            if seen {
                design_tokens::glyph::MAIL_UNREAD
            } else {
                design_tokens::glyph::MAIL_READ
            },
            if seen { "Mark unread" } else { "Mark read" },
            if seen {
                "Mark as unread"
            } else {
                "Mark as read"
            },
        );
        let _ = ui::set_icon_button(
            &self.widgets.flag_button,
            if flagged {
                design_tokens::glyph::STAR_FILLED
            } else {
                design_tokens::glyph::STAR
            },
            if flagged { "Unstar" } else { "Star" },
            if flagged { "Remove star" } else { "Add star" },
        );
    }

    pub(super) fn show_reader_empty(&self) {
        let _ = ui::set_visible(&self.widgets.reader_empty, true);
        let _ = ui::set_visible(&self.widgets.reader_content, false);
        self.reader_open.set(false);
        self.apply_pane_layout();
    }

    /// Re-apply the single-pane/three-pane layout after a selection or resize.
    pub(super) fn apply_pane_layout(&self) {
        let widgets = &self.widgets;
        let width = self.window_width.get();
        let _ = apply_pane_columns(
            width < BREAKPOINT_MOBILE,
            width < BREAKPOINT_TABLET,
            self.reader_open.get(),
            self.sidebar_open.get(),
            &widgets.sidebar_pane,
            &widgets.list_pane,
            &widgets.reader_host,
            &widgets.sidebar_column,
            &widgets.list_column,
            &widgets.reader_column,
            &widgets.back_button,
        );
    }

    /// Leaving the single-pane reader returns to the message list.
    pub(super) fn close_reader(self: &Rc<Self>) {
        {
            let mut state = self.state();
            state.selection.message = None;
        }
        self.show_reader_empty();
    }

    pub(super) fn selected_message(&self) -> Option<MessageHeader> {
        let id = self.state().selection.message?;
        self.app.mailin.message(id).ok().flatten()
    }

    pub(super) fn toggle_seen(&self) {
        let Some(message) = self.selected_message() else {
            // A7: tell the user why nothing happened instead of a silent no-op.
            self.show_banner("Select a message first.");
            return;
        };
        if message.is_seen() {
            self.app
                .engine
                .set_flags(message.id, Vec::new(), vec!["\\Seen".to_owned()]);
        } else {
            self.app
                .engine
                .set_flags(message.id, vec!["\\Seen".to_owned()], Vec::new());
        }
    }

    pub(super) fn toggle_flagged(&self) {
        let Some(message) = self.selected_message() else {
            // A7: tell the user why nothing happened instead of a silent no-op.
            self.show_banner("Select a message first.");
            return;
        };
        if message.is_flagged() {
            self.app
                .engine
                .set_flags(message.id, Vec::new(), vec!["\\Flagged".to_owned()]);
        } else {
            self.app
                .engine
                .set_flags(message.id, vec!["\\Flagged".to_owned()], Vec::new());
        }
    }

    pub(super) fn archive_selected(&self) {
        let Some(message) = self.selected_message() else {
            // A7: tell the user why nothing happened instead of a silent no-op.
            self.show_banner("Select a message first.");
            return;
        };
        let ids = vec![message.id];
        let pairs = self.undo_pairs(&ids);
        self.app.engine.archive_messages(&ids);
        self.show_undo_banner("Archived 1 message", pairs);
    }

    pub(super) fn delete_selected(self: &Rc<Self>) {
        let Some(message) = self.selected_message() else {
            // A7: tell the user why nothing happened instead of a silent no-op.
            self.show_banner("Select a message first.");
            return;
        };
        let ids = vec![message.id];
        if self.delete_is_permanent(&ids) {
            let this = Rc::clone(self);
            self.confirm_destructive(
                "Delete this message permanently?",
                Self::PERMANENT_DELETE_DETAIL,
                "Delete",
                move || {
                    this.app.engine.permanently_delete_messages(&ids);
                    this.show_banner("Deleting permanently…");
                },
            );
            return;
        }
        let pairs = self.undo_pairs(&ids);
        self.app.engine.delete_messages(&ids);
        self.show_undo_banner("Moved 1 message to Trash", pairs);
    }

    pub(super) fn mark_selected_junk(&self, junk: bool) {
        let Some(message) = self.selected_message() else {
            // A7: tell the user why nothing happened instead of a silent no-op.
            self.show_banner("Select a message first.");
            return;
        };
        let ids = vec![message.id];
        let pairs = self.undo_pairs(&ids);
        self.app.engine.mark_messages_junk(&ids, junk);
        self.show_undo_banner(
            if junk {
                "Marked 1 message as Junk"
            } else {
                "Moved 1 message to Inbox"
            },
            pairs,
        );
    }

    /// The ids an accelerator acts on: everything ticked, or the keyboard
    /// cursor when nothing is ticked, or the open reader message.
    pub(super) fn action_ids(&self) -> Vec<MessageId> {
        let state = self.state();
        if !state.selected.is_empty() {
            return state.selected.iter().copied().collect();
        }
        if let Some(focus) = state.focus {
            return vec![focus];
        }
        state.selection.message.into_iter().collect()
    }

    /// Untick every row, leaving the keyboard cursor alone. Accelerator
    /// actions call this after the engine acks the command; the row rebuild
    /// that follows re-syncs the checkboxes anyway.
    pub(super) fn clear_tick(&self) {
        {
            let mut state = self.state();
            state.selected.clear();
        }
        self.checkboxes.borrow_mut().clear();
        self.update_bulk_bar();
    }

    pub(super) fn plural_messages(count: usize) -> String {
        mailin_core::plural(count, "message", "messages")
    }

    pub(super) fn archive_ids(&self, ids: &[MessageId]) {
        if ids.is_empty() {
            return;
        }
        let count = ids.len();
        let pairs = self.undo_pairs(ids);
        self.app.engine.archive_messages(ids);
        let text = if count == 1 {
            "Archived 1 message".to_owned()
        } else {
            format!("Archived {}", Self::plural_messages(count))
        };
        self.show_undo_banner(&text, pairs);
        self.clear_tick();
    }

    pub(super) fn delete_ids(self: &Rc<Self>, ids: &[MessageId]) {
        if ids.is_empty() {
            return;
        }
        let count = ids.len();
        if self.delete_is_permanent(ids) {
            let ids = ids.to_vec();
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
                    this.clear_tick();
                },
            );
            return;
        }
        let pairs = self.undo_pairs(ids);
        self.app.engine.delete_messages(ids);
        let text = if count == 1 {
            "Moved 1 message to Trash".to_owned()
        } else {
            format!("Moved {} to Trash", Self::plural_messages(count))
        };
        self.show_undo_banner(&text, pairs);
        self.clear_tick();
    }

    pub(super) fn permanently_delete_ids(self: &Rc<Self>, ids: &[MessageId]) {
        if ids.is_empty() {
            return;
        }
        let ids = ids.to_vec();
        let count = ids.len();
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
                this.clear_tick();
            },
        );
    }

    pub(super) fn junk_ids(&self, ids: &[MessageId], junk: bool) {
        if ids.is_empty() {
            return;
        }
        let count = ids.len();
        let pairs = self.undo_pairs(ids);
        self.app.engine.mark_messages_junk(ids, junk);
        let text = if junk {
            if count == 1 {
                "Marked 1 message as Junk".to_owned()
            } else {
                format!("Marked {} as Junk", Self::plural_messages(count))
            }
        } else if count == 1 {
            "Moved 1 message to Inbox".to_owned()
        } else {
            format!("Moved {} to Inbox", Self::plural_messages(count))
        };
        self.show_undo_banner(&text, pairs);
        self.clear_tick();
    }

    /// Run a quick action on a specific message (from hover/swipe).
    pub(super) fn run_quick_action(
        self: &Rc<Self>,
        action: mailin_core::config::QuickAction,
        message_id: MessageId,
    ) {
        use mailin_core::config::QuickAction;
        let ids = vec![message_id];
        match action {
            QuickAction::Archive => {
                let pairs = self.undo_pairs(&ids);
                self.app.engine.archive_messages(&ids);
                self.show_undo_banner("Archived 1 message", pairs);
            }
            QuickAction::Delete => {
                if self.delete_is_permanent(&ids) {
                    let this = Rc::clone(self);
                    self.confirm_destructive(
                        "Delete this message permanently?",
                        Self::PERMANENT_DELETE_DETAIL,
                        "Delete",
                        move || {
                            this.app.engine.permanently_delete_messages(&ids);
                            this.show_banner("Deleting permanently…");
                        },
                    );
                    return;
                }
                let pairs = self.undo_pairs(&ids);
                self.app.engine.delete_messages(&ids);
                self.show_undo_banner("Moved 1 message to Trash", pairs);
            }
            QuickAction::Junk => {
                let pairs = self.undo_pairs(&ids);
                self.app.engine.mark_messages_junk(&ids, true);
                self.show_undo_banner("Marked 1 message as Junk", pairs);
            }
            QuickAction::Flag => {
                self.app
                    .engine
                    .bulk_set_flags(&ids, vec!["\\Flagged".to_owned()], Vec::new());
            }
            QuickAction::Unflag => {
                self.app
                    .engine
                    .bulk_set_flags(&ids, Vec::new(), vec!["\\Flagged".to_owned()]);
            }
            QuickAction::MarkRead => {
                self.app
                    .engine
                    .bulk_set_flags(&ids, vec!["\\Seen".to_owned()], Vec::new());
            }
            QuickAction::MarkUnread => {
                self.app
                    .engine
                    .bulk_set_flags(&ids, Vec::new(), vec!["\\Seen".to_owned()]);
            }
        }
    }

    /// Handle "Mark as read" action from a notification.
    ///
    /// `ids` are the message IDs the toast was about; when it is empty the
    /// action falls back to the account's unread inbox messages.
    pub(super) fn notification_mark_read(&self, account_id: AccountId, ids: Vec<MessageId>) {
        if ids.is_empty() {
            // An empty id list means the toast arguments were truncated or
            // malformed. Acting on "every unread message" instead would
            // touch mail the user never saw in the notification.
            tracing::warn!(%account_id, "the toast carried no message ids; nothing marked");
            return;
        }
        self.app
            .engine
            .bulk_set_flags(&ids, vec!["\\Seen".to_owned()], Vec::new());
        self.show_banner("Marked as read");
    }

    /// Handle "Archive" action from a notification.
    pub(super) fn notification_archive(&self, account_id: AccountId, ids: Vec<MessageId>) {
        if ids.is_empty() {
            // See `notification_mark_read`: an empty list never means "all".
            tracing::warn!(%account_id, "the toast carried no message ids; nothing archived");
            return;
        }
        self.app.engine.archive_messages(&ids);
        self.show_banner("Archiving…");
    }

    /// Handle the "Open" action from a notification: bring the window
    /// forward, switch to the account the toast was about and show the
    /// newest message it mentioned.
    pub(super) fn notification_open(self: &Rc<Self>, account_id: AccountId, ids: Vec<MessageId>) {
        let _ = self.widgets.window.Activate();
        if self.state().selection.account != Some(account_id) {
            self.select_account(account_id);
        }
        let Some(message_id) = ids.first().copied() else {
            // Nothing specific to open: the inbox of the selected account is
            // on screen.
            return;
        };
        let Ok(Some(header)) = self.app.mailin.message(message_id) else {
            self.show_error("Could not open the message");
            return;
        };
        self.open_message(header);
    }
}

/// What the reader worker prepared for one message. Building it touches the
/// store, the keyring (trusted-sender check) and the inline-image bytes, so
/// it all happens off the UI thread; only the widgets are touched afterwards.
enum ReaderContent {
    Pgp(mailin_core::model::PgpMime),
    Failed(String),
    /// The body was fetched but has no readable content.
    Empty,
    /// The body is not cached yet: ask the engine to fetch it.
    NotFetched,
    Text(String),
    HtmlOnly,
    Html {
        document: String,
        unresolved_cids: usize,
        allow_remote: bool,
        has_remote: bool,
        sender_domain: Option<String>,
    },
}

/// Prepare the reader content on a worker thread. Mirrors the GTK client's
/// `fetch_reader_content`: no widget or `Rc` access, only `Send` core handles.
fn fetch_reader_content(
    mailin: &Arc<mailin_core::client::Mailin>,
    message_id: MessageId,
    account_id: Option<mailin_core::AccountId>,
    sender_domain: Option<String>,
    html_enabled: bool,
    remote_content_enabled: bool,
    remote_allowed: bool,
) -> ReaderContent {
    if let Ok(Some(pgp)) = mailin.pgp_mime(message_id) {
        return ReaderContent::Pgp(pgp);
    }
    let body = match mailin.message_body(message_id) {
        Ok(body) => body,
        Err(error) => return ReaderContent::Failed(error.to_string()),
    };
    let Some((text, html)) = body else {
        let fetched = mailin
            .message(message_id)
            .ok()
            .flatten()
            .is_some_and(|message| message.body_fetched);
        return if fetched {
            ReaderContent::Empty
        } else {
            ReaderContent::NotFetched
        };
    };
    let has_text = text.as_deref().is_some_and(|text| !text.trim().is_empty());
    let has_html = html.as_deref().is_some_and(|html| !html.trim().is_empty());
    if has_html && html_enabled {
        let html_body = html.as_deref().unwrap_or_default();
        // The sender domain may only be known to the store when the message
        // is not in the loaded list: look it up here.
        let sender_domain = sender_domain.or_else(|| {
            mailin
                .message(message_id)
                .ok()
                .flatten()
                .and_then(|header| header.from_domain().map(str::to_owned))
        });
        // The trusted-sender check reads the account (and its keyring entry):
        // it happens here, on the worker.
        let trusted = sender_domain.as_deref().is_some_and(|domain| {
            account_id.is_some_and(|account_id| {
                mailin
                    .account(&account_id)
                    .ok()
                    .flatten()
                    .is_some_and(|account| account.remote_domain_allowed(domain))
            })
        });
        let allow_remote = remote_content_enabled || remote_allowed || trusted;
        // Inline attachments live in the store: read their bytes and rewrite
        // the `cid:` references to `data:` URLs here.
        let images: Vec<(String, String)> = mailin
            .list_attachments(message_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|attachment| attachment.is_inline)
            .filter_map(|attachment| {
                let content_id = attachment.content_id?;
                let data = mailin
                    .attachment(message_id, &attachment.part_id)
                    .ok()
                    .flatten()?
                    .data?;
                Some((content_id, html::data_url(&attachment.mime_type, &data)))
            })
            .collect();
        let (document, nonce) = html::document_with_nonce(html_body, allow_remote, &images);
        // The find-in-message script is appended after sanitizing, so it never
        // runs message content.
        let document = inject_find_script(&document, &nonce);
        let unresolved_cids = mailin_core::cid::references(&document).len();
        let has_remote = html::has_remote_content(html_body);
        return ReaderContent::Html {
            document,
            unresolved_cids,
            allow_remote,
            has_remote,
            sender_domain,
        };
    }
    if has_text {
        return ReaderContent::Text(text.unwrap_or_default());
    }
    if has_html {
        return ReaderContent::HtmlOnly;
    }
    ReaderContent::Empty
}
