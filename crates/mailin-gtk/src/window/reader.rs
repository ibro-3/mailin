//! Reader: body rendering, attachments, PGP and find-in-message.
//!
//! Split out of `window.rs` (move-only): these methods belong to
//! [`MainWindow`] and reach its widgets and state through `self`.

use super::*;

impl MainWindow {
    // --------------------------------------------------------------- reader

    pub(super) fn open_message(self: &Rc<Self>, message: &MessageHeader) {
        // A draft opens in the composer rather than the reader, ready to be
        // resumed and sent.
        let is_draft = message.is_draft()
            || self
                .folders
                .borrow()
                .iter()
                .find(|folder| folder.id == message.folder_id)
                .is_some_and(|folder| folder.role == FolderRole::Drafts);
        if is_draft {
            // The selection signal and row activation both reach this
            // method: focus an already-open composer instead of spawning a
            // second window for the same draft.
            if let Some((draft_id, window)) = self.last_draft.borrow().as_ref()
                && *draft_id == message.id
                && let Some(window) = window.upgrade()
            {
                window.present();
                return;
            }
            // Reading the draft body hits the store: do it on a worker. In
            // the unified inbox no account is selected; recover the draft's
            // account from its folder in the worker.
            let account_id = self.selection.borrow().account;
            let folder_id = message.folder_id;
            let mailin = std::sync::Arc::clone(&self.app.mailin);
            let window_id = self.window_id.get();
            let message_id = message.id;
            let message = message.clone();
            background::spawn_result(
                move || {
                    let account_id = account_id.or_else(|| {
                        mailin
                            .folder(folder_id)
                            .ok()
                            .flatten()
                            .map(|folder| folder.account_id)
                    });
                    let Some(account_id) = account_id else {
                        return Err(
                            "could not determine which account this draft belongs to".to_owned()
                        );
                    };
                    // The account is loaded here too: reading it asks the
                    // keyring for the credentials.
                    let account = mailin
                        .account(&account_id)
                        .map_err(|error| error.to_string())?
                        .ok_or_else(|| "the account is no longer available".to_owned())?;
                    let body = mailin
                        .message_body(message.id)
                        .map_err(|error| error.to_string())?
                        .and_then(|(text, _)| text);
                    let draft = mailin_core::compose::draft_from_header(&message, body.as_deref());
                    Ok::<_, String>((account, draft))
                },
                move |result| {
                    let Some(this) = live_window() else {
                        return;
                    };
                    if this.window_id.get() != window_id {
                        // A newer window replaced this one.
                        return;
                    }
                    let (account, draft) = match result {
                        Ok(Ok(value)) => value,
                        Ok(Err(error)) => {
                            this.toast(&format!("Could not open the draft: {error}"));
                            return;
                        }
                        Err(failed) => {
                            this.toast(&format!("Could not open the draft: {}", failed.message));
                            return;
                        }
                    };
                    if let Some(window) = this.open_compose(account, draft) {
                        *this.last_draft.borrow_mut() = Some((message_id, window));
                    }
                },
            );
            return;
        }

        // The row that is already open must not re-run the open side
        // effects: both row activation and selection changes call this.
        if self.selection.borrow().message == Some(message.id) {
            return;
        }

        let is_mobile = self.selection.borrow().is_mobile;

        self.selection.borrow_mut().message = Some(message.id);
        if self.remote_allowed.get() != Some(message.id) {
            self.remote_allowed.set(None);
        }

        // Mobile: push to navigation stack, show the reader full-screen
        if is_mobile {
            self.selection
                .borrow_mut()
                .nav_stack
                .push(NavTarget::MessageReader);
            self.widgets.list_pane.set_visible(false);
            self.widgets.reader_stack.set_visible(true);
            let back_button = &self.widgets.back_button;
            back_button.set_visible(true);
        }

        self.widgets.reader_stack.set_visible_child_name("message");
        self.render_headers(message);
        self.render_attachments(message.id);
        self.render_body(message.id);
        self.update_actions(message);
        if self.app.config.borrow().ui.mark_read_on_open && !message.is_seen() {
            self.app
                .engine
                .set_flags(message.id, vec!["\\Seen".to_owned()], Vec::new());
        }
    }

    pub(super) fn render_headers(&self, message: &MessageHeader) {
        self.widgets
            .reader_subject
            .set_text(&format::subject_label(message));
        let from_name = message.from_name.as_deref().unwrap_or("").trim();
        let from_addr = message.from_addr.as_deref().unwrap_or("").trim();
        let avatar_text = if from_name.is_empty() {
            from_addr
        } else {
            from_name
        };
        self.widgets
            .reader_avatar
            .set_text(Some(if avatar_text.is_empty() {
                "?"
            } else {
                avatar_text
            }));
        self.widgets.reader_from.set_text(&message.from_display());

        if message.to_addrs.is_empty() {
            self.widgets.reader_to.set_visible(false);
        } else {
            self.widgets
                .reader_to
                .set_text(&format!("To: {}", message.to_addrs));
            self.widgets.reader_to.set_visible(true);
        }
        if message.cc_addrs.is_empty() {
            self.widgets.reader_cc.set_visible(false);
        } else {
            self.widgets
                .reader_cc
                .set_text(&format!("Cc: {}", message.cc_addrs));
            self.widgets.reader_cc.set_visible(true);
        }

        let timestamp = message.sent_at.unwrap_or(message.received_at);
        self.widgets
            .reader_date
            .set_text(&format::full_date(timestamp));
    }

    /// Header for `message_id` from the loaded message list.
    ///
    /// This never touches the store, so it is safe to call on the UI thread.
    pub(super) fn header_from_list(&self, message_id: MessageId) -> Option<MessageHeader> {
        self.messages
            .borrow()
            .iter()
            .find(|message| message.id == message_id)
            .cloned()
    }

    /// Persist "always allow" for the sender's domain on the current account
    /// and re-render the message with remote content enabled.
    pub(super) fn trust_current_sender(&self) {
        let (message_id, account_id) = {
            let selection = self.selection.borrow();
            (selection.message, selection.account)
        };
        let (Some(message_id), Some(account_id)) = (message_id, account_id) else {
            return;
        };
        let Some(domain) = self
            .header_from_list(message_id)
            .and_then(|header| header.from_domain().map(str::to_owned))
        else {
            return;
        };
        // Reading the account asks the keyring for its credentials and
        // persisting the allowlist writes the account row (and the OAuth
        // token in the keyring): both happen off the main thread.
        let mailin = std::sync::Arc::clone(&self.app.mailin);
        let window_id = self.window_id.get();
        let domain_for_worker = domain.clone();
        background::spawn_result(
            move || {
                let account = mailin
                    .account(&account_id)
                    .map_err(|error| error.to_string())?;
                let Some(mut account) = account else {
                    return Ok::<bool, String>(false);
                };
                if !account.allow_remote_domain(&domain_for_worker) {
                    return Ok(false);
                }
                mailin
                    .save_account(&account, None)
                    .map_err(|error| error.to_string())?;
                Ok(true)
            },
            move |result| {
                let Some(this) = live_window() else {
                    return;
                };
                if this.window_id.get() != window_id {
                    return;
                }
                match result {
                    Ok(Ok(true)) => {
                        this.remote_allowed.set(Some(message_id));
                        this.widgets.remote_panel.set_reveal_child(false);
                        this.toast(&format!("Always showing content from @{domain}"));
                        this.render_body(message_id);
                    }
                    Ok(Ok(false)) => {}
                    Ok(Err(error)) => {
                        this.show_error(&error);
                    }
                    Err(failed) => {
                        this.show_error(&format!(
                            "Could not save the sender allowlist: {}",
                            failed.message
                        ));
                    }
                }
            },
        );
    }

