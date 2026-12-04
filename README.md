# Mailin

A native desktop email client with one shared Rust core and two native front-ends:

- **Linux** — GTK 4 + libadwaita
- **Windows** — WinUI 3 (Windows App SDK)

Mailin speaks IMAP and SMTP, keeps a local SQLite cache for offline reading, and
never stores passwords outside the OS keyring.

> **Status:** 0.1.0 release candidate — **not a finished release.** The core
> and Linux client are exercised by automated tests; the Windows client is
> cross-compiled in CI but has not been run on real hardware by the maintainers.
> OAuth2 needs build-supplied client IDs, and the message list does not recycle
> row widgets. See [RELEASE_BLOCKERS.md](RELEASE_BLOCKERS.md) for the remaining
> checks — do not cut a release tag until they are ticked.
>
> **Verified automatically:** core/store/protocol/HTML tests, STARTTLS upgrade
> for IMAP and SMTP against an in-process server, experimental-feature build,
> WinUI Windows-target cross-compile, 10k/50k store benchmark.
> **Needs a device:** Windows runtime rendering (WebView2, dialogs, scaling),
> Flatpak install on a clean GNOME session, and live Gmail/Microsoft sign-in.

## What works

- **Mail**: IMAP/SMTP accounts with auto-configuration, folder discovery,
  incremental sync, IDLE for new mail, CONDSTORE flag deltas, outbox retry,
  drafts and full-text search across the current folder or all mail.
- **Linux**: three-pane GTK 4 / libadwaita window, account wizard, HTML reader
  in a sandboxed WebKit view with remote content blocked by default,
  attachments, compose/reply/forward, templates, contact autocomplete, PGP,
  unified inbox for multiple accounts, desktop notifications, Flatpak package.
- **Windows**: WinUI 3 window, account wizard, WebView2 reader, attachments,
  compose, search, unified inbox, toast notifications and three installable
  artifact types (zip, unsigned MSIX, Inno Setup installer).
- **Both**: OS keyring credentials, offline SQLite cache, accessibility labels
  and keyboard shortcuts, rolling logs and a recovery path for unopenable
  local data. The account wizard has a "Connect with…" menu for one-click
  Google / Microsoft sign-in; the advanced form remains for other providers
  and bring-your-own client IDs.

## Known limitations

- On Windows, bulk selection uses checkboxes instead of GTK's multi-select
  list.
- The Windows MSIX and installer are unsigned: SmartScreen warns on first run.
  Verify the published `SHA256SUMS` and build attestations.
- **Core APIs present, no UI:** rules, CalDAV/calendar sync and Lua plugins
  exist in `mailin-core` but are behind the `experimental` feature and have no
  shipped preferences UI. Snooze and virtual-folder data types exist but are
  not exposed as user features. A plugin marketplace, background-on-close and
  macOS are not implemented. Do not treat any of these as working features.
- The message list fetches one bounded page at a time and loads the next page
  automatically as you scroll. GTK reuses unchanged rows between refreshes;
  Windows still rebuilds them, and neither front-end is fully virtualized, so
  folders with tens of thousands of messages still create more widgets than a
  fully virtualized list. The data layer is not the bottleneck: `cargo xtask
  bench-list` measures a 100-row page at ~0.3 ms (10k) and ~2.5 ms for a deep
  page (50k), with FTS search at ~15 ms / ~75 ms respectively.
- OAuth2 sign-in uses a shared client ID **when the build supplies one** (set
  `MAILIN_GOOGLE_CLIENT_ID` / `MAILIN_MICROSOFT_CLIENT_ID` at build time). The
  source tree contains no hard-coded IDs. Builds without one fall back to a
  bring-your-own client ID: enter it in the wizard or set the corresponding
  environment variable. Yahoo, Fastmail and custom providers always use that
  fallback. A runtime `MAILIN_*_CLIENT_ID` overrides the bundled ID.

## Install

