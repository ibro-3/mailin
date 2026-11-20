# Contributing to Mailin

Thanks for helping. Mailin handles mail and credentials, so the bar for changes
is higher than for a typical app: a regression can leak messages or passwords.
This document covers the local workflow and the checks every change must pass.

## Before you start

- Read [RELEASE_BLOCKERS.md](RELEASE_BLOCKERS.md). v0.1.0 is a release
  candidate, not a finished release; feature work is paused until those checks
  are ticked.
- Read [docs/architecture.md](docs/architecture.md) for the core/store/worker
  model and the WinUI binding constraints. Do not add network code to a
  front-end — everything protocol-related belongs in `mailin-core`.

## Setup

```sh
# Linux (GTK)
sudo apt install build-essential pkg-config libgtk-4-dev libadwaita-1-dev libwebkitgtk-6.0-dev
cargo build

# Windows: see README.md -> Building -> Windows. The core builds anywhere.
```

## The checks

Run the same gate CI runs:

```sh
cargo xtask check              # fmt + clippy -D warnings + all tests
cargo xtask check-experimental # compile rules/CalDAV/plugins behind the flag
```

`cargo xtask check` must be green before a pull request is reviewed. Two more
checks matter for specific changes:

```sh
cargo xtask bench-list   # store paging/search at 10k and 50k messages
cargo test -p mailin-core --test imap_it_starttls
```

The STARTTLS suite is self-contained (in-process server, committed test CA) and
runs by default. Do not reintroduce `#[ignore]` or `continue-on-error` for it.

### Server-backed integration tests

```sh
cargo xtask it-up                                                     # GreenMail, plaintext
cargo test -p mailin-core --test imap_it -- --ignored
cargo xtask it-down

cargo xtask it-up-tls                                                 # local CA, implicit TLS
SSL_CERT_FILE=target/it-certs/ca.crt cargo test -p mailin-core --test imap_it_tls -- --ignored
cargo xtask it-down-tls
```

These need Docker and are ignored by default. GreenMail cannot speak STARTTLS;
use the in-process suite above for that path.

### WinUI changes

The WinUI crate only compiles for Windows targets. On Linux you can still
catch compile errors with the GNU cross-target:

```sh
sudo apt install gcc-mingw-w64-x86-64
rustup target add x86_64-pc-windows-gnu
cargo check -p mailin-winui --target x86_64-pc-windows-gnu
```

CI runs this as a required job. It is not a substitute for a runtime pass on a
real Windows machine — see the platform checklist in RELEASE_BLOCKERS.md.

## Commit style

Use conventional commits (`feat:`, `fix:`, `docs:`, `chore:`, `test:`, `refactor:`)
with a short imperative summary and a body explaining *why* when it is not
obvious. Avoid task-queue labels (`A1:`, `Phase 4 U17-U29:`): they make the
history unreadable to anyone who was not in the planning meeting.

## Areas that need extra care

- **HTML and sanitizer changes.** Email is hostile input. Keep the CSP policy
  in `mailin-core::html` intact and add an adversarial test for any new path.
- **Credentials.** Passwords and tokens stay as `SecretString` and never enter
  the database, config file, logs or diagnostics.
- **Store writes.** Keep whole sync pages in a single transaction and preserve
  the FTS row-id invariant.
- **Experimental modules.** If you touch rules/CalDAV/plugins, run
  `cargo xtask check-experimental` — normal builds compile them out.

## Reporting bugs and vulnerabilities

Open a regular issue for bugs. For security issues, follow
[SECURITY.md](SECURITY.md) — do not open a public issue.
