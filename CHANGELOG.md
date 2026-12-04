# Changelog

All notable changes to Mailin are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- The message list on both front-ends now fetches the next page automatically
  when you scroll near the bottom; the Load more button remains as an explicit
  fallback. A shared, unit-tested paging helper decides when to fetch.
- `cargo xtask bench-list` seeds 10k and 50k messages and reports page and FTS
  query timings.
- `cargo test -p mailin-core --test engine_it`: engine integration tests
  against a self-contained in-process IMAP server (no Docker). Covers folder
  discovery, header sync, server-side deletion detection, UIDVALIDITY resets,
  incremental import and flag propagation — the sync paths previously had no
  tests against a real server. Runs in CI as a required check.

### Changed

- **GTK front-end: modernised the help and styling paths.** The keyboard
  shortcuts overlay now uses an `AdwDialog` instead of the deprecated
  `GtkShortcutsWindow` (removed in GTK 5), with F1/Ctrl+? and the app-menu item
  routed through one `win.show-help-overlay` action and accelerators rendered as
  readable key names. Added `app.quit` with Ctrl+Q and a Quit item in the app menu; quit
  closes windows gracefully so geometry is saved and dirty composers still get
  the "Save draft?" prompt. The application stylesheet moved from an escaped
  string literal into `crates/mailin-gtk/src/style.css`, using libadwaita's
  `--disabled-opacity` variable instead of the legacy `@disabled_text_color`.
- **GTK header bar:** the secondary controls (search scope, history, manual
  sync) are now shown only at desktop width, since each duplicates an overflow
  menu item. The search history popover anchors to the overflow button when
  its toolbar button is hidden, so the menu item keeps working on laptops.
- The 0.1.0 tag is now treated as a release candidate, not a finished release.
  The remaining checks are tracked in `RELEASE_BLOCKERS.md`.
- Rules, CalDAV sync and Lua plugins are behind an `experimental` Cargo feature,
  disabled in normal builds. Their preference pages are hidden unless the
  front-end is built with the same feature. `cargo xtask check-experimental`
  keeps them compiling in CI.
- OAuth client IDs can now be bundled at build time via
  `MAILIN_GOOGLE_CLIENT_ID` / `MAILIN_MICROSOFT_CLIENT_ID`, with the existing
  bring-your-own flow retained as a fallback. The wizard pre-fills the bundled
  ID when one is present.
- Accepted RUSTSEC exceptions now carry an owner, a tracking location and a
  review date.
- **Shared logic moved into the core.** The reply/reply-all/forward draft
  builders, the account-form validation, the pure formatting helpers
  (`list_time`, `sender_label`, `subject_label`, `one_line`, `file_size`,
  `folder_title`), the PGP signature labels and the UI behaviour constants
  (search limit, page cap, event poll, undo window, autosave cadence,
  attachment limits, responsive breakpoints) used to be copy-pasted into both
  front-ends — the attachment limit three times. They now live in
  `mailin-core` (`prefill`, `account_draft`, `format`, `ui_constants`,
  `SignatureStatus::label`), so the two clients cannot drift on them.
- The WinUI shortcuts help is generated from one table instead of a
  hand-written XAML list that could drift from the registered accelerators.
- The WinUI error banner now aggregates every error of a drain cycle (like
  GTK) instead of showing only the last one.
- The engine's two near-identical command enums (`Command`/`WorkerCommand`)
  are one type carried through to the workers; the eight copy-pasted
  select→act→patch→publish blocks in the rules path are three shared helpers.
- **God-files split (move-only).** `store/mod.rs` (2,545 lines) is a 485-line
  core plus 17 domain modules; `engine.rs` (3,061 lines) is a 616-line core
  plus worker/actions/rules/folders/calendars/outbox modules. The GTK
  `window.rs` (8,027 lines) is now 2,616 lines of construction/state plus
  accounts/folders/messages/reader/compose/events/actions method modules and
  attachment/row-builder helpers; the WinUI `window.rs` (7,511 lines) is
  2,890 lines plus the same method-module split. Methods resolve through the
  type, so no call sites changed; every split is compiler-verified and
  covered by the existing tests.
- The GTK config write on folder selection and the attachment-list read on
  message open run on worker threads instead of the main loop; the bulk-delete
  trash decision is resolved off-thread too.