- **Linux**: build or install the Flatpak bundle from a release (see
  [Building](#building) below).
- **Windows**: download the zip, unsigned MSIX or Inno Setup installer from a
  release; see [Windows Installation](#windows-installation-release-artifacts).
  The Windows App SDK 1.8 runtime is required.

Release notes and checksums live on the
[releases page](https://github.com/ibro-3/mailin/releases).

## Layout

```
crates/mailin-core      UI-agnostic core: accounts, store, credentials, sync
crates/mailin-gtk       GTK 4 front-end: shell, wizard, reader (M3–M4)
crates/mailin-winui     WinUI 3 front-end: shell, wizard, reader (M5–M6)
crates/mailin-winui-sys Generated Windows App SDK projection  (M5)
xtask                   repository automation
docs/                   architecture notes
packaging/              Flatpak manifest, desktop metadata and icon
```

## Building

### Linux

```sh
sudo apt install build-essential pkg-config libgtk-4-dev libadwaita-1-dev libwebkitgtk-6.0-dev
cargo build
```

Then start the client:

```sh
cargo run -p mailin-gtk
```

The binary is called `mailin`. The first start shows a welcome page; add an
account with the wizard and folders, message headers and bodies are fetched in
the background. The core alone needs only a Rust toolchain (SQLite is compiled
in through `rusqlite`'s `bundled` feature).

### Optional build features

- **Bundled OAuth client IDs.** Set `MAILIN_GOOGLE_CLIENT_ID` and/or
  `MAILIN_MICROSOFT_CLIENT_ID` in the build environment to enable zero-setup
  browser sign-in for those providers. These are public identifiers; PKCE and a
  loopback redirect keep the flow safe. Without them the wizard asks for a
  client ID instead. A runtime environment variable of the same name wins.
- **Experimental modules.** Rules, CalDAV sync and Lua plugins live in the tree
  but have no shipped UI. They are behind the `experimental` Cargo feature and
  are disabled in normal builds, so their dependencies are not linked. To
  compile and check them:

  ```sh
  cargo xtask check-experimental                 # CI gate
  cargo build --workspace --features experimental
  ```

  Their preference pages are hidden unless the front-end is built with the
  same feature. See `RELEASE_BLOCKERS.md` before treating any of this as a
  shipped feature.

### Flatpak

The manifest lives in `packaging/flatpak/`. Install the builder and the GNOME
runtime once, then build and run the sandboxed app:

```sh
sudo apt install flatpak-builder
flatpak remote-add --if-not-exists flathub https://flathub.org/repo/flathub.flatpakrepo
flatpak install flathub org.gnome.Platform//50 org.gnome.Sdk//50 \
  org.freedesktop.Sdk.Extension.rust-stable//25.08
flatpak-builder --user --install --force-clean \
  packaging/flatpak/build-dir packaging/flatpak/dev.mailin.Mailin.json
flatpak run dev.mailin.Mailin
```

`packaging/flatpak/cargo-sources.json` vendors every crate from `Cargo.lock` for
the offline build. Regenerate it with
[`flatpak-cargo-generator.py`](https://github.com/flatpak/flatpak-builder-tools/tree/master/cargo)
whenever the lockfile changes, and run `appstreamcli validate --no-net` after
editing the metainfo file. CI builds the bundle on every push and pull request.

### Windows

The WinUI front-end is built in CI on `windows-latest` (see
`.github/workflows/ci.yml`). A local Windows checkout needs the MSVC build tools
and the Windows App SDK 1.8 runtime. The core itself builds anywhere.

```powershell
cargo xtask winui-runtime          # download Microsoft.WindowsAppRuntime.Bootstrap.dll
$env:MAILIN_WINDOWSAPPSDK_BOOTSTRAP = "$PWD\target\winui-runtime\Microsoft.WindowsAppRuntime.Bootstrap.dll"
cargo build -p mailin-winui
cargo run -p mailin-winui
```

`cargo xtask winui-runtime` downloads the bootstrapper into
`target/winui-runtime/`; `build.rs` copies it next to `mailin-winui.exe` and
also finds that default path without the environment variable. Install the
runtime from
<https://aka.ms/windowsappsdk/1.8/latest/windowsappruntimeinstall-x64.exe> if
the application reports that it cannot attach the framework package.

The XAML projection is generated, not hand written:

```powershell
cargo xtask winui-bindgen
```

This downloads the pinned App SDK, WebView2 and Windows SDK Contracts metadata
into `target/winui-bindgen/` and rewrites
`crates/mailin-winui-sys/src/bindings.rs` from
`crates/mailin-winui-sys/filter.txt`. Commit both the filter and the generated
file when the projection changes.

### Windows Installation (Release Artifacts)

CI produces three Windows artifacts for each release tag (see `.github/workflows/release.yml`):

1. **Self-contained zip** — `mailin-winui-<version>-x86_64.zip`
   - Contains `mailin-winui.exe`, `Microsoft.WindowsAppRuntime.Bootstrap.dll`, and the Windows App SDK runtime installer
   - Extract anywhere; run the runtime installer once (requires Administrator), then run `mailin-winui.exe`
   - The bootstrap DLL must be next to the executable

2. **Unsigned MSIX** — `mailin-<version>-x86_64.msix`
   - Sideload with `Add-AppxPackage mailin-<version>-x86_64.msix` (PowerShell, requires Administrator)
   - ⚠️ Unsigned packages trigger SmartScreen; click "More info" → "Run anyway"
   - Integrates with Start Menu and Settings → Apps

3. **Inno Setup installer** — `mailin-setup-<version>.exe`
   - Classic installer with Start Menu shortcut, desktop icon option, and uninstaller
   - Runs the Windows App SDK runtime installer automatically if needed
   - Run `mailin-setup-<version>.exe` and follow the wizard

All artifacts include SHA-256 checksums in `SHA256SUMS`.

## Testing

```sh
cargo xtask check                 # fmt + clippy + unit/integration tests
cargo xtask check-experimental    # compile rules/CalDAV/plugins behind the flag
cargo xtask bench-list            # store paging/search at 10k and 50k messages
cargo test -p mailin-core         # just the core
cargo test -p mailin-gtk          # GTK helper logic, no display needed
```

The IMAP/SMTP harness talks to [GreenMail](https://greenmail-mail-test.github.io/greenmail/):

```sh
cargo xtask it-up
cargo test -p mailin-core --test imap_it -- --ignored
cargo xtask it-down
```

These tests are ignored by default so a normal `cargo test` needs no Docker.

The TLS tests run against GreenMail served with a locally generated CA
(`rustls-native-certs` honours `SSL_CERT_FILE`, so no system-store changes
needed):

```sh
cargo xtask it-up-tls                                        # generates target/it-certs/ and starts the server
SSL_CERT_FILE=target/it-certs/ca.crt cargo test -p mailin-core --test imap_it_tls -- --ignored
cargo xtask it-down-tls
```

The STARTTLS suite does **not** need Docker or GreenMail, which cannot speak
STARTTLS ([greenmail#135](https://github.com/greenmail-mail-test/greenmail/issues/135)).
It runs a self-contained in-process IMAP/SMTP server that rejects authentication
until the client has upgraded to TLS with the test CA in
`crates/mailin-core/tests/fixtures/`, so a passing test proves the upgrade
happened. It runs by default and is a required CI check:

```sh
cargo test -p mailin-core --test imap_it_starttls
```

## Where things live

| What | Linux | Windows |
|---|---|---|
| Preferences | `~/.config/mailin/config.toml` | `%APPDATA%\mailin\Mailin\config\config.toml` |
| Database | `~/.local/share/mailin/mailin.db` | `%LOCALAPPDATA%\mailin\Mailin\data\mailin.db` |
| Passwords | Secret Service (GNOME Keyring, KWallet) | Credential Manager |

Set `MAILIN_HOME` to relocate all three directories (used by tests and portable
installs). Accounts and their server settings live in the database; the config
file holds only application preferences and never contains secrets. The database
and config file are created with `0600` permissions on Unix.

## Logging and diagnostics

Both front-ends write a rolling log to `mailin.log` in the data directory above
(with `mailin.log.1` as the previous 5 MB file) and mirror it to stderr. Set
`RUST_LOG` to change verbosity, for example:

```sh
RUST_LOG=mailin_core=debug,mailin=info flatpak run dev.mailin.Mailin
```

If a start fails, the recovery window offers **Retry**, **Open data folder**,
**Reset local cache** (renames the unreadable files rather than deleting them)
and **Quit**. A panic notice is shown on the next start. **Preferences →
Copy diagnostics** copies a redacted report (version, OS, schema version,
settings, account count and the last 100 log lines) to the clipboard; **Back up
local data…** writes a zip with the database and configuration, without
secrets. See [SECURITY.md](SECURITY.md) for what is and is not logged.

## Roadmap

| Milestone | Scope |
|---|---|
| 0 | Workspace, CI, docs ✅ |
| 1 | Config, credentials, SQLite schema, search, outbox ✅ |
| 2 | IMAP/SMTP engine: folder discovery, incremental sync, IDLE, send ✅ |
| 3 | GTK shell: three-pane window, account wizard, reader ✅ |
| 4 | GTK polish: HTML mail, attachments, compose, notifications, Flatpak ✅ |
| 5 | WinUI 3 binding spike: projection, bootstrapping, window, WebView2 ✅ |
| 6 | WinUI front-end parity ✅ |
| 7 | Packaging, hardening, accessibility, performance ✅ |

## Design notes

- The core is synchronous and cheap to call from a UI thread. Network work is
  isolated in worker tasks; front-ends subscribe to a broadcast channel of
  advisory events and re-read the affected rows.
- One SQLite connection behind a mutex, WAL mode, single transaction per sync
  page. Search uses FTS5; the index row id mirrors `messages.id`, so updates and
  deletes stay cheap.
- UIDVALIDITY, CONDSTORE and IDLE handling are designed in `docs/architecture.md`.
- HTML bodies render in a locked-down WebKit view on Linux and WebView2 on
  Windows, using one policy from `mailin-core`: JavaScript, plugins and remote
  content are disabled until the user explicitly loads images for a message.
  Inline `cid:` images become `data:` URLs so they work offline.
- The Flatpak sandbox gets network, Wayland/X11, GPU access, the Secret Service
  and desktop notifications; nothing else is shared with the host.
- The WinUI front-end is plain Rust over a generated, filtered Windows App SDK
  projection. There is no C# project and no `.xaml`; the App SDK framework
  package is attached at startup with `MddBootstrapInitialize2`.

See [`docs/architecture.md`](docs/architecture.md) for the full picture and the
known Windows/WinUI constraints.

## License

Dual licensed under MIT or Apache-2.0, at your option. See
[`LICENSE-MIT`](LICENSE-MIT) and [`LICENSE-APACHE`](LICENSE-APACHE).
