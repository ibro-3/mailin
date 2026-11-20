//! Pure formatting helpers shared by both front-ends.
//!
//! Everything here is free of toolkit types and widget state. The only
//! platform-dependent piece is calendar-date rendering (glib on Linux, Win32
//! on Windows): [`list_time`] takes the formatted fallback date as a
//! parameter so the relative-time logic stays shared.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::model::MessageHeader;

/// Current Unix timestamp in seconds.
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or_default()
}

/// Compact timestamp for the message list: `now`, `12 min`, `3 h`, `5 d`,
/// then the calendar date produced by `short_date` (platform-specific).
pub fn list_time(now: i64, then: i64, short_date: impl Fn(i64) -> String) -> String {
    if then <= 0 {
        return String::new();
    }
    let delta = now.saturating_sub(then);
    match delta {
        d if d < 60 => "now".to_owned(),
        d if d < 3_600 => format!("{} min", d / 60),
        d if d < 86_400 => format!("{} h", d / 3_600),
        d if d < 7 * 86_400 => format!("{} d", d / 86_400),
        _ => short_date(then),
    }
}

/// Name shown in the message list: the display name when there is one.
pub fn sender_label(message: &MessageHeader) -> String {
    match (&message.from_name, &message.from_addr) {
        (Some(name), _) if !name.trim().is_empty() => name.clone(),
        (_, Some(address)) => address.clone(),
        _ => "(unknown sender)".to_owned(),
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

/// Collapse a snippet to a single line of at most `max` characters.
pub fn one_line(text: &str, max: usize) -> String {
    let mut collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > max {
        collapsed = collapsed.chars().take(max.saturating_sub(1)).collect();
        collapsed.push('…');
    }
    collapsed
}

/// Human readable file size for attachment metadata.
pub fn file_size(bytes: u32) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    let value = f64::from(bytes);
    if value < KIB {
        format!("{bytes} B")
    } else if value < MIB {
        format!("{:.0} KB", value / KIB)
    } else {
        format!("{:.1} MB", value / MIB)
    }
}

/// The leaf name of a folder path (`Archive/2025` → `2025`), used as the
/// row title in both front-ends' folder lists.
pub fn folder_title(folder: &crate::model::Folder) -> String {
    let leaf = if folder.delimiter.is_empty() {
        folder.name.as_str()
    } else {
        folder
            .name
            .rsplit(folder.delimiter.as_str())
            .next()
            .unwrap_or(folder.name.as_str())
    };
    if leaf.is_empty() {
        folder.name.clone()
    } else {
        leaf.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FolderId, MessageId};

    fn header() -> MessageHeader {
        MessageHeader {
            id: MessageId(1),
            folder_id: FolderId(1),
            uid: 1,
            message_id: None,
            thread_key: None,
            thread_root_key: None,
            thread_reply_count: 0,
            thread_depth: 0,
            subject: String::new(),
            from_name: None,
            from_addr: None,
            to_addrs: String::new(),
            cc_addrs: String::new(),
            sent_at: None,
            received_at: 0,
            snippet: None,
            size: None,
            flags: Vec::new(),
            has_attachments: false,
            body_fetched: false,
        }
    }

    #[test]
    fn relative_times_are_compact() {
        let now = 1_700_000_000;
        let date = |ts| format!("date({ts})");
        assert_eq!(list_time(now, now - 10, date), "now");
        assert_eq!(list_time(now, now - 120, date), "2 min");
        assert_eq!(list_time(now, now - 7_200, date), "2 h");
        assert_eq!(list_time(now, now - 2 * 86_400, date), "2 d");
        assert_eq!(list_time(now, 0, date), "");
        assert_eq!(
            list_time(now, now - 30 * 86_400, date),
            format!("date({})", now - 30 * 86_400)
        );
    }

    #[test]
    fn snippets_are_collapsed_and_capped() {
        assert_eq!(one_line("hello\n\n  world", 40), "hello world");
        assert_eq!(one_line("abcdef", 4), "abc…");
        // Multi-byte characters are counted as characters, not bytes.
        assert_eq!(one_line("héllo wörld", 6), "héllo…");
    }

    #[test]
    fn sizes_use_binary_units() {
        assert_eq!(file_size(512), "512 B");
        assert_eq!(file_size(2_048), "2 KB");
        assert_eq!(file_size(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn sender_label_prefers_the_display_name() {
        let mut message = header();
        assert_eq!(sender_label(&message), "(unknown sender)");
        message.from_addr = Some("ada@example.com".into());
        assert_eq!(sender_label(&message), "ada@example.com");
        message.from_name = Some("  ".into());
        assert_eq!(sender_label(&message), "ada@example.com");
        message.from_name = Some("Ada Lovelace".into());
        assert_eq!(sender_label(&message), "Ada Lovelace");
    }

    #[test]
    fn subject_label_falls_back_for_empty_subjects() {
        let mut message = header();
        assert_eq!(subject_label(&message), "(no subject)");
        message.subject = "  ".into();
        assert_eq!(subject_label(&message), "(no subject)");
        message.subject = " Report ".into();
        assert_eq!(subject_label(&message), "Report");
    }
}
