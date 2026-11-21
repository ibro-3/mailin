//! Design token system for WinUI front-end.
//!
//! This module provides semantic design tokens (colors, spacing, typography, radii, shadows)
//! to replace hardcoded values throughout the UI. Tokens can be swapped for high contrast
//! mode or custom themes.
//!
//! Pure color/contrast helpers compile on all targets (M3b-2) so Linux tests can
//! enforce WCAG contrast ratios.

// The token set is a complete palette: not every token is used by the current
// screens, but the palette is the contract the UI is written against.
#![allow(dead_code)]

#[cfg(windows)]
use mailin_winui_sys::FontWeight;

/// Parse `#RRGGBB` into linear-ish sRGB components for contrast math.
pub fn parse_hex(hex: &str) -> Option<(f64, f64, f64)> {
    let h = hex.trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&h[0..2], 16).ok()? as f64 / 255.0;
    let g = u8::from_str_radix(&h[2..4], 16).ok()? as f64 / 255.0;
    let b = u8::from_str_radix(&h[4..6], 16).ok()? as f64 / 255.0;
    Some((r, g, b))
}

/// Parse `#RRGGBB` into an opaque WinUI Color (for title-bar caption buttons).
#[cfg(windows)]
pub fn color_from_hex(hex: &str) -> Option<mailin_winui_sys::Color> {
    let h = hex.trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    Some(mailin_winui_sys::Color {
        a: 255,
        r: u8::from_str_radix(&h[0..2], 16).ok()?,
        g: u8::from_str_radix(&h[2..4], 16).ok()?,
        b: u8::from_str_radix(&h[4..6], 16).ok()?,
    })
}

