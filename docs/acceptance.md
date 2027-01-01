# Verification and release readiness

This page tracks what has been verified on each published release and what
must be verified on the exact source revision and packages of the next one.
Automated checks use synthetic fixtures. Hardware and installation checks exercise the packaged app. Anything not yet
observed on a real system stays open here and *verify* in the design document.

## Platform status

| Platform | Evidence so far | Checks still open |
| --- | --- | --- |
| macOS arm64 | The workspace and shipping-script suites pass from source. The 0.1.0 release workflow (tag `v0.1.0`, commit `c3e2147`) built, signed with Developer ID, notarized, stapled and verified the disk image and ZIP; hosted CI (`macos-15`) passed on that commit (2026-11-27). | A clean-account Gatekeeper check of the DMG and the ZIP, helper permissions, the live `daemon stop` check, and a signed update, rollback and uninstall of the published package. |
| Windows x64 | The full workspace suite passed natively with MSVC on Windows 11 x64. The uninstall clean-up matcher passes under Windows PowerShell 5.1 and PowerShell 7. Hosted CI (`windows-2025`, MSVC) passed Clippy, the fake/synthetic workspace tests and the release build on the 0.1.0 commit, and the release workflow built and verified the unsigned 0.1.0 ZIP (2026-11-27). | Authenticode, dependency redistribution, and clean-machine capture, playback, login, update, rollback and uninstall checks. |
| Linux x64 and arm64 | The arm64 container suite and bounded desktop tests have run. Hosted x64 and arm64 container CI passed on the 0.1.0 commit, and the release workflow built and verified both 0.1.0 tar.gz archives (2026-11-27). | The supported Ubuntu desktop baseline, package dependencies and permissions, native capture, update, rollback and uninstall checks. |

## Dictation delivery on the next release

- [ ] On macOS, Windows and X11, start in a synthetic editor. Switch fields or tabs
  before paste and again between paste and Return. Check that neither key
  reaches another editor. Include apps that reuse one control across tabs.
  Record how often an unchanged writable editor needs manual paste per app.
- [ ] On Windows, repeat with a rich text editor, a terminal, an elevated app,
  a hosted window, disabled and read-only fields, and a password field.
  A detected password must prevent copying too. Check that a newer
  clipboard owner keeps its contents.
- [ ] On X11, try RightCtrl and the toggle separately in GTK, Qt and
  Chromium. Change fields while holding the toggle. The first observed
  editor must remain the target. Release a modifier first and try auto-repeat.
  With focus hidden, only physical release should allow a retry. Measure
  startup and focus recovery on a large page. Delay UI processing and
  change fields before the first observation. Check the shared 220 ms limit.
  Try a password in an embedded web editor, too. A timeout, stale control,
  incomplete list or detected password must prevent copying. Toggle from
  BroScribe itself and verify manual copy without waiting for focus recovery.
  A complete walk with two unprotected controls sharing focus allows only
  manual paste. Test a Qt Quick field with the GTK theme. A synchronous
  request for formats must get a reply while the new owner withholds text.
  With Klipper history enabled, check for one entry after a manual copy
  and none for private paste. A clipboard manager must not trigger Return.
- [ ] With AT-SPI or XRes unavailable, a read-only field or an editor owned
  by another user, check that X11 offers manual paste for unprotected input.

## Meeting-app speaker identification

The [reader tests](../crates/broscribe-readers/src/rules/conformance.rs)
map synthetic app controls through AX, AT-SPI or UI Automation for each
supported rule on that platform. They replay the resulting journal against
one 12-second remote turn. This checks the evidence and eligibility for
automatic naming, suggestions and Off. It does not measure live accuracy.

- [x] Zoom's banner and active tile identify the same person. Together
  they contribute exactly 12 seconds.
- [x] Webex's speaking marker and Discord's speaking class each give a
  direct cue in their own scene. A muted participant with a speaking marker
  contributes only presence, even with a stale Webex banner.
- [x] Teams, Slack and each supported Meet browser show a single remote
  participant without a speaking cue. Presence alone is eligible only
  for a suggestion. All scenes exclude a configured self alias.
