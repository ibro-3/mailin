//! WebKit view for message bodies.
//!
//! The document, Content-Security-Policy, `cid:` rewriting and remote-content
//! detection live in [`mailin_core::html`] so the GTK and WinUI clients render
//! mail identically. This module only adds the WebKit-specific view and its
//! navigation policy.

use gtk::prelude::*;
use libadwaita as adw;
use webkit6::prelude::*;

pub use mailin_core::html::{data_url, document, has_remote_content};

/// WebView background matching the document's `light-dark()` palette. Keep in
/// sync with `mailin_core::html::document()`.
///
/// libadwaita's high-contrast variant keeps the same light/dark palette (it
/// only strengthens borders), so `is_dark()` is the only palette input here.
/// High-contrast *text* is handled by the document's `forced-colors` rules.
pub fn webview_background(manager: &adw::StyleManager) -> gtk::gdk::RGBA {
    palette_background(manager.is_dark())
}

/// Pure form of the palette choice, so the mapping can be tested without a
/// display or a running style manager.
fn palette_background(dark: bool) -> gtk::gdk::RGBA {
    if dark {
        gtk::gdk::RGBA::new(0.117647, 0.117647, 0.117647, 1.0) // #1e1e1e
    } else {
        gtk::gdk::RGBA::new(1.0, 1.0, 1.0, 1.0) // #ffffff
    }
}

/// Paint a WebView's background from the active style scheme and follow
/// dark-mode changes.
///
/// The signal handler holds a weak reference: the style manager is a
/// process-wide singleton, so capturing the view strongly would keep every
/// closed reader and composer alive for the rest of the session.
pub fn follow_color_scheme(view: &webkit6::WebView) {
    let manager = adw::StyleManager::default();
    view.set_background_color(&webview_background(&manager));

    let weak = gtk::glib::WeakRef::new();
    weak.set(Some(view));
    manager.connect_dark_notify(move |manager| {
        if let Some(view) = weak.upgrade() {
            view.set_background_color(&webview_background(manager));
        }
    });
}

/// Follow the GNOME text-scaling factor (Settings → Accessibility → Large
/// Text) so HTML bodies scale like the rest of the desktop. Zoom is text-only:
/// images and layout keep their size. Missing schema (non-GNOME sessions) or
/// an out-of-range value falls back to 1.0.
pub fn follow_text_scaling(view: &webkit6::WebView) {
    // The schema only exists in GNOME sessions; elsewhere keep the default
    // zoom instead of aborting on a missing schema.
    let schema_installed = gtk::gio::SettingsSchemaSource::default()
        .and_then(|source| source.lookup("org.gnome.desktop.interface", true))
        .is_some();
    if !schema_installed {
        return;
    }
    let settings = gtk::gio::Settings::new("org.gnome.desktop.interface");
    let apply = |settings: &gtk::gio::Settings, view: &webkit6::WebView| {
        let factor = settings.double("text-scaling-factor");
        let factor = if factor.is_finite() && factor > 0.0 {
            factor.clamp(0.5, 3.0)
        } else {
            1.0
        };
        view.set_zoom_level(factor);
    };
    if let Some(settings) = webkit6::prelude::WebViewExt::settings(view) {
        settings.set_zoom_text_only(true);
    }
    apply(&settings, view);
    settings.connect_changed(Some("text-scaling-factor"), {
        let view = view.clone();
        move |settings, _| apply(settings, &view)
    });
}

/// Step the reader text zoom by `delta` (e.g. +0.1 / -0.1), clamped to a
/// readable range (R3). Independent of the GNOME text-scaling factor: this is
/// the user's per-session Ctrl+Plus/Minus zoom.
pub fn step_zoom(view: &webkit6::WebView, delta: f64) {
    let next = (view.zoom_level() + delta).clamp(0.5, 3.0);
    view.set_zoom_level(next);
}

/// Reset the reader text zoom to 100%.
pub fn reset_zoom(view: &webkit6::WebView) {
    view.set_zoom_level(1.0);
}

