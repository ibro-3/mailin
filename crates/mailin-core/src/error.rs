use crate::account::AccountId;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("could not {action}: {reason}")]
    ActionFailed { action: String, reason: String },

    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("the local database failed its integrity check: {0}")]
    DatabaseCorrupt(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("invalid account: {0}")]
    InvalidAccount(String),

    #[error("invalid account id: {0}")]
    InvalidAccountId(String),

    #[error("account not found: {0}")]
    AccountNotFound(AccountId),

    #[error("folder not found: {0}")]
    FolderNotFound(i64),

    #[error("credentials error: {0}")]
    Credentials(String),

    #[error("IMAP error: {0}")]
    Imap(String),

    #[error("SMTP error: {0}")]
    Smtp(String),

    #[error("TLS error: {0}")]
    Tls(String),

    #[error("OAuth2 error: {0}")]
    OAuth(String),

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("plugin error: {0}")]
    Plugin(String),

    #[error("internal store lock is poisoned")]
    LockPoisoned,
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(feature = "experimental")]
impl From<mlua::Error> for Error {
    fn from(e: mlua::Error) -> Self {
        Error::Plugin(e.to_string())
    }
}

/// Broad reason an operation failed, phrase-matched from the underlying
/// error text.
enum Reason {
    Auth,
    NotFound,
    Network,
    Timeout,
    Certificate,
    Other,
}

/// Providers that reject the normal password usually put the actual remedy in
/// the IMAP/SMTP response (Gmail's "Application-specific password required" is
/// the common case). Keep that detail in the user-facing message: collapsing
/// it into "check credentials" sends people in circles.
fn app_password_advice(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if !lower.contains("application-specific password") && !lower.contains("app password") {
        return None;
    }
    Some(
        if lower.contains("support.google.com") || lower.contains("gmail") {
            "Gmail doesn't accept your account password here. Generate an app password in your Google Account under 2-Step Verification → App passwords, then save it in Account Settings. OAuth2 sign-in is another option."
        } else {
            "This provider requires an app password instead of your account password. Generate one in its security settings and save it in Account Settings."
        },
    )
}

fn reason_key(reason: &str) -> Reason {
    let lower = reason.to_lowercase();
    if lower.contains("authenticat")
        || lower.contains("login")
        || lower.contains("password")
        || lower.contains("credential")
        || lower.contains("auth")
        || lower.contains("not authorized")
    {
        return Reason::Auth;
    }
    if lower.contains("not exist")
        || lower.contains("does not exist")
        || lower.contains("no such")
        || lower.contains("not found")
        || lower.contains("missing")
    {
        return Reason::NotFound;
    }
    if lower.contains("timeout") || lower.contains("timed out") {
        return Reason::Timeout;
    }
    if lower.contains("certificate")
        || lower.contains("tls")
        || lower.contains("ssl")
        || lower.contains("untrusted")
    {
        return Reason::Certificate;
    }
    if lower.contains("connection")
        || lower.contains("refused")
        || lower.contains("reset")
        || lower.contains("dns")
        || lower.contains("name or service")
        || lower.contains("network unreachable")
        || lower.contains("no route")
        || lower.contains("unreachable")
        || lower.contains("offline")
    {
        return Reason::Network;
    }
    Reason::Other
}

/// First line of a possibly multi-line error, trimmed and capped so banners
/// stay readable.
fn reason_headline(reason: &str) -> String {
    let headline = reason.lines().next().unwrap_or(reason).trim();
    if headline.chars().count() > 140 {
        return headline
            .chars()
            .take(139)
            .collect::<String>()
            .trim_end()
            .to_owned();
    }
    headline.to_owned()
}

fn friendly_action(action: &str, reason: &str) -> String {
    let headline = format!("Couldn't {action}.");
    if let Some(advice) = app_password_advice(reason) {
        return format!("{headline} {advice}");
    }
    match reason_key(reason) {
        Reason::Auth => {
            format!("{headline} The server rejected the sign-in — check the account credentials.")
        }
        Reason::NotFound => format!("{headline} A required item is missing on the server."),
        Reason::Network => format!("{headline} Check your internet connection."),
        Reason::Timeout => format!("{headline} The server took too long to respond."),
        Reason::Certificate => {
            format!("{headline} The server's security certificate could not be verified.")
        }
        Reason::Other => format!("{headline} {}", reason_headline(reason)),
    }
}

