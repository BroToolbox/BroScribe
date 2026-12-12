# Changelog

All notable user-facing changes to BroScribe are recorded here. The format
follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

## [0.6.0] - 2026-12-12

### Added

- Make voice conflicts actionable and comparable (#28)
- Add double-check actions, unconfirm, kept-check reopening, and outlier sample review (#25)
- Name meeting speakers without captions from live UI activity (#30)
- Add saved transcript text editing and speech-turn splitting (#45)

### Changed

- Stop saving unused speaker identity conflict review notes (#41)
- Find known voices past deleted recordings and narrow legacy samples (#42)
- **Worker:** [NBR] cut live ASR worker PCM pipe traffic by 50–74% with 16-bit and silence frames (#38)
- Keep voice card status in one place, refine Identify reloads, and share review helpers (#43)
- **Models:** [NBR] cut remote embedding, LLM, and model-pull HTTP wire bytes by up to 74% (#35)
- **IPC:** [NBR] cut local IPC wire traffic by ~71–79% by stopping 1 Hz state storms and compacting live streams (#37)
- **Integrations:** [NBR] cut calendar and directory HTTP wire traffic by 65%+ (#36)
- **Updates:** [NBR] cut updater HTTP wire traffic up to 99.7% with ETag 304, gzip manifests, pooled redirects, and range resume (#39)
- **MCP:** [NBR] cut MCP handshake by 31%, compact JSON exports and CLI JSON pipes (#40)

### Fixed

- Make Activity failed jobs informative, actionable, and durably dismissible (#32)

## [0.5.0] - 2026-12-11

### Added

- Make voice conflicts actionable and comparable (#28)
- Add double-check actions, unconfirm, kept-check reopening, and outlier sample review (#25)
- Name meeting speakers without captions from live UI activity (#30)
- Add saved transcript text editing and speech-turn splitting (#45)

### Changed

- Stop saving unused speaker identity conflict review notes (#41)
- Find known voices past deleted recordings and narrow legacy samples (#42)
- **Worker:** [NBR] cut live ASR worker PCM pipe traffic by 50–74% with 16-bit and silence frames (#38)
- Keep voice card status in one place, refine Identify reloads, and share review helpers (#43)
- **Models:** [NBR] cut remote embedding, LLM, and model-pull HTTP wire bytes by up to 74% (#35)
- **IPC:** [NBR] cut local IPC wire traffic by ~71–79% by stopping 1 Hz state storms and compacting live streams (#37)
- **Integrations:** [NBR] cut calendar and directory HTTP wire traffic by 65%+ (#36)
- **Updates:** [NBR] cut updater HTTP wire traffic up to 99.7% with ETag 304, gzip manifests, pooled redirects, and range resume (#39)
- **MCP:** [NBR] cut MCP handshake by 31%, compact JSON exports and CLI JSON pipes (#40)

### Fixed

- Make Activity failed jobs informative, actionable, and durably dismissible (#32)

## [0.4.0] - 2026-12-09

A redesigned desktop app.

### Added

- **New interface.** The app opens on **Today**, with **Meetings**, **People**,
  **Review**, **Search**, **Actions** and **Identify** beside it. The meeting
  page, **Settings**, **Setup**, the recording controls and the new **Activity**
  popover are rebuilt on one colour system, in light and dark at every reading
  size from Standard to Largest.
- **Keyboard and screen reader.** Scroll regions are named, Tab order follows
  the layout, focus returns where it came from, and state is described in
  words.
- **Keep this recording** protects a meeting's audio from your Storage rule.
- **Delete recording** removes a meeting's audio right after you confirm. It is
  refused while a job is using the recording; delete it after the job finishes.
- The CLI and MCP server offer the same operations as the app. Confirm and
  recovery commands they print carry the library they came from
  (`--expect-library`) and are refused on any other library.

### Changed

- Deleting a meeting, discarding a recording, Storage retention, **Delete
  recording**, and forgetting a person or voice remove only files BroScribe
  created for that item. Anything else stays where it is and is listed in
  **Activity**.
- Your Storage rule applies to recordings made after this update. A one-time
  notice lists older recordings; BroScribe never removes them, so delete them
  yourself if you no longer need them.
- A removal that was interrupted or failed can be finished from **Activity**
  with **Try again**, or set aside with **Dismiss**.

### Fixed

- After you keep an update, the confirmation in the main window and in
  **Settings → Updates** can be dismissed.

## [0.3.0] - 2026-11-30

### Added

- **Speaker naming presets.** TitaNet Large uses **Standard** on new installs
  and upgrades without a saved preset. Choose **Conservative** for stricter
  matching or **Custom** to set your own thresholds under
  **Settings → Transcription → Speaker naming**. Your speaker grouping
  settings carry forward.
- **Learning from corrections.** Correcting a transcript line or resolving
  an identity check can add a voice sample when enough clean audio supports
  the correction. New confirmed samples can trigger a recheck of unconfirmed
  names in earlier meetings.
- **Update notices.** With automatic checks on, BroScribe checks for a signed
  update every 6 hours, counting time the computer was asleep, and retries a
  failed check after an hour. A newer build shows a banner in the main window
  and one system notification; both wait until recording ends. The banner opens
  **Settings → Updates**, and so does clicking the notification where the
  desktop supports it. **Later** hides the banner until a newer build arrives.
  Downloading and installing still wait for your confirmation.

### Fixed

- macOS updates start BroScribe Agent from the installed app after replacing
  it. If an older updater started the agent from its rollback copy, **Keep this
  version** restarts the agent and verifies the installed build before recording
  resumes.
- Opening the Word list from a transcript takes you directly to its card in
  **Settings → Transcription**.
- On Linux, the updater accepts an absolute library path when systemd reports
  the default working directory as optional.

## [0.2.0] - 2026-11-28

The first release that installations of 0.1.0 receive through the in-app
updater.

### Added

- **Identify voices**: a focused, keyboard-driven mode in the review queue that
  asks about one voice at a time, then walks possible duplicate people. Open it
  with **Start identifying** in the queue or **Identify voices** in a meeting's
  Speakers tab.
- **Speaking now** dock in the recording window: shows who is speaking and the
  people expected in the call, and names the current turn with a tap or keys 1–4.
  The agent now publishes the matching calendar event's invitees as expected
  names.
- Switch between downloaded models and delete models you no longer use from a
  compact list in Settings → Transcription, or with
  `broscribe models remove <id> --yes`. Models in use are protected.
- New models: Whisper base and small for speech, WeSpeaker ResNet34-LM for
  speaker recognition, and Potion Base 8M, Potion Retrieval 32M and Blink
  Multilingual INT8 (covers Portuguese) for search.
- Remove saved words and phrases from the Word list in Settings, the CLI and
  MCP.

### Fixed

- The Word list entry field in Settings no longer shrinks until each letter
  wraps, and it shows the saved terms.

## [0.1.0] - 2026-11-28

First public release: a notarized macOS arm64 disk image and ZIP, an unsigned
Windows x64 ZIP, and Linux x64 and arm64 tar.gz archives, with a signed update
envelope.

- Record meetings or import supported audio and video files, then transcribe and
  identify speakers locally.
- Search transcriptions from the desktop app, CLI or MCP server.
- Optionally connect calendars and enable providers for summaries and semantic search.
- Check GitHub Releases for signed updates, install them after confirmation and
  roll back a rejected update.
- Uninstall from the CLI or Settings after previewing the plan, keeping the
  library and data unless you choose to remove them.
- Install on macOS from a signed and notarized disk image: drag BroScribe to
  Applications. The release ZIP stays available and is what the updater installs.

See the [verification page](docs/acceptance.md) for current platform evidence.

[Unreleased]: https://github.com/BroToolbox/BroScribe/compare/v0.6.0...HEAD
[0.6.0]: https://github.com/BroToolbox/BroScribe/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/BroToolbox/BroScribe/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/BroToolbox/BroScribe/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/BroToolbox/BroScribe/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/BroToolbox/BroScribe/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/BroToolbox/BroScribe/releases/tag/v0.1.0