/// Create a WebView locked down for email rendering.
///
/// Links are handed to the desktop instead of navigating the reader.
pub fn new_view() -> webkit6::WebView {
    let settings = webkit6::Settings::new();
    settings.set_enable_javascript(false);
    settings.set_enable_javascript_markup(false);
    settings.set_enable_webgl(false);
    settings.set_enable_media(false);
    settings.set_enable_media_stream(false);
    settings.set_enable_mediasource(false);
    settings.set_enable_html5_database(false);
    settings.set_enable_html5_local_storage(false);
    settings.set_enable_developer_extras(false);
    settings.set_allow_file_access_from_file_urls(false);
    settings.set_allow_universal_access_from_file_urls(false);

    let view = webkit6::WebView::builder()
        .settings(&settings)
        .hexpand(true)
        .vexpand(true)
        .build();
    // Match the document's palette (including high contrast) so the web view
    // does not flash the wrong scheme before load.
    follow_color_scheme(&view);
    // Respect the desktop text-scaling factor (R3).
    follow_text_scaling(&view);

    view.connect_decide_policy(|_, decision, kind| {
        if kind != webkit6::PolicyDecisionType::NavigationAction
            && kind != webkit6::PolicyDecisionType::NewWindowAction
        {
            return false;
        }
        if let Some(navigation) = decision
            .downcast_ref::<webkit6::NavigationPolicyDecision>()
            .and_then(webkit6::NavigationPolicyDecision::navigation_action)
        {
            let user_gesture = navigation.is_user_gesture();
            if let Some(uri) = navigation.request().and_then(|request| request.uri()) {
                let uri = uri.as_str();
                if user_gesture
                    && (uri.starts_with("http://")
                        || uri.starts_with("https://")
                        || uri.starts_with("mailto:"))
                {
                    let _ = gtk::gio::AppInfo::launch_default_for_uri(
                        uri,
                        gtk::gio::AppLaunchContext::NONE,
                    );
                }
            }
        }
        // Never navigate the reader itself; the message stays on screen.
        decision.ignore();
        true
    });

    view
}

#[cfg(test)]
mod tests {
    use super::*;
    use mailin_core::html;

    #[test]
    fn webview_palette_matches_document_scheme() {
        let light = palette_background(false);
        assert_eq!(
            (light.red(), light.green(), light.blue(), light.alpha()),
            (1.0, 1.0, 1.0, 1.0)
        );
        let dark = palette_background(true);
        assert_eq!(
            (dark.red(), dark.green(), dark.blue(), dark.alpha()),
            (0.117647, 0.117647, 0.117647, 1.0)
        );
    }

    #[test]
    fn head_gets_the_policy_and_default_styles() {
        let document = document(
            "<html><head><title>x</title></head><body>hi</body></html>",
            false,
            &[],
        );
        assert!(document.contains("Content-Security-Policy"));
        assert!(document.contains("img-src data: cid:;"));
        assert!(document.contains("<title>x</title>"));
        assert!(
            document.find("Content-Security-Policy").unwrap() < document.find("<title>").unwrap()
        );
        assert!(document.contains("script-src 'nonce-"));
    }

    #[test]
    fn remote_content_is_allowed_only_on_request() {
        let blocked = document("<p>x</p>", false, &[]);
        assert!(blocked.contains("img-src data: cid:;"));
        let allowed = document("<p>x</p>", true, &[]);
        assert!(allowed.contains("img-src data: cid: http: https:;"));
        assert!(allowed.contains("#1e1e1e"));
    }

    #[test]
    fn fragments_are_wrapped_in_a_complete_document() {
        let document = document("<p>Hello</p>", false, &[]);
        assert!(document.starts_with("<!DOCTYPE html><html lang=\"en\"><head>"));
        assert!(document.contains("<body><p>Hello</p></body>"));
    }

    #[test]
    fn cid_images_become_data_urls() {
        let document = document(
            "<img src=\"cid:logo@example.com\"><img src=\"cid:other\">",
            false,
            &[(
                "logo@example.com".into(),
                "data:image/png;base64,AAAA".into(),
            )],
        );
        assert!(document.contains("src=\"data:image/png;base64,AAAA\""));
        assert!(document.contains("src=\"cid:other\""));
    }

    #[test]
    fn remote_resources_are_detected() {
        assert!(has_remote_content(
            "<p><img src=\"https://tracker.example/pixel.png\"></p>"
        ));
        assert!(has_remote_content(
            "<style>body { background: url(http://example.com/x) }</style>"
        ));
        assert!(has_remote_content(
            "<img src=\"//tracker.example/pixel.png\">"
        ));
        assert!(has_remote_content(
            "<style>body { background: url(//example.com/x) }</style>"
        ));
        assert!(!has_remote_content("<p>See https://example.com</p>"));
        assert!(!has_remote_content("<img src=\"cid:logo\">"));
        assert!(!has_remote_content(
            "<a href=\"https://example.com\">link</a>"
        ));
    }

    #[test]
    fn data_urls_are_base64() {
        assert_eq!(
            html::data_url("image/png", b"PNG"),
            "data:image/png;base64,UE5H"
        );
    }
}