fn to_linear(c: f64) -> f64 {
    if c <= 0.03928 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

pub fn relative_luminance(hex: &str) -> Option<f64> {
    let (r, g, b) = parse_hex(hex)?;
    Some(0.2126 * to_linear(r) + 0.7152 * to_linear(g) + 0.0722 * to_linear(b))
}

/// WCAG contrast ratio between two colors.
pub fn contrast_ratio(a: &str, b: &str) -> Option<f64> {
    let la = relative_luminance(a)?;
    let lb = relative_luminance(b)?;
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    Some((hi + 0.05) / (lo + 0.05))
}

/// Color tokens — semantic names that work in light and dark themes.
#[derive(Debug, Clone, Copy)]
pub struct Colors {
    pub destructive: &'static str,
    pub subtitle_opacity: f64,
    pub text_muted: &'static str,
    pub accent: &'static str,
    pub success: &'static str,
    pub warning: &'static str,
    pub error: &'static str,
    pub info: &'static str,
    pub on_accent: &'static str,
    /// Window/chrome background and primary text, used to theme the custom
    /// title bar's caption buttons so they match the app surface.
    pub background: &'static str,
    pub text: &'static str,
}

impl Colors {
    pub fn default() -> Self {
        Self {
            destructive: "#C42B1C",
            subtitle_opacity: 0.85,
            text_muted: "#6B6B6B",
            accent: "#0067C0",
            success: "#107C10",
            // #A05A00 passes ~4.6:1 on white (M3b-2); old #CC7700 failed AA.
            warning: "#A05A00",
            error: "#C42B1C",
            info: "#0067C0",
            on_accent: "#FFFFFF",
            background: "#F3F3F3",
            text: "#1C1C1C",
        }
    }

    pub fn dark() -> Self {
        Self {
            destructive: "#FF99A4",
            subtitle_opacity: 0.85,
            text_muted: "#C8C8C8",
            accent: "#4CC2FF",
            success: "#6CCB5F",
            warning: "#FCE100",
            error: "#FF99A4",
            info: "#4CC2FF",
            on_accent: "#000000",
            background: "#202020",
            text: "#EEEEEE",
        }
    }

    pub fn high_contrast() -> Self {
        Self {
            destructive: "#FF0000",
            subtitle_opacity: 1.0,
            text_muted: "#FFFFFF",
            accent: "#1AEBFF",
            success: "#3FF23F",
            warning: "#FFFF00",
            error: "#FF0000",
            info: "#1AEBFF",
            on_accent: "#000000",
            background: "#000000",
            text: "#FFFFFF",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Spacing {
    pub xs: f64,
    pub sm: f64,
    pub md: f64,
    pub lg: f64,
    pub xl: f64,
    pub xxl: f64,
}

impl Spacing {
    pub fn default() -> Self {
        Self {
            xs: 4.0,
            sm: 8.0,
            md: 12.0,
            lg: 16.0,
            xl: 24.0,
            xxl: 32.0,
        }
    }
}

/// Glyphs from the Segoe Fluent Icons font, which ships with Windows 11 and
/// WinUI. Stable private-use code points keep icon-only buttons crisp at any
/// DPI and avoid the emoji rendering that made the first shell look ad hoc.
/// Every glyph has an accessible name supplied by its caller.
pub mod glyph {
    pub const MENU: &str = "\u{E700}"; // List
    pub const COMPOSE: &str = "\u{E70F}"; // Edit
    pub const SYNC: &str = "\u{E72C}"; // Refresh
    pub const SEARCH: &str = "\u{E721}"; // ZoomIn / search
    pub const MORE: &str = "\u{E712}"; // More
    pub const SETTINGS: &str = "\u{E713}"; // Settings
    pub const ADD: &str = "\u{E710}"; // Add
    pub const CHEVRON_DOWN: &str = "\u{E70D}";
    pub const CHEVRON_RIGHT: &str = "\u{E76C}";
    pub const CHEVRON_LEFT: &str = "\u{E76B}";
    pub const STAR: &str = "\u{E734}";
    pub const STAR_FILLED: &str = "\u{E735}";
    pub const REPLY_ALL: &str = "\u{E8C2}";
    pub const MAIL_READ: &str = "\u{E8C3}"; // Read
    pub const MAIL_UNREAD: &str = "\u{E8C4}"; // Unread
    pub const ATTACH: &str = "\u{E723}";
    pub const INBOX: &str = "\u{E8BD}";
    pub const SENT: &str = "\u{E724}";
    pub const FORWARD: &str = "\u{E72A}";
    pub const DRAFTS: &str = "\u{E8A5}"; // Document
    pub const TRASH: &str = "\u{E74D}";
    pub const JUNK: &str = "\u{E733}"; // Blocked
    pub const ARCHIVE: &str = "\u{E7B8}";
    pub const FOLDER: &str = "\u{E8B7}";
    pub const INFO: &str = "\u{E946}";
    pub const KEYBOARD: &str = "\u{E765}";
}

/// Icon font stack. Segoe Fluent Icons ships with Windows 11; the MDL2 font
/// covers the same E7xx code points on Windows 10, so the glyphs still render.
pub const ICON_FONT: &str = "Segoe Fluent Icons, Segoe MDL2 Assets";

#[derive(Debug, Clone, Copy)]
pub struct Typography {
    pub caption_size: f64,
    pub body_size: f64,
    pub subheading_size: f64,
    pub h3_size: f64,
    pub h2_size: f64,
    pub h1_size: f64,
    pub icon_size: f64,
    pub weight_semibold: u16,
    pub weight_bold: u16,
}

impl Typography {
    /// Fluent type ramp: Caption 12, Body 14, BodyStrong/Subtitle 20,
    /// Title 24, TitleLarge 28. There is no 18pt step; section headings use
    /// BodyLarge 16 semibold. Weights follow the ramp: titles semibold (600),
    /// captions regular (400).
    pub fn default() -> Self {
        Self {
            caption_size: 12.0,
            body_size: 14.0,
            subheading_size: 16.0,
            h3_size: 16.0,
            h2_size: 20.0,
            h1_size: 24.0,
            icon_size: 16.0,
            weight_semibold: 600,
            weight_bold: 700,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Radii {
    pub sm: f64,
    pub md: f64,
    pub lg: f64,
}

impl Radii {
    pub fn default() -> Self {
        Self {
            sm: 4.0,
            md: 8.0,
            lg: 12.0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Shadows {
    pub subtle: &'static str,
    pub medium: &'static str,
    pub strong: &'static str,
}

impl Shadows {
    pub fn default() -> Self {
        Self {
            subtle: "0 1px 2px rgba(0,0,0,0.05)",
            medium: "0 4px 8px rgba(0,0,0,0.1)",
            strong: "0 8px 16px rgba(0,0,0,0.15)",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DesignTokens {
    pub colors: Colors,
    pub spacing: Spacing,
    pub typography: Typography,
    pub radii: Radii,
    pub shadows: Shadows,
}

impl DesignTokens {
    pub fn default() -> Self {
        Self {
            colors: Colors::default(),
            spacing: Spacing::default(),
            typography: Typography::default(),
            radii: Radii::default(),
            shadows: Shadows::default(),
        }
    }

    pub fn dark() -> Self {
        Self {
            colors: Colors::dark(),
            ..Self::default()
        }
    }

    pub fn high_contrast() -> Self {
        Self {
            colors: Colors::high_contrast(),
            ..Self::default()
        }
    }

    #[cfg(windows)]
    pub fn solid_brush(&self, hex: &str) -> anyhow::Result<mailin_winui_sys::SolidColorBrush> {
        use windows_core::Interface as _;

        use mailin_winui_sys::XamlReader;
        const XMLNS: &str = "http://schemas.microsoft.com/winfx/2006/xaml/presentation";
        let value = XamlReader::Load(&format!(
            "<SolidColorBrush xmlns=\"{XMLNS}\" Color=\"{hex}\" />"
        ))?;
        value.cast().map_err(Into::into)
    }

    #[cfg(windows)]
    pub fn destructive_brush(&self) -> anyhow::Result<mailin_winui_sys::SolidColorBrush> {
        self.solid_brush(self.colors.destructive)
    }
    #[cfg(windows)]
    pub fn text_muted_brush(&self) -> anyhow::Result<mailin_winui_sys::SolidColorBrush> {
        self.solid_brush(self.colors.text_muted)
    }
    #[cfg(windows)]
    pub fn accent_brush(&self) -> anyhow::Result<mailin_winui_sys::SolidColorBrush> {
        self.solid_brush(self.colors.accent)
    }
    #[cfg(windows)]
    pub fn on_accent_brush(&self) -> anyhow::Result<mailin_winui_sys::SolidColorBrush> {
        self.solid_brush(self.colors.on_accent)
    }
    #[cfg(windows)]
    pub fn success_brush(&self) -> anyhow::Result<mailin_winui_sys::SolidColorBrush> {
        self.solid_brush(self.colors.success)
    }
    #[cfg(windows)]
    pub fn warning_brush(&self) -> anyhow::Result<mailin_winui_sys::SolidColorBrush> {
        self.solid_brush(self.colors.warning)
    }
    #[cfg(windows)]
    pub fn error_brush(&self) -> anyhow::Result<mailin_winui_sys::SolidColorBrush> {
        self.solid_brush(self.colors.error)
    }
    #[cfg(windows)]
    pub fn info_brush(&self) -> anyhow::Result<mailin_winui_sys::SolidColorBrush> {
        self.solid_brush(self.colors.info)
    }
    #[cfg(windows)]
    pub fn semibold_weight(&self) -> FontWeight {
        FontWeight {
            weight: self.typography.weight_semibold,
        }
    }
    #[cfg(windows)]
    pub fn bold_weight(&self) -> FontWeight {
        FontWeight {
            weight: self.typography.weight_bold,
        }
    }
}

#[cfg(windows)]
static TOKENS: std::sync::LazyLock<std::sync::RwLock<DesignTokens>> =
    std::sync::LazyLock::new(|| std::sync::RwLock::new(DesignTokens::default()));

/// Current tokens snapshot (M3b-2: no `static mut`; safe to read from UI thread).
#[cfg(windows)]
pub fn tokens() -> DesignTokens {
    TOKENS.read().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg(windows)]
pub fn set_tokens(new_tokens: DesignTokens) {
    *TOKENS.write().unwrap_or_else(|e| e.into_inner()) = new_tokens;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeMode {
    System,
    Light,
    Dark,
}

impl ThemeMode {
    /// Map the shared configuration theme to the front-end mode.
    pub const fn from_config(theme: mailin_core::Theme) -> Self {
        match theme {
            mailin_core::Theme::System => Self::System,
            mailin_core::Theme::Light => Self::Light,
            mailin_core::Theme::Dark => Self::Dark,
        }
    }

    /// The XAML `RequestedTheme` for this mode. `System` maps to `Default`,
    /// which follows the OS; the token palette resolves it via `ActualTheme`.
    #[cfg(windows)]
    pub const fn element_theme(self) -> mailin_winui_sys::ElementTheme {
        match self {
            Self::System => mailin_winui_sys::ElementTheme::Default,
            Self::Light => mailin_winui_sys::ElementTheme::Light,
            Self::Dark => mailin_winui_sys::ElementTheme::Dark,
        }
    }
}

/// The last mode requested through [`apply_theme`]. Theme-change listeners
/// (OS light/dark switch, high contrast toggle) re-resolve against it.
#[cfg(windows)]
static CURRENT_MODE: std::sync::Mutex<ThemeMode> = std::sync::Mutex::new(ThemeMode::System);

/// The mode the token palette was last resolved for.
#[cfg(windows)]
pub fn current_mode() -> ThemeMode {
    *CURRENT_MODE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Resolve the token palette for a mode. Pure so the System-resolution rules
/// are testable on every platform: high contrast always wins; `System` follows
/// the *actual* OS theme, never a hardcoded light palette.
pub fn resolve_tokens(mode: ThemeMode, system_dark: bool, high_contrast: bool) -> DesignTokens {
    if high_contrast {
        return DesignTokens::high_contrast();
    }
    match mode {
        ThemeMode::Dark => DesignTokens::dark(),
        ThemeMode::Light => DesignTokens::default(),
        ThemeMode::System => {
            if system_dark {
                DesignTokens::dark()
            } else {
                DesignTokens::default()
            }
        }
    }
}

#[cfg(windows)]
pub fn apply_theme(mode: ThemeMode) {
    *CURRENT_MODE.lock().unwrap_or_else(|e| e.into_inner()) = mode;
    // The projection has no factory for `AccessibilitySettings`; the class
    // still has a default constructor, reached through the generic
    // activation factory.
    let high_contrast = mailin_winui_sys::activate::<
        mailin_winui_sys::AccessibilitySettings,
        mailin_winui_sys::IAccessibilitySettings,
    >()
    .map(|settings| settings.HighContrast().unwrap_or(false))
    .unwrap_or(false);

    // System must follow the OS theme. Before any themed root exists there is
    // no ActualTheme to read; assume light and let watch_theme re-resolve as
    // soon as a root is registered (it fires on the first theme evaluation).
    let system_dark = system_theme_is_dark().unwrap_or(false);
    set_tokens(resolve_tokens(mode, system_dark, high_contrast));
}

/// Read the OS theme from a registered themed root, if any.
#[cfg(windows)]
fn system_theme_is_dark() -> Option<bool> {
    let roots = THEME_ROOTS.lock().unwrap_or_else(|e| e.into_inner());
    let (_, root) = roots.last()?;
    Some(root.ActualTheme().ok()? == mailin_winui_sys::ElementTheme::Dark)
}

/// Re-resolve the palette for the current mode (after an OS theme or high
/// contrast change). Controls created afterwards pick up the new tokens;
/// existing custom-brushed controls keep their palette until rebuilt.
#[cfg(windows)]
pub fn refresh_theme() {
    apply_theme(current_mode());
    // Custom title bars capture their caption colors at creation; re-paint them
    // so they follow the new palette too.
    crate::platform::retheme_title_bars();
}

/// Watch the system high-contrast setting for the life of the process.
/// The subscription is deliberately kept forever (one per process).
#[cfg(windows)]
pub fn watch_high_contrast() {
    let Ok(settings) = mailin_winui_sys::activate::<
        mailin_winui_sys::AccessibilitySettings,
        mailin_winui_sys::IAccessibilitySettings,
    >() else {
        tracing::warn!("could not activate AccessibilitySettings for high-contrast tracking");
        return;
    };
    match settings.HighContrastChanged(|_, _| refresh_theme()) {
        Ok(revoker) => std::mem::forget(revoker),
        Err(error) => tracing::warn!(%error, "could not watch high-contrast changes"),
    }
}

/// Themed roots, keyed by the window's `ui::keep_alive` id so `ui::release`
/// can drop them when the window closes. The last entry is the newest window.
#[cfg(windows)]
static THEME_ROOTS: std::sync::Mutex<Vec<(u64, mailin_winui_sys::FrameworkElement)>> =
    std::sync::Mutex::new(Vec::new());

/// Drop a closed window's themed root (called from `ui::release`).
#[cfg(windows)]
pub fn untrack_theme_root(window_id: u64) {
    if let Ok(mut roots) = THEME_ROOTS.lock() {
        roots.retain(|(id, _)| *id != window_id);
    }
}

/// Apply the configured theme to a window root and keep the token palette in
/// step with it: the root's `RequestedTheme` drives system-styled controls,
/// `ActualThemeChanged` re-resolves the custom token palette when the OS
/// theme flips under `System`, and the root is registered so other windows'
/// System resolution can read it. Call once per window, after `SetContent`,
/// with the id returned by `ui::keep_alive`.
#[cfg(windows)]
pub fn theme_root(
    root: &impl windows_core::Interface,
    mode: ThemeMode,
    window_id: u64,
    events: &crate::ui::Revokers,
) {
    let Ok(root) = root.cast::<mailin_winui_sys::FrameworkElement>() else {
        tracing::warn!("could not theme the window root");
        return;
    };
    if let Err(error) = root.SetRequestedTheme(mode.element_theme()) {
        tracing::warn!(%error, "could not set the window theme");
    }
    if let Ok(mut roots) = THEME_ROOTS.lock() {
        roots.retain(|(id, _)| *id != window_id);
        roots.push((window_id, root.clone()));
    }
    // Re-resolve now that a root exists (System may have guessed light).
    refresh_theme();
    let revoker = root.ActualThemeChanged(|_, _| {
        refresh_theme();
    });
    match revoker {
        Ok(revoker) => events.keep(revoker),
        Err(error) => tracing::warn!(%error, "could not watch the window theme"),
    }
}

/// Apply the theme stored in the configuration.
///
/// This has to run before the widgets are built: a control captures its
/// brushes when it is created. Window roots additionally get `RequestedTheme`
/// and an `ActualThemeChanged` watcher through [`theme_root`], so
/// system-styled controls recolor immediately and the token palette follows
/// the OS theme when the user picks System.
#[cfg(windows)]
pub fn apply_config_theme(theme: mailin_core::Theme) {
    apply_theme(ThemeMode::from_config(theme));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_contrast(fg: &str, bg: &str, min: f64, label: &str) {
        let ratio = contrast_ratio(fg, bg).expect(label);
        assert!(
            ratio >= min,
            "{label}: {fg} on {bg} contrast {ratio:.2}:1 < {min}:1"
        );
    }

    #[test]
    fn default_tokens_meet_wcag_aa_for_text() {
        let c = Colors::default();
        let bg = "#FFFFFF";
        // text-like tokens against light background
        assert_contrast(c.text_muted, bg, 4.5, "muted");
        assert_contrast(c.accent, bg, 4.5, "accent");
        assert_contrast(c.destructive, bg, 4.5, "destructive");
        assert_contrast(c.error, bg, 4.5, "error");
        assert_contrast(c.success, bg, 3.0, "success (large/icon)");
        assert_contrast(c.warning, bg, 4.5, "warning");
    }

    #[test]
    fn dark_tokens_meet_wcag_aa_for_text() {
        let c = Colors::dark();
        let bg = "#202020";
        assert_contrast(c.text_muted, bg, 4.5, "dark muted");
        assert_contrast(c.accent, bg, 4.5, "dark accent");
        assert_contrast(c.destructive, bg, 4.5, "dark destructive");
        assert_contrast(c.warning, bg, 4.5, "dark warning");
    }

    #[test]
    fn system_mode_follows_the_actual_os_theme() {
        // The old code resolved System to the light palette unconditionally,
        // which failed contrast on a dark OS background.
        let dark = resolve_tokens(ThemeMode::System, true, false);
        assert_eq!(dark.colors.text_muted, Colors::dark().text_muted);
        let light = resolve_tokens(ThemeMode::System, false, false);
        assert_eq!(light.colors.text_muted, Colors::default().text_muted);
        // Explicit choices ignore the OS theme.
        let forced_light = resolve_tokens(ThemeMode::Light, true, false);
        assert_eq!(forced_light.colors.text_muted, Colors::default().text_muted);
        let forced_dark = resolve_tokens(ThemeMode::Dark, false, false);
        assert_eq!(forced_dark.colors.text_muted, Colors::dark().text_muted);
    }

    #[test]
    fn high_contrast_overrides_every_mode() {
        for mode in [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark] {
            for system_dark in [false, true] {
                let tokens = resolve_tokens(mode, system_dark, true);
                assert_eq!(tokens.colors.text_muted, Colors::high_contrast().text_muted);
            }
        }
    }
}

/// Cross-platform color snapshot for non-Windows compile contexts and tests.
#[cfg(not(windows))]
pub fn tokens() -> DesignTokens {
    DesignTokens::default()
}

#[cfg(not(windows))]
pub fn set_tokens(_new_tokens: DesignTokens) {}