- **WinUI threading: the port no longer freezes the UI.** The WinUI client had
  reintroduced every freeze the GTK side was engineered to avoid — SQLite/FTS
  queries, keyring reads, PGP decryption and even RSA key generation ran on the
  UI thread. A new `background.rs` (the WinUI counterpart of the GTK helper,
  marshalling results back through the DispatcherQueue) now carries the hot
  paths: account list (keyring per account), message list/search (with
  inflight/pending coalescing and a generation guard, like GTK), reader body
  (body + inline images + trusted-sender keyring check), attachment list, PGP
  decrypt, trusted-sender save, compose send (base64 + PGP + outbox write, via
  `Mailin::queue_outgoing` + `wake_outbox`), draft autosave, PGP key
  generation, and the reply/forward/new-compose entry points (account keyring
  read + body fetch). The remaining small reads (folder list, config
  persistence) are fast single-row queries.

### Removed

- Dead WinUI scaffolding: the computed-then-discarded list diff (and the
  now-unused `list_diff` core module), the write-only `checkboxes_by_id` map,
  the unused `remove_account` wrapper and the `margin_for_popover` stub.

### Fixed

- **Data safety:** bulk Delete now decides "permanent" from each message's
  *source* folder, not the selected view. Deleting a Trash message from the
  unified inbox or search results asked for no confirmation and destroyed it
  server-side; it now confirms on both front-ends. The GTK outbox discard
  gained the confirmation WinUI already had, and the move picker no longer
  offers the virtual Unified Inbox as a destination.
- **Windows reader security:** the Content-Security-Policy is now prepended
  before *any* mail content. Previously it was inserted at the mail's own
  `<head>` tag, so a `<script>` or tracking `<img>` placed before that tag ran
  before the policy existed (scripts are enabled on Windows for the
  find-in-message helper). Mail-authored `<head>`, `http-equiv` metas and
  `<base>` tags are neutralized so they cannot re-declare policy. The reader
  WebView2 is now explicitly initialized (`EnsureCoreWebView2Async`) and
  hardened (dev tools, script dialogs, context menus, host objects, status
  bar, zoom control and built-in error pages disabled). Link opening requires
  a user gesture, so a `<meta http-equiv="refresh">` mail can no longer pop
  the system browser unattended.
- **Windows composer:** the editor is loaded only after the window is
  activated and the WebView2 environment exists; a failed load is surfaced
  instead of silently wedging every later Send/Save. A watchdog abandons a
  content capture that never answers, so the composer can no longer get stuck
  on "Still finishing the previous capture".
- **Windows dead features:** five event registrations discarded their
  `EventRevoker` (which unsubscribes on drop), leaving folder
  create/rename/delete, reset-preferences, every toast button and the undo
  auto-hide timer inert. The revokers are now kept alive. A new
  `cargo xtask check-winui-events` gate (part of `cargo xtask check`) rejects
  discarded event registrations so this cannot regress silently.
- **Windows responsive layout:** `Window.SizeChanged` args were cast to the
  wrong interface (`ISizeChangedEventArgs` instead of
  `WindowSizeChangedEventArgs`), silently yielding width 0 and a permanent
  mobile layout; breakpoints now also divide by the display scale so 200%
  scaling works. The WinUI projection gained the previously empty
  `ICoreWebView2Settings`, `IWindowSizeChangedEventArgs` and `IXamlRoot`
  vtables (they were pulled in as dependencies only, which windows-bindgen
  emits empty).
- **Windows image previews:** `DataWriter.WriteBytes` only buffers; the bytes
  now reach the stream via `StoreAsync` before the bitmap reads it, so
  attachment thumbnails are no longer empty.
- **Non-ASCII folders:** SELECT, UID MOVE and UID COPY now encode mailbox
  names in modified UTF-7 like CREATE/APPEND already did. A folder named
  `Entwürfe` could be created but never opened or moved into on a standard
  server. Covered by wire-level regression tests against an in-process IMAP
  server.
- **Outbox retry:** a user-initiated Retry resets the attempt counter. After
  five automatic failures the old Retry flipped the state but the sender
  never picked the entry up again — a silent no-op.
- **MIME parsing:** the PGP/MIME scan has a depth limit (a crafted message
  with thousands of nested multiparts could overflow the sync worker's
  stack), boundary delimiters are matched per RFC 2046 (line-start, whole
  boundary, close-delimiter aware) instead of naive substring splits, and
  `boundary=` is no longer matched inside `xboundary=`.
- **Deletions by other clients:** unsolicited EXPUNGE/VANISHED responses are
  drained and trigger a deletion-aware full sync; recently-used non-inbox
  folders are refreshed on the full-sync cadence instead of never.