- [ ] *Verify* each rule separately in a consenting test call. Record the
  OS, app or browser version and locale. Check the names and intervals
  with captions on and off, when two people talk at once and when the
  active tile changes late. Check that conflicting cues leave the words
  intact and an unsupported identity open for review. Test visual fallback
  separately from accessibility. Keep call content out of the report.

## Local document context

- [x] The [Privacy switches](../crates/broscribe-app/src/views/settings/privacy.rs)
  and [CLI](../crates/broscribe-cli/tests/integration/config_cli.rs) save independent
  dictation and meeting request preferences. Old profiles start with both off
  regardless of participant tile settings. [MCP](../crates/broscribe-cli/tests/integration/mcp.rs)
  reports both preferences and the unavailable reader without a write option.
- [x] The exclusion picker runs only on request, saves a selected identifier
  for both purposes and forgets the open-app list on leaving Privacy.
  CLI edits preserve unrelated exclusions. MCP cannot list or change them.
- [x] The [synthetic reader tests](../crates/broscribe-platform/src/visual_context/tests.rs)
  cover scope and indicator changes, app exclusions, revocation, protected fields, local OCR
  consent, stalled reads, expired replies and refresh limits. Default and
  shipping builds leave the native document reader off.
- [x] In [synthetic selections](../crates/broscribe-platform/src/visual_context/terms.rs),
  dictation returns only distinct spelling candidates within the size and
  count limits. Recognized credential labels suppress the entire result.
  Filtering a nonempty response never triggers OCR. A pending attempt,
  a new grant or a second picker cannot read twice in one dictation.
- [x] In the [synthetic GPUI panel](../crates/broscribe-app/src/visual_session/tests.rs),
  the accessibility tree shows the selected terms once authorized and an
  empty result for a sample marked as backup codes. Loss of the original
  editor or revocation clears the preview. Only meetings offer Pause.
- [x] The [shortcut and chooser test](../crates/broscribe-app/src/dictation/tests/preview.rs)
  drives the dictation controller with a simulated hotkey and microphone.
  A denied replacement invalidates the previous selection. Global Escape
  yields to the chooser and panel, then returns on dismissal.
  Escape during startup, cancelling Review, a missing indicator, a lost
  editor and denied permission result in zero reads. Only the original
  window is offered. Allow produces one Accessibility read and displays
  two terms. A permission loss observed between frames ends the preview
  even if access returns before the next draw. Dictation keeps listening.
- [x] In a simulated GPUI desktop the dedicated preview window timed out
  without focus, declined a duplicate request, reopened in a fresh window
  and closed when the shortcut ended during startup. Escape at consent
  returned the cancel shortcut without reading. After Allow, Escape closed
  the preview with the microphone still listening. A second request in
  that dictation was refused.
  Losing the editor during a draw and failing to read the selected field
  both left an empty panel before the fix. Both now close the window,
  restore Escape to the running dictation and allow a fresh preview on
  the next shortcut.
- [x] On macOS, a standalone GPUI probe with a synthetic AppKit editor
  declined a different process ID. With the expected ID, the editor
  stayed in front while the nonactivating panel received the keyboard.
  GPUI reported focus and visibility after the native call returned.
  Dispatching Escape inside GPUI closed the panel and the editor
  recovered the keyboard with the same field selected. This probe
  exercised window behavior only.
- [x] On macOS, with a synthetic AppKit editor and GPUI panel, a
  click-through window covered only part of the panel. The editor alone
  still passed the area check. Checking both windows succeeded before
  and after the obstruction and failed while it was present. The panel
  check declined after Escape closed the window. No text was read.
- [x] In the GPUI test host, losing native panel evidence while the GPUI
  layout stayed visible closed the preview and restored Escape. The
  microphone stayed on and the next shortcut could open a new preview.
- [x] In the GPUI test host, a window covering the panel after the terms
  appeared ended access without another input or forced draw. The same
  shortcut could not read again. Losing the panel at consent closed it
  without spending the attempt.
