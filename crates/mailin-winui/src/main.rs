//! Mailin WinUI 3 front-end.
//!
//! The Windows client uses the same UI-agnostic `mailin-core` store and engine
//! as the GTK client. This crate composes the WinUI shell from Rust over the
//! generated Windows App SDK projection in `mailin-winui-sys`; there is no C#
//! project and no XAML compiler in the build. The GTK client remains the
//! supported Linux front-end; this binary only builds and runs on Windows.

#[cfg(windows)]
mod account_dialog;
#[cfg(windows)]
mod app;
#[cfg(windows)]
mod background;
#[cfg(windows)]
mod bootstrap;
#[cfg(windows)]
mod compose;
#[cfg(windows)]
mod design_tokens;
#[cfg(windows)]
mod format;
#[cfg(windows)]
mod move_dialog;
#[cfg(windows)]
mod pgp_keys;
#[cfg(windows)]
mod platform;
#[cfg(windows)]
mod preferences;
#[cfg(windows)]
mod recovery;
#[cfg(windows)]
mod ui;
#[cfg(windows)]
mod webview;
#[cfg(windows)]
mod window;

fn main() -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        let paths = mailin_core::Paths::discover().ok();
        if let Some(paths) = &paths {
            if let Err(error) =
                mailin_core::logging::init_logging(paths, "mailin_core=info,mailin_winui=info")
            {
                eprintln!("Mailin: could not initialize the log file: {error}");
            }
            mailin_core::logging::install_panic_hook(paths);
            if let Some(notice) = mailin_core::logging::take_panic_notice(paths) {
                app::set_startup_notice(notice);
            }
        } else {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "mailin_core=info,mailin_winui=info".into()),
                )
                .with_target(false)
                .init();
        }
        // Protocol activation from an unpackaged install launches us with the
        // URL as the first argument (e.g. by the system's mailto handler).
        // Packaged protocol activation goes through AppInstance and is not
        // wired yet.
        for arg in std::env::args().skip(1) {
            if arg.starts_with("mailto:")
                && let Some(draft) = mailin_core::mailto::parse_mailto_uri(&arg)
            {
                window::set_mailto_draft(draft);
                break;
            }
            if arg.starts_with("mailin:") {
                // M4-I/J: deep-link activation payload (message/account open).
                // Runtime handling is scaffolded; wire to window selection on Windows.
                tracing::info!(%arg, "received mailin protocol activation");
                break;
            }
        }
        app::run()
    }

    #[cfg(not(windows))]
    {
        anyhow::bail!("mailin-winui is a Windows front-end; use mailin-gtk on this platform")
    }
}
