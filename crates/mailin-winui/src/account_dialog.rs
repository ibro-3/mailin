//! The "Add/Edit Account" wizard.
//!
//! It mirrors the GTK wizard: identity fields, explicit IMAP and SMTP settings,
//! live server suggestions derived from the address domain, and the same
//! validation before anything is written to the store or the keyring.

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use mailin_core::autoconfig::{
    self, PROVIDER_PRESETS, ProviderPreset, QUICK_CONNECT_PRESETS, Suggestion, provider_for_email,
};
use mailin_core::{
    Account, AccountId, AuthMethod, OAuth2Tokens, OAuthProvider, PendingAuthorization, Security,
};
use mailin_winui_sys::{
    AutomationProperties, ComboBox, Grid, IFrameworkElement, IPanel, NumberBox, PasswordBox,
    TextBlock, TextBox, Window,
};
use secrecy::SecretString;
use windows_core::Interface;

use crate::app::AppState;
use crate::design_tokens;
use crate::ui;

// The form values and validation live in `mailin_core::account_draft`
// (shared with the GTK wizard). The WinUI poll field is raw text, so this
// thin wrapper resolves it before delegating to the shared builder.
use mailin_core::account_draft::{AccountDraft, ServerDraft};

struct Draft {
    inner: AccountDraft,
    /// Raw poll interval from the row; "" or "0" means "use the global default".
    poll_interval_raw: String,
}

impl Draft {
    fn build(&self, require_password: bool) -> std::result::Result<Account, String> {
        let mut inner = self.inner.clone();
        inner.sync.poll_interval_secs =
            mailin_core::account_draft::parse_poll_interval(&self.poll_interval_raw)?;
        inner.build(require_password)
    }
}

struct FormRows {
    name: TextBox,
    email: TextBox,
    password: PasswordBox,
    auth_method: ComboBox,
    oauth_provider: ComboBox,
    oauth_client_id: TextBox,
    oauth_tokens: Arc<Mutex<OAuth2Tokens>>,
    imap_host: TextBox,
    imap_port: NumberBox,
    imap_user: TextBox,
    imap_security: ComboBox,
    smtp_host: TextBox,
    smtp_port: NumberBox,
    smtp_user: TextBox,
    smtp_security: ComboBox,
    signature: TextBox,
    signature_html: TextBox,
    trust_container: mailin_winui_sys::StackPanel,
    allowlist: Arc<Mutex<Vec<String>>>,
    contacts_container: mailin_winui_sys::StackPanel,
    poll_interval: NumberBox,
    sync: mailin_core::AccountSyncSettings,
}

impl FormRows {
    fn draft(&self) -> Draft {
        let mut oauth2 = self
            .oauth_tokens
            .lock()
            .map(|tokens| tokens.clone())
            .unwrap_or_default();
        oauth2.provider = provider_at(ui::selected_index(&self.oauth_provider));
        oauth2.client_id = ui::text_value(&self.oauth_client_id);
        Draft {
            inner: AccountDraft {
                display_name: ui::text_value(&self.name),
                email: ui::text_value(&self.email),
                password: ui::password_value(&self.password),
                auth_method: auth_at(ui::selected_index(&self.auth_method)),
                oauth2,
                imap: ServerDraft {
                    host: ui::text_value(&self.imap_host),
                    port: ui::number_value(&self.imap_port),
                    username: ui::text_value(&self.imap_user),
                    security: security_at(ui::selected_index(&self.imap_security)),
                },
                smtp: ServerDraft {
                    host: ui::text_value(&self.smtp_host),
                    port: ui::number_value(&self.smtp_port),
                    username: ui::text_value(&self.smtp_user),
                    security: security_at(ui::selected_index(&self.smtp_security)),
                },
                sync: self.sync.clone(),
            },
            poll_interval_raw: ui::number_value(&self.poll_interval),
        }
    }
}

struct SuggestionWidgets {
    imap_host: TextBox,
    imap_port: NumberBox,
    imap_security: ComboBox,
    smtp_host: TextBox,
    smtp_port: NumberBox,
    smtp_security: ComboBox,
}

/// Mode for the account dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountDialogMode {
    /// Add a new account.
    Add,
    /// Edit an existing account.
    Edit,
}