- [x] A standalone GPUI probe sampled the macOS window stack every 200 ms
  with a synthetic AppKit editor. The first sample after a click-through
  window covered part of the panel failed even though the panel kept focus.
  With the editor maximized, the panel blocked the whole window and left
  a separate corner clear for all eleven samples. No document text was read.
- [ ] *Verify* short obstructions between samples, a busy UI, displays with
  different scales and moving between Spaces.
- [x] On macOS, with a synthetic AppKit editor, simulated agent events
  and a private pasteboard, each review read one field once, restored focus
  and kept the original in Recent. Accepting copied the corrected text.
  Closing from the popup, revoking or changing documents with a proposal
  open copied nothing. A document change during processing, unconfirmed
  speech, unrelated words and an automatic stop copied only the original.
  No case requested Paste or Return.
- [x] On macOS, the same eight cases started from the dictation popup
  in a debug build with `--features dictation-preview`. Pressing **Choose
  on-screen text for this dictation** opened the chooser without reading
  either test field. Only **Allow access** led to a read of the original
  field. In the default build, with requests off or with the editor
  excluded, the popup still offered Cancel and neither field was read.
- [ ] *Verify* in an isolated macOS test profile. Build the app, CLI,
  agent and worker together with
  `cargo build -p broscribe-app -p broscribe-cli -p broscribed -p broscribe-worker --features broscribe-app/dictation-preview`.
  Grant Accessibility to this build. In **Settings → Dictation → Popup
  while you speak**, select **Minimal** or **With text**. In **Settings →
  Privacy → On-screen text requests**, allow requests during dictation.
  Start Toggle in a test document, speak, open the chooser and check that Escape
  returns to dictation. Reopen, select the window and area, review the
  request and allow access. Choose **Review when I stop** and stop.
  Confirm that copying the correction requires a separate click.
- [ ] *Verify* the dictation preview with a real microphone, agent, system
  clipboard, keyboard shortcuts, VoiceOver and third-party editors.
  Confirm the displayed terms match the authorized selection and disappear
  on a focus change, interruption or revocation. Check an input with no matches
  and a fresh shortcut after cancellation. Check that the clipboard stays
  untouched, including when a protected field interrupts acquisition.
- [x] [GPUI session tests](../crates/broscribe-app/src/visual_session/tests.rs)
  exercise the consent panel with synthetic selections. They cover the
  accessible scope, keyboard and pointer actions, fresh consent after
  pause, stale actions, ending the capture and loss of the indicator.
- [x] With synthetic audio, the agent reports a different interval on
  resume and none during a pause, after stop or during dictation processing.
  With session events withheld, the GPUI tests block window enumeration
  for the old interval and reject a previous dictation. Meeting snapshots
  without an interval cannot start a choice.
- [ ] *Verify* with the native host and a separate agent process. Delay
  the event stream while pausing and resuming from the CLI, finishing a
  dictation or quitting the agent. Repeat during a delayed document read
  and after its final check but before drawing the preview. Confirm that
  old choices and replies cannot display text or initiate another read.
- [x] Synthetic [window choices](../crates/broscribe-app/src/visual_session/picker.rs)
  keep distinct windows of the same app, skip excluded and ambiguous owners,
  reject a different dictation field and reject an invalid crop. Ending
  access invalidates the open list. Literal dictation and protected or
  unidentified fields cannot open a document picker.
- [x] Opening and closing the language picker before the first microphone
  signal prevents document access. Opening it while listening invalidates
  the current choice. The microphone stays active and the delivery
  target remains available for verification. A synthetic macOS inspection
  rejects a replacement editor permanently, even in the same window.
- [x] In a synthetic file-backed AppKit window with two text views,
  dictation accepted the same editor with hidden input surfaces. Changing
  fields and returning did not revive the selection. A file change, a
  read-only field, a second visible window and a hidden window with the
  same frame blocked access. Meetings still rejected extra surfaces.
- [x] In a standalone macOS test host, the native Accessibility reader
  returned the three expected terms from a synthetic editor containing
  an emoji. It omitted a neighbouring editor. An empty field and a
  recovery-code label produced no terms. Clipping the editor, overflowing
  the window, changing fields or files and disabling edits blocked the
  preview. A text view counting Accessibility string requests received
  one request in the approved area and zero when it moved outside the
  area during the settings check. The shipping host still has no active
  document reader.
