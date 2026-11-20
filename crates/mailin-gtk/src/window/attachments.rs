//! Attachment save/download helpers: background byte reads, batch writes to
//! a directory, and the pending-download queue for uncached attachments.
//!
//! Split out of `window.rs` (move-only). The helpers use the window's private
//! `PendingAttachment` type and the shared `AppState`, reached via `super`.

use super::*;

/// The outcome of reading an attachment off the main thread.
pub(super) enum LoadedAttachment {
    /// The bytes were written to the requested directory.
    Written,
    /// The bytes are ready for the save dialog.
    Bytes(Vec<u8>),
}

/// Queue an attachment whose bytes are not cached yet, so it is downloaded
/// once the body is refreshed.
#[allow(clippy::too_many_arguments)]
pub(super) fn queue_attachment(
    app: &Rc<AppState>,
    toast: &adw::ToastOverlay,
    pending: &Rc<RefCell<Vec<PendingAttachment>>>,
    message_id: MessageId,
    attachment: &AttachmentMeta,
    target_dir: &Option<PathBuf>,
) {
    let mut pending = pending.borrow_mut();
    // Avoid queueing the same attachment twice.
    if !pending
        .iter()
        .any(|p| p.message_id == message_id && p.attachment.part_id == attachment.part_id)
    {
        pending.push(PendingAttachment {
            message_id,
            attachment: attachment.clone(),
            target_dir: target_dir.clone(),
        });
    } else if let Some(dir) = target_dir {
        // If already queued (e.g. user requested Download all after a
        // single save started), prefer saving to the chosen folder.
        if let Some(p) = pending
            .iter_mut()
            .find(|p| p.message_id == message_id && p.attachment.part_id == attachment.part_id)
        {
            p.target_dir = Some(dir.clone());
        }
    }
    app.engine.refresh_body(message_id);
    if target_dir.is_none() {
        toast.add_toast(adw::Toast::new("Downloading attachment…"));
    }
}

/// Start saving an attachment, downloading the body first when only metadata
/// was cached by an older version. If `target_dir` is set, save there instead
/// of prompting (used by "Download all" and queued completions).
#[allow(clippy::too_many_arguments)]
pub(super) fn request_save_attachment(
    app: Rc<AppState>,
    window: gtk::Window,
    toast: adw::ToastOverlay,
    pending: Rc<RefCell<Vec<PendingAttachment>>>,
    message_id: MessageId,
    attachment: AttachmentMeta,
    retry: bool,
    target_dir: Option<PathBuf>,
) {
    let unavailable = |toast: &adw::ToastOverlay, target_dir: &Option<PathBuf>| {
        let msg = if target_dir.is_some() {
            "Couldn't download an attachment; it may no longer be available."
        } else {
            "Could not load the attachment; it may no longer be available."
        };
        toast.add_toast(adw::Toast::new(msg));
    };
    // Reading the attachment pulls the whole blob out of the store and
    // writing it moves the bytes to disk: both happen on a worker so the
    // window never freezes on a large attachment.
    let mailin = std::sync::Arc::clone(&app.mailin);
    let part_id = attachment.part_id.clone();
    let attachment_for_worker = attachment.clone();
    let target_dir_for_worker = target_dir.clone();
    background::spawn_result(
        move || {
            let data = mailin
                .attachment(message_id, &part_id)
                .map_err(|error| error.to_string())?;
            let Some(data) = data else {
                return Ok::<Option<LoadedAttachment>, String>(None);
            };
            let Some(bytes) = data.data else {
                return Ok(None);
            };
            match &target_dir_for_worker {
                Some(dir) => {
                    save_attachment_to_dir(dir, &attachment_for_worker, &bytes)
                        .map_err(|error| error.to_string())?;
                    Ok(Some(LoadedAttachment::Written))
                }
                None => Ok(Some(LoadedAttachment::Bytes(bytes))),
            }
        },
        move |result| match result {
            Ok(Ok(Some(LoadedAttachment::Written))) => {
                // Progress reported by caller for batch saves.
            }
            Ok(Ok(Some(LoadedAttachment::Bytes(bytes)))) => {
                save_attachment_dialog(&window, &toast, &attachment, bytes);
            }
            Ok(Ok(None)) => {
                if retry {
                    unavailable(&toast, &target_dir);
                } else {
                    queue_attachment(&app, &toast, &pending, message_id, &attachment, &target_dir);
                }
            }
            Ok(Err(error)) => {
                toast.add_toast(adw::Toast::new(&format!(
                    "Could not read the attachment: {error}"
                )));
            }
            Err(failed) => {
                toast.add_toast(adw::Toast::new(&format!(
                    "Could not read the attachment: {}",
                    failed.message
                )));
            }
        },
    );
}

