//! Reply / reply-all / forward draft builders, shared by both front-ends.
//!
//! This logic used to be copy-pasted verbatim into `mailin-gtk` and
//! `mailin-winui` (with parallel unit tests on each side). It is pure
//! `Account × MessageHeader → OutgoingMessage` and belongs in the core.
//!
//! The only platform-dependent piece is the human-readable timestamp in the
//! quote/forward header: the front-ends pass their own `full_date` formatter
//! (glib on Linux, Win32 on Windows) as a function.

use crate::account::Account;
use crate::compose::{OutgoingMessage, recipient_addresses, with_signature_prefix};
use crate::model::MessageHeader;

/// Build a reply draft for `message`.
pub fn reply(
    account: &Account,
    message: &MessageHeader,
    body: Option<&str>,
    full_date: impl Fn(i64) -> String,
) -> OutgoingMessage {
    let recipients = message
        .from_addr
        .clone()
        .into_iter()
        .collect::<Vec<_>>()
        .join(", ");
    reply_with(account, message, body, recipients, String::new(), full_date)
}

/// Reply to the sender and keep everybody else from the original message in
/// `Cc`, excluding the account's own address.
pub fn reply_all(
    account: &Account,
    message: &MessageHeader,
    body: Option<&str>,
    full_date: impl Fn(i64) -> String,
) -> OutgoingMessage {
    let recipients = message.from_addr.clone().into_iter().collect::<Vec<_>>();
    let mut cc = Vec::new();
    for list in [&message.to_addrs, &message.cc_addrs] {
        if let Ok(addresses) = recipient_addresses(list) {
            cc.extend(addresses);
        }
    }
    let mut seen = Vec::new();
    cc.retain(|address| {
        let keep = !address.eq_ignore_ascii_case(&account.email)
            && !recipients
                .iter()
                .any(|recipient| recipient.eq_ignore_ascii_case(address))
            && !seen
                .iter()
                .any(|kept: &String| kept.eq_ignore_ascii_case(address));
        if keep {
            seen.push(address.clone());
        }
        keep
    });
    let to = recipients.join(", ");
    reply_with(account, message, body, to, cc.join(", "), full_date)
}

fn reply_with(
    account: &Account,
    message: &MessageHeader,
    body: Option<&str>,
    to: String,
    cc: String,
    full_date: impl Fn(i64) -> String,
) -> OutgoingMessage {
    let mut references = Vec::new();
    if let Some(root) = message.thread_key.clone() {
        references.push(root);
    }
    if let Some(id) = message.message_id.clone() {
        references.push(id);
    }
    OutgoingMessage {
        from_name: account.display_name.clone(),
        from_addr: account.email.clone(),
        to,
        cc,
        bcc: String::new(),
        subject: reply_subject(&message.subject),
        body: with_signature_prefix(&account.signature, &quoted_reply(message, body, &full_date)),
        html_body: None,
        in_reply_to: message.message_id.clone(),
        references,
        draft_key: None,
        attachments: Vec::new(),
    }
}

/// Build a forwarding draft with the original headers and body quoted below a
/// separator.
pub fn forward(
    account: &Account,
    message: &MessageHeader,
    body: Option<&str>,
    full_date: impl Fn(i64) -> String,
) -> OutgoingMessage {
    let timestamp = message.sent_at.unwrap_or(message.received_at);
    let mut text = String::new();
    text.push_str("\n\n---------- Forwarded message ----------\n");
    text.push_str(&format!("From: {}\n", message.from_display()));
    text.push_str(&format!("Date: {}\n", full_date(timestamp)));
    text.push_str(&format!("Subject: {}\n", subject_label(message)));
    if !message.to_addrs.is_empty() {
        text.push_str(&format!("To: {}\n", message.to_addrs));
    }
    if !message.cc_addrs.is_empty() {
        text.push_str(&format!("Cc: {}\n", message.cc_addrs));
    }
    text.push('\n');
    match body {
        Some(body) if !body.trim().is_empty() => text.push_str(body.trim_end()),
        _ => text.push_str("(no text body)"),
    }
    OutgoingMessage {
        from_name: account.display_name.clone(),
        from_addr: account.email.clone(),
        subject: forward_subject(&message.subject),
        body: with_signature_prefix(&account.signature, &text),
        references: Vec::new(),
        ..OutgoingMessage::default()
    }
}

/// `Re:` prefix, never doubled.
pub fn reply_subject(subject: &str) -> String {
    let subject = subject.trim();
    if subject.to_ascii_lowercase().starts_with("re:") {
        subject.to_owned()
    } else if subject.is_empty() {
        "Re:".to_owned()
    } else {
        format!("Re: {subject}")
    }
}

/// `Fwd:` prefix, never doubled (accepts `Fw:` as an existing prefix too).
pub fn forward_subject(subject: &str) -> String {
    let subject = subject.trim();
    if subject.to_ascii_lowercase().starts_with("fwd:")
        || subject.to_ascii_lowercase().starts_with("fw:")
    {
        subject.to_owned()
    } else if subject.is_empty() {
        "Fwd:".to_owned()
    } else {
        format!("Fwd: {subject}")
    }
}

