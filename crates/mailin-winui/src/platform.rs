//! Win32 file dialogs and attachment I/O.
//!
//! WinUI 3 does not expose the common file pickers through the filtered
//! projection, and the WinRT pickers need an `HWND` interop object. The classic
//! `GetOpenFileNameW` / `GetSaveFileNameW` dialogs are enough for choosing
//! attachments and a save location, and they run synchronously on the UI thread
//! just like the GTK file dialogs.

use std::path::{Path, PathBuf};

use anyhow::Context;
use mailin_core::ComposeAttachment;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, GetSaveFileNameW, OFN_ALLOWMULTISELECT, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
    OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows_sys::Win32::UI::Shell::{
    BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW, ILFree, SHBrowseForFolderW,
    SHGetPathFromIDListW, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

/// Maximum size of a single attached file, shared with the GTK client via
/// `mailin_core::ui_constants`; keeps the SQLite outbox and SMTP submission sane.
pub const MAX_ATTACHMENT_BYTES: u64 = mailin_core::ui_constants::MAX_ATTACHMENT_BYTES;

/// Set the window/taskbar icon from the deployed Assets folder (1.4). The
/// installer and MSIX place `Assets\` next to the executable; an unpackaged
/// build without the assets keeps the default icon. Best-effort: a missing
/// icon must never block window creation.
pub fn apply_window_icon(window: &mailin_winui_sys::Window) {
    use windows_core::Interface as _;
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else {
        return;
    };
    let icon = dir.join("Assets").join("Square44x44Logo.ico");
    let Some(icon_path) = icon.to_str() else {
        return;
    };
    if let Ok(app_window) = window
        .cast::<mailin_winui_sys::IWindow2>()
        .and_then(|window| window.AppWindow())
    {
        let _ = app_window.SetIcon(icon_path);
    }
}

/// Extend the window content into the title bar and theme the caption buttons
/// to match the app surface (1.2 / 1.3). `drag_region` becomes the draggable
/// title bar; the system caption buttons (minimize/maximize/close) are drawn
/// over its right edge. Returns the right inset to reserve so toolbar controls
/// never sit under the caption buttons, or `None` when the title bar could not
/// be customized (the caller then keeps the default chrome).
pub fn apply_custom_title_bar(
    window: &mailin_winui_sys::Window,
    drag_region: &mailin_winui_sys::UIElement,
) -> Option<i32> {
    use windows_core::Interface as _;
    let app_window = window
        .cast::<mailin_winui_sys::IWindow2>()
        .ok()
        .and_then(|window| window.AppWindow().ok())?;
    let title_bar = app_window.TitleBar().ok()?;

    theme_title_bar(&title_bar);

    let _ = title_bar.SetExtendsContentIntoTitleBar(true);
    let _ = window.SetTitleBar(drag_region);

    // Reserve the caption-button width on the right of the drag region.
    title_bar.RightInset().ok()
}

/// Paint a title bar's caption buttons from the active palette. Called when the
/// title bar is created and again whenever the theme changes, so the buttons
/// stay readable in light, dark and high contrast.
pub fn theme_title_bar(title_bar: &mailin_winui_sys::AppWindowTitleBar) {
    let colors = crate::design_tokens::tokens().colors;
    let bg = crate::design_tokens::color_from_hex(colors.background);
    let fg = crate::design_tokens::color_from_hex(colors.text);
    let _ = title_bar.SetBackgroundColor(bg);
    let _ = title_bar.SetForegroundColor(fg);
    let _ = title_bar.SetButtonBackgroundColor(bg);
    let _ = title_bar.SetButtonForegroundColor(fg);
    let _ = title_bar.SetButtonInactiveBackgroundColor(bg);
    let _ = title_bar.SetButtonInactiveForegroundColor(fg);
    // Hover/pressed use the accent so the buttons give feedback.
    let accent = crate::design_tokens::color_from_hex(colors.accent);
    let on_accent = crate::design_tokens::color_from_hex(colors.on_accent);
    let _ = title_bar.SetButtonHoverBackgroundColor(accent);
    let _ = title_bar.SetButtonHoverForegroundColor(on_accent);
    let _ = title_bar.SetButtonPressedBackgroundColor(accent);
    let _ = title_bar.SetButtonPressedForegroundColor(on_accent);
}

/// Customized title bars, re-painted whenever the theme changes. The main
/// window lives for the process; secondary windows are removed on close via
/// `untrack_title_bar` keyed by their `ui::keep_alive` id.
static TITLE_BARS: std::sync::Mutex<Vec<(u64, mailin_winui_sys::AppWindowTitleBar)>> =
    std::sync::Mutex::new(Vec::new());

/// Register a customized title bar for re-theming (id 0 = the main window,
/// which lives for the process).
pub fn track_title_bar(id: u64, title_bar: mailin_winui_sys::AppWindowTitleBar) {
    if let Ok(mut bars) = TITLE_BARS.lock() {
        bars.retain(|(key, _)| *key != id);
        bars.push((id, title_bar));
    }
}

/// Drop a closed window's title bar from the re-theming registry.
pub fn untrack_title_bar(id: u64) {
    if let Ok(mut bars) = TITLE_BARS.lock() {
        bars.retain(|(key, _)| *key != id);
    }
}

/// Re-paint every registered title bar from the active palette.
pub fn retheme_title_bars() {
    if let Ok(bars) = TITLE_BARS.lock() {
        for (_, bar) in bars.iter() {
            theme_title_bar(bar);
        }
    }
}

/// Show the common open dialog. Returns an empty list when the user cancels.
pub fn pick_files(title: &str) -> Vec<PathBuf> {
    let mut buffer = vec![0u16; 65_536];
    let filter = wide("All files\0*.*\0\0");
    let title = wide(title);

    let mut dialog: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    dialog.lpstrFilter = filter.as_ptr();
    dialog.lpstrFile = buffer.as_mut_ptr();
    dialog.nMaxFile = buffer.len() as u32;
    dialog.lpstrTitle = title.as_ptr();
    dialog.Flags = OFN_ALLOWMULTISELECT
        | OFN_FILEMUSTEXIST
        | OFN_PATHMUSTEXIST
        | OFN_NOCHANGEDIR
        | OFN_EXPLORER;

    if unsafe { GetOpenFileNameW(&mut dialog) } == 0 {
        return Vec::new();
    }
    parse_multiselect(&buffer)
}

/// Open a URL (http/https/mailto) with the shell association.
///
/// `ShellExecuteW` hands the URI directly to the shell without a `cmd.exe`
/// re-parse, so a crafted URL cannot inject extra command arguments the way
/// `cmd /C start <url>` could. Failures are logged, never ignored.
pub fn open_url(url: &str) {
    let verb = wide("open");
    let target = wide(url);
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW returns a value > 32 on success; anything else is an
    // SE_ERR_* code.
    if result as usize <= 32 {
        tracing::warn!(url = %url, code = result as usize, "ShellExecuteW could not open the URL");
    }
}

/// Open a folder in Explorer. Used by the startup recovery window, where a
/// user may want to inspect or move the database files by hand.
pub fn open_folder(path: &std::path::Path) {
    let verb = wide("explore");
    let target = wide(&path.to_string_lossy());
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as usize <= 32 {
        tracing::warn!(path = %path.display(), code = result as usize, "ShellExecuteW could not open the folder");
    }
}

/// Turn a display name into a file name that is safe to write into a
/// folder: path separators and characters Windows rejects are replaced,
/// and the result is capped in length.
pub fn safe_file_name(name: &str) -> String {
    let mut cleaned = String::with_capacity(name.len());
    for character in name.chars() {
        let replacement = match character {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            control if control.is_control() => '_',
            other => other,
        };
        cleaned.push(replacement);
    }
    let trimmed = cleaned.trim().trim_end_matches('.').to_owned();
    let trimmed = if trimmed.is_empty() {
        "attachment".to_owned()
    } else {
        trimmed
    };
    if trimmed.chars().count() > 120 {
        let mut shortened: String = trimmed.chars().take(120).collect();
        shortened.push('…');
        shortened
    } else {
        trimmed
    }
}

/// Ask the user for a folder. Returns `None` when the dialog is cancelled.
///
/// The classic folder browser is used for the same reason as the file
/// dialogs above: the WinRT pickers need an `HWND` interop object that the
/// filtered projection does not offer. It returns a filesystem directory
/// only, so the caller can save a batch of files into it.
pub fn pick_folder(title: &str) -> Option<PathBuf> {
    let title = wide(title);
    let mut display_name = vec![0u16; 260];

    let mut info: BROWSEINFOW = unsafe { std::mem::zeroed() };
    info.hwndOwner = std::ptr::null_mut();
    info.pidlRoot = std::ptr::null_mut();
    info.pszDisplayName = display_name.as_mut_ptr();
    info.lpszTitle = title.as_ptr();
    info.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE;

    let item = unsafe { SHBrowseForFolderW(&info) };
    if item.is_null() {
        return None;
    }
    let mut path = vec![0u16; 260];
    let ok = unsafe { SHGetPathFromIDListW(item, path.as_mut_ptr()) };
    unsafe { ILFree(item as *const _) };
    if ok == 0 {
        return None;
    }
    let length = path
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(path.len());
    let path = String::from_utf16_lossy(&path[..length]);
    if path.is_empty() {
        return None;
    }
    Some(PathBuf::from(path))
}

/// Copy text to the system clipboard. Returns false when another application
/// holds the clipboard or the allocation fails.
pub fn copy_to_clipboard(text: &str) -> bool {
    let mut units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return false;
        }
        if EmptyClipboard() == 0 {
            let _ = CloseClipboard();
            return false;
        }
        let handle = GlobalAlloc(GMEM_MOVEABLE, units.len() * std::mem::size_of::<u16>());
        if handle.is_null() {
            let _ = CloseClipboard();
            return false;
        }
        let pointer = GlobalLock(handle) as *mut u16;
        if pointer.is_null() {
            let _ = GlobalUnlock(handle);
            let _ = CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(units.as_ptr(), pointer, units.len());
        units.clear();
        let _ = GlobalUnlock(handle);
        let result = SetClipboardData(CF_UNICODETEXT as u32, handle);
        let _ = CloseClipboard();
        !result.is_null()
    }
}