/// Unread message IDs from the inbox folder of `account`.
///
/// Runs on a background thread: it reads the folder list and pages through
/// the inbox, so a large inbox is fully covered (the first-100 fallback
/// silently dropped older unread messages). The page count is capped as a
/// sanity limit.
pub(super) fn unread_inbox_message_ids(
    mailin: &std::sync::Arc<mailin_core::client::Mailin>,
    account_id: AccountId,
) -> Vec<MessageId> {
    let Ok(folders) = mailin.list_folders(&account_id) else {
        return Vec::new();
    };
    let Some(folder) = folders.iter().find(|f| f.role == FolderRole::Inbox) else {
        return Vec::new();
    };
    // The store clamps the limit to 1000; 50 pages of 1000 is far beyond any
    // real inbox, and the bound keeps a pathological store from looping.
    const PAGE: u32 = 1000;
    const MAX_PAGES: u32 = 50;
    let mut ids = Vec::new();
    for page in 0..MAX_PAGES {
        let Ok(messages) = mailin.list_messages(folder.id, page * PAGE, PAGE) else {
            break;
        };
        let done = (messages.len() as u32) < PAGE;
        ids.extend(messages.into_iter().filter(|m| !m.is_seen()).map(|m| m.id));
        if done {
            break;
        }
    }
    ids
}

/// Outcome of saving one attachment in a background batch.
pub(super) enum BatchSave {
    Saved,
    /// The bytes are not cached yet: queue the attachment for download and
    /// save it once it arrives.
    NotDownloaded(AttachmentMeta, Option<PathBuf>),
    /// Display name and the error that stopped the save.
    Failed(String, String),
}

/// Write attachments to `dir` on a background thread.
///
/// Attachments whose bytes are not cached yet are reported as
/// `NotDownloaded` so the caller can queue them for download instead of
/// writing an empty file.
pub(super) fn save_attachments_to_dir(
    mailin: &std::sync::Arc<mailin_core::client::Mailin>,
    message_id: MessageId,
    dir: &std::path::Path,
    attachments: &[AttachmentMeta],
) -> Vec<BatchSave> {
    attachments
        .iter()
        .map(
            |attachment| match mailin.attachment(message_id, &attachment.part_id) {
                Ok(Some(data)) => match data.data {
                    Some(bytes) => match save_attachment_to_dir(dir, attachment, &bytes) {
                        Ok(_) => BatchSave::Saved,
                        Err(error) => BatchSave::Failed(attachment.display_name(), error),
                    },
                    None => BatchSave::NotDownloaded(attachment.clone(), Some(dir.to_path_buf())),
                },
                Ok(None) => BatchSave::NotDownloaded(attachment.clone(), Some(dir.to_path_buf())),
                Err(error) => BatchSave::Failed(attachment.display_name(), error.to_string()),
            },
        )
        .collect()
}

pub(super) fn unique_attachment_path(dir: &std::path::Path, name: &str) -> PathBuf {
    let base = dir.join(name);
    if !base.exists() {
        return base;
    }
    let path = std::path::Path::new(name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = path.extension().and_then(|s| s.to_str());
    for i in 1..10_000u32 {
        let candidate = if let Some(ext) = ext {
            dir.join(format!("{stem} ({i}).{ext}"))
        } else {
            dir.join(format!("{stem} ({i})"))
        };
        if !candidate.exists() {
            return candidate;
        }
    }
    base
}

pub(super) fn save_attachment_to_dir(
    dir: &std::path::Path,
    attachment: &AttachmentMeta,
    data: &[u8],
) -> Result<PathBuf, String> {
    let path = unique_attachment_path(dir, &attachment.display_name());
    std::fs::write(&path, data).map_err(|e| e.to_string())?;
    Ok(path)
}

pub(super) fn save_attachment_dialog(
    window: &gtk::Window,
    toast: &adw::ToastOverlay,
    attachment: &AttachmentMeta,
    data: Vec<u8>,
) {
    let dialog = gtk::FileDialog::builder()
        .title("Save attachment")
        .initial_name(attachment.display_name())
        .build();
    let toast = toast.clone();
    dialog.save(Some(window), None::<&gio::Cancellable>, move |result| {
        let Ok(file) = result else {
            return;
        };
        // Writing the attachment moves up to 50 MB to disk: do it on a
        // worker instead of blocking the UI in the dialog callback.
        background::spawn_result(
            move || {
                file.replace_contents(
                    &data,
                    None::<&str>,
                    false,
                    gio::FileCreateFlags::REPLACE_DESTINATION,
                    None::<&gio::Cancellable>,
                )
                .map_err(|error| error.to_string())
            },
            move |result| match result {
                Ok(Ok(_)) => toast.add_toast(adw::Toast::new("Attachment saved")),
                Ok(Err(error)) => toast.add_toast(adw::Toast::new(&format!(
                    "Could not save the attachment: {error}"
                ))),
                Err(failed) => toast.add_toast(adw::Toast::new(&format!(
                    "Could not save the attachment: {}",
                    failed.message
                ))),
            },
        );
    });
}
