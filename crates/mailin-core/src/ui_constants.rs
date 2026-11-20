//! UI behaviour constants shared by both front-ends.
//!
//! These values used to be defined separately in `mailin-gtk` and
//! `mailin-winui` (the attachment limit three times). Keeping them here is
//! what makes "parity" a fact instead of a comment: a change to one of these
//! numbers applies to both clients at once.

/// Maximum rows a single search returns.
pub const SEARCH_LIMIT: u32 = 200;

/// Upper bound for the user-configurable page size.
pub const MAX_PAGE: u32 = 1_000;

/// How often the front-ends drain the engine's event broadcast (milliseconds).
pub const EVENT_POLL_MILLIS: u64 = 200;

/// A folder whose last sync is older than this is resynced on selection
/// (seconds).
pub const STALE_FOLDER_SECS: i64 = 60;

/// How long an undo toast/banner stays actionable (seconds).
pub const UNDO_WINDOW_SECS: u64 = 5;

/// Composer draft auto-save cadence (seconds).
pub const AUTOSAVE_SECS: u64 = 30;

/// Maximum size of a single attached file (bytes).
pub const MAX_ATTACHMENT_BYTES: u64 = 50 * 1024 * 1024;

/// Total attachment size above which the composer warns about large mail
/// (bytes). Below the per-file limit, but worth a heads-up.
pub const LARGE_ATTACHMENT_BYTES: u64 = 40 * 1024 * 1024;

/// Responsive breakpoints (effective pixels), shared so the two clients
/// collapse their panes at the same widths.
///
/// A three-pane layout needs at least 200 px of sidebar + 300 px of list +
/// 360 px of reader, plus handles. Collapsing below 900 px avoids the
/// 720–860 px band where none of the panes could keep its minimum width.
pub const BREAKPOINT_MOBILE: f64 = 900.0;
pub const BREAKPOINT_TABLET: f64 = 1024.0;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_limits_are_ordered() {
        const { assert!(LARGE_ATTACHMENT_BYTES < MAX_ATTACHMENT_BYTES) };
    }

    #[test]
    fn breakpoints_are_ordered() {
        const { assert!(BREAKPOINT_MOBILE < BREAKPOINT_TABLET) };
    }
}
