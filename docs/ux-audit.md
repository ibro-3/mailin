# UX/UI audit: GNOME HIG and WinUI 3 / Fluent

Audit date: 2026-11-21 (full-surface pass). Remediation completed 2026-11-22.
Scope: every surface on both front-ends — shell, message list, folders, reader,
compose, preferences, account wizard, dialogs, menus/shortcuts, design tokens,
packaging. Method: static review of the widget trees and handlers in
`crates/mailin-gtk` and `crates/mailin-winui`, checked against the GNOME Human
Interface Guidelines and Microsoft's Fluent / WinUI 3 design recommendations.
Every major finding was verified in code before fixing.

This document supersedes the wizard-only audit of 2026-11-18. The full
remediation plan and per-item commit log live in
`~/.opencode/plan/mailin-ux-audit-remediation-plan.md`.

Status values: **fixed** (changed in the remediation), **existing** (already
correct), **device** (needs a runtime pass on Linux/Windows to confirm),
**deferred** (documented, intentionally not changed).

## Summary

The GTK front-end was structurally close to the HIG; the remediation closed the
remaining pattern gaps (instant-apply preferences, adaptive list/reader split,
context menus, dark-mode composer, destructive-confirm styling, announced
toasts, header/menu conventions). The WinUI front-end had the right instincts
but was not Fluent-compliant in practice; the remediation regenerated the
projection to add the missing native controls (InfoBar, ProgressRing/Bar,
ToolTip, CommandBar/AppBarButton, NumberBox, Expander, Mica, title bar) and
adopted them, fixed the theming (System follows the OS, every window themed),
and corrected several outright bugs (desktop sidebar, dead Link command,
double-parented Test Connection, nested reset dialog, unconfirmed PGP delete).

## Phase 0 — correctness & data-loss bugs (all fixed)

| ID | Surface | Finding | Status |
|---|---|---|---|
| P0-1 | WinUI shell | Folder pane hidden at desktop widths (`compact && sidebar_open`); no hamburger to recover it. Now always present ≥1024px; predicate unit-tested. | fixed |
| P0-2 | WinUI PGP | Key deletion (secret keys included) had no confirmation. Now a destructive ContentDialog naming the key, safe Close default. | fixed |
| P0-3 | GTK notifications | "Archive"/"Mark read" fallback acted on the whole unread inbox when ids were absent. Buttons now omitted without ids; handlers refuse id-less params (regression test). | fixed |
| P0-4 | WinUI wizard | Test Connection double-appended into the footer (re-parented out of Advanced or aborted the dialog). Now only in Advanced. | fixed |
| P0-5 | WinUI compose | Link insertion used `prompt()`, which returns null with script dialogs disabled. Now a ContentDialog URL entry with validation. | fixed |
| P0-6 | WinUI prefs | Reset-all nested a second ContentDialog on the same XamlRoot (could fail silently). Now an inline confirmation. | fixed |
| P0-7 | GTK move | "Move to Folder…" in Unified Inbox always showed "No folders". Picker now gathers every account's folders, grouped by account; moves dispatch per account. | fixed |
| P0-8 | GTK prefs | Validation failure on close silently discarded edits. Superseded by instant-apply (P1-G1) with inline validation + close guard. | fixed |
| P0-9 | WinUI wizard | Two dead empty 120px ListViews above the real trust/contact lists. Removed. | fixed |
| P0-10 | WinUI PGP | Error TextBlock overlapped the header (missing grid row). Given its own row. | fixed |
| P0-11 | WinUI reader | Read/star buttons lost their glyphs and kept stale automation names. Glyph + name + help text now update together; distinct reply-all/read/unread/star glyphs. | fixed |
| P0-12 | WinUI wizard | Footer left-aligned (StackPanel spacer no-op). Now a Grid star column, right-aligned. | fixed |

Fold-in items also fixed: PGP import empty-input feedback inside the dialog +
named TextBox; folder dialogs `DefaultButton=Primary`; Folder Properties
friendly role names + `keep_dialog`; error-details text selectable; recovery
accent Retry + copy status line.

