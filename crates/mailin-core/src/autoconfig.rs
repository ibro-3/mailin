//! Server host and port suggestions for the account wizard.
//!
//! This is deliberately not a full autoconfig implementation (no DNS SRV,
//! autodiscover or Thunderbird style lookups). It covers the common providers
//! and otherwise guesses the conventional `imap.<domain>` and
//! `smtp.<domain>` hosts, which the user can correct in the wizard.

use crate::{OAuthProvider, Security};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_security: Security,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: Security,
}

impl Suggestion {
    fn new(
        imap_host: impl Into<String>,
        imap_port: u16,
        imap_security: Security,
        smtp_host: impl Into<String>,
        smtp_port: u16,
        smtp_security: Security,
    ) -> Self {
        Self {
            imap_host: imap_host.into(),
            imap_port,
            imap_security,
            smtp_host: smtp_host.into(),
            smtp_port,
            smtp_security,
        }
    }
}

/// A named mail provider offered as a shortcut in the account wizards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderPreset {
    Gmail,
    Outlook,
    Yahoo,
    ICloud,
    Fastmail,
    Gmx,
}

/// All presets, in the order shown by the account wizards.
pub const PROVIDER_PRESETS: [ProviderPreset; 6] = [
    ProviderPreset::Gmail,
    ProviderPreset::Outlook,
    ProviderPreset::Yahoo,
    ProviderPreset::ICloud,
    ProviderPreset::Fastmail,
    ProviderPreset::Gmx,
];

/// Providers offered by the account wizard's one-click "Connect with…" menu,
/// in display order. These are the two with a bundled client ID, so neither
/// front-end has to guess a provider from the address or ask for setup.
pub const QUICK_CONNECT_PRESETS: [ProviderPreset; 2] =
    [ProviderPreset::Gmail, ProviderPreset::Outlook];

impl ProviderPreset {
    /// Human-readable label for the preset.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Gmail => "Gmail",
            Self::Outlook => "Outlook / Microsoft 365",
            Self::Yahoo => "Yahoo Mail",
            Self::ICloud => "iCloud Mail",
            Self::Fastmail => "Fastmail",
            Self::Gmx => "GMX",
        }
    }

    /// Password guidance shown in the account wizard for this provider.
    /// Providers that require an app password cannot authenticate with the
    /// user's normal account password, so saying so up front avoids a failed
    /// connection test.
    pub const fn auth_hint(self) -> &'static str {
        match self {
            Self::Gmail => {
                "Gmail needs an app password (2-Step Verification → App passwords), or OAuth2."
            }
            Self::Outlook => {
                "Microsoft 365 and Outlook.com require OAuth2. Password sign-in is disabled."
            }
            Self::Yahoo => {
                "Yahoo needs an app password generated in your account security settings."
            }
            Self::ICloud => "iCloud needs an app-specific password generated at appleid.apple.com.",
            Self::Fastmail => "Fastmail accepts an app password; OAuth2 is also available.",
            Self::Gmx => "GMX uses your normal account password for IMAP and SMTP.",
        }
    }

    /// Whether password authentication is expected to fail for this provider.
    /// The wizard uses this to offer an explicit switch to OAuth2, never to
    /// change the authentication method behind the user's back.
    pub const fn requires_oauth2(self) -> bool {
        matches!(self, Self::Outlook)
    }

    /// OAuth2 provider to pre-select when the user asks to switch.
    pub const fn oauth_provider(self) -> OAuthProvider {
        match self {
            Self::Gmail => OAuthProvider::Google,
            Self::Outlook => OAuthProvider::Microsoft,
            Self::Yahoo => OAuthProvider::Yahoo,
            Self::Fastmail => OAuthProvider::Fastmail,
            Self::ICloud | Self::Gmx => OAuthProvider::Custom,
        }
    }

    /// Settings filled in when the user picks this provider.
    pub fn suggestion(self) -> Suggestion {
        match self {
            Self::Gmail => Suggestion::new(
                "imap.gmail.com",
                993,
                Security::Tls,
                "smtp.gmail.com",
                465,
                Security::Tls,
            ),
            Self::Outlook => Suggestion::new(
                "outlook.office365.com",
                993,
                Security::Tls,
                "smtp.office365.com",
                587,
                Security::StartTls,
            ),
            Self::Yahoo => Suggestion::new(
                "imap.mail.yahoo.com",
                993,
                Security::Tls,
                "smtp.mail.yahoo.com",
                465,
                Security::Tls,
            ),
            Self::ICloud => Suggestion::new(
                "imap.mail.me.com",
                993,
                Security::Tls,
                "smtp.mail.me.com",
                587,
                Security::StartTls,
            ),
            Self::Fastmail => Suggestion::new(
                "imap.fastmail.com",
                993,
                Security::Tls,
                "smtp.fastmail.com",
                465,
                Security::Tls,
            ),
            Self::Gmx => Suggestion::new(
                "imap.gmx.net",
                993,
                Security::Tls,
                "mail.gmx.net",
                587,
                Security::StartTls,
            ),
        }
    }
}

/// Preset whose canonical domain matches `domain`, if there is one.
fn preset_for_domain(domain: &str) -> Option<ProviderPreset> {
    match domain {
        "gmail.com" | "googlemail.com" => Some(ProviderPreset::Gmail),
        "outlook.com" | "hotmail.com" | "live.com" | "outlook.de" => Some(ProviderPreset::Outlook),
        "yahoo.com" | "yahoo.co.uk" | "ymail.com" => Some(ProviderPreset::Yahoo),
        "icloud.com" | "me.com" | "mac.com" => Some(ProviderPreset::ICloud),
        "fastmail.com" | "fastmail.fm" => Some(ProviderPreset::Fastmail),
        "gmx.net" | "gmx.de" | "gmx.com" => Some(ProviderPreset::Gmx),
        _ => None,
    }
}