- [x] In a synthetic AppKit scroll view with and without a conventional
  scrollbar, the text request excluded the partially visible first and
  last rows. Scrolling after the first preview invalidated it without
  another text request. A fresh grant read the new range. An overlapping
  button or overlay scrollbar blocked the read before any text request.
- [ ] *Verify* overlapping controls and partially hidden text in real
  editors before enabling native reads. Reported ranges can be inaccurate.
- [ ] *Verify* with the native dictation host that the shortcut, chooser
  and final check identify the same editor. Try two fields in one file,
  read-only and secure fields, and a switch away and back. When the
  editor cannot be verified, keep the preview unavailable.
- [x] In a synthetic GPUI window, the [chooser tests](../crates/broscribe-app/src/visual_session/tests.rs)
  select the second window of one app, correct an out-of-bounds area,
  choose the whole window and opt into local image recognition separately.
  The selected area reaches a separate consent prompt. Tab reaches each
  field at standard and largest text sizes. Escape and the platform cancel
  shortcut return focus to the opener. Ending the session or changing
  settings during the metadata check cancels the choice. Review also
  refuses a changed document, a resize, a missing window and a duplicate
  window number in the final list. A covered edge blocks whole-window
  review while a crop outside the obstruction reaches consent.
- [x] The same synthetic chooser reaches consent and then rejects a tab
  change before reading, even when the host and text adapter still report
  the old target. Covering the selected crop before or during either
  accessibility or local OCR stops the attempt or discards its result.
- [x] The [macOS document check](../crates/broscribe-platform-macos/src/windows/document.rs)
  ran off the main thread against a synthetic AppKit window at 2×. The
  same file passed whole-window and region checks. Changing the represented
  file in place ended the selection. Restoring it did not revive the
  selection. Two windows, a moved window and a missing file identifier
  failed. Cancelling a native check midway allowed a fresh check of the
  same file. A file change during the pause blocked it. The preview
  worker also withheld synthetic text after a file switch even when the
  host and text adapter still reported the original selection. GPUI
  declines a row without an inspector for its purpose.
- [ ] *Verify* document identity before enabling the chooser. Try a replaced
  file at the same path, two tabs with the same represented URL, a tab
  switch and immediate return, Accessibility revocation during inspection,
  a reused process ID, display rotation and movement between displays.
  Require independent checks at acquisition. Keep native reads off when
  the app cannot tell documents apart.
- [ ] *Verify* native area checks on macOS, Windows and X11. Move an
  overlapping window behind the target and then one pixel across the
  selected edge. Try a menu, a clipped window, two displays, a scale
  change and a workspace switch. On X11 try panning, a logical monitor
  without an output, an unplugged display, a shaped window and a second
  output translated over the first despite disjoint origins. On Windows
  check the worker's DPI awareness, maximized and snapped windows and an
  empty window above the target. Try a transparent overlay on each system.
  On macOS also check a rotated display, a zero-size window, Dock
  magnification and auto-hide, a side Dock, full-screen Spaces and Mission
  Control. Check that the full-display Dock exception fails without a
  reserved edge. Even with a small inset, reveal the hidden Dock over
  a corner between sample points and check that no read can follow.
  On the 2× Mac with the full window stack, both main and worker probes
  accepted touching edges and rejected a one-pixel overlap from a window
  that ignored clicks. A window crossing the bottom Dock strip failed
  whole-window review. Its crop above the strip passed.
- [ ] *Verify* native lists with two synthetic windows per app on macOS,
  Windows and X11. Check owner spelling against exclusions and the original
  shortcut target. Confirm that shared ApplicationFrameHost frames and X11
  clients without a local XRes PID are skipped, and that excluding an X11
  app by class still works without XRes. Minimize or hide a window during
  area selection. Check that Review refuses it and that the exclusion list
  keeps the app. Repeat on another Space or virtual desktop where supported.
  Close and reopen a window while choosing an area. Check that the chooser
  requires fresh document evidence even if the system reuses a window ID.
