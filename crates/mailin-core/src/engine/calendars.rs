//! CalDAV synchronization (experimental).
//!
//! Split out of `engine.rs` (move-only): these functions share the engine's
//! state, command type and helpers, which stay in the parent module.

use super::*;

/// Sync calendars for an account using CalDAV (`experimental` only).
#[cfg(feature = "experimental")]
pub(super) async fn sync_calendars(
    _session: &mut ImapSession,
    state: &Arc<EngineState>,
    account: &Account,
) -> Result<()> {
    use crate::caldav::{CalDavClient, parse_ical_events};

    // Check if the account has CalDAV settings
    let caldav_url = account
        .caldav_url
        .as_ref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let caldav_username = account
        .caldav_username
        .as_ref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    // The password is not persisted with the account; it is hydrated from
    // the keyring on every sync.
    let caldav_password = match &account.caldav_password {
        Some(password) if !password.trim().is_empty() => Some(password.trim().to_owned()),
        _ => match state.mailbox.get_caldav_password(&account.id) {
            Ok(Some(password)) if !password.trim().is_empty() => Some(password.trim().to_owned()),
            Ok(_) => {
                if caldav_url.is_some() {
                    tracing::warn!(
                        account = %account.email,
                        "CalDAV is configured but no CalDAV password is stored in the keyring; calendar sync skipped"
                    );
                }
                None
            }
            Err(error) => {
                tracing::warn!(account = %account.email, %error, "could not read the CalDAV password");
                None
            }
        },
    };

    let (Some(url), Some(username), Some(password)) =
        (caldav_url, caldav_username, caldav_password)
    else {
        // No CalDAV configured (or no credentials), skip silently
        return Ok(());
    };

    let client = CalDavClient::new(url, username, &password);

    // Discover calendar home
    let home_url = match client.discover_calendar_home() {
        Ok(url) => url,
        Err(error) => {
            tracing::warn!(account = %account.email, %error, "CalDAV calendar home discovery failed");
            return Ok(());
        }
    };

    // List calendars
    let calendars = match client.list_calendars(&home_url) {
        Ok(calendars) => calendars,
        Err(error) => {
            tracing::warn!(account = %account.email, %error, "CalDAV calendar listing failed");
            return Ok(());
        }
    };

    for calendar in calendars {
        // Get or create calendar in local store
        let cal_id = match state.mailbox.store().upsert_calendar(
            &account.id,
            &calendar.href,
            &calendar.display_name,
            calendar.color.as_deref(),
            calendar.ctag.as_deref(),
        ) {
            Ok(id) => id,
            Err(error) => {
                tracing::warn!(account = %account.email, %error, "could not upsert calendar");
                continue;
            }
        };

        // Sync events: pass the locally stored ctag so an unchanged calendar
        // is skipped instead of re-downloaded every cycle.
        let stored_ctag = state
            .mailbox
            .store()
            .calendar_by_href(&account.id, &calendar.href)
            .ok()
            .flatten()
            .and_then(|calendar| calendar.ctag);
        let events = match client.sync_calendar(&calendar.href, stored_ctag.as_deref()) {
            Ok(events) => events,
            Err(error) => {
                tracing::warn!(account = %account.email, calendar = %calendar.display_name, %error, "CalDAV calendar sync failed");
                continue;
            }
        };

        for event_info in events {
            let parsed = match parse_ical_events(&event_info.ical, cal_id) {
                Ok(parsed) => parsed,
                Err(error) => {
                    tracing::debug!(%error, "could not parse iCal event");
                    continue;
                }
            };

            for mut event in parsed {
                event.etag = Some(event_info.etag.clone());

                if let Err(error) = state.mailbox.store().upsert_calendar_event(&event) {
                    tracing::warn!(%error, "could not upsert calendar event");
                }
            }
        }

        // Update ctag if we got one from the sync
        if let Some(ref new_ctag) = calendar.ctag
            && let Err(error) = state.mailbox.store().update_calendar_ctag(cal_id, new_ctag)
        {
            tracing::debug!(%error, "could not update calendar ctag");
        }
    }

    Ok(())
}

/// CalDAV is compiled out of this build. The command reports an explicit
/// error instead of silently succeeding. See the `experimental` feature.
#[cfg(not(feature = "experimental"))]
pub(super) async fn sync_calendars(
    _session: &mut ImapSession,
    _state: &Arc<EngineState>,
    _account: &Account,
) -> Result<()> {
    Err(Error::Config(
        "calendar sync is not available in this build (experimental feature disabled)".into(),
    ))
}