/// Subject fallback for messages without one.
pub fn subject_label(message: &MessageHeader) -> String {
    let subject = message.subject.trim();
    if subject.is_empty() {
        "(no subject)".to_owned()
    } else {
        subject.to_owned()
    }
}

fn quoted_reply(
    message: &MessageHeader,
    body: Option<&str>,
    full_date: impl Fn(i64) -> String,
) -> String {
    let timestamp = message.sent_at.unwrap_or(message.received_at);
    let mut text = format!(
        "\n\nOn {}, {} wrote:\n",
        full_date(timestamp),
        message.from_display()
    );
    let quoted = body
        .map(|body| {
            body.lines()
                .map(|line| {
                    let line = line.trim_end();
                    if line.is_empty() {
                        ">".to_owned()
                    } else {
                        format!("> {line}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    text.push_str(&quoted);
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::ServerSettings;
    use crate::model::{FolderId, MessageId};

    fn account() -> Account {
        Account::new(
            "Ada",
            "ada@example.com",
            ServerSettings::imap("imap.example.com", "ada@example.com"),
            ServerSettings::smtp("smtp.example.com", "ada@example.com"),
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

    /// Deterministic stand-in for the platform date formatters.
    fn date(timestamp: i64) -> String {
        format!("date({timestamp})")
    }

    #[test]
    fn reply_goes_to_the_sender_and_quotes_the_body() {
        let draft = reply(&account(), &message(), Some("Hello\nworld"), date);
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
        let draft = reply_all(&account(), &message(), None, date);
        assert_eq!(draft.to, "grace@example.com");
        assert_eq!(draft.cc, "bob@example.com, carol@example.com");
    }

    #[test]
    fn reply_all_keeps_every_sender_and_deduplicates_cc() {
        let mut original = message();
        original.from_addr = Some("grace@example.com, alan@example.com".into());
        original.to_addrs = "ada@example.com, bob@example.com, BOB@example.com".into();
        let draft = reply_all(&account(), &original, None, date);
        assert_eq!(draft.to, "grace@example.com, alan@example.com");
        assert_eq!(draft.cc, "bob@example.com, carol@example.com");
    }

    #[test]
    fn subjects_do_not_get_double_prefixes() {
        assert_eq!(reply_subject("Re: Hi"), "Re: Hi");
        assert_eq!(reply_subject(""), "Re:");
        assert_eq!(forward_subject("Fwd: Hi"), "Fwd: Hi");
        assert_eq!(forward_subject("Fw: Hi"), "Fw: Hi");
        assert_eq!(forward_subject("Hi"), "Fwd: Hi");
        assert_eq!(forward_subject(""), "Fwd:");
    }

    #[test]
    fn forward_includes_the_original_headers() {
        let draft = forward(&account(), &message(), Some("Body text"), date);
        assert_eq!(draft.subject, "Fwd: Quarterly report");
        assert!(
            draft
                .body
                .contains("From: Grace Hopper <grace@example.com>")
        );
        assert!(draft.body.contains("Date: date(1700000000)"));
        assert!(draft.body.contains("Body text"));
        assert!(!draft.body.contains("root@example.com"));
    }

    #[test]
    fn forward_without_a_body_says_so() {
        let draft = forward(&account(), &message(), None, date);
        assert!(draft.body.contains("(no text body)"));
        let draft = forward(&account(), &message(), Some("   "), date);
        assert!(draft.body.contains("(no text body)"));
    }

    #[test]
    fn signatures_sit_above_quotes_and_forwards() {
        let mut account = account();
        account.signature = "Ada\nhttps://ada.example".into();

        let reply_draft = reply(&account, &message(), Some("Hello"), date);
        assert!(
            reply_draft
                .body
                .starts_with("-- \nAda\nhttps://ada.example\n\nOn "),
            "signature missing from reply: {:?}",
            reply_draft.body
        );
        assert!(reply_draft.body.contains("> Hello"));

        let forward_draft = forward(&account, &message(), Some("Body text"), date);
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
        let draft = reply(&account(), &message(), Some("Hello"), date);
        assert!(draft.body.starts_with("\n\nOn "));
        assert!(!draft.body.contains("-- \n"));
    }

    #[test]
    fn reply_preserves_angle_bracket_message_ids() {
        let mut original = message();
        original.message_id = Some("<test@example.com>".into());
        original.thread_key = None;
        let draft = reply(&account(), &original, Some("Hello"), date);
        assert_eq!(draft.in_reply_to, Some("<test@example.com>".into()));
        assert_eq!(draft.references, vec!["<test@example.com>".to_owned()]);
    }

    #[test]
    fn empty_quote_lines_become_bare_angle_brackets() {
        let draft = reply(&account(), &message(), Some("a\n\nb\n"), date);
        assert!(draft.body.contains("> a\n>\n> b"));
    }
}