- [x] With synthetic events, the [recording client](../crates/broscribe-app/src/daemon.rs)
  invalidates old selections on pause, stop, active discard, missed updates,
  disconnection, recording replacement, conflicting state or library change. [Dictation tests](../crates/broscribe-app/src/dictation/tests.rs)
  cover the listening interval for shortcuts and exclude temporary and test
  sessions. Ending capture during a read prevents a follow-up OCR request.
- [x] The [settings check](../crates/broscribe-app/src/visual_session/policy.rs) binds
  synthetic selections to a fresh read and a live capture. Tests cover a
  missing watch, deleted, invalid and older files, overlapping settings
  edits, a delayed picker and expiry before GPUI handles a file notification.
  The panel clears on expiry and the worker skips any subsequent OCR read.
- [x] Two private [macOS notification centers](../crates/broscribe-platform-macos/src/desktop.rs)
  deliver synthetic workspace events (app activation and deactivation,
  sleep, wake, session, Spaces and power) and display changes on their
  respective centers only while subscribed. In an isolated process,
  synthetic activation, deactivation and display events on the real
  centers produced 48 callbacks across 16 subscriptions, none after
  removal or failed readiness. [App tests](../crates/broscribe-app/src/visual_session/tests.rs)
  interrupt a preview before GPUI processes the event, keep the recording
  active and reject overlapping window checks. A result waiting for the
  UI at the three-second deadline is discarded. A late callback cannot
  end the next selection.
- [x] The [picker tests](../crates/broscribe-app/src/daemon.rs) hold back
  registration, drop the reply, deliver it after an interruption and
  let the deadline pass. Only a live, timely registration can proceed.
  An isolated D-Bus service exercised the [logind observer](../crates/broscribe-platform-linux/src/interruptions.rs)
  with simulated session changes, sleep, service loss and an already locked
  session. An event for another session left the choice intact. Sixteen
  immediate replacements on the same source completed in succession.
- [x] A visible GPUI window loses activation with a chooser open or
  a preview pending. Both are dismissed. The inactive window refuses
  consent and regaining focus does not resume a pending preview.
- [x] In an isolated macOS app with one file window and two buttons,
  changing the focused button invalidated the selection before the main
  loop processed the event. Returning to the original button did not
  restore it. Both changes delivered notifications. Pausing just
  after either focus sample could not hide an observed change.
  With the same button focused, pausing at either point still allowed
  revalidation after fresh consent. A synthetic event
  posted before attachment arrived after attachment. Across 16 further
  subscriptions, synthetic window and control events arrived only while
  attached. GPUI tests decline a failed attachment and cancel on a
  focus change during attachment. The observer remains attached
  during preview and is released on expiry even with a stale selection.
- [x] An isolated AppKit window reported a secure role, secure subrole
  or protected parent without changing the focused button. All three
  blocked initial selection and ended existing selections. Pausing just
  after either sample did not hide protection on the button or its parent.
  An ordinary button with an absent subrole passed. A changed parent,
  even in the same window, ended the selection. A chain exceeding the
  16-control bound was declined.
- [x] An isolated AppKit window kept a button focused while an empty
  `NSSecureTextField` appeared in a separate group, inside another
  group or after 40 buttons. All three blocked initial selection and
  invalidated an existing selection even after the field disappeared.
  An ordinary text field, a label and 40 buttons passed. A group with
  300 buttons failed. A simulated secure subrole on an unfocused
  control ended the selection even with a pause pending after either
  inspection. With the control unchanged, a pause allowed revalidation.
- [ ] *Verify* secure fields in other apps and Secure Event Input
  transitions. Include a password manager overlay and protected
  controls outside the selected area. Confirm that
  no values or pixels are read before the independent area check.
- [ ] *Verify* real app and display changes while the worker is busy.
  Switch apps and back, then change the display configuration and
  restore it between checks. Try a click that activates the app and
  opens the chooser, tab switches within the target app, delayed or
  missing notifications and a nonactivating panel. Keep native reads
  off until independent checks of focus and protected content pass.
