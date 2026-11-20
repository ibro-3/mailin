//! Account-form draft validation, shared by both front-ends.
//!
//! The add/edit account dialogs collect the same fields and apply the same
//! rules; this module owns them so the two wizards cannot drift. Each
//! front-end resolves its own poll-interval widget into
//! [`AccountSyncSettings::poll_interval_secs`] before calling [`AccountDraft::build`].

use crate::account::{
    Account, AccountSyncSettings, AuthMethod, OAuth2Tokens, Security, ServerSettings,
};

/// The raw form values of the account dialog, before validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountDraft {
    pub display_name: String,
    pub email: String,
    pub password: String,
    pub auth_method: AuthMethod,
    pub oauth2: OAuth2Tokens,
    pub imap: ServerDraft,
    pub smtp: ServerDraft,
    /// Sync settings carried from the edited account (a new account gets the
    /// defaults), with the poll override already resolved by the front-end.
    pub sync: AccountSyncSettings,
}

/// One server's raw form values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerDraft {
    pub host: String,
    /// Raw text from the port field; validated as 1–65535.
    pub port: String,
    pub username: String,
    pub security: Security,
}

impl AccountDraft {
    /// Validate the form and build the account.
    ///
    /// `require_password` is true when adding an account (a credential must
    /// be present) and false when editing (an empty password keeps the
    /// stored one). Errors are user-facing sentences, ready for the dialog's
    /// inline error line.
    pub fn build(&self, require_password: bool) -> Result<Account, String> {
        if require_password {
            match self.auth_method {
                AuthMethod::Password if self.password.is_empty() => {
                    return Err("Enter the account password.".to_owned());
                }
                AuthMethod::OAuth2 if self.oauth2.access_token.is_empty() => {
                    return Err("Sign in with the provider to obtain an access token.".to_owned());
                }
                _ => {}
            }
        }

        let email = self.email.trim();
        let display_name = if self.display_name.trim().is_empty() {
            email.split_once('@').map_or(email, |(local, _)| local)
        } else {
            self.display_name.trim()
        };

        let mut imap = self.imap.build(email, "IMAP")?;
        let mut smtp = self.smtp.build(email, "SMTP")?;
        if self.auth_method == AuthMethod::OAuth2 {
            imap.auth_method = AuthMethod::OAuth2;
            imap.oauth2 = self.oauth2.clone();
            smtp.auth_method = AuthMethod::OAuth2;
            smtp.oauth2 = self.oauth2.clone();
        }
        let mut account = Account::new(display_name, email, imap, smtp);
        account.sync = self.sync.clone();
        account.validate().map_err(|error| error.to_string())?;
        Ok(account)
    }
}

impl ServerDraft {
    /// Validate one server's fields. An empty username defaults to the
    /// account address; the port must parse as 1–65535.
    pub fn build(&self, email: &str, label: &str) -> Result<ServerSettings, String> {
        let port = self
            .port
            .trim()
            .parse::<u16>()
            .map_err(|_| format!("{label} port must be a number between 1 and 65535."))?;
        let username = if self.username.trim().is_empty() {
            email
        } else {
            self.username.trim()
        };
        Ok(ServerSettings {
            host: self.host.trim().to_owned(),
            port,
            security: self.security,
            username: username.to_owned(),
            auth_method: AuthMethod::Password,
            oauth2: OAuth2Tokens::default(),
        })
    }
}

/// Parse the raw poll-interval field: "" or "0" means "use the global
/// default" (`None`); anything else must be a number of seconds.
pub fn parse_poll_interval(raw: &str) -> Result<Option<u64>, String> {
    let poll = raw.trim();
    if poll.is_empty() || poll == "0" {
        Ok(None)
    } else {
        poll.parse::<u64>()
            .map(Some)
            .map_err(|_| "Poll interval must be a number of seconds.".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::OAuthProvider;

    fn sample() -> AccountDraft {
        AccountDraft {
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
            sync: AccountSyncSettings::default(),
        }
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
    fn missing_password_is_rejected_when_adding() {
        let mut draft = sample();
        draft.password.clear();
        assert!(draft.build(true).is_err());
        // Editing keeps the stored password when the field is left empty.
        assert!(draft.build(false).is_ok());
    }

    #[test]
    fn oauth2_requires_an_access_token() {
        let mut draft = sample();
        draft.password.clear();
        draft.auth_method = AuthMethod::OAuth2;
        draft.oauth2.client_id = "client-id".into();
        assert!(draft.build(true).is_err());

        draft.oauth2.access_token = "token".into();
        draft.oauth2.refresh_token = "refresh".into();
        let account = draft.build(true).expect("OAuth2 draft");
        assert_eq!(account.imap.auth_method, AuthMethod::OAuth2);
        assert_eq!(account.smtp.auth_method, AuthMethod::OAuth2);
        assert_eq!(account.imap.oauth2.access_token, "token");
    }

    #[test]
    fn invalid_port_and_host_are_rejected() {
        let mut draft = sample();
        draft.imap.port = "nope".into();
        assert!(draft.build(true).is_err());

        let mut draft = sample();
        draft.smtp.host = "  ".into();
        assert!(draft.build(true).is_err());

        let mut draft = sample();
        draft.imap.port = "0".into();
        assert!(draft.build(true).is_err());
    }

    #[test]
    fn poll_override_round_trips_through_build() {
        let mut draft = sample();
        assert_eq!(
            draft
                .build(true)
                .expect("valid draft")
                .sync
                .poll_interval_secs,
            None
        );
        draft.sync.poll_interval_secs = Some(120);
        assert_eq!(
            draft
                .build(true)
                .expect("valid draft")
                .sync
                .poll_interval_secs,
            Some(120)
        );
        draft.sync.poll_interval_secs = Some(5);
        assert!(draft.build(true).is_err());
    }

    #[test]
    fn poll_interval_parsing_matches_the_widget_contract() {
        assert_eq!(parse_poll_interval(""), Ok(None));
        assert_eq!(parse_poll_interval("  "), Ok(None));
        assert_eq!(parse_poll_interval("0"), Ok(None));
        assert_eq!(parse_poll_interval("120"), Ok(Some(120)));
        assert!(parse_poll_interval("soon").is_err());
    }

    #[test]
    fn oauth_provider_is_carried_into_the_tokens() {
        let mut draft = sample();
        draft.auth_method = AuthMethod::OAuth2;
        draft.oauth2 = OAuth2Tokens {
            access_token: "token".into(),
            refresh_token: "refresh".into(),
            provider: OAuthProvider::Microsoft,
            client_id: "client-id".into(),
            ..OAuth2Tokens::default()
        };
        let account = draft.build(true).expect("OAuth2 draft");
        assert_eq!(account.imap.oauth2.provider, OAuthProvider::Microsoft);
    }
}
