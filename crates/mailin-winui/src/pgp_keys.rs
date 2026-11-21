//! PGP key manager: list, import, generate and delete keys for an account.

use std::cell::RefCell;
use std::sync::Arc;

use anyhow::{Context, Result};
use mailin_core::AccountId;
use mailin_winui_sys::{
    ContentDialog, ContentDialogButton, Grid, Orientation, StackPanel, TextBlock, TextWrapping,
    Window,
};
use windows_core::Interface;

use crate::app::AppState;
use crate::ui;

/// Show the key manager for `account`.
pub fn present(app: Arc<AppState>, account: AccountId, account_email: String) -> Result<Window> {
    let root = Grid::new().context("could not create the key manager layout")?;
    ui::auto_row(&root)?;
    ui::auto_row(&root)?;
    ui::star_row(&root)?;

    let header = ui::stack_sm(Orientation::Horizontal)?;
    ui::margin_horizontal(&header, 16.0)?;
    ui::margin_vertical(&header, 8.0)?;
    let title = ui::heading2(&format!("PGP keys — {account_email}"))?;
    ui::stretch_horizontal(&title)?;
    ui::append(&header, &title)?;
    let import = ui::button(
        "Import…",
        Some("Import key"),
        Some("Import an armored public or secret key"),
    )?;
    let generate = ui::button(
        "Generate…",
        Some("Generate key"),
        Some("Generate a new key pair for this account"),
    )?;
    ui::append(&header, &import)?;
    ui::append(&header, &generate)?;
    ui::set_row(&header, 0)?;
    ui::append(&root, &header)?;

    let error: TextBlock = ui::text("")?;
    ui::margin_horizontal(&error, 16.0)?;
    ui::set_visible(&error, false)?;
    // Its own row: without this the error landed in row 0, on top of the
    // header buttons.
    ui::set_row(&error, 1)?;
    ui::append(&root, &error)?;

    let list = ui::stack_xs(Orientation::Vertical)?;
    ui::margin_lg(&list)?;
    let scroller = ui::scroll(&list)?;
    ui::set_row(&scroller, 2)?;
    ui::append(&root, &scroller)?;

    let window = Window::new().context("could not create the key manager window")?;
    window.SetTitle("PGP keys")?;
    window.SetContent(&root)?;
    crate::platform::apply_window_icon(&window);

    let events = ui::Revokers::default();

    populate(&list, &app, account, &window, &error, &events)?;

    {
        let app = Arc::clone(&app);
        let list = list.clone();
        let window = window.clone();
        let error = error.clone();
        let events_for_click = events.clone();
        let email = account_email.clone();
        let click = ui::on_click(&import, move || {
            if let Err(failure) = import_dialog(
                &app,
                account,
                &email,
                &list,
                &window,
                &error,
                &events_for_click,
            ) {
                tracing::error!(%failure, "could not open the PGP import dialog");
            }
        })?;
        events.keep(click);
    }
    {
        let app = Arc::clone(&app);
        let list = list.clone();
        let window = window.clone();
        let error = error.clone();
        let events_for_click = events.clone();
        let email = account_email.clone();
        let click = ui::on_click(&generate, move || {
            if let Err(failure) = generate_dialog(
                &app,
                account,
                &email,
                &list,
                &window,
                &error,
                &events_for_click,
            ) {
                tracing::error!(%failure, "could not open the PGP generate dialog");
            }
        })?;
        events.keep(click);
    }

    // Keep the revokers alive for as long as the window is open.
    let token = ui::keep_alive(&window);
    // Follow the configured theme in the key manager too (P1-W1).
    crate::design_tokens::theme_root(
        &root,
        crate::design_tokens::ThemeMode::from_config(app.config().ui.theme),
        token,
        &events,
    );
    let cleanup = events.clone();
    // The Closed handler must not release its own subscription: dropping the
    // revoker from inside the callback frees the delegate while it is still
    // running. Keep it in a set of its own, which is never cleared.
    let closed_revokers = ui::Revokers::default();
    let closed_keepalive = closed_revokers.clone();
    let closed = window.Closed(move |_, _| {
        cleanup.clear();
        ui::release(token);
        // Hold on to this handler's own subscription for as long as it runs.
        let _keepalive = &closed_keepalive;
    })?;
    closed_revokers.keep(closed);

    window.Activate()?;
    Ok(window)
}