/// Recognized provider for an email address, if any. This is the signal used
/// by both wizards to offer one-step setup: it deliberately only matches a
/// known domain and never falls back to a guessed `imap.<domain>` host.
pub fn provider_for_email(email: &str) -> Option<ProviderPreset> {
    let (_, domain) = email.rsplit_once('@')?;
    preset_for_domain(domain.trim().to_ascii_lowercase().as_str())
}

/// Suggest server settings based on the address domain. Returns `None` when
/// the input does not look like an email address.
pub fn suggest(email: &str) -> Option<Suggestion> {
    let (_, domain) = email.rsplit_once('@')?;
    let domain = domain.trim().to_ascii_lowercase();
    if domain.is_empty() {
        return None;
    }

    if let Some(preset) = preset_for_domain(&domain) {
        return Some(preset.suggestion());
    }

    if matches!(domain.as_str(), "proton.me" | "protonmail.com") {
        // Proton exposes IMAP only through Proton Bridge on localhost.
        return None;
    }

    Some(Suggestion::new(
        format!("imap.{domain}"),
        993,
        Security::Tls,
        format!("smtp.{domain}"),
        465,
        Security::Tls,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_providers_are_mapped() {
        let gmail = suggest("ada@gmail.com").expect("gmail");
        assert_eq!(gmail.imap_host, "imap.gmail.com");
        assert_eq!(gmail.smtp_security, Security::Tls);

        let outlook = suggest("ada@outlook.com").expect("outlook");
        assert_eq!(outlook.smtp_port, 587);
        assert_eq!(outlook.smtp_security, Security::StartTls);
    }

    #[test]
    fn suggestions_never_downgrade_to_plaintext() {
        // Autoconfig is the first security decision in the wizard. A provider
        // suggestion must never silently pick Security::None — users who need
        // plaintext for a local test server can still type it explicitly.
        for preset in PROVIDER_PRESETS {
            let suggestion = preset.suggestion();
            assert!(
                suggestion.imap_security != Security::None,
                "{} suggests plaintext IMAP",
                preset.label()
            );
            assert!(
                suggestion.smtp_security != Security::None,
                "{} suggests plaintext SMTP",
                preset.label()
            );
        }
        let fallback = suggest("ada@example.com").expect("fallback suggestion");
        assert_eq!(fallback.imap_security, Security::Tls);
        assert_eq!(fallback.smtp_security, Security::Tls);
    }

    #[test]
    fn unknown_domains_get_conventional_hosts() {
        let suggestion = suggest("ada@example.com").expect("suggestion");
        assert_eq!(suggestion.imap_host, "imap.example.com");
        assert_eq!(suggestion.smtp_host, "smtp.example.com");
    }

    #[test]
    fn invalid_addresses_and_proton_bridge_are_rejected() {
        assert!(suggest("nope").is_none());
        assert!(suggest("ada@").is_none());
        assert!(suggest("ada@proton.me").is_none());
    }

    #[test]
    fn provider_for_email_recognizes_canonical_and_alias_domains() {
        assert_eq!(
            provider_for_email("ada@gmail.com"),
            Some(ProviderPreset::Gmail)
        );
        assert_eq!(
            provider_for_email("ada@googlemail.com"),
            Some(ProviderPreset::Gmail)
        );
        assert_eq!(
            provider_for_email("ada@hotmail.com"),
            Some(ProviderPreset::Outlook)
        );
        assert_eq!(
            provider_for_email("ada@me.com"),
            Some(ProviderPreset::ICloud)
        );
        assert_eq!(provider_for_email("ada@gmx.de"), Some(ProviderPreset::Gmx));
        assert_eq!(provider_for_email("ada@example.com"), None);
        assert_eq!(provider_for_email("nope"), None);
        assert_eq!(provider_for_email("ada@"), None);
    }

    #[test]
    fn auth_hints_call_out_the_special_cases() {
        assert!(ProviderPreset::Outlook.requires_oauth2());
        assert!(ProviderPreset::Gmail.auth_hint().contains("app password"));
        assert!(ProviderPreset::Outlook.auth_hint().contains("OAuth2"));
        assert!(!ProviderPreset::Gmx.requires_oauth2());
        assert_eq!(
            ProviderPreset::Outlook.oauth_provider(),
            OAuthProvider::Microsoft
        );
    }

    #[test]
    fn quick_connect_presets_have_bundled_oauth_clients() {
        assert_eq!(
            QUICK_CONNECT_PRESETS,
            [ProviderPreset::Gmail, ProviderPreset::Outlook]
        );
        assert_eq!(
            QUICK_CONNECT_PRESETS.map(|preset| preset.oauth_provider()),
            [OAuthProvider::Google, OAuthProvider::Microsoft]
        );
        for preset in QUICK_CONNECT_PRESETS {
            assert!(PROVIDER_PRESETS.contains(&preset));
            assert!(!preset.label().is_empty());
        }
    }

    #[test]
    fn presets_match_the_suggestions_for_their_domains() {
        let cases = [
            (ProviderPreset::Gmail, "ada@gmail.com"),
            (ProviderPreset::Outlook, "ada@outlook.com"),
            (ProviderPreset::Yahoo, "ada@yahoo.com"),
            (ProviderPreset::ICloud, "ada@icloud.com"),
            (ProviderPreset::Fastmail, "ada@fastmail.com"),
            (ProviderPreset::Gmx, "ada@gmx.net"),
        ];
        for (preset, email) in cases {
            assert_eq!(preset.suggestion(), suggest(email).expect(email));
            assert!(!preset.label().is_empty());
        }
    }
}