- **Composer sanitizer:** replaced the hand-written character scanner with
  ammonia (html5ever parser + allowlist). The scanner could not model browser
  tree construction (mutation-XSS); the parser is immune by construction.
  `style` attributes are filtered to a formatting-only CSS allowlist (no
  positioning overlays), `data:` URLs are allowed on images but not links.
  Tests now re-parse the output with a real HTML parser and assert on the
  resulting tree, not string absence.
- **CID rewriting:** inline-image substitution is structural (real `<img>`
  `src`/`srcset` spans only) instead of a global string replace that corrupted
  prefix content-ids (`cid:logo` inside `cid:logo2@x`) and substituted into
  script text, comments and unrelated attributes.
- **SMTP OAuth downgrade:** an OAuth2 account with no access token now fails
  in `smtp::send`/`test_connection` instead of falling back to password LOGIN
  (the IMAP side already refused; the engine guard was the only defense).
- **OAuth hardening:** custom-provider endpoints from the environment must be
  https; the callback deadline is enforced across accepted connections; the
  `state` is validated before an `error` response can abort the flow;
  `OAuth2Tokens` Debug output redacts both tokens.
- **STARTTLS:** the server greeting must be `* OK`; `* BYE`/`* PREAUTH` fail
  loudly instead of proceeding into the upgrade.
- **Performance:** thread-root reply counts use one grouped query instead of
  two queries plus a depth recomputation per root (N+1 under the store
  mutex); bulk sync writes, deletion sweeps and flag refreshes run on the
  blocking pool instead of stalling one of the two network runtime workers;
  UID sequence sets compress consecutive runs into ranges (a 10k-message
  bulk op is now `1:10000`, not a ~60KB command line).