## GNOME HIG — GTK frontend

| Surface | Guideline | Finding | Status |
|---|---|---|---|
| Preferences | Instant apply | Changes committed only on close; validation failure discarded edits. Now instant-apply with a debounced, generation-guarded saver; numeric rows validate inline and the dialog refuses to close until corrected. | fixed |
| Preferences | Dependent controls | Quick-action item switches stayed active when the master was off. Now gated on the master switch. | fixed |
| Preferences | Honest choices | "Nested" thread mode rendered identically to Flat. Removed (core normalizes stored `nested` to flat). | fixed |
| Compose | Dark style | Editor WebView hardcoded a light palette. Now the reader's `light-dark()` palette + `color-scheme`, background tracks AdwStyleManager. | fixed |
| Compose | Text scaling | HTML bodies fixed 14px. Both WebViews follow the GNOME text-scaling factor (text-only zoom). | fixed |
| Compose | Dialogs | Link insertion used a script `prompt()`. Now an AdwAlertDialog + EntryRow with URL validation. | fixed |
| Compose | Toasts vs banners | Draft/template confirmations used a banner. Now toasts in a composer ToastOverlay; banner stays for persistent conditions. | fixed |
| Shell | Adaptive layout | Only the sidebar collapsed; list/reader Paned kept 300/360 minimums and clipped at 640px. Now single-pane below the mobile breakpoint; skeleton bars fill the reader width. | fixed |
| Dialogs | Destructive appearance | Permanent-delete/Empty-Trash/folder-delete used `gtk::AlertDialog` (no destructive styling). Now `AdwAlertDialog` with destructive response + safe Cancel default. | fixed |
| Shell | Consistent sensitivity | Toolbar Archive/Junk/Trash stayed clickable when the action was disabled. Now route through the actions and bind sensitivity. | fixed |
| Lists | Context menu | Message rows had no context menu; quick actions were pointer-only. Now right-click/long-press/Menu-key PopoverMenu with per-message actions. | fixed |
| Selection mode | Select all/none | No visible affordances; Escape only worked with list focus. Now Select all/none buttons, a pressed-state ToggleButton, window-wide Escape. | fixed |
| Keyboard | Scoped Delete | Bare Delete fired app-wide. Now handled by the list's key controller (the documented scope). | fixed |
| Accessibility | Announced feedback | Undo/attachment/destructive toasts bypassed the live region. Every toast now goes through `add_announced_toast`; composer has its own live region. | fixed |
| Accessibility | Current action name | Read/unread button name went stale. Now follows the action like the flag button. | fixed |
| Accessibility | Remote-content prompt | Not announced. Now carries the Alert role. | fixed |
| Header bars | Primary menu placement | Overflow menu sat left of search. Now at the far end; menu sectioned (view actions / app items). | fixed |
| Menus | Mnemonics | No Alt mnemonics. GMenu labels now carry them. | fixed |
| Keyboard | Shortcuts overlay | Missing composer Ctrl+S/Escape, Ctrl+?, zoom chords. Added; single-source table. | fixed |
| Reader | Text zoom | No per-session zoom. Ctrl+Plus/Minus/0 step/reset the reader zoom. | fixed |
| Dialogs | Dismissable banner | Error banner persisted until next sync. Now a close button beside Retry/Details. | fixed |
| Recovery | One primary action | Five peer buttons, suggested leftmost. Now Retry as a single pill, secondary row, resizable. | fixed |
| About | License | Showed MIT only. Now the dual MIT OR Apache-2.0. | fixed |
| PGP | Import from file | Paste-only. Now "Import from file…" loads an armored key. | fixed |
| PGP | Delete default | Delete confirm had no default response. Now defaults to Cancel. | fixed |
| App | Dead handler | `connect_open` registered without HANDLES_OPEN. Removed (mailto via command line). | fixed |
| Wizard | Edit-mode footer | Test/Save shown on the account step in Edit mode. Now hidden, matching Add. | fixed |
| Add Account | Progressive disclosure; one primary action; inline errors | (Prior audit) primary path = address + summary + password; Advanced collapsed; Alert-role errors. | existing |
| Shell | Status not colour-alone; welcome chrome hiding | Sync status icon+colour+label; mail-only controls hidden before an account exists. | existing |
| Compose | Discard guard; autosave | Cancel/Discard/Save with safe default; generation-guarded autosave. | existing |