fn populate(
    list: &StackPanel,
    app: &Arc<AppState>,
    account: AccountId,
    window: &Window,
    error: &TextBlock,
    events: &ui::Revokers,
) -> Result<()> {
    ui::clear(list)?;

    let keys = match app.mailin.list_pgp_keys(&account) {
        Ok(keys) => keys,
        Err(failure) => {
            let _ = error.SetText(&format!("Could not load keys: {failure}"));
            let _ = ui::set_visible(error, true);
            return Ok(());
        }
    };

    if keys.is_empty() {
        ui::append(
            list,
            &ui::body_text("No keys yet. Import a key or generate a new pair to use PGP.")?,
        )?;
        return Ok(());
    }

    for key in keys {
        let has_secret = app.mailin.has_pgp_secret(&account, &key.fingerprint);
        let row = ui::stack_sm(Orientation::Horizontal)?;
        let labels = ui::stack_xs(Orientation::Vertical)?;
        let title = if key.user_ids.is_empty() {
            key.fingerprint.clone()
        } else {
            key.user_ids.join(", ")
        };
        ui::append(&labels, &ui::body_text(&title)?)?;
        let subtitle = if has_secret {
            format!("{} · secret key available", key.fingerprint)
        } else {
            key.fingerprint.clone()
        };
        let subtitle_block = ui::caption(&subtitle)?;
        ui::append(&labels, &subtitle_block)?;
        ui::stretch_horizontal(&labels)?;
        ui::append(&row, &labels)?;

        let delete = ui::destructive_button(
            "Delete",
            Some(&format!("Delete key {}", key.fingerprint)),
            Some("Remove this key from the account"),
        )?;
        ui::append(&row, &delete)?;
        ui::append(list, &row)?;

        let app = Arc::clone(app);
        let list = list.clone();
        let window = window.clone();
        let error = error.clone();
        let events_for_populate = events.clone();
        let fingerprint = key.fingerprint.clone();
        let key_title = title.clone();
        let click =
            ui::on_click(&delete, move || {
                // Deleting a key is irreversible (secret keys included): confirm
                // first, naming the key that is about to go.
                let app = Arc::clone(&app);
                let list = list.clone();
                let window_for_confirm = window.clone();
                let window = window.clone();
                let error = error.clone();
                let events_for_populate = events_for_populate.clone();
                let fingerprint = fingerprint.clone();
                let detail = format!(
                    "{key_title} ({fingerprint}) will be removed from this account. \
                 Mail encrypted to this key can no longer be decrypted with it. \
                 This cannot be undone."
                );
                if let Err(failure) = confirm_delete_key(&window_for_confirm, &detail, move || {
                    match app.mailin.delete_pgp_key(&account, &fingerprint) {
                        Ok(_) => {
                            let _ = ui::set_visible(&error, false);
                            let _ = populate(
                                &list,
                                &app,
                                account,
                                &window,
                                &error,
                                &events_for_populate,
                            );
                        }
                        Err(failure) => {
                            let _ = error.SetText(&format!("Could not delete the key: {failure}"));
                            let _ = ui::set_visible(&error, true);
                        }
                    }
                }) {
                    tracing::error!(%failure, "could not open the key deletion confirmation");
                }
            })?;
        events.keep(click);
    }
    Ok(())
}

/// Modal confirmation before a key is deleted. Cancel/Esc/close never calls
/// `on_confirm`; confirming calls it exactly once. The dialog and its
/// subscription are kept alive until the manager window closes.
fn confirm_delete_key(
    window: &Window,
    detail: &str,
    on_confirm: impl FnOnce() + 'static,
) -> Result<()> {
    let dialog = ContentDialog::new().context("could not create the confirmation")?;
    let title: windows_core::IInspectable = ui::text("Delete this key?")?.cast()?;
    dialog.SetTitle(&title)?;
    let body = ui::text(detail)?;
    ui::set_content(&dialog, &body)?;
    dialog.SetPrimaryButtonText("Delete key")?;
    dialog.SetCloseButtonText("Cancel")?;
    // Safe default: Enter must not destroy a key.
    dialog.SetDefaultButton(ContentDialogButton::Close)?;
    let root = ui::window_xaml_root(window)?;
    ui::set_xaml_root(&dialog, &root)?;

    let callback = RefCell::new(Some(on_confirm));
    let revokers = ui::Revokers::default();
    revokers.keep(dialog.PrimaryButtonClick(move |_, _| {
        if let Some(callback) = callback.borrow_mut().take() {
            callback();
        }
    })?);
    ui::hold_dialog_until_closed(window, dialog.clone(), revokers);
    let _ = dialog.ShowAsync()?;
    Ok(())
}

