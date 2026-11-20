use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{Error, Result};

/// Stable identifier of an account.
///
/// Accounts are stored as JSON in the local database, so the identifier is a
/// random UUID rather than a database row id; that keeps it stable across
/// account renames and folder pruning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AccountId(Uuid);

impl AccountId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    pub fn parse(value: &str) -> Result<Self> {
        Uuid::parse_str(value)
            .map(Self)
            .map_err(|_| Error::InvalidAccountId(value.to_owned()))
    }
}

impl Default for AccountId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for AccountId {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

/// How the client connects to an IMAP or SMTP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Security {
    /// Implicit TLS, usually port 993 (IMAP) or 465 (SMTP).
    #[default]
    Tls,
    /// Upgrade a plain connection with `STARTTLS`.
    StartTls,
    /// Unencrypted. Only meant for local testing.
    None,
}

/// Authentication method for IMAP/SMTP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthMethod {
    /// Username/password authentication.
    #[default]
    Password,
    /// OAuth2 / XOAUTH2 authentication.
    OAuth2,
}

/// Identity provider used for OAuth2 authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OAuthProvider {
    /// Google (Gmail and Google Workspace).
    #[default]
    Google,
    /// Microsoft 365, Outlook.com and Exchange Online.
    Microsoft,
    /// Yahoo Mail.
    Yahoo,
    /// Fastmail.
    Fastmail,
    /// Any other provider; endpoints are read from `MAILIN_OAUTH_*` env vars.
    Custom,
}

/// OAuth2 tokens for an account.
///
/// The access token is intentionally not persisted to disk (`serde(skip)`):
/// only the long-lived refresh token is stored, and the access token is
/// refreshed from it on every startup and before each connection.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OAuth2Tokens {
    /// Access token for XOAUTH2 authentication.
    #[serde(skip, default)]
    pub access_token: String,
    /// Refresh token for obtaining new access tokens.
    pub refresh_token: String,
    /// Unix timestamp when the access token expires.
    pub expires_at: i64,
    /// Provider that issued the tokens.
    pub provider: OAuthProvider,
    /// Public OAuth2 client identifier used to obtain the tokens.
    pub client_id: String,
}

/// Redacted: a stray `{:?}` of an account in a log must never leak the
/// bearer or refresh token.
impl fmt::Debug for OAuth2Tokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuth2Tokens")
            .field("access_token", &"[redacted]")
            .field("refresh_token", &"[redacted]")
            .field("expires_at", &self.expires_at)
            .field("provider", &self.provider)
            .field("client_id", &self.client_id)
            .finish()
    }
}

impl OAuth2Tokens {
    /// Check if the access token is expired or about to expire (within 5 minutes).
    pub fn is_expired(&self) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or_default();
        self.expires_at <= now + 300 // 5 minutes buffer
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerSettings {
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub security: Security,
    pub username: String,
    /// Authentication method (defaults to Password).
    #[serde(default)]
    pub auth_method: AuthMethod,
    /// OAuth2 tokens (only used when auth_method is OAuth2).
    #[serde(default, skip_serializing_if = "OAuth2Tokens::is_empty")]
    pub oauth2: OAuth2Tokens,
}

impl OAuth2Tokens {
    fn is_empty(&self) -> bool {
        self.access_token.is_empty() && self.refresh_token.is_empty() && self.client_id.is_empty()
    }
}

impl ServerSettings {
    pub fn imap(host: impl Into<String>, username: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            port: 993,
            security: Security::Tls,
            username: username.into(),
            auth_method: AuthMethod::default(),
            oauth2: OAuth2Tokens::default(),
        }
    }

    pub fn imap_starttls(host: impl Into<String>, username: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            port: 143,
            security: Security::StartTls,
            username: username.into(),
            auth_method: AuthMethod::default(),
            oauth2: OAuth2Tokens::default(),
        }
    }

    pub fn smtp(host: impl Into<String>, username: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            port: 465,
            security: Security::Tls,
            username: username.into(),
            auth_method: AuthMethod::default(),
            oauth2: OAuth2Tokens::default(),
        }
    }

    pub fn smtp_starttls(host: impl Into<String>, username: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            port: 587,
            security: Security::StartTls,
            username: username.into(),
            auth_method: AuthMethod::default(),
            oauth2: OAuth2Tokens::default(),
        }
    }
}

/// Per-account synchronization preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountSyncSettings {
    /// Full IMAP paths to sync. Empty means every folder the server offers,
    /// except those marked `\Noselect`.
    pub folder_allowlist: Vec<String>,
    /// Idle watchers fall back to polling with this interval. `None`
    /// inherits the global `sync.poll_interval_secs` preference.
    pub poll_interval_secs: Option<u64>,
    /// Keep the connection and refresh folders in the background.
    pub background_sync: bool,
}

impl Default for AccountSyncSettings {
    fn default() -> Self {
        Self {
            folder_allowlist: Vec::new(),
            poll_interval_secs: None,
            background_sync: true,
        }
    }
}

