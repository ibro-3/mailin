# Release blockers

A tag must not be cut until **every** box below is ticked and dated by a maintainer.
This file exists because v0.1.0 was labelled a release before these checks had been
made. The full rationale and work plan live in the remediation plan.

## Accounts

- [ ] A clean install can add a **Gmail** account on Linux using the built-in client ID,
      with no environment variables and no manual app registration. Date / tester:
- [ ] Same for **Microsoft 365 / Outlook** on Linux. Date / tester:
- [ ] Both flows pass on **Windows**. Date / tester:
- [ ] Google OAuth verification is submitted (or the "unverified app" interstitial is
      explicitly accepted and explained in the wizard). Tracking link:

## Security paths

- [x] `cargo test -p mailin-core --test imap_it_starttls` runs in CI, is not ignored,
      and is a **required** check (no `continue-on-error`). The in-process server
      rejects pre-upgrade authentication. Verified 2026-11-19.
- [x] Each accepted RUSTSEC exception has an owner, a tracking location and a review
      date (2027-02-01) in `deny.toml` and `SECURITY.md`. Still open: open a
      GitHub issue per exception and replace the "RELEASE_BLOCKERS.md" pointer.
- [x] `cargo deny check` is green. Verified 2026-11-19 after fixing three newly
      surfaced advisories (see CHANGELOG): upgraded lettre to 0.11.24 and removed
      the unmaintained chrono/chrono-tz dependencies. No new ignores were added.

## Platforms

- [ ] WinUI has been launched and exercised on real Windows hardware (a Windows 11 VM
      with WebView2 support is acceptable). Screenshots/notes attached.
- [ ] The following were checked on Windows: account wizard, 200% zoom, 640×480 window,
      plain + HTML reader, remote-content prompt, link opening, file dialogs, toast
      activation, keyboard accelerators, delete confirmations, recovery window.
- [ ] Flatpak bundle installs and runs on a clean GNOME session, including the keyring
      prompt, notifications and shortcuts overlay.
- [ ] `docs/ux-audit.md` has no remaining "manual — not available" rows for shipped
      behaviour.

## Performance

- [x] A committed benchmark seeds 10,000 messages and measures page/FTS queries
      (`cargo xtask bench-list`). Data-layer results on the reference machine:
      10k first page 0.3 ms, deep page 0.7 ms, FTS 15 ms; 50k first page
      0.3 ms, deep page 2.5 ms, FTS 75 ms — all under 100 ms. Verified
      2026-11-19. **Still open:** widget realisation time is not measured here
      (needs a display); row recycling is not implemented.

## Documentation and gates

- [x] README and CHANGELOG describe only shipped, tested behaviour, including an
      explicit "verified automatically" vs "needs a device" status block.
- [x] Rules, CalDAV, snooze, virtual folders and plugins are labelled "core API
      present, no UI" in the README.
- [x] `cargo xtask check` is green.
- [x] `cargo xtask check-experimental` is green.
- [x] `cargo check -p mailin-winui --target x86_64-pc-windows-gnu` is green and is a
      required CI job. Verified 2026-11-19.
- [x] `CONTRIBUTING.md` documents the test commands, commit style and the areas
      that need extra care.
- [ ] This file is fully ticked and signed off by: __________  Date: __________