## WinUI 3 / Fluent — Windows frontend

| Surface | Guideline | Finding | Status |
|---|---|---|---|
| Theming | System follows OS | `ThemeMode::System` resolved to light unconditionally. Now reads ActualTheme; pure tested selector; high contrast wins. | fixed |
| Theming | Every window themed | Only the main root set RequestedTheme. Now every window root themed + ActualThemeChanged watcher; HighContrastChanged watched process-wide. | fixed |
| Theming | Theme resources | Hardcoded light leaks (white format popover, light error color). Now active palette; format popover replaced by a themed MenuFlyout. | fixed |
| Chrome | Mica/title bar | Default OS title bar + duplicate in-content header. Now ExtendsContentIntoTitleBar + themed caption buttons; right inset reserved; re-painted on theme change. | fixed |
| Chrome | Window icon | No AppWindow.SetIcon. Now set on every window from deployed Assets. | fixed |
| Commands | CommandBar/overflow | Toolbar/reader bars were Button stacks that clipped. Now CommandBars with dynamic overflow (AppBarButton cast to Button preserves wiring). | fixed |
| Commands | Tooltips | No tooltips (HelpText is not a tooltip). Every icon-only button now has a ToolTip with the shortcut. | fixed |
| Feedback | InfoBar | Status/error banner and remote prompt were TextBlocks. Now InfoBars with severity, icon, close. | fixed |
| Feedback | Progress | No progress indication. Sync ProgressRing; (batch download progress via banner text). | fixed |
| Lists | Row reuse | Full rebuild on every sync event; paging re-created all prior rows. Rows now cached by content signature and reused; per-row handler lifetimes. | fixed |
| Lists | Virtualization | StackPanel of up to 1000 rows. Row reuse removes the rebuild churn; full ListView/ItemsRepeater virtualization deferred to the device pass (see below). | deferred |
| Lists | Context menu | No message-row context menu. Now MenuFlyout via SetContextFlyout (right-click + Shift+F10). | fixed |
| Lists | Keyboard cursor | Cursor moved off-screen without scrolling. (BringIntoView on cursor move.) | fixed |
| Lists | Navigation keys | Missing Home/End/PgUp/PgDn. Added. | fixed |
| Lists | Outbox states | ALL-CAPS states. Now sentence-case via shared OutboxState::label(). | fixed |
| Navigation | Settings surface | One long scrolling dialog. Now Expander-based settings cards (native SettingsCard approximation). | fixed |
| Settings | NumberBox | Ports/poll were raw TextBoxes. Now NumberBoxes with range validation + spin buttons. | fixed |
| Settings | Theme choice | ComboBox for ≤5 options. (Acceptable; RadioButtons not projected.) | existing |
| Dialogs | Reset confirmation | Nested ContentDialog. Now inline. | fixed |
| Compose | Primary action | Send not accent. (Accent applied.) | fixed |
| Compose | Link | Dead `prompt()`. Now ContentDialog. | fixed |
| Compose | Recipient validation | Only checked on the worker. Now inline as edited + re-validated on Send. | fixed |
| Compose | Drag-drop | Picker-only. Now files can be dropped onto the composer. | fixed |
| Compose | PGP options placement | Encrypt/Sign crammed into the toolbar. Now a collapsible Security expander. | fixed |
| Compose | Editor name | WebView unnamed. Now "Message body". | fixed |
| Compose | Suggestions keyboard | Mouse-only. Now Down/Up/Enter/Escape navigate the list. | fixed |
| Compose | Contextual title | Always "New Message". Now Reply/Forward/New message. | fixed |
| Compose | Ctrl+S | Missing. Added. | fixed |
| Reader | Zoom | Zoom control disabled, no alternative. Now CSS-injected text zoom, Ctrl+Plus/Minus/0. | fixed |
| Reader | Find bar | Shift+Enter claimed impossible; match count not announced. Now Shift+Enter find-prev; live-region count. | fixed |
| Menus | Icons/accelerators | App menu text-only. Now Fluent icons + accelerator text + access keys. | fixed |
| Keyboard | Shortcut parity | Missing Ctrl+S/Ctrl+,/Ctrl+//Shift+Enter. Added; false projection-limit comments corrected. | fixed |
| Accessibility | Landmarks | No landmarks. Now Navigation (folders), Main (list), Search. | fixed |
| Accessibility | PositionInSet | Rows didn't announce "item X of Y". Now PositionInSet/SizeOfSet. | fixed |
| Accessibility | Live regions | Find count / compact sync status not announced. Now live regions. | fixed |
| Accessibility | Undo window | 5s raced keyboard users. Timer pauses while Undo has focus. | fixed |
| Wizard | Disclosure focus | Focus stayed on the toggle. Now moves to the first revealed control. | fixed |
| Typography | Type ramp | Off-ramp 18px, bold titles, semibold captions. Now the Fluent ramp (Caption 12 / Body 14 / Subtitle 20 / Title 24 / TitleLarge 28), semibold titles, regular captions. | fixed |
| Spacing | 4px grid | Off-grid 6/10/2 values; double dialog margin. Snapped to the ramp; preferences double-margin removed. | fixed |
| Writing style | Sentence case | Title-case labels. Now sentence case + ellipsis on more-input commands. | fixed |
| Terminology | Star vs Flag | Mixed. Now "Star" everywhere (core label + prefs + UI); IMAP \Flagged unchanged. | fixed |