/// A configured mail account. Passwords are stored separately in the keyring.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: AccountId,
    pub display_name: String,
    pub email: String,
    pub imap: ServerSettings,
    pub smtp: ServerSettings,
    #[serde(default)]
    pub sync: AccountSyncSettings,
    /// Signature appended to outgoing mail. The `-- ` separator is added by
    /// the composer helpers, not stored here.
    #[serde(default)]
    pub signature: String,
    /// Rich-text signature appended to HTML messages. Sanitized before it is
    /// inserted into a draft.
    #[serde(default)]
    pub signature_html: String,
    /// Sender domains (bare, lowercase) whose remote content is always
    /// rendered for this account.
    #[serde(default)]
    pub remote_allowed_domains: Vec<String>,
    /// CalDAV server URL (e.g., https://caldav.example.com/).
    #[serde(default)]
    pub caldav_url: Option<String>,
    /// CalDAV username (if different from email).
    #[serde(default)]
    pub caldav_username: Option<String>,
    /// CalDAV password (stored in keyring, not in config).
    #[serde(skip)]
    pub caldav_password: Option<String>,
}

impl Account {
    pub fn new(
        display_name: impl Into<String>,
        email: impl Into<String>,
        imap: ServerSettings,
        smtp: ServerSettings,
    ) -> Self {
        Self {
            id: AccountId::new(),
            display_name: display_name.into(),
            email: email.into(),
            imap,
            smtp,
            sync: AccountSyncSettings::default(),
            signature: String::new(),
            signature_html: String::new(),
            remote_allowed_domains: Vec::new(),
            caldav_url: None,
            caldav_username: None,
            caldav_password: None,
        }
    }

    /// Local part of the address, used to prefill the IMAP/SMTP username.
    pub fn local_part(&self) -> &str {
        self.email
            .split_once('@')
            .map_or(self.email.as_str(), |(l, _)| l)
    }

    pub fn domain(&self) -> Option<&str> {
        let (_, domain) = self.email.rsplit_once('@')?;
        (!domain.is_empty()).then_some(domain)
    }

    /// Trust `domain` for remote content. The value is normalized to a bare
    /// lowercase domain and deduplicated; returns `true` when it was added.
    pub fn allow_remote_domain(&mut self, domain: &str) -> bool {
        let domain = domain.trim().trim_start_matches('@').to_ascii_lowercase();
        if domain.is_empty() || domain.contains(char::is_whitespace) || domain.contains('@') {
            return false;
        }
        if self.remote_domain_allowed(&domain) {
            return false;
        }
        self.remote_allowed_domains.push(domain);
        true
    }

