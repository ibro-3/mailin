# UX/UI audit: GNOME HIG and WinUI 3 / Fluent

Audit date: 2026-11-18. Scope: account add/edit flow, main window, Preferences,
compose and dialogs, on both frontends. Method: static review of the widget
trees and handlers in `crates/mailin-gtk` and `crates/mailin-winui`, checked
against the GNOME Human Interface Guidelines and Microsoft's WinUI 3 / Fluent
design recommendations. Runtime rendering was not available in the audit
environment; items marked **manual** need a device pass on Linux and Windows.

Status values: **fixed** in this pass, **existing** (already correct before this
pass), **deferred** (documented, not changed), **manual** (needs runtime check).

## Summary

The main complaint — "adding an account should be easier; the UI is cluttered
with advanced options" — traced to the account wizard exposing every control
on its first screen: optional display name, provider override, authentication
method, provider password guidance, OAuth2 switch, and a Test Connection button.
Only the address and the credential are needed for the common case, and the
core already detects the provider and prefills the servers from the domain.

Both wizards now use the same information architecture:

1. **Primary screen**: email address, passive summary of the settings that will
   be saved, password, one line of provider guidance (with a one-click OAuth2
   switch where it is required), and a single primary action.
2. **Advanced setup**: one collapsed disclosure holding display name, provider
   override, authentication method, OAuth2 client ID, full IMAP/SMTP settings,
   and connection testing. Everything remains reachable.
3. **After saving**: signature, trusted senders, templates, contacts and poll
   interval stay in Edit Account, not in the add flow.

## GNOME HIG — GTK frontend

| Surface | Guideline | Finding | Status |
|---|---|---|---|
| Add Account | Progressive disclosure; one primary action | First step exposed seven rows. Now only address, server summary and password; the rest is in an `AdwExpanderRow` "Advanced setup". | fixed |
| Add Account | Predictable primary action | The header button used to change label from "Continue" to "Add Account" when a provider was recognized. It is now a stable "Add Account" that validates and saves directly; the server editor opens from the summary's Edit button or the Advanced link. | fixed |
| Add Account | One action per target | The server-summary row was activatable and contained a separate Edit button. It is now a passive row with a single labelled button. | fixed |
| Add Account | Button hierarchy | Test Connection sat in the primary footer; it now lives with the server editor. The primary step keeps Cancel in the header bar next to the suggested action, avoiding a lone footer button. | fixed |
| Add Account | One line of critical guidance, not a form section | Provider password guidance remains a single passive row on the primary path (it is the only way an Outlook user learns password sign-in cannot work); the authentication selector, OAuth2 client ID and server editor are in Advanced. | fixed |
| Add Account | Errors are inline and announced | Error label has `AccessibleRole::Alert`, feedback sits above the action row, and validation now also runs on the primary step. | fixed / existing |
| Edit Account | Separate destructive actions | Remove Account is in a "Danger zone" group, not in the footer between Test and Cancel. | existing |
| Edit Account | Advanced settings belong after save | Signature, HTML signature, trusted senders, templates, contacts and poll interval are Edit-only. | existing |
| Wizard | Subtitle names the current step | `AdwWindowTitle` subtitle changes with the visible page. | existing |
| Shell | Status is not conveyed by colour alone | Sync status changes its icon as well as its colour. | existing |
| Shell | Responsive layout | `AdwOverlaySplitView` breakpoints collapse the three-pane layout instead of clipping it. | existing |
| Shell / Welcome | No mail-only controls before an account exists | `update_account_chrome` hides search, compose, sync, select and sidebar controls on the welcome screen. | existing |
| Preferences | Standard widgets, grouped pages | Six `AdwPreferencesPage`s with `PreferencesGroup`s and `AdwActionRow`/`ComboRow`/`SwitchRow`; no custom-drawn controls. | existing |
| Compose | Inline recipient validation and banners | Highlighted recipients plus a banner, accessible names on icon buttons. | existing |