    pub(super) fn render_body(&self, message_id: MessageId) {
        // Invalidate any background finalization that is still pending for a
        // previous render (e.g. inline images), then rebuild the content.
        let reader_generation = self.reader_generation.get().wrapping_add(1);
        self.reader_generation.set(reader_generation);
        clear_box(&self.widgets.reader_body);
        self.widgets.remote_panel.set_reveal_child(false);

        // Reading the body, the inline images and rewriting the HTML are all
        // expensive: they run on a worker and only the widgets are touched
        // on the main thread.
        let account_id = self.selection.borrow().account;
        // The sender domain is taken from the loaded list; the worker falls
        // back to the store when the message is not in it.
        let sender_domain = self
            .header_from_list(message_id)
            .and_then(|header| header.from_domain().map(str::to_owned));
        let html_enabled = self.html_mode_for(message_id);
        let remote_content_enabled = self.app.config.borrow().ui.remote_content_enabled;
        let remote_allowed = self.remote_allowed.get() == Some(message_id);
        let mailin = std::sync::Arc::clone(&self.app.mailin);
        let window_id = self.window_id.get();
        self.widgets
            .reader_body
            .append(&loading_body("Loading message…"));
        background::spawn_result(
            move || {
                Self::fetch_reader_content(
                    &mailin,
                    message_id,
                    account_id,
                    sender_domain,
                    html_enabled,
                    remote_content_enabled,
                    remote_allowed,
                )
            },
            move |result| {
                let Some(this) = live_window() else {
                    return;
                };
                if this.window_id.get() != window_id {
                    // A newer window replaced this one.
                    return;
                }
                let Ok(content) = result else {
                    tracing::error!("the reader worker failed");
                    return;
                };
                if this.closed.get()
                    || this.reader_generation.get() != reader_generation
                    || this.selection.borrow().message != Some(message_id)
                {
                    return;
                }
                this.apply_reader_content(message_id, content);
            },
        );
    }

    /// Show the content the reader worker prepared.
    pub(super) fn apply_reader_content(&self, message_id: MessageId, content: ReaderContent) {
        clear_box(&self.widgets.reader_body);
        match content {
            ReaderContent::Pgp(pgp) => {
                self.render_pgp_body(message_id, &pgp);
            }
            ReaderContent::Html {
                document,
                unresolved_cids,
                allow_remote,
                has_remote,
                sender_domain,
            } => {
                self.set_html_button(true, true);
                let view = self.html_view();
                view.load_html(&document, None);
                *self.find_target_view.borrow_mut() = Some(view.clone());
                self.widgets.reader_body.append(&view);
                // If cid: image sources remain unresolved after rewriting,
                // show a small notice (M4-D). The check parses the markup
                // instead of grepping for `cid:` so quoted text and
                // `data-src` attributes do not raise a false alarm.
                if unresolved_cids > 0 {
                    self.widgets.reader_body.append(&notice_body(&format!(
                        "{} couldn't be loaded.",
                        mailin_core::plural(unresolved_cids, "inline image", "inline images")
                    )));
                }
                if !allow_remote && has_remote {
                    match sender_domain {
                        Some(domain) => {
                            self.widgets
                                .remote_trust
                                .set_label(&format!("Always allow @{domain}"));
                            self.widgets.remote_trust.set_visible(true);
                        }
                        None => self.widgets.remote_trust.set_visible(false),
                    }
                    self.widgets.remote_panel.set_reveal_child(true);
                }
            }
            ReaderContent::Text { body, has_html } => {
                self.set_html_button(has_html, false);
                self.reset_find();
                self.widgets.reader_body.append(&text_body(&body));
            }
            ReaderContent::HtmlOnly => {
                self.set_html_button(true, false);
                self.reset_find();
                self.widgets.reader_body.append(&notice_with_action_body(
                    "This message has no text body.",
                    "Show HTML",
                    {
                        move || {
                            // Handled through the live window to avoid holding
                            // an `Rc` cycle in the widget tree.
                            if let Some(window) = live_window() {
                                window.html_modes.borrow_mut().insert(message_id, true);
                                window.render_body(message_id);
                            }
                        }
                    },
                ));
            }
            ReaderContent::Empty => {
                self.set_html_button(false, false);
                self.reset_find();
                self.widgets
                    .reader_body
                    .append(&notice_body("This message has no text body."));
            }
            ReaderContent::NotFetched => {
                self.widgets.reader_body.append(&skeleton_body());
                self.app.engine.fetch_body(message_id);
            }
            ReaderContent::Failed(details) => {
                self.widgets
                    .reader_body
                    .append(&failure_body(&details, message_id));
            }
        }
    }

    /// Update the HTML/plain-text toggle without triggering a re-render.
    pub(super) fn set_html_button(&self, has_html: bool, active: bool) {
        self.programmatic.set(true);
        self.widgets.html_button.set_sensitive(has_html);
        self.widgets.html_button.set_active(active);
        self.programmatic.set(false);
    }

    /// Drop the find-in-message state of the previous body.
    pub(super) fn reset_find(&self) {
        self.widgets.reader_find_revealer.set_reveal_child(false);
        self.widgets.reader_find_entry.set_text("");
        self.widgets.reader_find_status.set_text("");
        *self.find_target_view.borrow_mut() = None;
        if let Some(view) = self.html_view.borrow().as_ref()
            && let Some(fc) = view.find_controller()
        {
            fc.search_finish();
        }
    }