fn import_dialog(
    app: &Arc<AppState>,
    account: AccountId,
    email: &str,
    list: &StackPanel,
    window: &Window,
    error: &TextBlock,
    events: &ui::Revokers,
) -> Result<()> {
    let dialog = ContentDialog::new().context("could not create the import dialog")?;
    let title_block = ui::text("Import PGP key")?;
    title_block.SetText(&format!("Import PGP key — {email}"))?;
    let title: windows_core::IInspectable = title_block.cast()?;
    dialog.SetTitle(&title)?;
    let view = ui::text_box(
        "Paste an armored public or secret key block",
        Some("Armored key block"),
    )?;
    view.SetAcceptsReturn(true)?;
    view.SetTextWrapping(TextWrapping::Wrap)?;
    ui::min_height(&view, 200.0)?;
    let panel = ui::stack_md(Orientation::Vertical)?;
    ui::append(
        &panel,
        &ui::body_text("Paste an armored public or secret key block.")?,
    )?;
    ui::append(&panel, &view)?;
    // Validation feedback belongs inside the dialog: an error on the parent
    // window would be hidden behind the modal.
    let dialog_error = ui::text("")?;
    ui::set_visible(&dialog_error, false)?;
    ui::append(&panel, &dialog_error)?;
    ui::set_content(&dialog, &panel)?;
    dialog.SetPrimaryButtonText("Import")?;
    dialog.SetCloseButtonText("Cancel")?;
    dialog.SetDefaultButton(ContentDialogButton::Primary)?;
    let root = ui::window_xaml_root(window)?;
    let element: mailin_winui_sys::IUIElement = dialog.cast()?;
    element.SetXamlRoot(&root)?;

    let app = Arc::clone(app);
    let list = list.clone();
    let window = window.to_owned();
    let error = error.to_owned();
    let events = events.to_owned();
    // The handler owns its own copy: the revoker set stays with this scope.
    let events_for_populate = events.clone();
    let window_for_hold = window.clone();
    let dialog_revokers = ui::Revokers::default();
    dialog_revokers.keep(dialog.PrimaryButtonClick(move |sender, _| {
        let armored = ui::text_value(&view);
        if armored.trim().is_empty() {
            let _ = dialog_error.SetText("No key data provided");
            let _ = ui::set_visible(&dialog_error, true);
            // Keep the dialog open so the user can paste a key.
            return;
        }
        let result = if armored.contains("PRIVATE KEY BLOCK") {
            app.mailin.import_pgp_secret_key(&account, &armored)
        } else {
            app.mailin.import_pgp_public_key(&account, &armored)
        };
        match result {
            Ok(key) => {
                let _ = error.SetText(&format!("Imported key {}", key.fingerprint));
                let _ = ui::set_visible(&error, true);
                let _ = populate(&list, &app, account, &window, &error, &events_for_populate);
            }
            Err(failure) => {
                let _ = dialog_error.SetText(&format!("Could not import the key: {failure}"));
                let _ = ui::set_visible(&dialog_error, true);
                return;
            }
        }
        if let Some(dialog) = sender.as_ref() {
            let _ = dialog.Hide();
        }
    })?);
    ui::hold_dialog_until_closed(&window_for_hold, dialog.clone(), dialog_revokers);

    let _ = dialog.ShowAsync()?;
    Ok(())
}