impl Error {
    /// User-facing text for the error. The technical details go to the
    /// log (the engine logs every failure before publishing it); what the
    /// user reads should say what happened in plain words.
    pub fn friendly(&self) -> String {
        match self {
            Error::ActionFailed { action, reason } => friendly_action(action, reason),
            Error::Database(_) => {
                "The local mail database failed. Restart Mailin and try again.".into()
            }
            Error::DatabaseCorrupt(_) => {
                "The local mail database is damaged. Mailin can reset its local cache and download your mail again; your accounts are recovered when possible.".into()
            }
            Error::Io(io) => match io.kind() {
                std::io::ErrorKind::ConnectionRefused => {
                    "The server refused the connection.".into()
                }
                std::io::ErrorKind::ConnectionReset => {
                    "The connection was reset by the server.".into()
                }
                std::io::ErrorKind::NotConnected | std::io::ErrorKind::UnexpectedEof => {
                    "The connection dropped before the operation finished.".into()
                }
                std::io::ErrorKind::TimedOut => {
                    "The server took too long to respond. Check your connection.".into()
                }
                std::io::ErrorKind::NetworkUnreachable | std::io::ErrorKind::HostUnreachable => {
                    "Check your internet connection.".into()
                }
                _ => format!(
                    "A connection error occurred: {}.",
                    reason_headline(&io.to_string())
                ),
            },
            Error::Json(_) => "The local data could not be read.".into(),
            Error::InvalidAccount(_) | Error::InvalidAccountId(_) => {
                "The account settings are invalid.".into()
            }
            Error::AccountNotFound(_) => "The account no longer exists.".into(),
            Error::FolderNotFound(_) => "The folder does not exist on the server.".into(),
            Error::Credentials(_) => "The stored credentials are missing or invalid.".into(),
            Error::Imap(text) => {
                if let Some(advice) = app_password_advice(text) {
                    return advice.to_owned();
                }
                match reason_key(text) {
                    Reason::Auth => {
                        "The server rejected the sign-in — check the account credentials.".into()
                    }
                    Reason::NotFound => "A folder or mailbox on the server is missing.".into(),
                    Reason::Network => "Check your internet connection.".into(),
                    Reason::Timeout => "The server took too long to respond.".into(),
                    Reason::Certificate => {
                        "The server's security certificate could not be verified.".into()
                    }
                    Reason::Other => format!("Mail couldn't be synced: {}", reason_headline(text)),
                }
            }
            Error::Smtp(text) => {
                if let Some(advice) = app_password_advice(text) {
                    return advice.to_owned();
                }
                match reason_key(text) {
                    Reason::Auth => {
                        "The outgoing server rejected the sign-in — check the account credentials."
                            .into()
                    }
                    Reason::Network => "Check your internet connection.".into(),
                    Reason::Timeout => "The outgoing server took too long to respond.".into(),
                    _ => format!("The message could not be sent: {}", reason_headline(text)),
                }
            }
            Error::Tls(_) => "The server's security certificate could not be verified.".into(),
            Error::OAuth(_) => {
                "Sign-in expired or was rejected. Connect again in Account Settings.".into()
            }
            Error::Protocol(_) => {
                "The server sent something unexpected. Check the account settings.".into()
            }
            Error::Plugin(_) => "A plugin failed.".into(),
            Error::Config(_) => "The account configuration is invalid.".into(),
            Error::LockPoisoned => {
                "The application is in an inconsistent state. Restart Mailin.".into()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gmail_app_password_failure_stays_actionable() {
        let error = Error::Imap(
            "login failed: no response: code: Some(Alert), info: Some(\"Application-specific password required: https://support.google.com/accounts/answer/185833 (Failure)\")"
                .into(),
        );
        let message = error.friendly();
        assert!(message.contains("app password"), "{message}");
        assert!(message.contains("Google Account"), "{message}");
        assert!(!message.contains("code: Some"), "{message}");
    }

    #[test]
    fn other_providers_get_a_generic_app_password_hint() {
        let message =
            Error::Smtp("login failed: application-specific password required".into()).friendly();
        assert!(message.contains("app password"), "{message}");
        assert!(message.contains("security settings"), "{message}");
    }

    #[test]
    fn ordinary_auth_failure_keeps_the_short_message() {
        let message = Error::Imap("login failed: authentication failed".into()).friendly();
        assert_eq!(
            message,
            "The server rejected the sign-in — check the account credentials."
        );
    }

    #[test]
    fn action_failed_keeps_its_verb_with_app_password_advice() {
        let message = Error::ActionFailed {
            action: "sync mail".into(),
            reason: "Application-specific password required".into(),
        }
        .friendly();
        assert!(message.starts_with("Couldn't sync mail."), "{message}");
        assert!(message.contains("app password"), "{message}");
    }
}