/// Show the common save dialog. Returns `None` when the user cancels.
pub fn save_file(title: &str, suggested_name: &str) -> Option<PathBuf> {
    let mut buffer = vec![0u16; 32_768];
    let name = wide(suggested_name);
    let name_length = name.len().saturating_sub(1).min(buffer.len() - 1);
    buffer[..name_length].copy_from_slice(&name[..name_length]);

    let filter = wide("All files\0*.*\0\0");
    let title = wide(title);

    let mut dialog: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    dialog.lpstrFilter = filter.as_ptr();
    dialog.lpstrFile = buffer.as_mut_ptr();
    dialog.nMaxFile = buffer.len() as u32;
    dialog.lpstrTitle = title.as_ptr();
    dialog.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_EXPLORER;

    if unsafe { GetSaveFileNameW(&mut dialog) } == 0 {
        return None;
    }
    nul_terminated(&buffer).map(PathBuf::from)
}

const OFN_EXPLORER: u32 = 0x0008_0000;

/// Parse the double-NUL buffer returned by a multi-select open dialog.
fn parse_multiselect(buffer: &[u16]) -> Vec<PathBuf> {
    let parts = split_nul(buffer);
    match parts.as_slice() {
        [] => Vec::new(),
        [single] => vec![PathBuf::from(single)],
        [directory, files @ ..] => files
            .iter()
            .map(|file| Path::new(directory).join(file))
            .collect(),
    }
}