- [ ] *Verify* Windows session registration and power broadcasts on a real
  desktop, including the first display report, display off and on, and
  Modern Standby. Check Linux session discovery with both a desktop
  launcher and a terminal, including missing logind and loss of the system
  bus. User services without a session for their PID are declined.
  Resolve that limitation before enabling document choices.
- [ ] *Verify* on real desktops that locking, sleeping and switching users
  cancel pending choices and previews. Include delayed notifications,
  return to the same desktop and a stalled window inspector. Verify an
  independent check of lock state before any document access.
- [x] With watcher notifications withheld, disabling requests through the
  same settings update used by the CLI before or during window enumeration
  prevents delivery of the list. A replacement with identical bytes expires
  the old settings snapshot. The selection stays expired after settings
  are restored. With a missed change to the other purpose, the picker
  declines once, schedules a settings reload and allows a fresh request.
  Synthetic changes during inspection or reading veto both accessibility
  and OCR results.
- [x] Synthetic preview tests cover a crop covered after acquisition,
  protected content discovered on the final OCR check, stale approvals
  and the original delivery deadline. Showing a dictation result again
  checks for missed settings changes without reading content again.
  Rechecking a preview preserves the meeting refresh interval. Losing
  the GPUI indicator with a check pending clears the panel.
- [ ] *Verify* native preference changes during watcher delays or interruption.
  Change exclusions from the CLI while a read is pending and confirm that
  restoring the old file never restores a grant. Include a completed reply
  waiting for the UI, an idle preview and an edit during native acquisition.
  Measure the three-second deadline and the 250 ms budget from the start
  of the final check to display. Check events in that last interval and
  verify the host clears the previous display while awaiting approval.
- [ ] *Verify* open-app identifiers with synthetic windows on macOS, Windows
  and X11. Check that the picker skips titles, that two windows with the
  same identifier have one entry and that saved exclusions are editable
  without a running app or a working picker, including on Wayland. Check
  macOS helpers, shared Windows hosts and X11 windows without a PID.
  A shared host exclusion should cover all apps with that identifier.
- [ ] Before enabling each native adapter, *verify* isolation with synthetic
  windows on macOS, Windows, X11 and Wayland. Switch tabs, move between
  displays with different scales, obscure the selection and minimize the
  window. Reject uncertain targets without reading a larger area.
- [ ] *Verify* that disabling requests for the active purpose, changing
  profiles, pause, exclusion, screen lock, permission loss and closing
  the accessible indicator clear the preview and invalidate pending work.
  Return to the same window and require fresh consent. Stall the reader
  during recording and check that both audio tracks continue.

## Release 0.1.0 (published 2026-11-28)

