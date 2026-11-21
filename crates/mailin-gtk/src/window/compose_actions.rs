//! Compose entry points: new, reply, forward and drafts.
//!
//! Split out of `window.rs` (move-only): these methods belong to
//! [`MainWindow`] and reach its widgets and state through `self`.

use super::*;

impl MainWindow {
    // --------------------------------------------------------------- compose

    pub(super) fn compose_reply(this: &Rc<Self>, all: bool) {
        let Some(message_id) = this.selection.borrow().message else {
            this.toast("Select a message first");
            return;
        };
        let account_id = this.selection.borrow().account;
        let folder_id = this.selected_message().map(|message| message.folder_id);
        // Reading the account asks the keyring for its credentials and the
        // body comes from the store: both happen on a worker.
        let mailin = std::sync::Arc::clone(&this.app.mailin);
        let window_id = this.window_id.get();
        // The header is usually already in the loaded list; the worker falls
        // back to the store when it is not.
        let message_for_worker = this.selected_message();
        background::spawn_result(
            move || {
                // In the unified inbox no account is selected; recover the
                // message's account from its folder.
                let account_id = account_id.or_else(|| {
                    folder_id
                        .and_then(|id| mailin.folder(id).ok().flatten())
                        .map(|folder| folder.account_id)
                });
                let Some(account_id) = account_id else {
                    return Err(
                        "could not determine which account this message belongs to".to_owned()
                    );
                };
                let message = match message_for_worker {
                    Some(message) => message,
                    None => mailin
                        .message(message_id)
                        .map_err(|error| error.to_string())?
                        .ok_or_else(|| "the message is no longer available".to_owned())?,
                };
                let account = mailin
                    .account(&account_id)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| "the account is no longer available".to_owned())?;
                let body = mailin
                    .message_body(message.id)
                    .map_err(|error| error.to_string())?
                    .and_then(|(text, _)| text)
                    .filter(|text| !text.trim().is_empty())
                    .or_else(|| message.snippet.clone());
                let draft = if all {
                    compose::reply_all(&account, &message, body.as_deref())
                } else {
                    compose::reply(&account, &message, body.as_deref())
                };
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
                match result {
                    Ok(Ok((account, draft))) => {
                        let _ = this.open_compose(account, draft);
                    }
                    Ok(Err(error)) => {
                        this.toast(&format!("Could not start the reply: {error}"));
                    }
                    Err(failed) => {
                        this.toast(&format!("Could not start the reply: {}", failed.message));
                    }
                }
            },
        );
    }

    pub(super) fn compose_forward(this: &Rc<Self>) {
        let Some(message_id) = this.selection.borrow().message else {
            this.toast("Select a message first");
            return;
        };
        let account_id = this.selection.borrow().account;
        let folder_id = this.selected_message().map(|message| message.folder_id);
        // Reading the account asks the keyring for its credentials and the
        // body comes from the store: both happen on a worker.
        let mailin = std::sync::Arc::clone(&this.app.mailin);
        let window_id = this.window_id.get();
        // The header is usually already in the loaded list; the worker falls
        // back to the store when it is not.
        let message_for_worker = this.selected_message();
        background::spawn_result(
            move || {
                // In the unified inbox no account is selected; recover the
                // message's account from its folder.
                let account_id = account_id.or_else(|| {
                    folder_id
                        .and_then(|id| mailin.folder(id).ok().flatten())
                        .map(|folder| folder.account_id)
                });
                let Some(account_id) = account_id else {
                    return Err(
                        "could not determine which account this message belongs to".to_owned()
                    );
                };
                let message = match message_for_worker {
                    Some(message) => message,
                    None => mailin
                        .message(message_id)
                        .map_err(|error| error.to_string())?
                        .ok_or_else(|| "the message is no longer available".to_owned())?,
                };
                let account = mailin
                    .account(&account_id)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| "the account is no longer available".to_owned())?;
                let body = mailin
                    .message_body(message.id)
                    .map_err(|error| error.to_string())?
                    .and_then(|(text, _)| text)
                    .or_else(|| message.snippet.clone());
                let draft = compose::forward(&account, &message, body.as_deref());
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
                match result {
                    Ok(Ok((account, draft))) => {
                        let _ = this.open_compose(account, draft);
                    }
                    Ok(Err(error)) => {
                        this.toast(&format!("Could not start the forward: {error}"));
                    }
                    Err(failed) => {
                        this.toast(&format!("Could not start the forward: {}", failed.message));
                    }
                }
            },
        );
    }

    pub fn open_compose_new(&self) {
        let Some(account_id) = self.selection.borrow().account else {
            let hint = self.no_account_hint();
            add_announced_toast(
                &self.widgets.toast,
                &self.widgets.live_region,
                adw::Toast::new(hint),
            );
            return;
        };
        // Reading the account asks the keyring for its credentials: the
        // signature must not be fetched on the UI thread.
        let mailin = std::sync::Arc::clone(&self.app.mailin);
        let window_id = self.window_id.get();
        background::spawn_result(
            move || {
                let account = mailin
                    .account(&account_id)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| "the account is no longer available".to_owned())?;
                let signature = mailin_core::compose::signature_block(&account.signature);
                let draft = OutgoingMessage {
                    body: signature,
                    ..OutgoingMessage::default()
                };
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
                        this.toast(&format!("Could not start a new message: {error}"));
                        return;
                    }
                    Err(failed) => {
                        this.toast(&format!(
                            "Could not start a new message: {}",
                            failed.message
                        ));
                        return;
                    }
                };
                let _ = this.open_compose(account, draft);
            },
        );
    }

    /// Open a compose window with `draft` for `account`.
    ///
    /// The account is passed in because loading it asks the keyring for the
    /// credentials, which must not happen on the UI thread.
    pub fn open_compose(
        &self,
        account: Account,
        draft: OutgoingMessage,
    ) -> Option<glib::WeakRef<gtk::Window>> {
        let parent = self.widgets.window.clone().upcast::<gtk::Window>();
        let toast = self.widgets.toast.clone();
        let toast_for_close = self.widgets.toast.clone();
        let live_region = self.widgets.live_region.clone();
        let live_region_for_close = self.widgets.live_region.clone();
        compose::present(
            &parent,
            Rc::clone(&self.app),
            account,
            draft,
            move || {
                add_announced_toast(
                    &toast,
                    &live_region,
                    adw::Toast::new("Message queued in the outbox"),
                );
            },
            move |draft_saved| {
                if draft_saved {
                    add_announced_toast(
                        &toast_for_close,
                        &live_region_for_close,
                        adw::Toast::new("Draft saved"),
                    );
                }
            },
        )
        .map(|window| window.upcast::<gtk::Window>().downgrade())
    }

    /// Open a compose window with `draft`, loading the selected account on a
    /// worker (also used for mailto: links).
    pub fn open_compose_loading(&self, draft: OutgoingMessage) {
        let Some(account_id) = self.selection.borrow().account else {
            let hint = self.no_account_hint();
            add_announced_toast(
                &self.widgets.toast,
                &self.widgets.live_region,
                adw::Toast::new(hint),
            );
            return;
        };
        let mailin = std::sync::Arc::clone(&self.app.mailin);
        let window_id = self.window_id.get();
        background::spawn_result(
            move || {
                mailin
                    .account(&account_id)
                    .map_err(|error| error.to_string())
            },
            move |result| {
                let Some(this) = live_window() else {
                    return;
                };
                if this.window_id.get() != window_id {
                    // A newer window replaced this one.
                    return;
                }
                match result {
                    Ok(Ok(Some(account))) => {
                        let _ = this.open_compose(account, draft);
                    }
                    Ok(Ok(None)) => {
                        this.toast("That account is no longer available");
                    }
                    Ok(Err(error)) => {
                        this.toast(&format!("Could not open the composer: {error}"));
                    }
                    Err(failed) => {
                        this.toast(&format!("Could not open the composer: {}", failed.message));
                    }
                }
            },
        );
    }
}