/// Split a wide buffer at its first NUL and decode the prefix.
fn nul_terminated(buffer: &[u16]) -> Option<String> {
    let length = buffer.iter().position(|unit| *unit == 0)?;
    Some(String::from_utf16_lossy(&buffer[..length]))
}

/// Split a double-NUL terminated wide buffer into its non-empty segments.
fn split_nul(buffer: &[u16]) -> Vec<String> {
    let mut parts = Vec::new();
    let mut start = 0;
    for (index, unit) in buffer.iter().enumerate() {
        if *unit == 0 {
            if index == start {
                break;
            }
            parts.push(String::from_utf16_lossy(&buffer[start..index]));
            start = index + 1;
        }
    }
    parts
}

/// Read an attached file and guess its MIME type from the extension.
pub fn load_attachment(path: &Path) -> Result<ComposeAttachment, String> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "attachment".to_owned());
    let metadata =
        std::fs::metadata(path).map_err(|error| format!("Could not read {name}: {error}"))?;
    if metadata.len() > MAX_ATTACHMENT_BYTES {
        return Err(format!(
            "{name} is larger than {}",
            file_size(MAX_ATTACHMENT_BYTES)
        ));
    }
    let data = std::fs::read(path).map_err(|error| format!("Could not read {name}: {error}"))?;
    if data.len() as u64 > MAX_ATTACHMENT_BYTES {
        return Err(format!(
            "{name} is larger than {}",
            file_size(MAX_ATTACHMENT_BYTES)
        ));
    }
    Ok(ComposeAttachment::new(name, mime_type(path), data))
}