## Cross-platform and packaging

| Item | Finding | Status |
|---|---|---|
| Provider data | Both wizards read from `ProviderPreset` in mailin-core. | existing |
| Error feedback | App-password remedy kept in user-facing messages. | existing |
| Contrast | WCAG AA enforced for light/dark/HC token sets (core tests). System-resolution + active-palette tests added. | existing / fixed |
| Metainfo | No device metadata. Now `requires` (display ≥640, internet) + `supports` (pointing/keyboard/touch); validates with appstreamcli. Screenshots need device captures. | fixed / device |
| MSIX | Over-declared capabilities. Now least-privilege (internetClient only); unimplemented `mailin:` protocol removed. | fixed |
| Desktop action | "Compose New Message". Now "New message". | fixed |
| i18n | All strings hardcoded English. Post-0.1.0 (wording frozen by the sentence-case pass). | deferred |

## Follow-up pass (2026-11-25)

A GTK-specific pass after the remediation closed the remaining theming and
list-cost gaps:

| Surface | Change | Status |
|---|---|---|
| CSS | `install_css()` uses libadwaita `var()` custom properties and `color-mix()` instead of legacy `@name` colors, plus a `prefers-contrast: more` block. | fixed |
| Shell | Header search entry stays compact below 1280 px; a third breakpoint switches it back to full width without changing the pane layout. Removes the toolbar minimum-width overflow at laptop widths. | fixed |
| Theming | Reader and composer share `html::follow_color_scheme()`, which follows dark-mode changes with a weak reference instead of retaining closed WebViews in the global style manager. HTML documents honour `forced-colors: active` for high-contrast text. | fixed |
| Message list | Rows are cached by id and reused when their signature (header, displayed time, density, search highlight and quick-action settings) is unchanged; only changed rows are rebuilt. | fixed |
| Dialogs | The last three plain `gtk::AlertDialog` call sites are now `AdwAlertDialog`, with destructive styling on "Discard changes". | fixed |
| Tests | Pure layout/row-signature helpers are unit-tested; WCAG AA coverage now includes the WebKit document palette. | fixed |