    /// Whether remote content from `domain` is trusted. Comparison ignores
    /// case and a leading `@`.
    pub fn remote_domain_allowed(&self, domain: &str) -> bool {
        let domain = domain.trim().trim_start_matches('@');
        !domain.is_empty()
            && self
                .remote_allowed_domains
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(domain))
    }

    pub fn validate(&self) -> Result<()> {
        let (local, domain) = self
            .email
            .split_once('@')
            .ok_or_else(|| Error::InvalidAccount("email address must contain '@'".to_owned()))?;
        if local.is_empty() || domain.is_empty() || self.email.contains(char::is_whitespace) {
            return Err(Error::InvalidAccount(format!(
                "invalid email address: {}",
                self.email
            )));
        }
        for (label, server) in [("IMAP", &self.imap), ("SMTP", &self.smtp)] {
            if server.host.trim().is_empty() {
                return Err(Error::InvalidAccount(format!("{label} host is empty")));
            }
            if server.host.contains(char::is_whitespace) {
                return Err(Error::InvalidAccount(format!(
                    "{label} host contains whitespace: {}",
                    server.host
                )));
            }
            if server.port == 0 {
                return Err(Error::InvalidAccount(format!("{label} port is zero")));
            }
            if server.username.trim().is_empty() {
                return Err(Error::InvalidAccount(format!("{label} username is empty")));
            }
        }
        if let Some(poll) = self.sync.poll_interval_secs
            && poll < 15
        {
            return Err(Error::InvalidAccount(
                "poll interval must be at least 15 seconds".to_owned(),
            ));
        }
        if self.display_name.trim().is_empty() {
            return Err(Error::InvalidAccount("display name is empty".to_owned()));
        }
        if self.signature.chars().count() > 4_096 {
            return Err(Error::InvalidAccount(
                "signature is longer than 4096 characters".to_owned(),
            ));
        }
        if self.signature_html.chars().count() > 8_192 {
            return Err(Error::InvalidAccount(
                "signature_html is longer than 8192 characters".to_owned(),
            ));
        }

        // OAuth2 validation
        for (label, server) in [("IMAP", &self.imap), ("SMTP", &self.smtp)] {
            if server.auth_method == AuthMethod::OAuth2 {
                if server.oauth2.client_id.trim().is_empty() {
                    return Err(Error::InvalidAccount(format!(
                        "{} OAuth2 client_id is required",
                        label
                    )));
                }

                // For custom provider, check required env vars exist
                if server.oauth2.provider == OAuthProvider::Custom {
                    let token_env = format!(
                        "MAILIN_OAUTH_{}_TOKEN_ENDPOINT",
                        server
                            .oauth2
                            .client_id
                            .to_uppercase()
                            .replace(['-', '.'], "_")
                    );
                    if std::env::var(&token_env).is_err() {
                        return Err(Error::InvalidAccount(format!(
                            "Custom OAuth2 provider requires {} environment variable",
                            token_env
                        )));
                    }
                    let auth_env = format!(
                        "MAILIN_OAUTH_{}_AUTH_ENDPOINT",
                        server
                            .oauth2
                            .client_id
                            .to_uppercase()
                            .replace(['-', '.'], "_")
                    );
                    if std::env::var(&auth_env).is_err() {
                        return Err(Error::InvalidAccount(format!(
                            "Custom OAuth2 provider requires {} environment variable",
                            auth_env
                        )));
                    }
                }

                // Must have either access_token or refresh_token
                if server.oauth2.refresh_token.is_empty() && server.oauth2.access_token.is_empty() {
                    return Err(Error::InvalidAccount(format!(
                        "{} OAuth2 requires either access_token or refresh_token",
                        label
                    )));
                }

                // If refresh_token provided, expires_at should be set (or 0 for unknown)
                if !server.oauth2.refresh_token.is_empty() && server.oauth2.expires_at < 0 {
                    return Err(Error::InvalidAccount(format!(
                        "{} OAuth2 expires_at must be >= 0 when refresh_token provided",
                        label
                    )));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> Account {
        Account::new(
            "Ada",
            "ada@example.com",
            ServerSettings::imap("imap.example.com", "ada@example.com"),
            ServerSettings::smtp_starttls("smtp.example.com", "ada@example.com"),
        )
    }

    #[test]
    fn valid_account_passes_validation() {
        let acc = account();
        acc.validate().expect("valid account");
        assert_eq!(acc.local_part(), "ada");
        assert_eq!(acc.domain(), Some("example.com"));
    }

    #[test]
    fn invalid_accounts_are_rejected() {
        let mut acc = account();
        acc.email = "no-at-sign".to_owned();
        assert!(acc.validate().is_err());

        let mut acc = account();
        acc.imap.host = "  ".to_owned();
        assert!(acc.validate().is_err());

        let mut acc = account();
        acc.smtp.port = 0;
        assert!(acc.validate().is_err());

        let mut acc = account();
        acc.sync.poll_interval_secs = Some(5);
        assert!(acc.validate().is_err());
    }

    #[test]
    fn account_round_trips_through_json() {
        let acc = account();
        let json = serde_json::to_string(&acc).expect("serialize");
        let back: Account = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(acc, back);
    }

    #[test]
    fn security_kebab_case() {
        let json = serde_json::to_string(&Security::StartTls).expect("serialize");
        assert_eq!(json, "\"start-tls\"");
    }

    #[test]
    fn account_id_parses_and_formats() {
        let id = AccountId::new();
        assert_eq!(AccountId::parse(&id.to_string()).expect("parse"), id);
        assert!(AccountId::parse("nope").is_err());
    }

    #[test]
    fn legacy_account_json_without_new_fields_still_parses() {
        let json = serde_json::json!({
            "id": AccountId::new().to_string(),
            "display_name": "Ada",
            "email": "ada@example.com",
            "imap": {
                "host": "imap.example.com",
                "port": 993,
                "security": "tls",
                "username": "ada@example.com",
                "auth_method": "password",
                "oauth2": {
                    "provider": "google",
                    "client_id": "",
                    "access_token": "",
                    "refresh_token": "",
                    "expires_at": 0,
                },
            },
            "smtp": {
                "host": "smtp.example.com",
                "port": 465,
                "security": "tls",
                "username": "ada@example.com",
                "auth_method": "password",
                "oauth2": {
                    "provider": "google",
                    "client_id": "",
                    "access_token": "",
                    "refresh_token": "",
                    "expires_at": 0,
                },
            },
            "sync": {
                "folder_allowlist": [],
                "poll_interval_secs": 60,
                "background_sync": true,
            },
        })
        .to_string();
        let account: Account = serde_json::from_str(&json).expect("legacy account parses");
        assert_eq!(account.signature, "");
        assert!(account.remote_allowed_domains.is_empty());
    }

    #[test]
    fn allow_remote_domain_normalizes_and_deduplicates() {
        let mut acc = account();
        assert!(acc.allow_remote_domain("News.Example.COM"));
        assert!(acc.remote_domain_allowed("news.example.com"));
        assert!(acc.remote_domain_allowed("@NEWS.example.com"));
        // Already present, added with different casing.
        assert!(!acc.allow_remote_domain("news.example.com"));
        // Invalid values are ignored.
        assert!(!acc.allow_remote_domain("  "));
        assert!(!acc.allow_remote_domain("a@b.example"));
        assert_eq!(
            acc.remote_allowed_domains,
            vec!["news.example.com".to_owned()]
        );
    }

    #[test]
    fn oversized_signature_is_rejected() {
        let mut acc = account();
        acc.signature = "sig\n".repeat(2_000);
        assert!(acc.validate().is_err());
    }
}
