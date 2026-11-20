//! Shared folder-selection semantics for the front-ends.
//!
//! The virtual Outbox must never be selected just because it is the only
//! row available yet; instead the front-ends keep showing a "syncing"
//! state and select the Inbox as soon as it arrives.

use crate::model::{Folder, FolderId, FolderRole};

/// Resolve which folder row in `folders` should be selected.
///
/// The explicitly selected folder wins when it still exists — including
/// the virtual Outbox when the user opened it deliberately. Otherwise the
/// Inbox is preferred. When neither applies, return `None`: the virtual
/// Outbox is never auto-selected, and the caller shows a "syncing folders"
/// state until a real folder arrives.
pub fn resolve_folder_index(folders: &[Folder], selected_id: Option<FolderId>) -> Option<usize> {
    if let Some(id) = selected_id
        && let Some(index) = folders.iter().position(|folder| folder.id == id)
    {
        return Some(index);
    }
    folders
        .iter()
        .position(|folder| folder.role == FolderRole::Inbox && !folder.id.is_virtual_ui())
}

/// True when `folders` contains at least one real (non-virtual) folder.
pub fn has_real_folder(folders: &[Folder]) -> bool {
    folders.iter().any(|folder| !folder.id.is_virtual_ui())
}

/// Whether a delete of `message_folders` must be confirmed as permanent.
///
/// The engine permanently destroys a message whose *source* folder is Trash
/// (`MoveTarget::Trash` with a Trash source), so the decision must use each
/// message's own folder — never the folder selected in the UI. In the unified
/// inbox or search results the selection spans folders, and a single Trash
/// message in the batch makes the whole delete irreversible.
///
/// `role_of` resolves a folder id to its role; unknown folders resolve to
/// `None` and are treated as non-permanent (the engine moves them to Trash).
pub fn delete_needs_permanent_confirm(
    message_folders: &[FolderId],
    role_of: impl Fn(FolderId) -> Option<FolderRole>,
) -> bool {
    message_folders
        .iter()
        .any(|id| role_of(*id) == Some(FolderRole::Trash))
}

/// True when a folder may be renamed or deleted by the user.
///
/// Virtual UI rows (Unified Inbox, Outbox) and system-role folders (Inbox,
/// Sent, Drafts, Trash, Junk, Archive) are managed by the server or the
/// front-end; only user-created folders (`FolderRole::Other`) are editable.
pub fn folder_is_user_managed(folder: &Folder) -> bool {
    !folder.id.is_virtual_ui() && folder.role == FolderRole::Other
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FolderId, FolderRole};

    fn folder(id: i64, role: FolderRole, name: &str) -> Folder {
        Folder {
            id: FolderId(id),
            account_id: crate::AccountId::new(),
            name: name.to_owned(),
            delimiter: "/".to_owned(),
            role,
            uid_validity: None,
            uid_next: None,
            highest_modseq: None,
            last_synced_at: None,
            subscribed: true,
            message_count: 0,
            unread_count: 0,
        }
    }

    fn outbox() -> Folder {
        folder(FolderId::OUTBOX.0, FolderRole::Other, "Outbox")
    }

    #[test]
    fn empty_list_selects_nothing() {
        assert_eq!(resolve_folder_index(&[], None), None);
        assert!(!has_real_folder(&[]));
    }

    #[test]
    fn virtual_outbox_alone_selects_nothing() {
        let folders = vec![outbox()];
        assert_eq!(resolve_folder_index(&folders, None), None);
        assert!(!has_real_folder(&folders));
    }

    #[test]
    fn inbox_is_preferred_when_nothing_is_selected() {
        let folders = vec![
            outbox(), // would be index 0 without the fix
            folder(1, FolderRole::Inbox, "INBOX"),
            folder(2, FolderRole::Archive, "Archive"),
        ];
        assert_eq!(resolve_folder_index(&folders, None), Some(1));
    }

    #[test]
    fn explicit_outbox_selection_is_honoured() {
        let folders = vec![outbox(), folder(1, FolderRole::Inbox, "INBOX")];
        assert_eq!(
            resolve_folder_index(&folders, Some(FolderId::OUTBOX)),
            Some(0)
        );
    }

    #[test]
    fn stale_selection_falls_back_to_inbox() {
        let folders = vec![folder(1, FolderRole::Inbox, "INBOX"), outbox()];
        assert_eq!(resolve_folder_index(&folders, Some(FolderId(999))), Some(0));
    }

    #[test]
    fn stale_selection_without_inbox_selects_nothing() {
        let folders = vec![folder(1, FolderRole::Archive, "Archive"), outbox()];
        assert_eq!(resolve_folder_index(&folders, Some(FolderId(999))), None);
    }

    #[test]
    fn real_folder_detection_ignores_virtual_rows() {
        assert!(!has_real_folder(&[outbox()]));
        assert!(has_real_folder(&[
            outbox(),
            folder(1, FolderRole::Inbox, "INBOX")
        ]));
    }

    #[test]
    fn delete_in_trash_folder_needs_confirm() {
        let trash = FolderId(7);
        let roles = |id: FolderId| (id == trash).then_some(FolderRole::Trash);
        assert!(delete_needs_permanent_confirm(&[trash], roles));
        assert!(delete_needs_permanent_confirm(&[trash, trash], roles));
    }

    #[test]
    fn mixed_selection_with_one_trash_message_needs_confirm() {
        // Unified inbox / search: the selected view is not Trash, but one
        // message lives in Trash. The engine would destroy it permanently.
        let inbox = FolderId(1);
        let trash = FolderId(7);
        let roles = |id: FolderId| {
            Some(if id == trash {
                FolderRole::Trash
            } else {
                FolderRole::Inbox
            })
        };
        assert!(delete_needs_permanent_confirm(&[inbox, trash], roles));
        assert!(delete_needs_permanent_confirm(&[trash, inbox], roles));
        assert!(!delete_needs_permanent_confirm(&[inbox, inbox], roles));
    }

    #[test]
    fn unknown_folder_does_not_force_confirm() {
        assert!(!delete_needs_permanent_confirm(&[FolderId(99)], |_| None));
        assert!(!delete_needs_permanent_confirm(&[], |_| None));
    }

    #[test]
    fn only_real_other_folders_are_user_managed() {
        assert!(folder_is_user_managed(&folder(
            5,
            FolderRole::Other,
            "Projects"
        )));
        assert!(!folder_is_user_managed(&folder(
            1,
            FolderRole::Inbox,
            "INBOX"
        )));
        assert!(!folder_is_user_managed(&folder(
            7,
            FolderRole::Trash,
            "Trash"
        )));
        assert!(!folder_is_user_managed(&folder(
            FolderId::UNIFIED_INBOX.0,
            FolderRole::Other,
            "Unified Inbox"
        )));
        assert!(!folder_is_user_managed(&outbox()));
    }
}