- [x] Every [CI lane](release.md#continuous-integration) passed on the release commit (`c3e2147`).
- [x] The release workflow produced and verified every archive, checksum and provenance file and the notarized macOS disk image, and the signed update envelope verified with the compiled release key.
- Envelope refresh: not run for 0.1.0; 0.2.0 replaced it as the latest release first, and the refresh only renews the latest one.

The native checks below were not completed before 0.1.0 was published. They
carried over to 0.2.0.

## Release 0.2.0 (published 2026-11-28)

The first release that existing installations receive through the updater, so
the update checks run from an installed 0.1.0.

- [x] Every [CI lane](release.md#continuous-integration) passed on the release commit (`5eed8f1`), and a manual release dry run passed on all four platforms.
- [x] The release workflow produced and verified every archive, checksum and provenance file and the notarized macOS disk image (build 300000007), and the signed update envelope verified with the compiled release key.
- [x] The envelope refresh workflow ran once by hand after publication and replaced the envelope with new dates and the same build.
- The signed 0.1.0 → 0.2.0 update replaced the macOS app, but launchd restarted the 0.1.0 agent from the rollback copy (2026-11-29). Updating the registration from the installed 0.2.0 CLI under the durable admission and moving the empty legacy updater lock out of staging let confirmation complete. The 0.2.0 agent ran from the installed bundle and the recording control was enabled again.
- [ ] The envelope refresh workflow ran on its schedule.
- [ ] Each final archive installed and ran on a clean instance of its supported OS.
- [ ] On macOS, the notarized DMG downloaded in Safari, dragged to Applications in Finder, ejected and opened from Applications as a standard user passed Gatekeeper without translocation, and running directly from the mounted image was refused for agent registration and updates.
- [ ] A synthetic recording captured, saved and played the expected tracks.
- [ ] Permissions, launch at login, and CLI and MCP integration were verified.
- [ ] Installation, manual upgrade and removal preserved user data.
- [ ] Each platform updated from an installed 0.1.0 through the in-app updater, then passed the rollback and recovery rehearsal.
- [ ] Each platform passed a native uninstall, including the refusal and retry cases in the [release checklist](release.md#publication-checklist).
- [ ] The published archives and update artifacts matched the verified exact hashes.

The open native checks were not completed before 0.2.0 was published either. They
carry over to the next release.

## Release 0.3.0 (published 2026-11-30)

- The full [hosted CI matrix](https://github.com/BroToolbox/BroScribe/actions/runs/46285106678)
  passed on `dbae380`, which includes the macOS updater fix, speaker naming
  changes and update notices. The [package rehearsal](https://github.com/BroToolbox/BroScribe/actions/runs/46212168307)
  passed on all four targets at `1f5b5cf`, before the speaker naming and update
  notice changes.
- In an isolated ARM64 Debian 13 container with systemd 257, the published
  0.2.0 CLI refused the in-app install because systemd reported the default
  working directory as `!/home/qa`. With an explicit directory in the test
  unit, the [package rehearsal](https://github.com/BroToolbox/BroScribe/actions/runs/46305133762)
  at `8396c55` (build 300000009) passed update, rollback and a second update
  followed by confirmation. In each step the systemd agent reported the
  installed version and the synthetic library marker was preserved.
- [x] Every [CI lane](release.md#continuous-integration) passed on the release
  commit (`b82c4dd`), and a manual release dry run passed on all four platforms.
- [x] The release workflow produced and verified every archive, checksum and
  provenance file and the notarized macOS disk image (build 300000011), and the
  signed update envelope verified with the compiled release key.
- [x] The envelope refresh workflow ran once by hand after publication and
  replaced the envelope with new dates and the same build. Its scheduled run
  on 2026-12-02 succeeded too.
- On macOS, a separate Developer ID–signed test bundle and launchd label reproduced the old service registration after a bundle move. With the same stop and bundle layout, starting through the CLI at the installation path started the agent from that path.
- On Windows x64, the 300000009 candidate completed two installs in an
  isolated desktop session. The first rolled back to 0.2.0 and released the
  restored agent's hold through `update recover`. The second was confirmed.
  Both preserved the synthetic library marker. This was a CLI and runner
  rehearsal; it did not exercise desktop update notices or recording.
- On macOS, the published 0.2.0 CLI downloaded and staged the notarized
  300000009 candidate from an HTTPS test feed using an isolated profile.
  This check stopped before replacing the bundle or changing the launchd job.
- [ ] Update and rollback with the built 0.3.0 release artifacts on isolated prior-release installations.
- [ ] Update notices on each platform: a due check after sleep and wake, the system notification (and, where the desktop supports clicks, opening **Settings → Updates** from it; on Xfce only that it appears), the main-window banner with **Update** and **Later**, and the screen-reader text.

## Release 0.4.0 (published 2026-12-10)

The redesigned desktop app, with removals limited to files BroScribe created,
**Keep this recording** and **Delete recording**.

- [x] The final release commit `3c33ebf` passed the [hosted CI matrix](https://github.com/BroToolbox/BroScribe/actions/runs/48399412119),
  and the [release workflow](https://github.com/BroToolbox/BroScribe/actions/runs/48415426264)
  built and verified all four packages, the notarized macOS disk image and the
  signed update envelope for 0.4.0, build 300000014. The update envelope was
  refreshed by hand after publication.
- [ ] Update from an installed 0.3.0 on each platform, including the one-time
  older-recordings notice.
- [ ] Native checks for the redesign on Windows (handle-based delete on NTFS,
  FAT32 and exFAT, junction guards, the named-pipe QoS, the updater
  and the uninstall script) and Linux (native playback and file-watcher events).

## Recording, recovery, library and updater checks (pre-release candidate)

Synthetic temporary-directory checks on Linux x64 (with fake platform capture,
fake models, synthetic tones and FFmpeg AAC encoding where installed) cover
two-track start/stop separation, stale Record/Ignore notification fencing
(including resumed detections and auto-record fallbacks), conservative `io`
refusal for unreadable or non-regular open chunks, recoverable
`journal_open_chunk_missing` refusal and confirmed partial rescue (read-only
preview bound to manifest/WAL/checkpoints/remaining-chunk full marks with
closed-chunk and zero-truncated-checkpoint coherence, worker revalidation,
`verify_final_save` on partial resume, gap disclosure in
`meeting.json`/`meeting.md` without leaking local tokens or inventing unknown
durations, preservation of originals and `.live` sidecars across
restart/prune/retention, bound preview/confirm/snapshot-verified journal-only
discard after partial save or refused upgrade following
`Owner::Session -> Owner::Meeting` (preserving returned audio on any change),
explicit audio-only deletion after proven journal discard while keeping
automatic retention protection, gap-preserving timeline alignment across
omitted middle chunks, repeatable same-inode retry after `Stopped` refusal and
checkpoint-covered new-inode copy recovery without removal ownership,
progressive partial upgrades without per-track/per-chunk or legacy
empty-coverage regression via `partial_rescue_regression`, authoritative
preservation of saved user work including deleted bookmarks, confirmed speakers,
groups, and summaries/marked actions, strict 1-to-1 manual text/attribution
validation with resulting-fingerprint uniqueness and conservative refusal of
structural splits/merges via `recording_upgrade_edits_ambiguous` before any
sample migration or publication, 2-sample live-identity reconciliation, and
non-masking Activity/Panel diagnostics), full-content and publication-identity
(`Entry::file_id`) cleanup of killed private encoder output folders, superseded
partial AAC copies, explicit recording deletions, and sealed recovery stages
after verified full saves, single-pass per-track spectral and temporal
fingerprint verification, double-interrupted final save and discard
idempotency, data-dir-anchored orphan temporary sweeping and inode-bound repair
previews in unpublished meeting and journal session folders, post-save and
post-discard retention, multi-library isolation and SQLite index rebuilds, and
synthetic update interruption and rollback preserving a saved library.
`CHANGELOG.md` reconciles `0.5.0` and `0.6.0` against the local Git tags
(`v0.5.0` = `986be34`, `v0.6.0` = `5ca434a`).

The physical, native-OS and packaged-release checks below remain open and are
**not** satisfied by synthetic tests:

- [ ] macOS Apple Silicon physical recording trial (headset and speakers,
  English test calls in Teams, Meet and Zoom): measure per-source start
  latency, first captured sample, stop request, save confirmation, and
  reopened two-track playback; test simultaneous speech, Bluetooth switch,
  mic channel change, live preview failure, UI close, sleep/wake, and call end
  (resolving the open failure note in [design.md](design.md#L2495)).
- [ ] GPUI interactive review of Activity and Recording Panel for missing open
  chunks (distinct **Try again**, **Save remaining…** preview dialog + cancel +
  stale state before confirm, **Discard…** confirmation, readable warning, and
  clearing of the warning after full recovery).
- [ ] Repeat critical physical capture, device-switch, preview-interruption
  and playback checks on Windows and Linux with real audio hardware.
- [ ] Native desktop notification delivery, hidden-preview rendering, and late
  Record/Ignore activation across app/daemon restarts on macOS, Windows and
  Linux.
- [ ] Real packaged-app update, interrupted replacement recovery, rollback
  (including cross-protocol recovery and WAL compaction before rolling back to
  pre-WAL builds), permissions/service-registration check, and a fresh
  playable recording after recovery on an isolated prior-release installation
  for each target platform.
- [ ] Physical power-loss / real-fsync durability checks (debug tests run with
  `test-no-fsync`).

See [release.md](release.md#publication-checklist) for the publication checklist.