/// Enable file drag-and-drop on `element` (5.6). Dropped files are loaded as
/// attachments and handed to `on_files` on the UI thread. The extraction runs
/// asynchronously (GetStorageItemsAsync); the callback is marshalled back via
/// the dispatcher queue captured at setup time.
pub fn enable_file_drop(
    element: &mailin_winui_sys::UIElement,
    on_files: impl Fn(Vec<PathBuf>) + 'static,
) -> anyhow::Result<windows_core::EventRevoker> {
    use windows_core::Interface as _;
    // The UI callback is parked in an Rc slot handed across the async boundary
    // as a raw address (same pattern as webview::enqueue_ui_boxed).
    type DropCallbackSlot =
        std::rc::Rc<std::cell::RefCell<Option<std::rc::Rc<dyn Fn(Vec<PathBuf>)>>>>;
    element.SetAllowDrop(true)?;
    let queue = mailin_winui_sys::DispatcherQueue::GetForCurrentThread()
        .context("the UI thread has no dispatcher queue")?;
    let on_files = std::rc::Rc::new(on_files);
    let revoker = element.Drop(move |_, args| {
        let Some(args) = args.as_ref() else {
            return;
        };
        let Ok(data) = args.Data() else {
            return;
        };
        let Ok(view) = data.GetView() else {
            return;
        };
        let Ok(format) = mailin_winui_sys::StandardDataFormats::StorageItems() else {
            return;
        };
        if !view.Contains(&format).unwrap_or(false) {
            return;
        }
        let Ok(operation) = view.GetStorageItemsAsync() else {
            return;
        };
        let queue = queue.clone();
        let on_files = std::rc::Rc::clone(&on_files);
        // The completion runs on a thread-pool thread; only Send data crosses
        // it. The paths are extracted there, then the UI callback is enqueued.
        let slot: DropCallbackSlot = std::rc::Rc::new(std::cell::RefCell::new(Some(on_files)));
        let slot_addr = std::rc::Rc::into_raw(slot) as usize;
        let _ = operation.when(move |result| {
            let paths: Vec<PathBuf> = result
                .map(|items| {
                    let mut paths = Vec::new();
                    for item in items {
                        if let Ok(path) = item.Path() {
                            paths.push(PathBuf::from(path.to_string()));
                        }
                    }
                    paths
                })
                .unwrap_or_default();
            // The handler is Fn (may be called once); take the paths out of a
            // cell so the move happens exactly once.
            let paths = std::cell::RefCell::new(Some(paths));
            // SAFETY: reconstruct the exact Rc leaked above, once, on the UI
            // thread (same pattern as webview::enqueue_ui_boxed).
            let handler = mailin_winui_sys::DispatcherQueueHandler::new(move || {
                let Some(paths) = paths.borrow_mut().take() else {
                    return;
                };
                let slot = unsafe {
                    std::rc::Rc::from_raw(
                        slot_addr
                            as *const std::cell::RefCell<Option<std::rc::Rc<dyn Fn(Vec<PathBuf>)>>>,
                    )
                };
                if let Some(callback) = slot.borrow_mut().take() {
                    callback(paths);
                }
            });
            let _ = queue.TryEnqueue(handler.to_ref());
        });
        let _ = args.SetHandled(true);
    })?;
    Ok(revoker)
}

/// Write attachment bytes to the path chosen by the user.
pub fn save_attachment(path: &Path, data: &[u8]) -> Result<(), String> {
    std::fs::write(path, data).map_err(|error| format!("Could not save the attachment: {error}"))
}

/// Human readable size for the attachment picker's error messages.
fn file_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    let value = bytes as f64;
    if value < KIB {
        format!("{bytes} B")
    } else if value < MIB {
        format!("{:.0} KB", value / KIB)
    } else {
        format!("{:.1} MB", value / MIB)
    }
}

/// A deliberately small extension table. Unknown types fall back to the generic
/// binary type, which is what the SMTP builder expects.
fn mime_type(path: &Path) -> String {
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "txt" | "log" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "csv" => "text/csv",
        "json" => "application/json",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
    .to_owned()
}

/// NUL-terminated UTF-16.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiselect_buffers_are_parsed() {
        let single = wide("C:\\Mail\\note.txt");
        assert_eq!(
            parse_multiselect(&single),
            vec![PathBuf::from("C:\\Mail\\note.txt")]
        );

        let multiple = wide("C:\\Mail\0a.txt\0b.txt\0c.txt\0");
        assert_eq!(
            parse_multiselect(&multiple),
            vec![
                PathBuf::from("C:\\Mail\\a.txt"),
                PathBuf::from("C:\\Mail\\b.txt"),
                PathBuf::from("C:\\Mail\\c.txt"),
            ]
        );
    }

    #[test]
    fn extensions_map_to_mime_types() {
        assert_eq!(mime_type(Path::new("photo.PNG")), "image/png");
        assert_eq!(
            mime_type(Path::new("letter.unknown")),
            "application/octet-stream"
        );
    }
}