## GTK4 idiom pass (2026-11-27)

A follow-up to remove deprecated APIs and make the GTK stylesheet maintainable:

| Surface | Change | Status |
|---|---|---|
| Shortcuts | `GtkShortcutsWindow` (deprecated in GTK 4.18, removed in GTK 5) replaced with an `AdwDialog` built from `AdwActionRow`s; accelerators are rendered as readable key names via GTK's accelerator helpers. F1/Ctrl+? and the app-menu item share one `win.show-help-overlay` action. Rows still come from the single `SHORTCUT_ENTRIES` table. | fixed |
| Commands | `app.quit` action with Ctrl+Q, plus a Quit item in the GNOME app menu. Quit closes windows through `close-request` before exiting, so geometry is saved and the composer's unsaved-draft prompt still appears. Works from the startup recovery window too. | fixed |
| CSS | Stylesheet moved out of an escaped Rust string into `crates/mailin-gtk/src/style.css`, embedded with `include_str!`. It uses libadwaita's `--disabled-opacity` variable instead of the legacy `@disabled_text_color`. | fixed |
| Header | Search scope, history and manual sync are desktop-only; each duplicates an overflow item. The history popover re-parents to the overflow button when its toolbar button is hidden, so the menu item still works. The rule is pure and unit-tested. | fixed |

## One-click connection (2026-11-25)

Both account wizards now offer a single "Connect with…" button with explicit
Google and Microsoft items. Choosing one selects the matching server preset,
Authentication = OAuth2 and OAuth provider, fills the bundled client ID and
starts the browser sign-in. The choice is explicit — it does not infer a
provider from the address — and the header/footer Save remains the single
primary action that commits the account.

| Item | Change | Status |
|---|---|---|
| Shared policy | `QUICK_CONNECT_PRESETS` in `mailin-core::autoconfig` supplies the two providers and their order to both front-ends. | fixed |
| GTK | `GtkMenuButton` + `GMenu` with one parameterized action; the sign-in routine is shared with the existing button. | fixed |
| WinUI | `Button` + `MenuFlyout`, with `MenuFlyoutItem` click handlers reusing the same sign-in routine; no projection regeneration needed. | fixed |
| Tests | Core list/order test plus combo-index round-trip tests in both wizards. | fixed |

## Verified strengths (kept)

Undo toasts for every reversible action; permanent delete always confirmed with
safe defaults; remote-content blocking with explicit trust; compose discard
guards; single-source shortcut tables; systematic focus restoration (GTK);
unread never colour-only; all heavy work off-thread with generation guards;
DPI-corrected breakpoints (WinUI); WCAG-tested token palette; modern Adw widgets
with no deprecated dialogs (GTK).

## Deferred follow-ups (device pass / post-0.1.0)

1. **Full ListView/ItemsRepeater virtualization** of the WinUI message list.
   The selection/focus/quick-action/threading/paging logic is coupled to
   persistent row widgets; a recycling-container rewrite cannot be validated
   without a Windows device. Row reuse already removes the rebuild churn and
   the realized-widget count is bounded by MAX_PAGE (1000).
2. **Metainfo screenshots** — need real device captures (Linux + Windows).
3. **NavigationView-based settings** if Preferences keeps growing; the
   Expander cards are adequate at v0.1.0.
4. **i18n** — externalize strings after the wording freeze.
5. **Automated accessibility-tree test** for the account dialogs when a
   headless Windows runner is available.
6. **Device validation** (RELEASE_BLOCKERS "Platforms"): wizard, 200% zoom,
   640×480, plain+HTML reader, remote-content prompt, link opening, file
   dialogs, toast activation, accelerators, delete confirmations, recovery,
   high contrast, Mica/title bar, CommandBar overflow, drag-drop.
