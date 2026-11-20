//! Formatting helpers for the GTK widgets.
//!
//! The pure logic lives in `mailin_core::format` (shared with the WinUI
//! front-end); this module only adds the glib-backed calendar rendering.

use gtk::glib;

pub use mailin_core::format::{file_size, now_unix, one_line, sender_label, subject_label};

/// Compact timestamp for the message list: `now`, `12 min`, `3 h`, `5 d`,
/// then the calendar date.
pub fn list_time(now: i64, then: i64) -> String {
    mailin_core::format::list_time(now, then, short_date)
}

/// `Oct 12` for the current year, `Oct 12, 2024` otherwise.
fn short_date(timestamp: i64) -> String {
    let Some(date) = glib::DateTime::from_unix_local(timestamp).ok() else {
        return String::new();
    };
    let this_year = glib::DateTime::now_local()
        .map(|now| now.year())
        .unwrap_or_default();
    let pattern = if date.year() == this_year {
        "%b %-e"
    } else {
        "%b %-e, %Y"
    };
    date.format(pattern)
        .map(|value| value.to_string())
        .unwrap_or_default()
}

/// Full timestamp for the reader header.
pub fn full_date(timestamp: i64) -> String {
    glib::DateTime::from_unix_local(timestamp)
        .and_then(|date| date.format("%a, %b %-e, %Y at %H:%M"))
        .map(|value| value.to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_times_are_compact() {
        let now = 1_700_000_000;
        assert_eq!(list_time(now, now - 10), "now");
        assert_eq!(list_time(now, now - 120), "2 min");
        assert_eq!(list_time(now, now - 7_200), "2 h");
        assert_eq!(list_time(now, now - 2 * 86_400), "2 d");
        assert_eq!(list_time(now, 0), "");
        assert!(!list_time(now, now - 30 * 86_400).is_empty());
    }

    #[test]
    fn snippets_are_collapsed_and_capped() {
        assert_eq!(one_line("hello\n\n  world", 40), "hello world");
        assert_eq!(one_line("abcdef", 4), "abc…");
    }

    #[test]
    fn sizes_use_binary_units() {
        assert_eq!(file_size(512), "512 B");
        assert_eq!(file_size(2_048), "2 KB");
        assert_eq!(file_size(5 * 1024 * 1024), "5.0 MB");
    }
}