/// Present the account dialog for adding or editing an account.
///
/// In edit mode, the form is pre-filled with the existing account's settings.
/// The password field is left empty; if the user enters a new password, it will
/// be updated. If left empty, the existing password is kept.
pub fn present(
    app: Arc<AppState>,
    mode: AccountDialogMode,
    existing_account: Option<Account>,
    on_saved: impl Fn(AccountId) + 'static,
) -> Result<Window> {
    let (title_text, subtitle_text, save_label) = match mode {
        AccountDialogMode::Add => (
            "Add account",
            "Connect an IMAP and SMTP mailbox",
            "Add account",
        ),
        AccountDialogMode::Edit => ("Edit account", "Update account settings", "Save changes"),
    };

    let revokers = ui::Revokers::default();
    let root = Grid::new().context("could not create the wizard layout")?;
    ui::auto_row(&root)?;
    ui::star_row(&root)?;
    ui::auto_row(&root)?;

    let header = ui::stack_xs(mailin_winui_sys::Orientation::Vertical)?;
    let title = ui::heading1(title_text)?;
    ui::margin_horizontal(&title, 24.0)?;
    ui::margin_vertical(&title, 8.0)?;
    let subtitle = ui::text(subtitle_text)?;
    ui::margin(&subtitle, 24.0, 0.0, 24.0, 8.0)?;
    ui::append(&header, &title)?;
    ui::append(&header, &subtitle)?;
    ui::set_row(&header, 0)?;
    ui::append(&root, &header)?;

    let form = ui::stack_lg(mailin_winui_sys::Orientation::Vertical)?;
    ui::margin_lg(&form)?;
    ui::margin_vertical(&form, 8.0)?;

    let identity = ui::subheading("Account")?;
    ui::append(&form, &identity)?;

    // The address is the only required field on the primary path. Display name
    // is derived from it, and choosing how to sign in is the one other choice.
    let email = ui::text_box("ada@example.com", Some("Email address"))?;
    let password = ui::password_box("Password")?;
    let password_field = ui::field("Password", &password)?;
    ui::append(&form, &ui::field("Email address", &email)?)?;
    // One entry point for the two providers with a bundled client ID. The menu
    // is explicit, so a chosen provider wins over any domain guess. It stays a
    // regular button: the footer's Save is the dialog's single primary action.
    let quick_connect = ui::button(
        "Connect with…",
        Some("Connect with Google or Microsoft"),
        Some("Choose Google or Microsoft and sign in with the browser"),
    )?;
    ui::set_visible(&quick_connect, mode == AccountDialogMode::Add)?;
    ui::append(&form, &quick_connect)?;
    ui::append(&form, &password_field)?;

    // Passive guidance about the detected provider or guessed hosts, kept on
    // the primary path so "Add account" is never a blind action.
    let provider_preset = ui::combo(&email_provider_labels(), 0, Some("Email provider"))?;
    let provider_preset_field = ui::field("Email provider", &provider_preset)?;
    ui::set_visible(&provider_preset_field, mode == AccountDialogMode::Add)?;
    let auth_hint = ui::body_text("")?;
    let _ = AutomationProperties::SetName(&auth_hint, "Detected server settings");
    ui::set_visible(&auth_hint, false)?;
    ui::append(&form, &auth_hint)?;
    let use_oauth = ui::button(
        "Use OAuth2",
        Some("Use OAuth2"),
        Some("Switch authentication to OAuth2 for this provider"),
    )?;
    ui::set_visible(&use_oauth, false)?;
    ui::append(&form, &use_oauth)?;

    // One collapsed section holds every uncommon control. It is closed in Add
    // mode and open in Edit mode, where the existing settings matter.
    let advanced_toggle = ui::button(
        "Advanced setup",
        Some("Advanced setup"),
        Some("Show or hide advanced account settings"),
    )?;
    let advanced_panel = ui::stack_lg(mailin_winui_sys::Orientation::Vertical)?;
    ui::set_visible(&advanced_panel, mode == AccountDialogMode::Edit)?;

    let name = ui::text_box("Ada Lovelace", Some("Account name"))?;
    ui::append(&advanced_panel, &ui::field("Display name", &name)?)?;
    ui::append(&advanced_panel, &provider_preset_field)?;
    let auth_method = ui::combo(&["Password", "OAuth2"], 0, Some("Authentication"))?;
    ui::append(&advanced_panel, &ui::field("Authentication", &auth_method)?)?;

    let server_toggle = ui::button(
        "Show server settings",
        Some("Show server settings"),
        Some("Show or hide the IMAP and SMTP settings"),
    )?;
    ui::append(&advanced_panel, &server_toggle)?;
    let server_panel = ui::stack_sm(mailin_winui_sys::Orientation::Vertical)?;
    ui::set_visible(&server_panel, mode == AccountDialogMode::Edit)?;
    ui::append(&advanced_panel, &server_panel)?;

    // Connection testing is an advanced action, not a primary footer button.
    let test = ui::button(
        "Test connection",
        Some("Test connection"),
        Some("Test IMAP and SMTP connection"),
    )?;
    ui::append(&advanced_panel, &test)?;

    // OAuth2 sign-in section, hidden while password authentication is active.
    let oauth_panel = ui::stack_sm(mailin_winui_sys::Orientation::Vertical)?;
    let oauth_provider = ui::combo(&provider_labels(), 0, Some("OAuth2 provider"))?;
    let oauth_client_id = ui::text_box("Client ID (from your provider)", Some("OAuth2 client ID"))?;
    // Pre-fill the bundled client ID when this build has one, so the happy
    // path needs no setup. The field stays editable for BYO deployments.
    let initial_client_id = provider_at(0).default_client_id();
    let _ = oauth_client_id.SetText(&initial_client_id);
    // Explain the client-ID situation before Sign in is pressed rather than
    // failing in the browser flow later.
    let oauth_client_hint = ui::text(&provider_at(0).client_id_hint())?;
    let oauth_sign_in = ui::button(
        "Sign in with browser…",
        Some("Sign in with browser"),
        Some("Sign in with your mail provider via browser"),
    )?;
    let oauth_status = ui::text("")?;
    // Live region for sign-in status announcements
    AutomationProperties::SetLiveSetting(
        &oauth_status,
        mailin_winui_sys::AutomationLiveSetting::Polite,
    )?;
    ui::append(&oauth_panel, &ui::subheading("OAuth2 sign-in")?)?;
    ui::append(&oauth_panel, &ui::field("Provider", &oauth_provider)?)?;
    ui::append(
        &oauth_panel,
        &ui::field("Client ID (from your provider)", &oauth_client_id)?,
    )?;
    ui::append(&oauth_panel, &oauth_client_hint)?;
    AutomationProperties::SetName(&oauth_client_hint, "OAuth2 client ID guidance")?;
    ui::append(&oauth_panel, &oauth_sign_in)?;
    ui::append(&oauth_panel, &oauth_status)?;
    ui::set_visible(&oauth_panel, false)?;
    ui::append(&form, &oauth_panel)?;
    ui::append(&form, &advanced_toggle)?;
    ui::append(&form, &advanced_panel)?;

    let incoming = ui::subheading("Incoming mail (IMAP)")?;
    ui::append(&server_panel, &incoming)?;
    let imap_host = ui::text_box("imap.example.com", Some("IMAP server"))?;
    let imap_port = ui::number_box(993.0, 1.0, 65535.0, Some("IMAP port"))?;
    let imap_user = ui::text_box("Leave empty to use the email address", Some("Username"))?;
    let imap_security = ui::combo(&["TLS", "STARTTLS", "None"], 0, Some("Encryption"))?;
    ui::append(&server_panel, &ui::field("IMAP server", &imap_host)?)?;
    ui::append(&server_panel, &ui::field("Port", &imap_port)?)?;
    ui::append(&server_panel, &ui::field("Username", &imap_user)?)?;
    ui::append(&server_panel, &ui::field("Encryption", &imap_security)?)?;
    let imap_security_warning =
        ui::body_text("Warning: no encryption. Passwords and mail may be sent in clear text.")?;
    ui::set_visible(&imap_security_warning, false)?;
    ui::append(&server_panel, &imap_security_warning)?;

    let outgoing = ui::subheading("Outgoing mail (SMTP)")?;
    ui::append(&server_panel, &outgoing)?;
    let smtp_host = ui::text_box("smtp.example.com", Some("SMTP server"))?;
    let smtp_port = ui::number_box(465.0, 1.0, 65535.0, Some("SMTP port"))?;
    let smtp_user = ui::text_box("Leave empty to use the email address", Some("Username"))?;
    let smtp_security = ui::combo(&["TLS", "STARTTLS", "None"], 0, Some("Encryption"))?;
    ui::append(&server_panel, &ui::field("SMTP server", &smtp_host)?)?;
    ui::append(&server_panel, &ui::field("Port", &smtp_port)?)?;
    ui::append(&server_panel, &ui::field("Username", &smtp_user)?)?;
    ui::append(&server_panel, &ui::field("Encryption", &smtp_security)?)?;
    let smtp_security_warning =
        ui::body_text("Warning: no encryption. Passwords and mail may be sent in clear text.")?;
    ui::set_visible(&smtp_security_warning, false)?;
    ui::append(&server_panel, &smtp_security_warning)?;

    // Per-account poll interval override; 0 means "use the global default".
    let sync_heading = ui::subheading("Synchronization")?;
    ui::append(&advanced_panel, &sync_heading)?;
    let poll_interval =
        ui::number_box(0.0, 0.0, 86400.0, Some("Poll interval override (seconds)"))?;
    poll_interval.SetPlaceholderText(
        "Seconds between polls for this account; 0 uses the global default (15 or more)",
    )?;
    ui::append(
        &advanced_panel,
        &ui::field("Poll interval override (seconds)", &poll_interval)?,
    )?;

    // Signature: plain text, shown under the composer's `-- ` separator.
    let signature_heading = ui::subheading("Signature")?;
    let signature = ui::text_box("", Some("Signature"))?;
    signature.SetPlaceholderText(
        "Appended to messages you send. Mailin adds the “-- ” separator for you.",
    )?;
    signature.SetAcceptsReturn(true)?;
    signature.SetTextWrapping(mailin_winui_sys::TextWrapping::Wrap)?;
    ui::height(&signature, 120.0)?;
    let signature_html_heading = ui::subheading("HTML signature")?;
    let signature_html = ui::text_box("", Some("HTML signature"))?;
    signature_html.SetPlaceholderText(
        "Optional HTML signature used by the rich composer. Scripts and event handlers are removed when composing.",
    )?;
    signature_html.SetAcceptsReturn(true)?;
    signature_html.SetTextWrapping(mailin_winui_sys::TextWrapping::Wrap)?;
    ui::height(&signature_html, 120.0)?;
    ui::append(&advanced_panel, &signature_heading)?;
    ui::append(&advanced_panel, &signature)?;
    ui::append(&advanced_panel, &signature_html_heading)?;
    ui::append(&advanced_panel, &signature_html)?;

    // Remote-content allowlist: domains whose images and resources always load.
    let trust_heading = ui::subheading("Trusted senders for remote content")?;
    let trust_desc = ui::body_text(
        "Messages from these domains always load remote content, regardless of the global setting.",
    )?;
    ui::append(&advanced_panel, &trust_heading)?;
    ui::append(&advanced_panel, &trust_desc)?;
    // The trusted-sender rows are built into `trust_container` below; an
    // extra empty ListView here only rendered a dead 120 px box.

    // Contacts manager: per-account contacts for compose autocomplete.
    let contacts_heading = ui::subheading("Contacts")?;
    let contacts_desc = ui::body_text(
        "Manage contacts for autocomplete in compose. Auto-seeded from mail or added manually.",
    )?;
    ui::append(&advanced_panel, &contacts_heading)?;
    ui::append(&advanced_panel, &contacts_desc)?;
    // Contact rows are built into `contacts_container` below.

    let scroller = ui::scroll(&form)?;
    ui::set_row(&scroller, 1)?;
    ui::append(&root, &scroller)?;

    // Feedback lives above the action row so a message is never visually
    // attached to the buttons that produced it.
    let footer_area = ui::stack_sm(mailin_winui_sys::Orientation::Vertical)?;
    let error: TextBlock = ui::text("")?;
    let _ = error.SetIsTextSelectionEnabled(true);
    // Live region for validation/connection error announcements
    AutomationProperties::SetLiveSetting(
        &error,
        mailin_winui_sys::AutomationLiveSetting::Assertive,
    )?;
    ui::set_visible(&error, false)?;
    ui::margin_horizontal(&error, 20.0)?;
    ui::append(&footer_area, &error)?;

    // Right-aligned commit actions. A horizontal StackPanel measures children
    // at their desired width, so a "stretching" spacer does nothing there; a
    // star column absorbs the spare width instead (see ui::grid_row).
    let footer = ui::grid_row(&[
        (mailin_winui_sys::GridUnitType::Star, 1.0),
        (mailin_winui_sys::GridUnitType::Auto, 0.0),
        (mailin_winui_sys::GridUnitType::Auto, 0.0),
    ])?;
    ui::margin_horizontal(&footer, 16.0)?;
    ui::margin_vertical(&footer, 8.0)?;

    let cancel = ui::button("Cancel", Some("Cancel"), Some("Cancel without saving"))?;
    let save = ui::button(
        save_label,
        Some(save_label),
        Some(if mode == AccountDialogMode::Add {
            "Create the account and start syncing"
        } else {
            "Save account settings"
        }),
    )?;
    ui::accent_button(&save)?;

    // Destructive action lives in its own section, not in the footer.
    let remove = match mode {
        AccountDialogMode::Edit => {
            ui::append(&advanced_panel, &ui::subheading("Danger zone")?)?;
            ui::append(
                &advanced_panel,
                &ui::body_text("Removing an account also deletes its local mail cache.")?,
            )?;
            Some(ui::destructive_button(
                "Remove account",
                Some("Remove account"),
                Some("Permanently delete this account and all its data"),
            )?)
        }
        AccountDialogMode::Add => None,
    };
    if let Some(remove) = &remove {
        ui::append(&advanced_panel, remove)?;
    }

    // Test Connection stays in Advanced setup only: the footer is for the
    // dialog's commit actions (Cancel + Save/Add). Appending `test` here as
    // well would re-parent it out of Advanced — a XAML element has one visual
    // parent — or fail the second append entirely.
    ui::append(&footer, &cancel)?;
    ui::set_column(&cancel, 1)?;
    ui::append(&footer, &save)?;
    ui::set_column(&save, 2)?;
    ui::append(&footer_area, &footer)?;
    ui::set_row(&footer_area, 2)?;
    ui::append(&root, &footer_area)?;

    let window = Window::new().context("could not create the wizard window")?;
    window.SetTitle(title_text)?;
    if let Ok(window2) = window.cast::<mailin_winui_sys::IWindow2>()
        && let Ok(app_window) = window2.AppWindow()
    {
        // Fit a 768 px-tall screen with a taskbar; the form scrolls if more
        // room is needed. Resizing is a suggestion, not a minimum, so the
        // user can still grow the window or snap it.
        let _ = app_window.Resize(mailin_winui_sys::SizeInt32 {
            width: 600,
            height: 700,
        });
    }
    window.SetContent(&root)?;
    crate::platform::apply_window_icon(&window);

    // Escape closes the account window, the standard Windows dismissal for a
    // modal setup surface. Attached to the content root so it works wherever
    // focus is inside the form.
    let escape = mailin_winui_sys::KeyboardAccelerator::new()
        .context("could not create the Escape accelerator")?;
    escape.SetKey(mailin_winui_sys::VirtualKey::Escape)?;
    let escape_revoker = escape.Invoked({
        let window = window.clone();
        move |_, _| {
            let _ = window.Close();
        }
    })?;
    revokers.keep(escape_revoker);
    ui::add_keyboard_accelerator(&root, &escape)?;

    let oauth_tokens: Arc<Mutex<OAuth2Tokens>> = Arc::new(Mutex::new(OAuth2Tokens::default()));
    let previous_provider = Arc::new(Mutex::new(OAuthProvider::default()));
    let allowlist: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(
        existing_account
            .as_ref()
            .map(|account| account.remote_allowed_domains.clone())
            .unwrap_or_default(),
    ));

    // Trust list container: a vertical stack of rows (domain + remove button)
    let trust_container = ui::stack_xs(mailin_winui_sys::Orientation::Vertical)?;
    ui::append(&advanced_panel, &trust_container)?;

    // Helper to rebuild the trust list UI
    fn repopulate_trust_list(
        trust_container: &mailin_winui_sys::StackPanel,
        allowlist: &Arc<Mutex<Vec<String>>>,
        revokers: &ui::Revokers,
    ) -> Result<()> {
        // The rows are rebuilt from scratch, so the previous handlers go away
        // with them.
        revokers.replace();
        let children = trust_container
            .cast::<IPanel>()
            .and_then(|panel| panel.Children())
            .context("could not read the trust list")?;
        let _ = children.Clear();
        for domain in allowlist
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
        {
            let row = ui::stack_sm(mailin_winui_sys::Orientation::Horizontal)?;
            let label = ui::text(domain)?;
            label
                .cast::<IFrameworkElement>()?
                .SetVerticalAlignment(mailin_winui_sys::VerticalAlignment::Center)?;
            ui::stretch_horizontal(&label)?;
            ui::append(&row, &label)?;
            let remove = ui::button(
                "Remove",
                Some(&format!("Stop trusting {domain}")),
                Some(&format!("Remove {domain} from trusted senders")),
            )?;
            let tokens = design_tokens::tokens();
            ui::padding(&remove, tokens.spacing.xs, 2.0, tokens.spacing.xs, 2.0)?;
            ui::append(&row, &remove)?;
            children.Append(&row)?;

            let allowlist = Arc::clone(allowlist);
            let trust_container = trust_container.clone();
            let revokers_for_handler = revokers.clone();
            let domain = domain.clone();
            revokers.keep(ui::on_click(&remove, move || {
                allowlist
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .retain(|entry| entry != &domain);
                let _ = repopulate_trust_list(&trust_container, &allowlist, &revokers_for_handler);
            })?);
        }
        Ok(())
    }
    // The trust list is rebuilt whenever a domain is removed. Its handlers
    // live in a set of their own so a rebuild can replace them.
    let trust_revokers = ui::Revokers::default();
    repopulate_trust_list(&trust_container, &allowlist, &trust_revokers)?;

    // Contacts container: a vertical stack of rows (email + name + edit/remove buttons)
    let contacts_container = ui::stack_xs(mailin_winui_sys::Orientation::Vertical)?;
    ui::append(&advanced_panel, &contacts_container)?;

    // Helper to rebuild the contacts list UI
    fn repopulate_contacts_list(
        contacts_container: &mailin_winui_sys::StackPanel,
        app: &Arc<AppState>,
        account_id: AccountId,
        window: &Window,
        revokers: &ui::Revokers,
    ) -> Result<()> {
        let children = contacts_container
            .cast::<IPanel>()
            .and_then(|panel| panel.Children())
            .context("could not read the contacts list")?;
        let _ = children.Clear();
        if let Ok(contacts) = app.mailin.store().list_contacts(&account_id) {
            for contact in contacts {
                let row = ui::stack_sm(mailin_winui_sys::Orientation::Horizontal)?;
                let labels = ui::stack_xs(mailin_winui_sys::Orientation::Vertical)?;
                let email_label = ui::text(&contact.email)?;
                ui::append(&labels, &email_label)?;
                if !contact.display_name.is_empty() {
                    let name_label = ui::caption(&contact.display_name)?;
                    ui::append(&labels, &name_label)?;
                }
                ui::stretch_horizontal(&labels)?;
                ui::append(&row, &labels)?;

                let edit = ui::button(
                    "Edit",
                    Some(&format!("Edit contact {}", contact.email)),
                    Some("Edit this contact"),
                )?;
                let tokens = design_tokens::tokens();
                ui::padding(&edit, tokens.spacing.xs, 2.0, tokens.spacing.xs, 2.0)?;
                ui::append(&row, &edit)?;

                let remove = ui::button(
                    "Remove",
                    Some(&format!("Remove contact {}", contact.email)),
                    Some("Delete this contact"),
                )?;
                ui::padding(&remove, tokens.spacing.xs, 2.0, tokens.spacing.xs, 2.0)?;
                ui::append(&row, &remove)?;

                children.Append(&row)?;

                let app_for_edit = Arc::clone(app);
                let window_for_edit = window.clone();
                let revokers_for_edit = revokers.clone();
                let contact_email = contact.email.clone();
                let contact_name = contact.display_name.clone();
                revokers.keep(ui::on_click(&edit, move || {
                    if let Err(failure) = new_contact_dialog(
                        &window_for_edit,
                        &app_for_edit,
                        account_id,
                        &contact_email,
                        &contact_name,
                        true, // is_edit
                        &revokers_for_edit,
                    ) {
                        tracing::error!(%failure, "could not open edit contact dialog");
                    }
                })?);

                let app_for_remove = Arc::clone(app);
                let contacts_container = contacts_container.clone();
                let window = window.clone();
                let revokers_for_handler = revokers.clone();
                let contact_email = contact.email.clone();
                revokers.keep(ui::on_click(&remove, move || {
                    if let Err(failure) = app_for_remove
                        .mailin
                        .store()
                        .delete_contact(&account_id, &contact_email)
                    {
                        tracing::error!(%failure, "could not delete contact");
                    } else {
                        let _ = repopulate_contacts_list(
                            &contacts_container,
                            &app_for_remove,
                            account_id,
                            &window,
                            &revokers_for_handler,
                        );
                    }
                })?);
            }
        }
        Ok(())
    }
    // Contacts belong to a saved account, so the list is only populated when
    // an existing account is being edited.
    if let Some(account) = existing_account.as_ref() {
        repopulate_contacts_list(&contacts_container, &app, account.id, &window, &revokers)?;
    }

    // Pre-fill form if editing
    if let Some(account) = existing_account.clone() {
        let _ = name.SetText(&account.display_name);
        let _ = email.SetText(&account.email);
        // Password left empty - user can enter new one to change it

        let oauth = account.imap.auth_method == AuthMethod::OAuth2;
        ui::select_index(&auth_method, auth_index(account.imap.auth_method));
        let _ = ui::set_visible(&oauth_panel, oauth);
        let _ = ui::set_visible(&password_field, !oauth);
        if oauth {
            if let Ok(mut tokens) = oauth_tokens.lock() {
                *tokens = account.imap.oauth2.clone();
            }
            ui::select_index(
                &oauth_provider,
                provider_index(account.imap.oauth2.provider),
            );
            let _ = oauth_client_id.SetText(&account.imap.oauth2.client_id);
            let _ = oauth_status.SetText("Signed in. Sign in again to replace the token.");
            let _ = ui::set_visible(&oauth_status, true);
            if let Ok(mut previous) = previous_provider.lock() {
                *previous = account.imap.oauth2.provider;
            }
        }

        let _ = imap_host.SetText(&account.imap.host);
        let _ = ui::set_number_value(&imap_port, account.imap.port as i64);
        let _ = imap_user.SetText(&account.imap.username);
        ui::select_index(&imap_security, security_index(account.imap.security));
        let _ = ui::set_visible(
            &imap_security_warning,
            account.imap.security == Security::None,
        );

        let _ = smtp_host.SetText(&account.smtp.host);
        let _ = ui::set_number_value(&smtp_port, account.smtp.port as i64);
        let _ = smtp_user.SetText(&account.smtp.username);
        ui::select_index(&smtp_security, security_index(account.smtp.security));
        let _ = ui::set_visible(
            &smtp_security_warning,
            account.smtp.security == Security::None,
        );
        let _ = ui::set_number_value(
            &poll_interval,
            account.sync.poll_interval_secs.unwrap_or(0) as i64,
        );

        // Disable email field in edit mode (account identity shouldn't change)
        let _ = ui::set_enabled(&email, false);

        // Pre-fill signature
        let _ = signature.SetText(&account.signature);
        let _ = signature_html.SetText(&account.signature_html);

        // Pre-fill trust list (already populated from allowlist above)
    }

    revokers.keep(ui::on_selection_changed(&auth_method, {
        let oauth_panel = oauth_panel.clone();
        let password_field = password_field.clone();
        let auth_method = auth_method.clone();
        move || {
            let oauth = ui::selected_index(&auth_method) == 1;
            let _ = ui::set_visible(&oauth_panel, oauth);
            let _ = ui::set_visible(&password_field, !oauth);
        }
    })?);

    revokers.keep(ui::on_selection_changed(&oauth_provider, {
        let oauth_provider = oauth_provider.clone();
        let oauth_client_id = oauth_client_id.clone();
        let oauth_client_hint = oauth_client_hint.clone();
        let oauth_tokens = Arc::clone(&oauth_tokens);
        let previous_provider = Arc::clone(&previous_provider);
        move || {
            let provider = provider_at(ui::selected_index(&oauth_provider));
            let previous = previous_provider
                .lock()
                .map(|mut slot| std::mem::replace(&mut *slot, provider))
                .unwrap_or_default();
            if let Ok(mut tokens) = oauth_tokens.lock()
                && tokens.provider != provider
            {
                tokens.access_token.clear();
                tokens.refresh_token.clear();
                tokens.expires_at = 0;
                tokens.provider = provider;
            }
            let current = ui::text_value(&oauth_client_id);
            if current.trim().is_empty() || current == previous.default_client_id() {
                let _ = oauth_client_id.SetText(&provider.default_client_id());
            }
            let _ = oauth_client_hint.SetText(&provider.client_id_hint());
        }
    })?);

    let client_id_for_signin = oauth_client_id.clone();
    revokers.keep(ui::on_text_changed(&oauth_client_id, {
        let oauth_sign_in = oauth_sign_in.clone();
        move || {
            let enabled = !ui::text_value(&client_id_for_signin).trim().is_empty();
            let _ = ui::set_enabled(&oauth_sign_in, enabled);
        }
    })?);
    let _ = ui::set_enabled(&oauth_sign_in, !initial_client_id.trim().is_empty());

    // M4-F: warn when encryption is disabled.
    revokers.keep(ui::on_selection_changed(&imap_security, {
        let imap_security = imap_security.clone();
        let warning = imap_security_warning.clone();
        move || {
            let none = ui::selected_index(&imap_security) == 2;
            let _ = ui::set_visible(&warning, none);
        }
    })?);
    revokers.keep(ui::on_selection_changed(&smtp_security, {
        let smtp_security = smtp_security.clone();
        let warning = smtp_security_warning.clone();
        move || {
            let none = ui::selected_index(&smtp_security) == 2;
            let _ = ui::set_visible(&warning, none);
        }
    })?);

    // Shared by the existing sign-in button and the quick-connect menu.
    let start_oauth_sign_in: Arc<dyn Fn() + Send + Sync> = Arc::new({
        let window = window.clone();
        let email = email.clone();
        let oauth_provider = oauth_provider.clone();
        let oauth_client_id = oauth_client_id.clone();
        let oauth_status = oauth_status.clone();
        let oauth_tokens = Arc::clone(&oauth_tokens);
        move || {
            let provider = provider_at(ui::selected_index(&oauth_provider));
            let client_id = ui::text_value(&oauth_client_id);
            let hint = ui::text_value(&email);
            let pending = match PendingAuthorization::begin(provider, &client_id, Some(&hint)) {
                Ok(pending) => pending,
                Err(error) => {
                    let _ = oauth_status.SetText(&error.to_string());
                    let _ = ui::set_visible(&oauth_status, true);
                    return;
                }
            };
            let url = pending.auth_url().to_owned();
            // Opened via the shell (ShellExecuteW) instead of `cmd /C start`
            // so a crafted URL cannot inject extra command-line arguments.
            crate::platform::open_url(&url);
            let _ = oauth_status.SetText("Waiting for the browser to complete sign-in…");
            let _ = ui::set_visible(&oauth_status, true);

            let window = window.clone();
            let oauth_status = oauth_status.clone();
            let oauth_tokens = Arc::clone(&oauth_tokens);
            std::thread::spawn(move || {
                let result = pending.wait(std::time::Duration::from_secs(300));
                // The dispatcher callback is `Fn`, so hand it owned copies
                // instead of the `Result` itself.
                let (tokens, failure) = match result {
                    Ok(tokens) => (Some(tokens), None),
                    Err(error) => (None, Some(error.to_string())),
                };
                let enqueue = window.DispatcherQueue().and_then(|queue| {
                    let handler = mailin_winui_sys::DispatcherQueueHandler::new(move || {
                        if let Some(tokens) = &tokens {
                            if let Ok(mut slot) = oauth_tokens.lock() {
                                *slot = tokens.clone();
                            }
                            let _ = oauth_status.SetText("Signed in successfully.");
                        } else if let Some(failure) = &failure {
                            let _ = oauth_status.SetText(&format!("Sign-in failed: {failure}"));
                        }
                        let _ = ui::set_visible(&oauth_status, true);
                    });
                    queue.TryEnqueue(handler.to_ref())
                });
                if let Err(error) = enqueue {
                    tracing::warn!(%error, "could not report the sign-in result on the UI thread");
                }
            });
        }
    });
    revokers.keep(ui::on_click(&oauth_sign_in, {
        let start = Arc::clone(&start_oauth_sign_in);
        move || start()
    })?);

    // One-click sign-in: attach a menu to the button and configure the same
    // controls the advanced OAuth panel uses before starting the browser flow.
    let flyout = mailin_winui_sys::MenuFlyout::new()?;
    let items = flyout.Items()?;
    for preset in QUICK_CONNECT_PRESETS {
        let item = mailin_winui_sys::MenuFlyoutItem::new()?;
        item.SetText(preset.oauth_provider().label())?;
        let base: mailin_winui_sys::MenuFlyoutItemBase = item.cast()?;
        items.Append(&base)?;
        revokers.keep(item.Click({
            let auth_method = auth_method.clone();
            let oauth_provider = oauth_provider.clone();
            let provider_preset = provider_preset.clone();
            let email = email.clone();
            let oauth_status = oauth_status.clone();
            let start = Arc::clone(&start_oauth_sign_in);
            move |_, _| {
                let index = email_provider_index(preset);
                ui::select_index(&provider_preset, index);
                ui::select_index(&auth_method, auth_index(AuthMethod::OAuth2));
                ui::select_index(&oauth_provider, provider_index(preset.oauth_provider()));
                if ui::text_value(&email).trim().is_empty() {
                    let _ =
                        oauth_status.SetText("Enter your email address first, then connect again.");
                    let _ = ui::set_visible(&oauth_status, true);
                    return;
                }
                start();
            }
        })?);
    }
    quick_connect.SetFlyout(&flyout)?;

    // Sync settings carried into the saved account; a new account gets the defaults.
    let sync = existing_account
        .as_ref()
        .map_or_else(mailin_core::AccountSyncSettings::default, |a| {
            a.sync.clone()
        });
    // Fill server fields from the address domain while they are still the
    // values the previous suggestion put there. Anything the user typed wins.
    let last_suggestion: Arc<Mutex<Option<Suggestion>>> = Arc::new(Mutex::new(None));
    let programmatic = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let rows = FormRows {
        name: name.clone(),
        email,
        password,
        auth_method,
        oauth_provider,
        oauth_client_id,
        oauth_tokens: Arc::clone(&oauth_tokens),
        imap_host,
        imap_port,
        imap_user,
        imap_security,
        smtp_host,
        smtp_port,
        smtp_user,
        smtp_security,
        signature,
        signature_html,
        trust_container,
        allowlist: Arc::clone(&allowlist),
        contacts_container,
        poll_interval,
        sync,
    };

    // Provider guidance: a recognized provider or domain explains its
    // password requirements; "Other IMAP server" expands the server settings
    // so hosts can be entered by hand. Recognizing a domain never changes the
    // authentication method by itself.
    let update_guidance: Arc<dyn Fn() + Send + Sync> = Arc::new({
        let email = rows.email.clone();
        let provider_preset = provider_preset.clone();
        let auth_hint = auth_hint.clone();
        let use_oauth = use_oauth.clone();
        move || {
            let preset = quick_provider(ui::selected_index(&provider_preset), &email);
            let suggestion = preset
                .map(|preset| preset.suggestion())
                .or_else(|| autoconfig::suggest(&ui::text_value(&email)));
            let _ = ui::set_visible(&auth_hint, suggestion.is_some());
            let _ = ui::set_visible(
                &use_oauth,
                preset.is_some_and(ProviderPreset::requires_oauth2),
            );
            if let Some(preset) = preset {
                let _ = auth_hint.SetText(preset.auth_hint());
            } else if let Some(suggestion) = suggestion {
                let _ = auth_hint.SetText(&format!(
                    "Suggested servers: {} / {}. Open Advanced setup to change them.",
                    suggestion.imap_host, suggestion.smtp_host
                ));
            }
        }
    });

    let server_open = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let set_server_open: Arc<dyn Fn(bool) + Send + Sync> = Arc::new({
        let server_panel = server_panel.clone();
        let server_toggle = server_toggle.clone();
        let server_open = Arc::clone(&server_open);
        move |open| {
            server_open.store(open, std::sync::atomic::Ordering::Relaxed);
            let _ = ui::set_visible(&server_panel, open);
            let label = if open {
                "Hide server settings"
            } else {
                "Show server settings"
            };
            let _ = ui::set_button_label(&server_toggle, label);
        }
    });
    revokers.keep(ui::on_click(&server_toggle, {
        let set_server_open = Arc::clone(&set_server_open);
        let server_open = Arc::clone(&server_open);
        move || {
            let open = !server_open.load(std::sync::atomic::Ordering::Relaxed);
            set_server_open(open);
        }
    })?);
    // Edit mode must always expose the existing server settings.
    if mode == AccountDialogMode::Edit {
        set_server_open(true);
    }

    // A single disclosure for all uncommon controls. Add mode starts closed;
    // Edit mode starts open so existing per-account settings are discoverable.
    let advanced_open = Arc::new(std::sync::atomic::AtomicBool::new(
        mode == AccountDialogMode::Edit,
    ));
    let set_advanced_open: Arc<dyn Fn(bool) + Send + Sync> = Arc::new({
        let advanced_panel = advanced_panel.clone();
        let advanced_toggle = advanced_toggle.clone();
        let advanced_open = Arc::clone(&advanced_open);
        let name_for_focus = name.clone();
        move |open| {
            advanced_open.store(open, std::sync::atomic::Ordering::Relaxed);
            let _ = ui::set_visible(&advanced_panel, open);
            let label = if open {
                "Hide advanced setup"
            } else {
                "Advanced setup"
            };
            let _ = ui::set_button_label(&advanced_toggle, label);
            // Focus the first revealed control so keyboard users land in the
            // newly disclosed section (7.7).
            if open && let Ok(element) = name_for_focus.cast::<mailin_winui_sys::IUIElement>() {
                let _ = element.Focus(mailin_winui_sys::FocusState::Programmatic);
            }
        }
    });
    revokers.keep(ui::on_click(&advanced_toggle, {
        let set_advanced_open = Arc::clone(&set_advanced_open);
        let advanced_open = Arc::clone(&advanced_open);
        move || {
            let open = !advanced_open.load(std::sync::atomic::Ordering::Relaxed);
            set_advanced_open(open);
        }
    })?);
    set_advanced_open(mode == AccountDialogMode::Edit);

    revokers.keep(ui::on_click(&use_oauth, {
        let email = rows.email.clone();
        let provider_preset = provider_preset.clone();
        let auth_method = rows.auth_method.clone();
        let oauth_provider = rows.oauth_provider.clone();
        move || {
            if let Some(preset) = quick_provider(ui::selected_index(&provider_preset), &email) {
                ui::select_index(&oauth_provider, provider_index(preset.oauth_provider()));
            }
            ui::select_index(&auth_method, auth_index(AuthMethod::OAuth2));
        }
    })?);

    revokers.keep(ui::on_text_changed(&rows.email, {
        let rows_email = rows.email.clone();
        let widgets = SuggestionWidgets {
            imap_host: rows.imap_host.clone(),
            imap_port: rows.imap_port.clone(),
            imap_security: rows.imap_security.clone(),
            smtp_host: rows.smtp_host.clone(),
            smtp_port: rows.smtp_port.clone(),
            smtp_security: rows.smtp_security.clone(),
        };
        let last_suggestion = Arc::clone(&last_suggestion);
        let programmatic = Arc::clone(&programmatic);
        let update_guidance = Arc::clone(&update_guidance);
        move || {
            if programmatic.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let Some(suggestion) = autoconfig::suggest(&ui::text_value(&rows_email)) else {
                return;
            };
            let previous = last_suggestion.lock().ok().and_then(|slot| slot.clone());

            programmatic.store(true, std::sync::atomic::Ordering::Relaxed);
            let imap_text = ui::text_value(&widgets.imap_host);
            let imap_untouched = imap_text.trim().is_empty()
                || previous
                    .as_ref()
                    .is_some_and(|previous| previous.imap_host == imap_text);
            if imap_untouched {
                let _ = widgets.imap_host.SetText(&suggestion.imap_host);
                let _ = ui::set_number_value(&widgets.imap_port, suggestion.imap_port as i64);
                ui::select_index(
                    &widgets.imap_security,
                    security_index(suggestion.imap_security),
                );
            }

            let smtp_text = ui::text_value(&widgets.smtp_host);
            let smtp_untouched = smtp_text.trim().is_empty()
                || previous
                    .as_ref()
                    .is_some_and(|previous| previous.smtp_host == smtp_text);
            if smtp_untouched {
                let _ = widgets.smtp_host.SetText(&suggestion.smtp_host);
                let _ = ui::set_number_value(&widgets.smtp_port, suggestion.smtp_port as i64);
                ui::select_index(
                    &widgets.smtp_security,
                    security_index(suggestion.smtp_security),
                );
            }
            programmatic.store(false, std::sync::atomic::Ordering::Relaxed);

            if let Ok(mut slot) = last_suggestion.lock() {
                *slot = Some(suggestion);
            }
            update_guidance();
        }
    })?);

    // A named provider is an explicit choice: override any server fields
    // already on screen and record the suggestion so a later email edit does
    // not replace it with a domain-based one.
    revokers.keep(ui::on_selection_changed(&provider_preset, {
        let provider_preset = provider_preset.clone();
        let widgets = SuggestionWidgets {
            imap_host: rows.imap_host.clone(),
            imap_port: rows.imap_port.clone(),
            imap_security: rows.imap_security.clone(),
            smtp_host: rows.smtp_host.clone(),
            smtp_port: rows.smtp_port.clone(),
            smtp_security: rows.smtp_security.clone(),
        };
        let last_suggestion = Arc::clone(&last_suggestion);
        let programmatic = Arc::clone(&programmatic);
        let update_guidance = Arc::clone(&update_guidance);
        let set_server_open = Arc::clone(&set_server_open);
        move || {
            let index = ui::selected_index(&provider_preset);
            let Some(preset) = email_provider_at(index) else {
                update_guidance();
                // The trailing "Other IMAP server" entry needs manual hosts.
                if index == email_provider_labels().len() - 1 && mode == AccountDialogMode::Add {
                    set_server_open(true);
                }
                return;
            };
            let suggestion = preset.suggestion();
            programmatic.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = widgets.imap_host.SetText(&suggestion.imap_host);
            let _ = ui::set_number_value(&widgets.imap_port, suggestion.imap_port as i64);
            ui::select_index(
                &widgets.imap_security,
                security_index(suggestion.imap_security),
            );
            let _ = widgets.smtp_host.SetText(&suggestion.smtp_host);
            let _ = ui::set_number_value(&widgets.smtp_port, suggestion.smtp_port as i64);
            ui::select_index(
                &widgets.smtp_security,
                security_index(suggestion.smtp_security),
            );
            if let Ok(mut slot) = last_suggestion.lock() {
                *slot = Some(suggestion);
            }
            programmatic.store(false, std::sync::atomic::Ordering::Relaxed);
            update_guidance();
        }
    })?);

    revokers.keep(ui::on_click(&cancel, {
        let window = window.clone();
        move || {
            let _ = window.Close();
        }
    })?);

    let test_button = test.clone();
    revokers.keep(ui::on_click(&test, {
        let window = window.clone();
        let app = Arc::clone(&app);
        let test_button = test_button.clone();
        let rows = FormRows {
            name: rows.name.clone(),
            email: rows.email.clone(),
            password: rows.password.clone(),
            auth_method: rows.auth_method.clone(),
            oauth_provider: rows.oauth_provider.clone(),
            oauth_client_id: rows.oauth_client_id.clone(),
            oauth_tokens: Arc::clone(&rows.oauth_tokens),
            imap_host: rows.imap_host.clone(),
            imap_port: rows.imap_port.clone(),
            imap_user: rows.imap_user.clone(),
            imap_security: rows.imap_security.clone(),
            smtp_host: rows.smtp_host.clone(),
            smtp_port: rows.smtp_port.clone(),
            smtp_user: rows.smtp_user.clone(),
            smtp_security: rows.smtp_security.clone(),
            signature: rows.signature.clone(),
            signature_html: rows.signature_html.clone(),
            trust_container: rows.trust_container.clone(),
            allowlist: Arc::clone(&rows.allowlist),
            contacts_container: rows.contacts_container.clone(),
            poll_interval: rows.poll_interval.clone(),
            sync: rows.sync.clone(),
        };
        let error = error.clone();
        move || {
            let draft = rows.draft();
            let password = draft.inner.password.clone();
            // In edit mode, we don't require password for test if it's empty
            let require_password = mode == AccountDialogMode::Add;
            let account = match draft.build(require_password) {
                Ok(account) => account,
                Err(message) => {
                    let _ = error.SetText(&message);
                    let _ = ui::set_visible(&error, true);
                    return;
                }
            };
            let _ = error.SetText("Testing connection…");
            let _ = ui::set_visible(&error, true);
            let _ = ui::set_enabled(&test_button, false);
            let app = Arc::clone(&app);
            let error = error.clone();
            let window = window.clone();
            let test_button = test_button.clone();
            std::thread::spawn(move || {
                // The engine owns the shared runtime, so create a short-lived
                // one here (only on the worker thread, never on the UI
                // thread). The button is disabled until this completes, so
                // the runtime cannot be created concurrently.
                let result = tokio::runtime::Runtime::new().map(|runtime| {
                    // M4-F: per-stage report; both servers are probed.
                    runtime.block_on(app.mailin.test_connection_staged(
                        &account.imap,
                        &account.smtp,
                        &password,
                    ))
                });
                let (message, _is_error) = match result {
                    Ok(report) => {
                        let summary = report
                            .stages()
                            .iter()
                            .map(|stage| {
                                format!(
                                    "{}: {}",
                                    stage.stage.as_str(),
                                    if stage.ok {
                                        "✓".to_owned()
                                    } else {
                                        format!("✗ {}", stage.error.clone().unwrap_or_default())
                                    }
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(" · ");
                        if report.all_ok() {
                            (format!("{summary}  Connection successful."), false)
                        } else {
                            (summary, true)
                        }
                    }
                    Err(runtime_error) => (
                        format!("Could not start the connection test: {runtime_error}"),
                        true,
                    ),
                };
                // XAML objects are thread-affine: hand the result back to the
                // UI thread via the dispatcher queue.
                let enqueue = window.DispatcherQueue().and_then(|queue| {
                    let handler = mailin_winui_sys::DispatcherQueueHandler::new(move || {
                        let _ = error.SetText(&message);
                        let _ = ui::set_visible(&error, true);
                        let _ = ui::set_enabled(&test_button, true);
                    });
                    queue.TryEnqueue(handler.to_ref())
                });
                if let Err(enqueue_error) = enqueue {
                    tracing::warn!(%enqueue_error, "could not report the connection test on the UI thread");
                }
            });
        }
    })?);

    // Clone for use in both save and remove closures
    let existing_account_for_save = existing_account.clone();
    let existing_account_for_remove = existing_account.clone();

    let on_saved: Arc<dyn Fn(AccountId) + 'static> = Arc::new(on_saved);
    let account_id: Arc<Mutex<Option<AccountId>>> = Arc::new(Mutex::new(None));
    revokers.keep(ui::on_click(&save, {
        let window = window.clone();
        let app = Arc::clone(&app);
        let on_saved = Arc::clone(&on_saved);
        let account_id = Arc::clone(&account_id);
        let rows = FormRows {
            name: rows.name.clone(),
            email: rows.email.clone(),
            password: rows.password.clone(),
            auth_method: rows.auth_method.clone(),
            oauth_provider: rows.oauth_provider.clone(),
            oauth_client_id: rows.oauth_client_id.clone(),
            oauth_tokens: Arc::clone(&rows.oauth_tokens),
            imap_host: rows.imap_host.clone(),
            imap_port: rows.imap_port.clone(),
            imap_user: rows.imap_user.clone(),
            imap_security: rows.imap_security.clone(),
            smtp_host: rows.smtp_host.clone(),
            smtp_port: rows.smtp_port.clone(),
            smtp_user: rows.smtp_user.clone(),
            smtp_security: rows.smtp_security.clone(),
            signature: rows.signature.clone(),
            signature_html: rows.signature_html.clone(),
            trust_container: rows.trust_container.clone(),
            allowlist: Arc::clone(&rows.allowlist),
            contacts_container: rows.contacts_container.clone(),
            poll_interval: rows.poll_interval.clone(),
            sync: rows.sync.clone(),
        };
        let error = error.clone();
        move || {
            let draft = rows.draft();
            // The primary action is on the first screen now, so validate the
            // address here instead of relying on a second step.
            if mode == AccountDialogMode::Add {
                let email = draft.inner.email.trim();
                if email.is_empty() || !email.contains('@') {
                    let _ = error.SetText("Enter a valid email address.");
                    let _ = ui::set_visible(&error, true);
                    return;
                }
            }
            let password = draft.inner.password.clone();
            let is_oauth = draft.inner.auth_method == AuthMethod::OAuth2;
            // In edit mode, we don't require password if it's empty (keep existing)
            let require_password = mode == AccountDialogMode::Add;
            let mut account = match draft.build(require_password) {
                Ok(account) => account,
                Err(message) => {
                    let _ = error.SetText(&message);
                    let _ = ui::set_visible(&error, true);
                    return;
                }
            };
            // Keep the identifier across retries: a failed keyring write must
            // not leave an account row behind that a second click duplicates.
            // In edit mode, preserve the existing account ID and non-form fields:
            // sync settings and the remote-content allowlist are edited elsewhere
            // and must survive a settings save.
            if let Some(existing) = &existing_account_for_save {
                account.id = existing.id;
                account.sync = existing.sync.clone();
                account
                    .remote_allowed_domains
                    .clone_from(&existing.remote_allowed_domains);
            } else {
                if let Ok(mut slot) = account_id.lock() {
                    match *slot {
                        Some(id) => account.id = id,
                        None => *slot = Some(account.id),
                    }
                }
            }
            // Apply signatures from the form fields
            account.signature = ui::text_value(&rows.signature);
            account.signature_html = ui::text_value(&rows.signature_html);
            // Apply allowlist from the shared cell
            account
                .remote_allowed_domains
                .clone_from(&rows.allowlist.lock().unwrap_or_else(|err| err.into_inner()));
            // Only update password if user entered a new one. OAuth2 accounts
            // keep tokens in the account row and do not use the keyring.
            let secret = if password.is_empty() || is_oauth {
                None
            } else {
                Some(SecretString::from(password))
            };
            if let Err(failure) = app.mailin.save_account(&account, secret.as_ref()) {
                let _ = error.SetText(&failure.to_string());
                let _ = ui::set_visible(&error, true);
                return;
            }
            app.engine.sync_account(account.id);
            on_saved(account.id);
            let _ = window.Close();
        }
    })?);

    // Remove account handler (asks for confirmation first: the removal
    // deletes the account and all locally stored mail and cannot be undone)
    if let Some(remove) = remove {
        let window = window.clone();
        let app = Arc::clone(&app);
        let existing = existing_account_for_remove;
        let revokers_for_remove = revokers.clone();
        revokers.keep(ui::on_click(&remove, move || {
            let Some(account) = &existing else { return };
            let account_id = account.id;
            let email = account.email.clone();
            let window = window.clone();
            let app = Arc::clone(&app);
            let revokers_for_remove = revokers_for_remove.clone();

            let shown = (|| -> Result<()> {
                let dialog = mailin_winui_sys::ContentDialog::new()
                    .context("could not create the remove confirmation")?;
                dialog.SetTitle(&ui::text("Remove account?")?)?;
                let body = ui::text(&format!(
                    "Are you sure you want to remove '{email}'? This deletes the account and all locally stored mail on this device. This cannot be undone."
                ))?;
                ui::set_content(&dialog, &body)?;
                dialog.SetPrimaryButtonText("Remove")?;
                dialog.SetCloseButtonText("Cancel")?;
                dialog.SetDefaultButton(mailin_winui_sys::ContentDialogButton::Close)?;
                let element: mailin_winui_sys::IUIElement = dialog.cast()?;
                element.SetXamlRoot(&ui::window_xaml_root(&window)?)?;

                let window_for_click = window.clone();
                let app_for_click = Arc::clone(&app);
                let error_for_failure = error.clone();
                let revoker = dialog.PrimaryButtonClick(move |_, _| {
                    let window = window_for_click.clone();
                    let app = Arc::clone(&app_for_click);
                    let mailin = Arc::clone(&app.mailin);
                    let error = error_for_failure.clone();
                    std::thread::spawn(move || {
                        let outcome = mailin.remove_account(&account_id);
                        let closed = window.DispatcherQueue().and_then(|queue| {
                            let handler = mailin_winui_sys::DispatcherQueueHandler::new(move || {
                                match &outcome {
                                    Ok(()) => {
                                        let _ = window.Close();
                                    }
                                    Err(failure) => {
                                        let _ = error.SetText(&format!(
                                            "Could not remove the account: {failure}"
                                        ));
                                        let _ = ui::set_visible(&error, true);
                                    }
                                }
                            });
                            queue.TryEnqueue(handler.to_ref())
                        });
                        if let Err(error) = closed {
                            tracing::warn!(%error, "could not report the removal result on the UI thread");
                        }
                    });
                })?;
                revokers_for_remove.keep(revoker);
                let _ = dialog.ShowAsync()?;
                Ok(())
            })();
            if let Err(error) = shown {
                tracing::warn!(%error, "could not ask to remove the account");
            }
        })?);
    }

    let window_token = ui::keep_alive(&window);
    // Follow the configured theme in the wizard too (P1-W1).
    design_tokens::theme_root(
        &root,
        design_tokens::ThemeMode::from_config(app.config().ui.theme),
        window_token,
        &revokers,
    );
    let cleanup = revokers.clone();
    // The Closed handler must not release its own subscription: dropping the
    // revoker from inside the callback frees the delegate while it is still
    // running. Keep it in a set of its own, which is never cleared.
    let closed_revokers = ui::Revokers::default();
    let closed_keepalive = closed_revokers.clone();
    let closed = window.Closed(move |_, _| {
        cleanup.clear();
        ui::release(window_token);
        // Hold on to this handler's own subscription for as long as it runs.
        let _keepalive = &closed_keepalive;
    })?;
    closed_revokers.keep(closed);
    window.Activate()?;
    Ok(window)
}

fn security_index(security: Security) -> usize {
    match security {
        Security::Tls => 0,
        Security::StartTls => 1,
        Security::None => 2,
    }
}

fn security_at(index: usize) -> Security {
    match index {
        1 => Security::StartTls,
        2 => Security::None,
        _ => Security::Tls,
    }
}

fn auth_index(method: AuthMethod) -> usize {
    match method {
        AuthMethod::Password => 0,
        AuthMethod::OAuth2 => 1,
    }
}

fn auth_at(index: usize) -> AuthMethod {
    match index {
        1 => AuthMethod::OAuth2,
        _ => AuthMethod::Password,
    }
}

/// Labels for the email-provider shortcut: an automatic entry, the named
/// presets, then a manual entry.
fn email_provider_labels() -> Vec<&'static str> {
    let mut labels = vec!["Automatic (from email address)"];
    labels.extend(PROVIDER_PRESETS.iter().map(|preset| preset.label()));
    labels.push("Other IMAP server");
    labels
}

fn email_provider_at(index: usize) -> Option<ProviderPreset> {
    index
        .checked_sub(1)
        .and_then(|offset| PROVIDER_PRESETS.get(offset).copied())
}

/// Combo index of a preset in the email-provider list (entry 0 is Automatic).
fn email_provider_index(preset: ProviderPreset) -> usize {
    PROVIDER_PRESETS
        .iter()
        .position(|candidate| *candidate == preset)
        .unwrap_or(0)
        + 1
}

/// An explicit preset wins; a known domain is the fallback. The trailing
/// "Other IMAP server" entry opts out of quick setup entirely.
fn quick_provider(index: usize, email: &TextBox) -> Option<ProviderPreset> {
    if index == email_provider_labels().len() - 1 {
        None
    } else {
        email_provider_at(index).or_else(|| provider_for_email(&ui::text_value(email)))
    }
}

fn provider_labels() -> [&'static str; 5] {
    [
        OAuthProvider::Google.label(),
        OAuthProvider::Microsoft.label(),
        OAuthProvider::Yahoo.label(),
        OAuthProvider::Fastmail.label(),
        OAuthProvider::Custom.label(),
    ]
}

fn provider_index(provider: OAuthProvider) -> usize {
    match provider {
        OAuthProvider::Google => 0,
        OAuthProvider::Microsoft => 1,
        OAuthProvider::Yahoo => 2,
        OAuthProvider::Fastmail => 3,
        OAuthProvider::Custom => 4,
    }
}

fn provider_at(index: usize) -> OAuthProvider {
    match index {
        1 => OAuthProvider::Microsoft,
        2 => OAuthProvider::Yahoo,
        3 => OAuthProvider::Fastmail,
        4 => OAuthProvider::Custom,
        _ => OAuthProvider::Google,
    }
}

/// Dialog to create or edit a contact.
fn new_contact_dialog(
    parent: &Window,
    app: &Arc<AppState>,
    account_id: AccountId,
    current_email: &str,
    current_name: &str,
    is_edit: bool,
    revokers: &ui::Revokers,
) -> Result<()> {
    let (title, save_label) = if is_edit {
        ("Edit Contact", "Save")
    } else {
        ("New contact", "Add")
    };

    let dialog = mailin_winui_sys::ContentDialog::new()?;
    dialog.SetTitle(&ui::text(title)?)?;
    dialog.SetPrimaryButtonText(save_label)?;
    dialog.SetCloseButtonText("Cancel")?;
    dialog.SetDefaultButton(mailin_winui_sys::ContentDialogButton::Primary)?;

    let panel = ui::stack_xs(mailin_winui_sys::Orientation::Vertical)?;
    ui::margin_lg(&panel)?;
    ui::margin_vertical(&panel, 8.0)?;

    let email_label = ui::text("Email")?;
    let email_box = ui::text_box(current_email, Some("Email address"))?;
    ui::append(&panel, &email_label)?;
    ui::append(&panel, &email_box)?;

    let name_label = ui::text("Display name (optional)")?;
    let name_box = ui::text_box(current_name, Some("Display name"))?;
    ui::append(&panel, &name_label)?;
    ui::append(&panel, &name_box)?;

    ui::set_content(&dialog, &panel)?;

    // A content dialog needs the parent's XAML root before it can be shown.
    let element: mailin_winui_sys::IUIElement = dialog.cast()?;
    element.SetXamlRoot(&ui::window_xaml_root(parent)?)?;

    let app = Arc::clone(app);
    let current_email = current_email.to_owned();

    // The revoker keeps both the handler and the dialog alive while it is
    // shown: the handler owns a reference to the dialog.
    revokers.keep(dialog.PrimaryButtonClick({
        let dialog = dialog.clone();
        let email_box = email_box.clone();
        let name_box = name_box.clone();
        let app = Arc::clone(&app);
        let current_email = current_email.clone();
        move |_, _| {
            let email = ui::text_value(&email_box).trim().to_owned();
            let display_name = ui::text_value(&name_box);
            if !email.is_empty() && email.contains('@') {
                // If editing and email changed, delete old contact
                if is_edit && email != current_email {
                    let _ = app
                        .mailin
                        .store()
                        .delete_contact(&account_id, &current_email);
                }
                let _ = app
                    .mailin
                    .store()
                    .upsert_contact(&account_id, &email, &display_name, true);
            }
            let _ = dialog.Hide();
        }
    })?);

    let _ = dialog.ShowAsync()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_connect_targets_point_at_the_matching_presets() {
        for preset in QUICK_CONNECT_PRESETS {
            let index = email_provider_index(preset);
            assert_eq!(email_provider_at(index), Some(preset));
            assert_eq!(
                provider_at(provider_index(preset.oauth_provider())),
                preset.oauth_provider()
            );
        }
    }

    fn sample() -> Draft {
        Draft {
            inner: AccountDraft {
                display_name: String::new(),
                email: "ada@example.com".into(),
                password: "secret".into(),
                auth_method: AuthMethod::Password,
                oauth2: OAuth2Tokens::default(),
                imap: ServerDraft {
                    host: "imap.example.com".into(),
                    port: "993".into(),
                    username: String::new(),
                    security: Security::Tls,
                },
                smtp: ServerDraft {
                    host: "smtp.example.com".into(),
                    port: "465".into(),
                    username: String::new(),
                    security: Security::Tls,
                },
                sync: mailin_core::AccountSyncSettings::default(),
            },
            poll_interval_raw: String::new(),
        }
    }

    #[test]
    fn guidance_tracks_the_selected_provider_or_email_domain() {
        for (index, preset) in PROVIDER_PRESETS.iter().enumerate() {
            assert_eq!(email_provider_at(index + 1), Some(*preset));
        }
        // The domain table, not the display label, drives detection.
        assert_eq!(
            provider_for_email("ada@outlook.com"),
            Some(ProviderPreset::Outlook)
        );
        assert_eq!(
            provider_for_email("ada@hotmail.com"),
            Some(ProviderPreset::Outlook)
        );
        assert!(ProviderPreset::Outlook.requires_oauth2());
        assert!(!ProviderPreset::Gmail.requires_oauth2());
        assert!(!email_provider_labels().is_empty());
        assert_eq!(email_provider_at(email_provider_labels().len() - 1), None);
    }

    #[test]
    fn email_provider_presets_round_trip_through_combo_index() {
        for (offset, preset) in PROVIDER_PRESETS.iter().enumerate() {
            assert_eq!(email_provider_at(offset + 1), Some(*preset));
        }
        assert_eq!(email_provider_at(0), None);
        assert_eq!(email_provider_at(PROVIDER_PRESETS.len() + 1), None);
        assert_eq!(email_provider_labels().len(), PROVIDER_PRESETS.len() + 2);
    }

    #[test]
    fn poll_override_round_trips_and_validates() {
        let mut draft = sample();
        // Empty means inherit the global default.
        let account = draft.build(true).expect("valid draft");
        assert_eq!(account.sync.poll_interval_secs, None);

        draft.poll_interval_raw = "300".to_owned();
        let account = draft.build(true).expect("valid draft");
        assert_eq!(account.sync.poll_interval_secs, Some(300));

        draft.poll_interval_raw = "5".to_owned();
        assert!(draft.build(true).is_err());

        draft.poll_interval_raw = "not-a-number".to_owned();
        assert!(draft.build(true).is_err());
    }

    #[test]
    fn oauth2_requires_an_access_token() {
        let mut draft = sample();
        draft.inner.password.clear();
        draft.inner.auth_method = AuthMethod::OAuth2;
        assert!(draft.build(true).is_err());
        draft.inner.oauth2.access_token = "token".into();
        // An OAuth2 account also needs the client id the tokens belong to.
        draft.inner.oauth2.client_id = "client-id".into();
        let account = draft.build(true).expect("OAuth2 draft");
        assert_eq!(account.imap.auth_method, AuthMethod::OAuth2);
        assert_eq!(account.smtp.auth_method, AuthMethod::OAuth2);
    }

    #[test]
    fn empty_optional_fields_get_sensible_defaults() {
        let account = sample().build(true).expect("valid draft");
        assert_eq!(account.display_name, "ada");
        assert_eq!(account.imap.username, "ada@example.com");
        assert_eq!(account.smtp.username, "ada@example.com");
        assert_eq!(account.imap.port, 993);
    }

    #[test]
    fn missing_password_is_rejected() {
        let mut draft = sample();
        draft.inner.password.clear();
        assert!(draft.build(true).is_err());
    }

    #[test]
    fn edit_mode_allows_empty_password() {
        let mut draft = sample();
        draft.inner.password.clear();
        // In edit mode (require_password = false), empty password should be OK
        assert!(draft.build(false).is_ok());
    }

    #[test]
    fn invalid_port_and_host_are_rejected() {
        let mut draft = sample();
        draft.inner.imap.port = "nope".into();
        assert!(draft.build(true).is_err());

        let mut draft = sample();
        draft.inner.smtp.host = "  ".into();
        assert!(draft.build(true).is_err());
    }

    #[test]
    fn security_round_trips_through_combo_index() {
        for security in [Security::Tls, Security::StartTls, Security::None] {
            assert_eq!(security_at(security_index(security)), security);
        }
    }
}