fn generate_dialog(
    app: &Arc<AppState>,
    account: AccountId,
    email: &str,
    list: &StackPanel,
    window: &Window,
    error: &TextBlock,
    events: &ui::Revokers,
) -> Result<()> {
    let dialog = ContentDialog::new().context("could not create the generate dialog")?;
    let title: windows_core::IInspectable = ui::text("Generate key pair")?.cast()?;
    dialog.SetTitle(&title)?;
    let entry = ui::text_box("Mailin user <you@example.com>", Some("User ID"))?;
    entry.SetText(&format!("Mailin user <{email}>"))?;
    let panel = ui::stack_md(Orientation::Vertical)?;
    ui::append(
        &panel,
        &ui::body_text("The secret key is stored in the system keyring.")?,
    )?;
    ui::append(&panel, &ui::field("User ID", &entry)?)?;
    // Progress and errors are shown inside the dialog: the parent window's
    // status line is hidden behind the modal.
    let dialog_status = ui::text("")?;
    ui::set_visible(&dialog_status, false)?;
    ui::append(&panel, &dialog_status)?;
    ui::set_content(&dialog, &panel)?;
    dialog.SetPrimaryButtonText("Generate")?;
    dialog.SetCloseButtonText("Cancel")?;
    dialog.SetDefaultButton(ContentDialogButton::Primary)?;
    let root = ui::window_xaml_root(window)?;
    let element: mailin_winui_sys::IUIElement = dialog.cast()?;
    element.SetXamlRoot(&root)?;

    let app = Arc::clone(app);
    let list = list.clone();
    let window = window.to_owned();
    let error = error.to_owned();
    let events = events.to_owned();
    // The handler owns its own copy: the revoker set stays with this scope.
    let events_for_populate = events.clone();
    let window_for_hold = window.clone();
    let dialog_revokers = ui::Revokers::default();
    dialog_revokers.keep(dialog.PrimaryButtonClick(move |sender, _| {
        let user_id = ui::text_value(&entry);
        if user_id.trim().is_empty() {
            let _ = dialog_status.SetText("Enter a user ID (name and email)");
            let _ = ui::set_visible(&dialog_status, true);
            return;
        }
        // RSA key generation for a three-subkey cert takes seconds: run it on
        // a worker (the GTK client does the same) so the dialog stays live.
        // Disable Generate while it runs so a second click cannot start a
        // second key generation.
        let dialog = sender.clone();
        if let Some(dialog) = dialog.as_ref() {
            let _ = dialog.SetIsPrimaryButtonEnabled(false);
        }
        let _ = dialog_status.SetText("Generating key pair… this can take a few seconds.");
        let _ = ui::set_visible(&dialog_status, true);
        let app_for_worker = Arc::clone(&app);
        let account_for_worker = account;
        let user_id_for_worker = user_id.trim().to_owned();
        let app = Arc::clone(&app);
        let list = list.clone();
        let window = window.clone();
        let error = error.clone();
        let events_for_populate = events_for_populate.clone();
        let dialog_status_done = dialog_status.clone();
        crate::background::spawn_result(
            move || {
                app_for_worker
                    .mailin
                    .generate_pgp_key(&account_for_worker, &user_id_for_worker)
            },
            move |result| match result {
                Ok(Ok(key)) => {
                    let _ = error.SetText(&format!("Generated key {}", key.fingerprint));
                    let _ = ui::set_visible(&error, true);
                    let _ = populate(&list, &app, account, &window, &error, &events_for_populate);
                    if let Some(dialog) = dialog.as_ref() {
                        let _ = dialog.Hide();
                    }
                }
                Ok(Err(failure)) => {
                    let _ =
                        dialog_status_done.SetText(&format!("Could not generate a key: {failure}"));
                    let _ = ui::set_visible(&dialog_status_done, true);
                    if let Some(dialog) = dialog.as_ref() {
                        let _ = dialog.SetIsPrimaryButtonEnabled(true);
                    }
                }
                Err(failed) => {
                    let _ = dialog_status_done
                        .SetText(&format!("Could not generate a key: {}", failed.message));
                    let _ = ui::set_visible(&dialog_status_done, true);
                    if let Some(dialog) = dialog.as_ref() {
                        let _ = dialog.SetIsPrimaryButtonEnabled(true);
                    }
                }
            },
        );
    })?);
    ui::hold_dialog_until_closed(&window_for_hold, dialog.clone(), dialog_revokers);

    let _ = dialog.ShowAsync()?;
    Ok(())
}