## WinUI 3 / Fluent — Windows frontend

| Surface | Guideline | Finding | Status |
|---|---|---|---|
| Add Account | Simple forms, progressive disclosure | All fields were in one long scrolling `StackPanel`. Email, password and passive guidance are now primary; display name, provider override, authentication, OAuth2 and server settings moved into a collapsed "Advanced setup" section. Edit mode opens it by default. | fixed |
| Add Account | Secondary vs. primary commands | Test Connection was a primary footer button; it now lives in Advanced setup. The footer keeps Cancel plus a single accent "Add Account" button. | fixed |
| Add Account | Standard dismissal | The custom `Window` had no Escape handling. A `KeyboardAccelerator` on the content root now closes it. | fixed |
| Add Account | Accessible names match the action | Save button was named "Save account" even in Add mode; its automation name now follows the visible label. | fixed |
| Add Account | Placeholders are hints, not labels | `ui::field` stacks a caption and sets `AutomationProperties.LabeledBy`; placeholders remain examples only. | existing |
| Add Account | Status announcements | Error block uses `Assertive` live setting, OAuth status `Polite`. | existing |
| Add Account | Never a blind action | Guidance now shows the detected provider's advice or the conventional hosts guessed for an unknown domain, with a pointer to Advanced setup. | fixed |
| Shell | Adaptive layout | Responsive three-pane/single-pane breakpoints, folder overlay and compact toolbar are wired. | existing |
| Shell | Discoverable secondary surfaces | App menu exposes Settings, Shortcuts and About; mail-only controls are hidden on the welcome screen. | existing |
| Preferences | Fluent settings controls | Preferences use the same caption + control pattern as the wizard rather than `SettingsCard`/`SettingsExpander`. The generated WinUI projection does not include those controls, so this remains a custom pattern. | deferred |
| Dialogs | `ContentDialog` button order/default button | The account wizard is a standalone `Window`, not a `ContentDialog`. Changing that would require extending the binding projection and reworking all handler wiring; the existing window already has correct primary/secondary ordering and Escape handling. | deferred |
| Typography / spacing | Fluent type ramp and 4/8/16/24 spacing | `design_tokens.rs` uses the Fluent spacing steps; type sizes approximate the type ramp. High-contrast and WCAG AA tokens are enforced by tests. | existing / manual |

## Cross-platform and quality gates

| Item | Finding | Status |
|---|---|---|
| Provider data | Both wizards read labels, auth hints, required-OAuth flag and server suggestions from `ProviderPreset` in `mailin-core`, so fixing a provider once fixes both. | existing |
| Error feedback | IMAP/SMTP responses that say an app password is required keep that remedy in the user-facing message instead of collapsing into "check credentials". | fixed |
| Contrast | `crates/mailin-core/tests/wcag_contrast.rs` asserts AA for light, dark and high-contrast token sets; all three pass. | existing |
| Automated tests | `cargo test -p mailin-core` passes (including contrast); `cargo check --workspace` and `cargo check -p mailin-gtk` pass. | existing |
| Keyboard reachability | Advanced controls are hidden, not removed, and remain in the tab order when disclosed. | manual |
| Focus after disclosure | Verify focus lands on the newly revealed first control when Advanced setup opens. | manual |
| WinUI runtime | WinUI modules are `#[cfg(windows)]`; they cannot be compiled or rendered in the Linux audit environment. Verify form order, accelerator and disclosure behaviour on Windows. | manual |

## Deferred follow-ups

1. Revisit `SettingsCard`/`SettingsExpander` and `InfoBar` once the WinUI
   binding projection is extended; they would replace the custom caption rows
   and error text block.
2. Move the per-account poll override out of Edit Account into Preferences →
   Synchronization once every account can inherit the global default cleanly.
3. Add a `NavigationView`-based Settings surface if Preferences keeps growing;
   the current page tabs are adequate at v0.1.0.
4. Add an automated accessibility-tree test for the account dialogs when a
   headless Windows runner is available.