    /// Read the message and prepare its reader content off the main thread.
    ///
    /// The body, the inline images and the HTML rewrite are all proportional
    /// to the size of the message, so none of them may run on the UI thread.
    pub(super) fn fetch_reader_content(
        mailin: &std::sync::Arc<mailin_core::client::Mailin>,
        message_id: MessageId,
        account_id: Option<AccountId>,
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
            // The sender domain may only be known to the store when the
            // message is not in the loaded list: look it up here.
            let sender_domain = sender_domain.or_else(|| {
                mailin
                    .message(message_id)
                    .ok()
                    .flatten()
                    .and_then(|header| header.from_domain().map(str::to_owned))
            });
            // The trusted-sender check reads the account (and its keyring
            // entry): it happens here, on the worker.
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
            // Inline attachments live in the store: read their bytes and
            // rewrite the `cid:` references to `data:` URLs here.
            let inline_parts: Vec<(String, String, String)> = mailin
                .list_attachments(message_id)
                .unwrap_or_default()
                .into_iter()
                .filter(|attachment| attachment.is_inline)
                .filter_map(|attachment| {
                    let content_id = attachment.content_id?;
                    Some((content_id, attachment.part_id, attachment.mime_type))
                })
                .collect();
            let images = Self::fetch_inline_images(mailin, message_id, inline_parts);
            let document = html::document(html_body, allow_remote, &images);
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
            return ReaderContent::Text {
                body: text.unwrap_or_default(),
                has_html,
            };
        }
        if has_html {
            return ReaderContent::HtmlOnly;
        }
        ReaderContent::Empty
    }

    /// Render the placeholder for a PGP-protected message and decrypt/verify on demand.
    pub(super) fn render_pgp_body(&self, message_id: MessageId, pgp: &mailin_core::PgpMime) {
        *self.find_target_view.borrow_mut() = None;
        self.widgets.reader_find_revealer.set_reveal_child(false);
        self.widgets.reader_find_entry.set_text("");
        self.widgets.reader_find_status.set_text("");
        let encrypted = pgp.kind == mailin_core::PgpMimeKind::Encrypted;
        let title = if encrypted {
            "This message is encrypted with OpenPGP."
        } else {
            "This message is signed with OpenPGP."
        };
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let action_label = gtk::Label::new(Some(title));
        action_label.set_xalign(0.0);
        action_label.set_hexpand(true);
        action_label.set_wrap(true);
        let action = gtk::Button::with_label(if encrypted { "Decrypt" } else { "Verify" });
        action.add_css_class("suggested-action");
        actions.append(&action_label);
        actions.append(&action);
        actions.set_margin_top(6);
        actions.set_margin_bottom(6);

        let status = gtk::Label::new(None);
        status.set_xalign(0.0);
        status.set_wrap(true);
        status.set_visible(false);
        status.set_accessible_role(gtk::AccessibleRole::Status);

        let holder = gtk::Box::new(gtk::Orientation::Vertical, 8);
        self.widgets.reader_body.append(&actions);
        self.widgets.reader_body.append(&status);
        self.widgets.reader_body.append(&holder);

        let mailin = std::sync::Arc::clone(&self.app.mailin);
        let config = Rc::clone(&self.app.config);
        let actions_for_click = actions.clone();
        let status_for_click = status.clone();
        let holder_for_click = holder.clone();
        let find_target_for_click = Rc::clone(&self.find_target_view);
        let find_status_for_click = self.widgets.reader_find_status.clone();
        action.connect_clicked(move |button| {
            button.set_sensitive(false);
            button.set_label("Decrypting…");
            status_for_click.set_text("");
            status_for_click.set_visible(false);
            let mailin = std::sync::Arc::clone(&mailin);
            let config = Rc::clone(&config);
            let actions_for_click = actions_for_click.clone();
            let status_for_click = status_for_click.clone();
            let holder_for_click = holder_for_click.clone();
            let find_target_for_click = Rc::clone(&find_target_for_click);
            let find_status_for_click = find_status_for_click.clone();
            let button = button.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let result = mailin.decrypted_body(message_id);
                let _ = tx.send(result);
            });
            glib::timeout_add_local(Duration::from_millis(50), move || {
                match rx.try_recv() {
                    Ok(Ok((text, html_body, signature))) => {
                        if holder_for_click.parent().is_none() {
                            // The user opened another message (or re-rendered
                            // this one) while the decrypt was running: the
                            // placeholder widgets are detached. Updating them
                            // here would repoint the shared find-in-message
                            // target at a stale view, so just stop polling.
                            return glib::ControlFlow::Break;
                        }
                        actions_for_click.set_visible(false);
                        status_for_click.set_text(&format!(
                            "OpenPGP signature: {}",
                            signature_label(signature)
                        ));
                        status_for_click.set_visible(true);
                        clear_box(&holder_for_click);
                        *find_target_for_click.borrow_mut() = None;

                        let has_html =
                            html_body.as_deref().is_some_and(|html| !html.trim().is_empty());
                        let has_text =
                            text.as_deref().is_some_and(|text| !text.trim().is_empty());
                        let want_html = has_html && config.borrow().ui.html_enabled;
                        if want_html {
                            let view = html::new_view();
                            view.load_html(
                                &html::document(
                                    html_body.as_deref().unwrap_or_default(),
                                    false,
                                    &[],
                                ),
                                None,
                            );
                            if let Some(fc) = view.find_controller() {
                                let st = find_status_for_click.clone();
                                fc.connect_found_text(move |_, match_count| {
                                    if match_count == 0 {
                                        st.set_text("No matches");
                                    } else {
                                        st.set_text(&format!("{match_count} matches"));
                                    }
                                });
                                let st = find_status_for_click.clone();
                                fc.connect_counted_matches(move |_, match_count| {
                                    if match_count == 0 {
                                        st.set_text("No matches");
                                    } else {
                                        st.set_text(&format!("{match_count} matches"));
                                    }
                                });
                            }
                            *find_target_for_click.borrow_mut() = Some(view.clone());
                            holder_for_click.append(&view);
                        } else if has_text {
                            holder_for_click
                                .append(&text_body(text.as_deref().unwrap_or_default()));
                        } else if has_html {
                            holder_for_click.append(&notice_body(
                                "This message only provides an HTML body. Enable HTML in Preferences to show it.",
                            ));
                        } else {
                            holder_for_click.append(&notice_body(
                                "The decrypted message has no readable body.",
                            ));
                        }
                        glib::ControlFlow::Break
                    }
                    Ok(Err(error)) => {
                        button.set_sensitive(true);
                        button.set_label("Decrypt");
                        let msg = error.to_string();
                        let friendly = if msg.to_ascii_lowercase().contains("secret key")
                            || msg.to_ascii_lowercase().contains("no key")
                            || msg.to_ascii_lowercase().contains("private key")
                        {
                            "No matching secret key is available for this message. Import your key in Account Settings → Encryption.".to_owned()
                        } else {
                            format!("Couldn't decrypt this message: {msg}")
                        };
                        status_for_click.set_text(&friendly);
                        status_for_click.add_css_class("error");
                        status_for_click.set_visible(true);
                        glib::ControlFlow::Break
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        button.set_sensitive(true);
                        button.set_label("Decrypt");
                        status_for_click.set_text("Couldn't decrypt this message.");
                        status_for_click.set_visible(true);
                        glib::ControlFlow::Break
                    }
                }
            });
        });
    }

    pub(super) fn html_view(&self) -> webkit6::WebView {
        let mut slot = self.html_view.borrow_mut();
        if let Some(view) = slot.as_ref() {
            return view.clone();
        }
        let view = html::new_view();
        if let Some(fc) = view.find_controller() {
            let status = self.widgets.reader_find_status.clone();
            fc.connect_found_text(move |_, match_count| {
                if match_count == 0 {
                    status.set_text("No matches");
                } else {
                    status.set_text(&format!("{match_count} matches"));
                }
            });
            let status = self.widgets.reader_find_status.clone();
            fc.connect_counted_matches(move |_, match_count| {
                if match_count == 0 {
                    status.set_text("No matches");
                } else {
                    status.set_text(&format!("{match_count} matches"));
                }
            });
        }
        *slot = Some(view.clone());
        view
    }

    /// Load inline attachment bodies on a background thread and turn them into
    /// `data:` URLs. `parts` carries the `(content_id, part_id, mime_type)`
    /// triples snapshotted on the main thread by `render_body`.
    pub(super) fn fetch_inline_images(
        mailin: &std::sync::Arc<mailin_core::client::Mailin>,
        message_id: MessageId,
        parts: Vec<(String, String, String)>,
    ) -> Vec<(String, String)> {
        parts
            .into_iter()
            .filter_map(|(content_id, part_id, mime_type)| {
                let data = mailin
                    .attachment(message_id, &part_id)
                    .ok()
                    .flatten()?
                    .data?;
                Some((content_id, html::data_url(&mime_type, &data)))
            })
            .collect()
    }

    /// Decode an attachment thumbnail on a background thread and return it as
    /// PNG bytes. gdk-pixbuf decoding is thread-safe, and the encoded result
    /// is plain data, so it can cross the thread boundary (`Pixbuf` itself is
    /// not `Send`).
    pub(super) fn decode_attachment_thumbnail(
        mailin: &std::sync::Arc<mailin_core::client::Mailin>,
        message_id: MessageId,
        part_id: &str,
    ) -> Option<Vec<u8>> {
        let data = mailin
            .attachment(message_id, part_id)
            .ok()
            .flatten()?
            .data?;
        let pixbuf = Self::bytes_to_pixbuf(&data).ok()?;
        let (width, height) = (pixbuf.width().max(1), pixbuf.height().max(1));
        let scale = (128.0 / width.max(height) as f64).min(1.0);
        let thumbnail = if scale < 1.0 {
            let thumb_width = (width as f64 * scale).max(1.0) as i32;
            let thumb_height = (height as f64 * scale).max(1.0) as i32;
            pixbuf.scale_simple(thumb_width, thumb_height, gdk_pixbuf::InterpType::Bilinear)?
        } else {
            pixbuf
        };
        thumbnail.save_to_bufferv("png", &[]).ok()
    }

    /// Turn encoded thumbnail bytes into a texture. Must run on the main
    /// thread; the image is already small, so decoding it here is cheap.
    pub(super) fn texture_from_png(png: Vec<u8>) -> Option<gtk::gdk::Texture> {
        let bytes = glib::Bytes::from(png.as_slice());
        gtk::gdk::Texture::from_bytes(&bytes).ok()
    }

    pub(super) fn bytes_to_pixbuf(bytes: &[u8]) -> Result<gdk_pixbuf::Pixbuf, glib::Error> {
        let loader = gdk_pixbuf::PixbufLoader::new();
        loader.write(bytes)?;
        loader.close()?;
        loader.pixbuf().ok_or_else(|| {
            glib::Error::new(
                gdk_pixbuf::PixbufError::InsufficientMemory,
                "Failed to load pixbuf",
            )
        })
    }

    pub(super) fn render_attachments(&self, message_id: MessageId) {
        clear_box(&self.widgets.reader_attachments);
        // The attachment list is a store read shared with the sync writers:
        // fetch it on a worker so opening a message never stalls behind a
        // bulk insert. The generation guard drops results for a message the
        // user has already moved on from.
        let generation = self.attachment_generation.get() + 1;
        self.attachment_generation.set(generation);
        let mailin = std::sync::Arc::clone(&self.app.mailin);
        let window_id = self.window_id.get();
        background::spawn_result(
            move || mailin.list_attachments(message_id).unwrap_or_default(),
            move |result| {
                let Ok(attachments) = result else {
                    tracing::error!("the attachment list worker failed");
                    return;
                };
                let Some(this) = live_window() else {
                    return;
                };
                if this.window_id.get() != window_id
                    || this.attachment_generation.get() != generation
                {
                    return;
                }
                this.render_attachment_rows(message_id, attachments);
            },
        );
    }

    pub(super) fn render_attachment_rows(
        &self,
        message_id: MessageId,
        attachments: Vec<AttachmentMeta>,
    ) {
        clear_box(&self.widgets.reader_attachments);
        let inline_count = attachments
            .iter()
            .filter(|attachment| attachment.is_inline)
            .count();
        let visible: Vec<_> = attachments
            .into_iter()
            .filter(|attachment| !attachment.is_inline)
            .collect();
        if visible.is_empty() && inline_count == 0 {
            self.widgets.reader_attachments.set_visible(false);
            return;
        }
        if inline_count > 0 {
            let label = gtk::Label::new(Some(mailin_core::plural_noun(
                inline_count as u32,
                "inline image",
                "inline images",
            )));
            label.set_xalign(0.0);
            label.add_css_class("dim-label");
            label.add_css_class("caption");
            self.widgets.reader_attachments.append(&label);
        }
        if visible.is_empty() {
            self.widgets.reader_attachments.set_visible(true);
            return;
        }

        // "Save all" button when multiple attachments
        if visible.len() > 1 {
            let download_all_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            download_all_row.add_css_class("card");
            download_all_row.set_margin_top(2);
            download_all_row.set_margin_bottom(2);
            let download_all = gtk::Button::with_label("Save all");
            download_all.add_css_class("flat");
            download_all.set_margin_start(10);
            let app = Rc::clone(&self.app);
            let window = self.widgets.window.clone().upcast::<gtk::Window>();
            let toast = self.widgets.toast.clone();
            let live_region = self.widgets.live_region.clone();
            let pending = Rc::clone(&self.pending_attachment);
            let attachment_dir = Rc::clone(&self.attachment_dir);
            let visible_clone = visible.clone();
            download_all.connect_clicked(move |_| {
                let mut builder = gtk::FileDialog::builder().title("Save all attachments");
                if let Some(dir) = attachment_dir.borrow().as_ref() {
                    builder = builder.initial_folder(&gio::File::for_path(dir));
                }
                let dialog = builder.build();
                let attachment_dir = Rc::clone(&attachment_dir);
                let app = Rc::clone(&app);
                let window = window.clone();
                let toast = toast.clone();
                let live_region = live_region.clone();
                let pending = Rc::clone(&pending);
                let visible_clone = visible_clone.clone();
                let parent = window.clone();
                dialog.select_folder(Some(&parent), None::<&gio::Cancellable>, move |result| {
                    let Ok(folder) = result else {
                        return;
                    };
                    let Some(dir) = folder.path() else {
                        add_announced_toast(
                            &toast,
                            &live_region,
                            adw::Toast::new("Couldn't access the selected folder."),
                        );
                        return;
                    };
                    *attachment_dir.borrow_mut() = Some(dir.clone());
                    let total = visible_clone.len();
                    let mailin = std::sync::Arc::clone(&app.mailin);
                    // Writing the files happens on a background thread: the
                    // loop blocked the whole window while it ran.
                    add_announced_toast(
                        &toast,
                        &live_region,
                        adw::Toast::new(&format!(
                            "Saving {}…",
                            mailin_core::plural(total, "attachment", "attachments")
                        )),
                    );
                    let attachments = visible_clone.clone();
                    let dir_for_worker = dir.clone();
                    let live_region = live_region.clone();
                    background::spawn_result(
                        move || {
                            save_attachments_to_dir(
                                &mailin,
                                message_id,
                                &dir_for_worker,
                                &attachments,
                            )
                        },
                        move |result| {
                            let Ok(outcomes) = result else {
                                tracing::error!("the attachment save worker failed");
                                add_announced_toast(
                                    &toast,
                                    &live_region,
                                    adw::Toast::new("Could not save the attachments."),
                                );
                                return;
                            };
                            let mut saved = 0usize;
                            let mut failed = 0usize;
                            let mut first_error: Option<String> = None;
                            let mut queued = 0usize;
                            for outcome in outcomes {
                                match outcome {
                                    BatchSave::Saved => saved += 1,
                                    BatchSave::Failed(name, error) => {
                                        failed += 1;
                                        if first_error.is_none() {
                                            first_error = Some(format!("{name}: {error}"));
                                        }
                                    }
                                    BatchSave::NotDownloaded(attachment, target_dir) => {
                                        queued += 1;
                                        // The bytes are not in the cache yet:
                                        // ask the engine for them and save
                                        // them when they arrive.
                                        request_save_attachment(
                                            Rc::clone(&app),
                                            window.clone(),
                                            toast.clone(),
                                            live_region.clone(),
                                            Rc::clone(&pending),
                                            message_id,
                                            attachment,
                                            false,
                                            target_dir,
                                        );
                                    }
                                }
                            }
                            let mut msg = if queued > 0 {
                                format!("Saved {saved} of {total}; downloading {queued} more…")
                            } else if failed == 0 {
                                format!(
                                    "Saved {}",
                                    mailin_core::plural(saved, "attachment", "attachments")
                                )
                            } else {
                                format!("Saved {saved}, couldn't save {failed}")
                            };
                            if let Some(error) = first_error {
                                msg.push_str(&format!(" ({error})"));
                            }
                            add_announced_toast(&toast, &live_region, adw::Toast::new(&msg));
                        },
                    );
                });
            });
            download_all_row.append(&download_all);
            self.widgets.reader_attachments.append(&download_all_row);
        }

        for attachment in visible {
            self.widgets
                .reader_attachments
                .append(&self.attachment_row(message_id, attachment));
        }
        self.widgets.reader_attachments.set_visible(true);
    }

    pub(super) fn attachment_row(
        &self,
        message_id: MessageId,
        attachment: AttachmentMeta,
    ) -> gtk::Widget {
        let is_image = attachment.mime_type.starts_with("image/");
        let is_pdf = attachment.mime_type == "application/pdf";
        let is_large = attachment.size.map(|s| s > 40_000_000).unwrap_or(false);

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row.add_css_class("card");
        row.set_margin_top(2);
        row.set_margin_bottom(2);

        // Preview for images and PDFs
        if (is_image || is_pdf)
            && let Ok(preview) = self.attachment_preview(message_id, attachment.clone())
        {
            row.append(&preview);
        }

        let icon = gtk::Image::from_icon_name("mail-attachment-symbolic");
        icon.set_pixel_size(16);
        icon.set_margin_start(10);
        row.append(&icon);

        let name = gtk::Label::new(Some(&attachment.display_name()));
        name.set_xalign(0.0);
        name.set_hexpand(true);
        name.set_ellipsize(pango::EllipsizeMode::Middle);
        row.append(&name);

        if let Some(size) = attachment.size {
            let size_label = gtk::Label::new(Some(&format::file_size(size)));
            size_label.add_css_class("caption");
            size_label.add_css_class("dim-label");
            if is_large {
                size_label.add_css_class("warning");
            }
            row.append(&size_label);
        }

        if is_large {
            let warning = gtk::Label::new(Some("⚠ Large file"));
            warning.add_css_class("warning");
            warning.set_margin_end(8);
            // Convey the warning text to screen readers (the ⚠ glyph alone is
            // decorative).
            {
                warning.update_property(&[Property::Label("Large file")]);
            }
            row.append(&warning);
        }

        let save = gtk::Button::with_label("Save");
        save.add_css_class("flat");
        save.set_margin_end(4);
        // Distinguish this Save button from others by naming the file.
        {
            let save_name = format!("Save {}", attachment.display_name());
            save.update_property(&[Property::Label(&save_name)]);
        }
        let app = Rc::clone(&self.app);
        let window = self.widgets.window.clone().upcast::<gtk::Window>();
        let toast = self.widgets.toast.clone();
        let live_region = self.widgets.live_region.clone();
        let pending = Rc::clone(&self.pending_attachment);
        save.connect_clicked(move |_| {
            request_save_attachment(
                Rc::clone(&app),
                window.clone(),
                toast.clone(),
                live_region.clone(),
                Rc::clone(&pending),
                message_id,
                attachment.clone(),
                false,
                None,
            );
        });
        row.append(&save);
        row.upcast()
    }

    pub(super) fn attachment_preview(
        &self,
        message_id: MessageId,
        attachment: AttachmentMeta,
    ) -> Result<gtk::Widget, glib::Error> {
        let container = gtk::Box::new(gtk::Orientation::Vertical, 2);
        container.set_size_request(60, 60);

        let is_image = attachment.mime_type.starts_with("image/");
        let is_pdf = attachment.mime_type == "application/pdf";

        if is_image {
            // Show an immediate placeholder and decode the thumbnail in the
            // background: decoding a multi-megabyte image on the main thread
            // froze the whole window per attachment row.
            let key = (message_id, attachment.part_id.clone());
            let cached = self.preview_cache.borrow().get(&key).cloned();
            let texture = match cached {
                Some(result) => result,
                None => {
                    self.spawn_attachment_thumbnail(
                        message_id,
                        attachment.clone(),
                        container.clone(),
                    );
                    None
                }
            };
            if let Some(texture) = texture {
                let image = gtk::Image::from_paintable(Some(&texture));
                image.set_halign(gtk::Align::Center);
                image.set_valign(gtk::Align::Center);
                container.append(&image);
            } else {
                // Placeholder (while decoding, or after a known-undecodable
                // attachment; the cache stores the failure as `None`).
                let icon = gtk::Image::from_icon_name("mail-attachment-symbolic");
                icon.set_pixel_size(24);
                icon.set_halign(gtk::Align::Center);
                icon.set_valign(gtk::Align::Center);
                container.append(&icon);
            }
        } else if is_pdf {
            // PDF preview - show icon
            let icon = gtk::Image::from_icon_name("application-pdf-symbolic");
            icon.set_pixel_size(32);
            icon.set_halign(gtk::Align::Center);
            container.append(&icon);
            let label = gtk::Label::new(Some("PDF"));
            label.add_css_class("caption");
            label.set_halign(gtk::Align::Center);
            container.append(&label);
        }

        Ok(container.upcast())
    }

    /// Decode one attachment thumbnail on a background thread and swap it
    /// into the placeholder when (and only when) the row is still on screen.
    pub(super) fn spawn_attachment_thumbnail(
        &self,
        message_id: MessageId,
        attachment: AttachmentMeta,
        container: gtk::Box,
    ) {
        let key = (message_id, attachment.part_id.clone());
        // Skip duplicates: multiple renders must not queue the same decode.
        if !self.preview_inflight.borrow_mut().insert(key.clone()) {
            return;
        }
        let mailin = std::sync::Arc::clone(&self.app.mailin);
        let cache = Rc::clone(&self.preview_cache);
        let inflight = Rc::clone(&self.preview_inflight);
        background::spawn_result(
            move || Self::decode_attachment_thumbnail(&mailin, message_id, &attachment.part_id),
            move |decoded| {
                inflight.borrow_mut().remove(&key);
                let Ok(decoded) = decoded else {
                    tracing::error!("the attachment thumbnail worker failed");
                    return;
                };
                // The texture is built on the main thread: `Pixbuf` is not
                // `Send`, so the worker hands over encoded PNG bytes instead.
                let texture = decoded.and_then(Self::texture_from_png);
                cache.borrow_mut().insert(key.clone(), texture.clone());
                if container.parent().is_none() {
                    // The row was detached: either the user moved on, or the
                    // message was rendered again while the decode was still
                    // running. In the latter case the fresh row still shows
                    // the placeholder, so rebuild the list to pick up the
                    // cached thumbnail.
                    if let Some(this) = live_window()
                        && this.selection.borrow().message == Some(message_id)
                    {
                        this.render_attachments(message_id);
                    }
                    return;
                }
                if let Some(texture) = texture {
                    while let Some(child) = container.first_child() {
                        container.remove(&child);
                    }
                    let image = gtk::Image::from_paintable(Some(&texture));
                    image.set_halign(gtk::Align::Center);
                    image.set_valign(gtk::Align::Center);
                    container.append(&image);
                }
            },
        );
    }

    /// Finish saves that were waiting for attachment bytes to be downloaded.
    /// Several attachments of the same message may be queued at once.
    pub(super) fn resolve_pending_attachment(&self, message_id: MessageId) {
        let ready: Vec<PendingAttachment> = {
            let mut pending = self.pending_attachment.borrow_mut();
            let (for_message, rest): (Vec<_>, Vec<_>) = pending
                .drain(..)
                .partition(|pending| pending.message_id == message_id);
            *pending = rest;
            for_message
        };
        if ready.is_empty() {
            return;
        }
        let app = Rc::clone(&self.app);
        let window = self.widgets.window.clone().upcast::<gtk::Window>();
        let toast = self.widgets.toast.clone();
        let live_region = self.widgets.live_region.clone();
        let pending_list = Rc::clone(&self.pending_attachment);

        // Writes happen on a background thread; only the queueing of still
        // missing attachments needs the main thread.
        let (with_dir, without_dir): (Vec<PendingAttachment>, Vec<PendingAttachment>) = ready
            .into_iter()
            .partition(|pending| pending.target_dir.is_some());
        for pending in &without_dir {
            request_save_attachment(
                Rc::clone(&app),
                window.clone(),
                toast.clone(),
                live_region.clone(),
                Rc::clone(&pending_list),
                message_id,
                pending.attachment.clone(),
                true,
                None,
            );
        }
        if with_dir.is_empty() {
            return;
        }
        let mailin = std::sync::Arc::clone(&self.app.mailin);
        background::spawn_result(
            move || {
                with_dir
                    .iter()
                    .map(|pending| {
                        let dir = pending
                            .target_dir
                            .clone()
                            .unwrap_or_else(std::path::PathBuf::new);
                        match mailin.attachment(message_id, &pending.attachment.part_id) {
                            Ok(Some(data)) => match data.data {
                                Some(bytes) => {
                                    match save_attachment_to_dir(&dir, &pending.attachment, &bytes)
                                    {
                                        Ok(_) => BatchSave::Saved,
                                        Err(error) => BatchSave::Failed(
                                            pending.attachment.display_name(),
                                            error,
                                        ),
                                    }
                                }
                                None => BatchSave::NotDownloaded(
                                    pending.attachment.clone(),
                                    pending.target_dir.clone(),
                                ),
                            },
                            Ok(None) => BatchSave::NotDownloaded(
                                pending.attachment.clone(),
                                pending.target_dir.clone(),
                            ),
                            Err(error) => BatchSave::Failed(
                                pending.attachment.display_name(),
                                error.to_string(),
                            ),
                        }
                    })
                    .collect::<Vec<_>>()
            },
            move |result| {
                let Ok(outcomes) = result else {
                    tracing::error!("the attachment save worker failed");
                    add_announced_toast(
                        &toast,
                        &live_region,
                        adw::Toast::new("Could not save the attachments."),
                    );
                    return;
                };
                let mut saved = 0usize;
                let mut failed = 0usize;
                let mut first_error: Option<String> = None;
                for outcome in outcomes {
                    match outcome {
                        BatchSave::Saved => saved += 1,
                        BatchSave::Failed(name, error) => {
                            failed += 1;
                            if first_error.is_none() {
                                first_error = Some(format!("{name}: {error}"));
                            }
                        }
                        BatchSave::NotDownloaded(attachment, target_dir) => {
                            request_save_attachment(
                                Rc::clone(&app),
                                window.clone(),
                                toast.clone(),
                                live_region.clone(),
                                Rc::clone(&pending_list),
                                message_id,
                                attachment,
                                true,
                                target_dir,
                            );
                        }
                    }
                }
                if saved > 0 || failed > 0 {
                    let mut msg = if failed == 0 {
                        format!(
                            "Saved {}",
                            mailin_core::plural(saved, "attachment", "attachments")
                        )
                    } else {
                        format!("Saved {saved}, couldn't save {failed}")
                    };
                    if let Some(error) = first_error {
                        msg.push_str(&format!(" ({error})"));
                    }
                    add_announced_toast(&toast, &live_region, adw::Toast::new(&msg));
                }
            },
        );
    }

    pub(super) fn update_actions(&self, message: &MessageHeader) {
        let seen = message.is_seen();
        let flagged = message.is_flagged();
        self.programmatic.set(true);
        self.widgets.flag_button.set_active(flagged);
        self.widgets.flag_button.set_icon_name(if flagged {
            "starred-symbolic"
        } else {
            "non-starred-symbolic"
        });
        self.widgets.flag_button.set_tooltip_text(Some(if flagged {
            "Remove star"
        } else {
            "Star message"
        }));
        {
            let name = if flagged {
                "Remove star"
            } else {
                "Star message"
            };
            self.widgets
                .flag_button
                .update_property(&[Property::Label(name)]);
        }
        self.widgets.read_button.set_icon_name(if seen {
            "mail-mark-unread-symbolic"
        } else {
            "mail-mark-read-symbolic"
        });
        self.widgets.read_button.set_tooltip_text(Some(if seen {
            "Mark as unread"
        } else {
            "Mark as read"
        }));
        // The accessible name must follow the action, like the flag button —
        // otherwise screen readers keep announcing "Mark as read" (R1).
        {
            let name = if seen {
                "Mark as unread"
            } else {
                "Mark as read"
            };
            self.widgets
                .read_button
                .update_property(&[Property::Label(name)]);
        }
        self.programmatic.set(false);
    }

    pub(super) fn show_reader_empty(&self) {
        self.widgets.reader_stack.set_visible_child_name("empty");
        // If the reader was dismissed while the mobile list was hidden,
        // bring the list back.
        self.reset_mobile_nav();
    }

    /// The selected message, taken from the loaded list.
    ///
    /// This never touches the store, so it is safe to call on the UI thread.
    pub(super) fn selected_message(&self) -> Option<MessageHeader> {
        let id = self.selection.borrow().message?;
        self.header_from_list(id)
    }

    /// All messages currently selected in the list, in list order.
    pub(super) fn selected_message_ids(&self) -> Vec<MessageId> {
        let messages = self.messages.borrow();
        self.widgets
            .message_list
            .selected_rows()
            .iter()
            .filter_map(|row| {
                messages
                    .get(usize::try_from(row.index()).unwrap_or(usize::MAX))
                    .map(|message| message.id)
            })
            .collect()
    }

    pub(super) fn toast(&self, text: &str) {
        add_announced_toast(
            &self.widgets.toast,
            &self.widgets.live_region,
            adw::Toast::new(text),
        );
    }

    /// Return the mobile UI to the message list (folder switch, width
    /// growth, or explicit back navigation). Harmless on desktop widths.
    pub(super) fn reset_mobile_nav(&self) {
        self.selection.borrow_mut().nav_stack.clear();
        self.widgets.list_pane.set_visible(true);
        self.widgets.back_button.set_visible(false);
        // On mobile the reader shares the pane with the list: hide it and
        // return it to its empty state so re-opening a message is clean.
        if self.selection.borrow().is_mobile {
            self.widgets.reader_stack.set_visible(false);
            self.widgets.reader_stack.set_visible_child_name("empty");
        }
    }

    /// Ask for confirmation before a destructive action, then run it.
    /// `run` is only invoked when the user picks the destructive button;
    /// Cancel (or closing the dialog) is always the safe default.
    pub(super) fn confirm_destructive(
        &self,
        title: &str,
        detail: &str,
        ok_label: &str,
        run: impl FnOnce() + 'static,
    ) {
        // AdwAlertDialog gives the destructive response its red appearance and
        // the standard heading/body layout; gtk::AlertDialog cannot style it.
        let confirm = adw::AlertDialog::builder()
            .heading(title)
            .body(detail)
            .build();
        confirm.add_responses(&[("cancel", "Cancel"), ("confirm", ok_label)]);
        confirm.set_response_appearance("confirm", adw::ResponseAppearance::Destructive);
        // Safe default: Enter must not destroy mail.
        confirm.set_default_response(Some("cancel"));
        confirm.set_close_response("cancel");
        let window = self.widgets.window.clone();
        let prior_focus = gtk::prelude::RootExt::focus(&window);
        let run = RefCell::new(Some(run));
        confirm.connect_response(None, move |_dialog, response| {
            if response == "confirm"
                && let Some(run) = run.borrow_mut().take()
            {
                run();
            }
            // M3a-5: restore focus to the invoking control when possible.
            if let Some(focus) = prior_focus.clone() {
                let _ = focus.grab_focus();
            }
        });
        confirm.present(Some(&window));
    }

    /// Enter or leave multi-select mode. Leaving clears the selection so the
    /// bulk bar does not linger after the user is done with it.
    pub(super) fn toggle_selection_mode(&self) {
        let mode = !self.selection_mode.get();
        self.selection_mode.set(mode);
        self.widgets.select_button.set_active(mode);
        if !mode {
            self.widgets.message_list.unselect_all();
        }
        self.update_bulk_bar();
    }

    pub(super) fn exit_selection_mode(&self) {
        self.selection_mode.set(false);
        self.widgets.select_button.set_active(false);
        self.widgets.message_list.unselect_all();
        self.update_bulk_bar();
    }

    /// Show or hide the bulk action bar for the current selection.
    pub(super) fn update_bulk_bar(&self) {
        if self.programmatic.get() {
            return;
        }
        let count = if self.selection.borrow().show_outbox {
            0
        } else {
            self.widgets.message_list.selected_rows().len()
        };
        self.widgets
            .bulk_count
            .set_text(&format!("{count} selected"));
        self.widgets
            .bulk_bar
            .set_reveal_child(self.selection_mode.get() || count > 0);
    }

    pub(super) fn archive_selected(&self) {
        let ids = self.selected_message_ids();
        if ids.is_empty() {
            self.toast("Select a message first");
            return;
        }
        let pairs = self.undo_pairs(&ids);
        let count = ids.len();
        self.app.engine.archive_messages(&ids);
        self.toast_undo_move(
            &format!(
                "Archived {}",
                mailin_core::plural(count, "message", "messages")
            ),
            &pairs,
        );
    }

    /// Handle "Mark as read" action from notification.
    /// Parameter format: "account_id:message_id1,message_id2,...". The ids are
    /// required: a notification must never act on mail it did not name (the
    /// old "all unread inbox" fallback could mark the whole inbox read).
    pub fn notification_mark_read(&self, param: &str) {
        let Some(ids) = notification_message_ids(param) else {
            return;
        };
        // Mark as read by adding \Seen flag
        self.app
            .engine
            .bulk_set_flags(&ids, vec!["\\Seen".to_owned()], Vec::new());
        self.toast("Marked as read");
    }

    /// Handle "Archive" action from notification.
    /// Parameter format: "account_id:message_id1,message_id2,...". Ids are
    /// required — archiving "all unread" would destroy mail the notification
    /// never named, so a parameter without ids is ignored.
    pub fn notification_archive(&self, param: &str) {
        let Some(ids) = notification_message_ids(param) else {
            return;
        };
        self.app.engine.archive_messages(&ids);
        self.toast("Archiving…");
    }

    pub(super) fn delete_selected(&self, permanent: bool) {
        // Bare Delete is handled by the message list's key controller, so it
        // only fires while the list is active (M3); this method is reached
        // from there, the toolbar button and the menu, all intentional.
        let ids = self.selected_message_ids();
        if ids.is_empty() {
            self.toast("Select a message first");
            return;
        }
        // The engine permanently destroys messages whose *source* folder is
        // Trash, so the decision must use each message's own folder — not the
        // selected view. In the unified inbox or search results a selection
        // can span folders, and one Trash message makes the delete
        // irreversible (the per-row quick action already does this).
        let source_folders: Vec<FolderId> = {
            let messages = self.messages.borrow();
            ids.iter()
                .filter_map(|id| {
                    messages
                        .iter()
                        .find(|message| message.id == *id)
                        .map(|message| message.folder_id)
                })
                .collect()
        };
        // The folder roles are store reads shared with the sync writers:
        // resolve them on a worker so a bulk delete never stalls the UI
        // behind a bulk insert. The confirmation and the move itself stay
        // on the main thread.
        let mailin = std::sync::Arc::clone(&self.app.mailin);
        let window_id = self.window_id.get();
        let pairs = self.undo_pairs(&ids);
        background::spawn_result(
            move || {
                mailin_core::delete_needs_permanent_confirm(&source_folders, |id| {
                    mailin.folder(id).ok().flatten().map(|folder| folder.role)
                })
            },
            move |result| {
                let Ok(in_trash) = result else {
                    tracing::error!("the delete-decision worker failed");
                    return;
                };
                let Some(this) = live_window() else {
                    return;
                };
                if this.window_id.get() != window_id {
                    return;
                }
                this.finish_delete(&ids, permanent || in_trash, &pairs);
            },
        );
    }

    /// Apply the delete decision: confirm permanent destruction, or move to
    /// Trash with an undo toast. Runs on the main thread after the worker
    /// resolved the source-folder roles.
    pub(super) fn finish_delete(
        &self,
        ids: &[MessageId],
        permanent: bool,
        pairs: &[(MessageId, FolderId)],
    ) {
        // Deleting from Trash and an explicit permanent delete are both
        // irreversible — ask first, showing how much will be destroyed.
        if permanent {
            let count = ids.len();
            let ids = ids.to_vec();
            let noun = mailin_core::plural_noun(count, "message", "messages");
            let app = self.app.clone();
            let toast = self.widgets.toast.clone();
            let live_region = self.widgets.live_region.clone();
            self.confirm_destructive(
                &format!("Delete {count} {noun} permanently?"),
                "The selected messages will be deleted from the server and from local storage. This cannot be undone.",
                "Delete",
                move || {
                    app.engine.permanently_delete_messages(&ids);
                    add_announced_toast(&toast, &live_region, adw::Toast::new(mailin_core::plural_noun(
                        count,
                        "Message deleted permanently",
                        "Messages deleted permanently",
                    )));
                },
            );
            return;
        }
        let count = ids.len();
        self.app.engine.delete_messages(ids);
        self.toast_undo_move(
            &format!(
                "Moved {} to Trash",
                mailin_core::plural(count, "message", "messages")
            ),
            pairs,
        );
    }

    pub(super) fn mark_selected_junk(&self, junk: bool) {
        let ids = self.selected_message_ids();
        if ids.is_empty() {
            self.toast("Select a message first");
            return;
        }
        let pairs = self.undo_pairs(&ids);
        let count = ids.len();
        self.app.engine.mark_messages_junk(&ids, junk);
        let text = if junk {
            format!(
                "Marked {} as Junk",
                mailin_core::plural(count, "message", "messages")
            )
        } else {
            "Moved to Inbox".to_owned()
        };
        self.toast_undo_move(&text, &pairs);
    }

    /// Swipe/quick-action entry point. Mirrors the toolbar actions exactly:
    /// moves get the same undo/confirm treatment, and the source folder of
    /// the row is used for undo instead of whatever folder is selected, which
    /// matters in the unified inbox.
    pub(super) fn run_quick_action(
        &self,
        action: mailin_core::config::QuickAction,
        message_id: MessageId,
        source_folder: FolderId,
    ) {
        use mailin_core::config::QuickAction;

        // Respect per-action enablement: an action that cannot apply to the
        // source folder gives feedback instead of silently doing nothing (E3).
        let source_role = self
            .app
            .mailin
            .folder(source_folder)
            .ok()
            .flatten()
            .map(|folder| folder.role);
        match (action, source_role) {
            (QuickAction::Archive, Some(FolderRole::Archive | FolderRole::Trash)) => {
                self.toast("This message is already archived");
                return;
            }
            (QuickAction::Junk, Some(FolderRole::Junk)) => {
                self.toast("This message is already in Junk");
                return;
            }
            _ => {}
        }

        let ids = vec![message_id];
        match action {
            QuickAction::Archive => {
                self.app.engine.archive_messages(&ids);
                self.toast_undo_move("Archived 1 message", &[(message_id, source_folder)]);
            }
            QuickAction::Delete => {
                let in_trash = self
                    .app
                    .mailin
                    .folder(source_folder)
                    .ok()
                    .flatten()
                    .is_some_and(|folder| folder.role == FolderRole::Trash);
                if in_trash {
                    let app = self.app.clone();
                    let toast = self.widgets.toast.clone();
                    let live_region = self.widgets.live_region.clone();
                    self.confirm_destructive(
                        "Delete this message permanently?",
                        "The message will be deleted from the server and from local storage. This cannot be undone.",
                        "Delete",
                        move || {
                            app.engine.permanently_delete_messages(&ids);
                            add_announced_toast(
                                &toast,
                                &live_region,
                                adw::Toast::new("Message deleted permanently"),
                            );
                        },
                    );
                } else {
                    self.app.engine.delete_messages(&ids);
                    self.toast_undo_move(
                        "Moved 1 message to Trash",
                        &[(message_id, source_folder)],
                    );
                }
            }
            QuickAction::Junk => {
                self.app.engine.mark_messages_junk(&ids, true);
                self.toast_undo_move("Marked 1 message as Junk", &[(message_id, source_folder)]);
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

    /// The hint shown when a composer action runs without an account.
    pub(super) fn no_account_hint(&self) -> &'static str {
        if self.accounts.borrow().is_empty() {
            "Add an account before composing mail"
        } else {
            "Switch to an account to compose mail"
        }
    }

    pub(super) fn empty_trash(&self) {
        let Some(account_id) = self.selection.borrow().account else {
            self.toast("Switch to an account to empty its trash");
            return;
        };
        let app = self.app.clone();
        let toast = self.widgets.toast.clone();
        let live_region = self.widgets.live_region.clone();
        self.confirm_destructive(
            "Empty Trash?",
            "All messages in Trash will be permanently deleted from the server and from local storage. This cannot be undone.",
            "Empty trash",
            move || {
                app.engine.empty_trash(account_id);
                add_announced_toast(&toast, &live_region, adw::Toast::new("Trash emptied"));
            },
        );
    }

    pub(super) fn outbox_retry_selected(&self) {
        let Some(account_id) = self.selection.borrow().account else {
            self.toast("Switch to an account to manage the outbox");
            return;
        };
        let ids = self.selected_outbox_ids();
        if ids.is_empty() {
            self.toast("Select an outbox entry first");
            return;
        }
        for id in ids {
            self.app.engine.retry_outbox(account_id, id);
        }
        self.toast("Retrying…");
    }

    pub(super) fn outbox_discard_selected(&self) {
        let Some(account_id) = self.selection.borrow().account else {
            self.toast("Switch to an account to manage the outbox");
            return;
        };
        let ids = self.selected_outbox_ids();
        if ids.is_empty() {
            self.toast("Select an outbox entry first");
            return;
        }
        // Discarding queued mail cannot be undone: confirm first, naming how
        // much will be destroyed (matches the WinUI frontend).
        let count = ids.len();
        let noun = mailin_core::plural_noun(count, "queued message", "queued messages");
        let app = self.app.clone();
        let toast = self.widgets.toast.clone();
        let live_region = self.widgets.live_region.clone();
        self.confirm_destructive(
            &format!("Discard {count} {noun}?"),
            "The queued mail will be removed from the outbox without being sent. This cannot be undone.",
            "Discard",
            move || {
                for id in ids {
                    app.engine.cancel_outbox(account_id, id);
                }
                add_announced_toast(&toast, &live_region, adw::Toast::new("Discarding…"));
            },
        );
    }

    pub(super) fn outbox_edit_selected(this: &Rc<Self>) {
        let Some(account_id) = this.selection.borrow().account else {
            return;
        };
        let ids = this.selected_outbox_ids();
        if ids.len() != 1 {
            return;
        }
        let id = ids[0];
        // Reading the queued message and parsing its MIME structure is
        // proportional to the message size: run it on a worker.
        let mailin = std::sync::Arc::clone(&this.app.mailin);
        let window_id = this.window_id.get();
        background::spawn_result(
            move || {
                // The account is loaded here too: reading it asks the
                // keyring for the credentials.
                let account = mailin
                    .account(&account_id)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| "the account is no longer available".to_owned())?;
                let entry = mailin.outbox_entry(id).map_err(|error| error.to_string())?;
                let Some(entry) = entry else {
                    return Ok::<Option<(Account, OutgoingMessage)>, String>(None);
                };
                let env = serde_json::from_str::<OutgoingEnvelope>(&entry.envelope_json)
                    .map_err(|error| error.to_string())?;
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
                // Parse the raw message to get subject and body. The envelope
                // carries no subject, so an unparseable message keeps an
                // empty subject instead of showing the recipients as one.
                if let Some(parsed) = mail_parser::MessageParser::default().parse(&entry.raw) {
                    draft.subject = parsed.subject().unwrap_or_default().to_owned();
                    if let Some(text) = parsed.body_text(0) {
                        draft.body = text.to_string();
                    }
                }
                Ok(Some((account, draft)))
            },
            move |result| {
                let Some(this) = live_window() else {
                    return;
                };
                if this.window_id.get() != window_id {
                    // A newer window replaced this one.
                    return;
                }
                let (account, draft) = match result {
                    Ok(Ok(Some(value))) => value,
                    Ok(Ok(None)) => return,
                    Ok(Err(error)) => {
                        this.toast(&format!("Could not open the queued message: {error}"));
                        return;
                    }
                    Err(failed) => {
                        this.toast(&format!(
                            "Could not open the queued message: {}",
                            failed.message
                        ));
                        return;
                    }
                };
                // Open the composer first and only cancel the queued entry
                // once the draft is safely on screen: cancelling first would
                // destroy the message whenever opening the composer fails
                // (e.g. no account selected).
                if this.open_compose(account, draft).is_some() {
                    this.app.engine.cancel_outbox(account_id, id);
                }
            },
        );
    }

    pub(super) fn selected_outbox_ids(&self) -> Vec<i64> {
        let entries = self.selection.borrow().outbox_entries.clone();
        self.widgets
            .message_list
            .selected_rows()
            .iter()
            .filter_map(|row| {
                let index = row.index() as usize;
                entries.get(index).map(|entry| entry.id)
            })
            .collect()
    }

    pub(super) fn mark_selected_seen(&self, seen: bool) {
        let ids = self.selected_message_ids();
        if ids.is_empty() {
            self.toast("Select a message first");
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

    pub(super) fn mark_selected_flagged(&self, flagged: bool) {
        let ids = self.selected_message_ids();
        if ids.is_empty() {
            self.toast("Select a message first");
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

    pub(super) fn toggle_seen(&self) {
        // The reader button reflects the open message; apply its direction
        // to every selected message. Without an open message there is no
        // selection at all, and mark_selected_seen says so.
        let direction = self
            .selected_message()
            .map(|m| !m.is_seen())
            .unwrap_or(true);
        self.mark_selected_seen(direction);
    }

    pub(super) fn toggle_flagged(&self, flagged: bool) {
        self.mark_selected_flagged(flagged);
    }

    /// Ask for a destination folder and move the selection there.
    pub(super) fn move_selected(this: &Rc<Self>) {
        let ids = this.selected_message_ids();
        if ids.is_empty() {
            this.toast("Select a message first");
            return;
        }
        let unified = this.selection.borrow().unified_inbox;
        if unified {
            // The unified inbox spans accounts: offer every account's folders
            // and move each account's messages into its own destination. The
            // folder list only holds the virtual unified row here, so gather
            // the real folders off the main thread first.
            let mailin = std::sync::Arc::clone(&this.app.mailin);
            let accounts = this.accounts.borrow().clone();
            let window_id = this.window_id.get();
            background::spawn_result(
                move || {
                    let mut folders = Vec::new();
                    for account in &accounts {
                        match mailin.list_folders(&account.id) {
                            Ok(list) => folders.extend(list),
                            Err(error) => {
                                tracing::warn!(%error, "could not list folders for the move picker");
                            }
                        }
                    }
                    (accounts, folders)
                },
                move |result| {
                    let Some(this) = live_window() else {
                        return;
                    };
                    if this.window_id.get() != window_id {
                        return;
                    }
                    let Ok((accounts, folders)) = result else {
                        this.toast("Could not load folders");
                        return;
                    };
                    crate::move_dialog::show_grouped(&this.widgets.window, &accounts, &folders, {
                        let this = Rc::clone(&this);
                        let folders = folders.clone();
                        move |folder_id| {
                            this.move_to_folder_grouped(&ids, &folders, folder_id);
                        }
                    });
                },
            );
            return;
        }
        let current = this.selection.borrow().folder;
        let folders = this.folders.borrow().clone();
        crate::move_dialog::show(&this.widgets.window, &folders, current, {
            let this = Rc::clone(this);
            move |folder_id| {
                let pairs = this.undo_pairs(&ids);
                let count = ids.len();
                this.app.engine.move_messages(&ids, folder_id);
                this.toast_undo_move(
                    &format!(
                        "Moved {}",
                        mailin_core::plural(count, "message", "messages")
                    ),
                    &pairs,
                );
            }
        });
    }

    /// Move a cross-account selection into `target`, which belongs to one
    /// account. Each other account's messages go to the same-named folder
    /// when it has one; the rest stay put and are named in the toast.
    fn move_to_folder_grouped(&self, ids: &[MessageId], folders: &[Folder], target: FolderId) {
        let Some(destination) = folders.iter().find(|folder| folder.id == target) else {
            return;
        };
        let mut per_account: std::collections::HashMap<AccountId, (FolderId, Vec<MessageId>)> =
            std::collections::HashMap::new();
        let mut skipped = 0usize;
        {
            let messages = self.messages.borrow();
            for id in ids {
                let Some(message) = messages.iter().find(|message| message.id == *id) else {
                    continue;
                };
                let Some(source) = folders.iter().find(|folder| folder.id == message.folder_id)
                else {
                    continue;
                };
                let account_target = if source.account_id == destination.account_id {
                    Some(target)
                } else {
                    folders
                        .iter()
                        .find(|folder| {
                            folder.account_id == source.account_id
                                && folder.name == destination.name
                        })
                        .map(|folder| folder.id)
                };
                match account_target {
                    Some(folder_id) => per_account
                        .entry(source.account_id)
                        .or_insert_with(|| (folder_id, Vec::new()))
                        .1
                        .push(*id),
                    None => skipped += 1,
                }
            }
        }
        if per_account.is_empty() {
            self.toast("No matching folder in the other accounts");
            return;
        }
        let pairs = self.undo_pairs(ids);
        let mut moved = 0usize;
        for (_, (folder_id, account_ids)) in per_account {
            moved += account_ids.len();
            self.app.engine.move_messages(&account_ids, folder_id);
        }
        self.refresh_folders();
        self.refresh_messages();
        let text = if skipped > 0 {
            format!(
                "Moved {}; {} left in place (no matching folder)",
                mailin_core::plural(moved, "message", "messages"),
                mailin_core::plural(skipped, "message", "messages")
            )
        } else {
            format!(
                "Moved {}",
                mailin_core::plural(moved, "message", "messages")
            )
        };
        self.toast_undo_move(&text, &pairs);
    }
}

/// Parse a notification action parameter ("account_id:id1,id2,...") into the
/// message ids it names. Returns `None` when the account or any id is missing
/// or malformed: notification actions must only ever touch the exact messages
/// the notification was about, never a broader fallback set. Mirrors the
/// WinUI toast parser (all-or-nothing, capped at 500 ids).
fn notification_message_ids(param: &str) -> Option<Vec<MessageId>> {
    const MAX_IDS: usize = 500;
    let (account_id_str, ids_str) = param.split_once(':')?;
    account_id_str.parse::<AccountId>().ok()?;
    let mut ids = Vec::new();
    for entry in ids_str.split(',') {
        if ids.len() >= MAX_IDS {
            return None;
        }
        ids.push(MessageId(entry.parse::<i64>().ok()?));
    }
    if ids.is_empty() { None } else { Some(ids) }
}

#[cfg(test)]
mod tests {
    use super::notification_message_ids;
    use mailin_core::MessageId;

    const ACCOUNT: &str = "6f9619ff-8b86-d011-b42d-00c04fc964ff";

    #[test]
    fn notification_param_requires_account_and_ids() {
        assert_eq!(
            notification_message_ids(&format!("{ACCOUNT}:1,2,3")),
            Some(vec![MessageId(1), MessageId(2), MessageId(3)])
        );
        // Account-only parameters (the old whole-inbox fallback) are refused.
        assert_eq!(notification_message_ids(ACCOUNT), None);
        assert_eq!(notification_message_ids(&format!("{ACCOUNT}:")), None);
        assert_eq!(notification_message_ids(""), None);
        assert_eq!(notification_message_ids("not-a-uuid:1"), None);
        assert_eq!(notification_message_ids("7:1"), None);
        // A malformed id fails the whole list rather than acting on a subset.
        assert_eq!(notification_message_ids(&format!("{ACCOUNT}:x")), None);
        assert_eq!(notification_message_ids(&format!("{ACCOUNT}:1,x,3")), None);
        // Oversized lists are refused (matches the WinUI cap).
        let many = (0..501)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(notification_message_ids(&format!("{ACCOUNT}:{many}")), None);
    }
}