- **Search:** LIKE filters escape `%`, `_` and `\` so literal searches are
  not wildcard-expanded.
- **mUTF-7 decoding:** non-canonical base64 pad bits are rejected, so two
  distinct wire names can no longer decode to the same local folder.
- **Retention no longer hides mail.** The retention pass recorded a
  `MAX(uid)` watermark of date-pruned messages and sync refused to re-import
  anything at or below it. UIDs track *arrival* order, not message date: an
  old-dated message APPENDed with a high UID (a Sent copy, an imported
  archive) raised the watermark above newer low-UID messages, which then
  never re-imported — a silent data-hiding failure. Retention now records the
  **exact set of pruned UIDs** per folder (migration 0016) and sync excludes
  only those, so a high-UID prune can never hide newer mail. Covered by a
  store regression test and a sync-filter test.
- **CONDSTORE:** flag-delta fetches use the `CHANGEDSINCE` modifier, closing
  the race where a flag change between SEARCH and FETCH was recorded as
  seen; folders too large for a full flag refresh log a warning instead of
  silently leaving read state stale.
- Feature-gated commands (rules, calendar sync) report an explicit error in
  builds without the `experimental` feature instead of silently succeeding.
- Upgraded `lettre` to 0.11.24 to fix RUSTSEC-2026-0565 (unbounded buffering of
  an SMTP reply), which applied directly to STARTTLS connections.
- Removed the unmaintained `chrono` and `chrono-tz` dependencies
  (RUSTSEC-2026-0543 / 2026-0555). Search date parsing now uses a small local
  civil-date helper; experimental CalDAV parsing uses `jiff`. `cargo deny check`
  is green with no new advisory ignores.
- STARTTLS is now covered by a real, non-ignored integration suite. A
  self-contained in-process IMAP/SMTP server with a test CA rejects
  authentication before the TLS upgrade, so a passing run proves the client
  upgraded rather than falling back to plaintext. The CI job is no longer
  `continue-on-error` and no longer needs GreenMail.
- The composition HTML sanitizer gained an adversarial corpus test covering
  entity/whitespace/comment smuggling, mixed-case handlers, malformed tags and
  active elements. Autoconfig is covered by a regression test proving provider
  suggestions never default to plaintext.

## [0.1.0] - 2026-11-17

The first public release: a native IMAP/SMTP desktop client for Linux (GTK 4 +
libadwaita) and Windows (WinUI 3), sharing one Rust core.

### Added

- **Accounts and sync**: IMAP/SMTP accounts with automatic configuration,
  folder discovery (including SPECIAL-USE roles), incremental sync, IDLE for
  new mail, and CONDSTORE `CHANGEDSINCE` flag deltas with a full-sync fallback.
- **Offline-first storage**: a local SQLite cache for headers and bodies, so
  mail remains readable offline and on the next start.
- **Linux client (GTK 4 / libadwaita)**: three-pane shell, account wizard,
  per-account last-folder and window/split persistence, unified inbox for
  multiple accounts, HTML reader in a sandboxed WebKit view, remote-content
  blocking with per-sender trust, attachments, compose/reply/forward,
  a single Insert menu for templates, contacts, signatures and attachments,
  full-text search, and desktop notifications.
- **Windows client (WinUI 3)**: three-pane shell, account wizard, reader with
  WebView2, attachments, compose, search, a unified inbox for multiple accounts,
  the core event pump, and toast notifications with activation.
- **Mail features**: PGP encryption and signing with a key manager, queueing in
  an outbox with retry, draft auto-save, `mailto:` handling, and
  `src/mailto` composition prefills.
- **Search**: full-text search across the current folder or all mail, with
  per-account search history (delete one query or clear all) and highlighted
  matches in result snippets.
- **Packaging**: Flatpak bundle and desktop metadata for Linux; a
  self-contained zip, an unsigned MSIX, and an Inno Setup installer for
  Windows, with `SHA256SUMS`, build-provenance attestations, and a release
  workflow.
- **Supportability**: a rolling log (`mailin.log`, two files of 5 MB), a panic
  hook with a next-start notice, a "Copy diagnostics" action, a "Back up local
  data…" action, a pre-migration database snapshot, and a recovery window for
  unopenable local data (retry, open the data folder, reset the local cache,
  quit).
- **Accessibility**: keyboard navigation, a shortcuts overlay, focus handling
  in dialogs, screen-reader labels for icon-only buttons, and unread counts
  spelled out.

### Changed

- Preferences apply their changes on save instead of immediately on selection.
- The default message page size is 100 (range 1–1000).
- Theme changes apply without restarting the Linux client.
- Raised the workspace MSRV to 1.95; the child crates now inherit it.

### Fixed

- The account wizard no longer shows the password field and OAuth2 panel at the
  same time.
- A fresh account no longer opens on the virtual Outbox before folders arrive.
- Synchronization preferences now control real behaviour instead of being
  no-ops.
- The virtual Outbox no longer shows a misleading unread badge.
- Actions that need a selected message or account now give feedback instead of
  doing nothing.
- Repository and documentation URLs point at the real project location.
- Permanent deletion now asks for confirmation on every Windows path, including
  Delete in Trash, Ctrl+Delete, the reader and bulk actions, quick actions and
  Empty Trash. Cancelling leaves the messages untouched.
- Recipient autocomplete now works for the 2nd and later recipients on both
  front-ends, including semicolon-separated lists and quoted display names that
  contain commas.
- WinUI preferences now expose quick-action toggles and message defaults, with
  a "Restore message defaults" button; selections persist across restarts.

### Security

- Upgraded bundled SQLite (`libsqlite3-sys`) to 0.39.1 for `RUSTSEC-2026-0459`;
  no advisory ignore was added.

### Known limitations

- **WinUI parity**: the Windows client uses checkbox-based bulk selection
  rather than GTK's multi-select list, and its two-pane reader keeps one
  message open at a time.
- **Windows signing**: the MSIX and installer are unsigned, so SmartScreen
  warns on first run.
- **Narrow windows and accessibility**: the WinUI main window has no enforced
  minimum size; the 640×480 / 200% zoom, keyboard and screen-reader passes are
  manual before RC1.
- **Windows App SDK**: the 1.8 runtime is required; the zip and installer
  include or fetch it.
- **STARTTLS**: no longer a coverage gap. The suite uses a self-contained
  in-process server that refuses authentication before the upgrade, and its
  CI job is now required rather than `continue-on-error`.
- **OAuth2**: Mailin does not ship a shared client ID. To sign in with a
  provider you need a client ID from a registered application (or an
  administrator-supplied `MAILIN_*_CLIENT_ID`); the account wizard says so and
  keeps browser sign-in disabled until one is entered.
- **Not yet available in the UI**: rules, CalDAV/calendar, snooze, virtual
  folders, a plugin marketplace, tray/background-on-close, and macOS.
- **Local search scaling**: pages now load automatically on scroll, but row
  widgets are not recycled; very large folders still create more widgets than
  a fully virtualized list. A committed benchmark (`cargo xtask bench-list`)
  measures the data layer at 10k and 50k messages.

[0.1.0]: https://github.com/ibro-3/mailin/releases/tag/v0.1.0
