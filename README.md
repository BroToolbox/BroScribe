# BroScribe

**Your meetings, recorded, transcribed and searchable — on your own computer.**

BroScribe notices when a call starts and records it, or asks you first. Follow a
live transcript while people talk. After the call, you get a transcript
organized by speaker, and BroScribe can recognize voices you've named in earlier
meetings. Turn on an AI provider and ask for a summary, decisions and action
items. Search everything from the app, the command line or your AI assistant.
Transcription runs on your computer, and BroScribe never uploads your audio.

> **Status: early releases.** Download the
> [latest release](https://github.com/BroToolbox/BroScribe/releases/latest) for
> macOS, Windows or Linux; the [changelog](CHANGELOG.md) lists what each one
> brought. macOS is the most complete platform; Windows and Linux packages are
> published but not yet verified on real desktops. You can also
> [build it from source](#build-from-source).

![BroScribe's Today view with recording controls, action items and recent meetings](https://raw.githubusercontent.com/BroToolbox/BroScribe/screenshots/library.png)

## How it works

### 1. A call starts — BroScribe notices

Join a call in Teams, Zoom, Google Meet, Slack, Discord or Webex and BroScribe
sees it from the app using your microphone. Depending on what you choose for each
app, it starts recording right away, asks you first, or stays out of the way. By
default Teams, Zoom, Discord and Webex record automatically; Meet
and Slack ask unless BroScribe can read window titles (on macOS, the optional
Screen Recording permission; on Linux, X11 only). You can also start a recording yourself — for an
in-person meeting, for example — from the app, the menu bar or tray icon, or the
command line.

For an online call, BroScribe records two separate tracks: **you** (your
microphone) and **everyone else** (the computer's sound). If you use speakers
instead of headphones, it reduces their echo on your track before transcribing.

### 2. Follow along live

![The recording controls in front of the main window: a paused recording with its live transcript](https://raw.githubusercontent.com/BroToolbox/BroScribe/screenshots/recording.png)

The recording controls show a provisional transcript a short delay behind the
conversation, and can suggest names for voices BroScribe already knows. Bookmark
a moment, type a note, pause and resume, change the title or tags, or switch the
language mid-meeting. On Windows and macOS 14 you can hide the controls from
screen sharing (not available on macOS 15 or later, or on Linux), and an optional
reminder helps you tell people they are being recorded.

### 3. The call ends — BroScribe saves and transcribes it

![A saved meeting with the Summary tab open and speakers listed alongside](https://raw.githubusercontent.com/BroToolbox/BroScribe/screenshots/meeting.png)

When BroScribe detects that a call has ended, you have 10 seconds to choose
**Keep recording** before it saves. By default, a recording you start yourself
continues until you stop it. BroScribe then transcribes the recording on your computer with local speech
models and works out who said what. In your first meetings speakers appear as
*Voice 1*, *Voice 2*: name a voice once and BroScribe suggests that person in
later meetings and can name strong matches automatically. The review queue
lets you confirm or correct uncertain matches. On 0.3.0 and later, choose how
strict matching is in **Settings → Voices → Speaker naming**. Corrections
with enough clean audio can improve future matches. Record your own voice during
setup and BroScribe can recognize your lines on your microphone track and show
them under your name.

### 4. Summaries, decisions and search

Turn on an AI provider and ask for a summary of any meeting, with topics,
decisions and action items with owners and status (single imported files, and
recorded meetings if you choose, can be summarized automatically). Tell it what
summaries should focus on, or run templates such as meeting notes, a follow-up
e-mail or a BANT qualification. It works with AI command-line tools you already
have (such as Claude Code or Codex) or any OpenAI-compatible server, including
one running locally such as Ollama or LM Studio. This is off until you turn it
on.

Then find anything: search every transcript by words, speaker or tag, browse
people with their meetings and talking time, and export a meeting as Markdown,
text or JSON.

![People gallery showing each person's meetings, talking time and notes](https://raw.githubusercontent.com/BroToolbox/BroScribe/screenshots/people.png)

## Highlights

- **Private by design.** Recordings, transcripts and voice profiles are ordinary
  files on your computer. Transcription and speaker recognition run
  locally, and BroScribe never uploads your audio.
- **Learns the people you meet.** A people gallery with every person's meetings,
  talking time and voice samples. Group duplicate speakers, correct a line, forget
  a voice.
- **Knows your calendar.** Connect the calendars on your Mac to match
  recordings with event titles and attendees; BroScribe only reads the calendars
  you pick. Microsoft 365 and Google can also be connected with an OAuth
  application you register yourself; those sign-ins are not yet validated against
  real accounts.
- **Imports what you already have.** Drop in audio or video files, a whole folder,
  or a manifest with one track per participant.
- **Works with your AI tools.** A full command-line interface and an optional
  MCP server (off until you enable it) let assistants such as Claude Code or
  Codex search, read and update your meetings and control recording.
- **A native desktop app.** Built in Rust with GPUI for macOS, Windows and
  Linux, with light and dark themes, adjustable text size, support for the
  system's increased-contrast setting, labels for screen readers, a menu bar or
  tray icon and notifications.

![The same meeting’s Transcript tab in dark mode with each line attributed to a speaker](https://raw.githubusercontent.com/BroToolbox/BroScribe/screenshots/meeting-dark.png)

<details>
<summary>More screenshots: Meetings list, Voice review, Search, Actions and Privacy settings</summary>

#### Meetings list

![Filterable list of meetings grouped by day](https://raw.githubusercontent.com/BroToolbox/BroScribe/screenshots/meetings.png)

#### Voice review queue

![Review queue for confirming suggested voices and naming unknown speakers](https://raw.githubusercontent.com/BroToolbox/BroScribe/screenshots/review.png)

#### Global search

![Global search matching meetings and transcript excerpts](https://raw.githubusercontent.com/BroToolbox/BroScribe/screenshots/search.png)

#### Action items and decisions

![Action items and decisions across meetings with filters](https://raw.githubusercontent.com/BroToolbox/BroScribe/screenshots/actions.png)

#### Privacy settings

![Privacy settings explaining what stays on your computer and what is opt-in](https://raw.githubusercontent.com/BroToolbox/BroScribe/screenshots/settings.png)

</details>

*Screenshots: current development build on Linux (XFCE/X11) with invented data,
updated by CI when the interface changes on `main`.*

## Privacy

- Recordings, transcripts and voice profiles live in a library folder you choose
  (default `~/BroScribe`) and in BroScribe's own data and cache folders. Protect
  them with your system's disk encryption.
- You choose how long to keep audio: forever, deleted after a number of days, or
  deleted as soon as the transcript is done. Transcripts and notes stay.
- AI providers are **off by default** and need your consent one by one. An
  enabled summary provider receives the meeting date, transcript text, notes,
  bookmarks, your word list and your instructions. Once you enable a summary provider, single
  imported files are summarized automatically unless you turn that off in
  Settings. Recorded meetings are summarized when you ask, unless you turn on
  automatic summaries for them: each one is then sent once it is saved. An
  enabled search provider receives transcript excerpts and your search
  queries. Neither receives audio or voice data.
- MCP access is **off by default**. Once you enable it, connected AI tools can
  read and change your meetings, and depending on how a tool is set up, it may
  send meeting content to its provider. `broscribe agents install` is separate:
  it gives your AI command-line tools a BroScribe skill, so they can run the
  `broscribe` command on your meetings even while MCP is off.
- Calendar connections are optional and read only the calendars you select.
- Model downloads and update checks contact their hosts. BroScribe checks
  GitHub for signed updates by default (you can turn this off in Settings) and
  installs one only after you confirm.

The [security policy](SECURITY.md) describes the security model and how to
report a vulnerability.

## Platforms

| System | Status |
| --- | --- |
| macOS 14.2 or later, Apple silicon | Main supported build; signed and notarized disk image |
| Windows 11, x64 | ZIP, not yet Authenticode-signed; not yet verified on a real desktop |
| Linux x64 and arm64, glibc 2.39 or later | per-user tar.gz; not yet verified on a real desktop (reference: Ubuntu 24.04 with GNOME and PipeWire) |

Intel Macs are not supported. The [verification page](docs/acceptance.md)
shows what has been tested on each system so far.

## Install

Download the
[latest release](https://github.com/BroToolbox/BroScribe/releases/latest). On macOS,
open the disk image and drag BroScribe to Applications. On Linux, unpack the
tar.gz and run its per-user installer. On Windows, extract the ZIP into
`%LOCALAPPDATA%\Programs`; it is not yet Authenticode-signed, so SmartScreen
may warn. Starting in 0.3.0, a verified update can send a system notification
and show a banner once recording ends. Find the update and choose when to
download and install it in **Settings → Updates**. The
[installation guide](docs/install.md) covers installing, upgrading and removing
BroScribe on each system.

### Build from source

You need Rust (through rustup; the repository pins the version), CMake and the
native prerequisites for your system. The
[installation guide](docs/install.md) has the prerequisites and build steps for
each platform, and [CONTRIBUTING.md](CONTRIBUTING.md) explains how to run the
tests. On first launch, a setup assistant walks you through recording permissions,
downloading the local speech models and recording your voice.

## Practice a dictation shortcut

Open **Settings → Dictation → Practice shortcuts**. Use one of the displayed
shortcuts and say a short phrase. All shortcuts use local, literal recognition
here, including the AI shortcut. The words appear in Settings. Practice skips
pasting, translation, AI editing and Recent. It cannot verify pasting in
another app. Leaving the page or switching windows ends practice and clears
the results. Esc cancels the current attempt. Press Esc while idle to leave
practice.

The first time shown estimates how long it took to receive a microphone
signal. The second measures the wait from releasing the key or pressing
the shortcut again until the text arrives. Repeat the same phrase three
times with each installed model to compare typical waits on this computer.
Only attempts with a reported input signal and no microphone or channel
fallback count towards the median.
**Use for dictation** also changes the model for future dictations.
Without a microphone, open **Settings → Speech models → Test with 5 s of
audio** to try the meeting model on a bundled example.

## Recover a dictation

Set a shortcut in **Settings → Dictation → Shortcuts**. Use it while
another app is in front. To copy the last result again, open BroScribe's
status menu and choose **Copy last delivered dictation**. This only copies
the text. You decide where to paste it. A clipboard manager may keep a copy.

On macOS, use the menu bar icon. If it is hidden, turn on **Settings →
General → Show BroScribe in the menu bar**. On Windows, look in the
notification area, including hidden icons. On Linux, the menu action
requires X11 and a desktop that shows tray menus. On Wayland or without
a tray, use **Dictation → Recent → Copy** on the result you want.

Run `broscribe dictate recents last` to print the text in a terminal.
The menu and command select the newest finished dictation that BroScribe
copied or pasted with a known target app. They skip tests, temporary
dictations and results that were only saved. Wayland shortcuts cannot
identify the target app, so the command may print a result from an earlier
session. If the menu selection changed, reopen the menu and choose again.

In **Dictation → Recent**, click **+** on a finished result and choose
a meeting. Append it to your notes draft or review it as an action with
an optional owner and due date. Save or add the item when ready. Connected
tools with permission can read saved copies, which remain if you delete
the dictation. For a new note after recording, open the meeting and choose
**Notes → Dictate locally**. Switching windows while the microphone is
starting or listening cancels capture. Click **Stop** after speaking and
you can switch apps while recognition finishes. Keep Notes open in
BroScribe until the text appears. Hiding Notes or opening Settings cancels
the dictation. Review the text and save.
This uses local recognition without translation or a new history entry.

When you correct a short phrase in a transcript and save the line, you
can approve a local spelling for future plain dictation. For example, you
can replace “bro scribe” with “BroScribe”. BroScribe matches whole words
with the same case and accents before adding sentence capitals. A rule for
“arc” skips “arc’s” and “l’arc”. Changes to numbers and simple word
insertions or deletions are not suggested.
Literal, translated and AI dictations skip these rules. View or remove
pairs in **Dictation → Local spellings**.

To correct a saved meeting, open **Transcript → Find → Review spellings**
with all speakers and the original language visible. The preview follows
the transcript in time order and skips lines it cannot safely edit.
Select each match you want to change, then click **Apply selected**.
**Undo** restores the whole selection. Removing a pair leaves past text
unchanged.

If an AI rewrite appears to change a number, reverse a statement, answer
your question or repeat model instructions, BroScribe pauses delivery.
Open **Dictation → Recent → Review rewrite** to compare the saved text
with the suggestion on this device. You can copy the saved text or replace
it and then copy the result. Reviewing sends nothing to a provider and
never pastes or presses Enter. The checks can miss changes, so double-check
important details.

For an interrupted translation or rewrite, open **Dictation → Recent**.
Review the approved providers, then choose **Send for preview** to send
the saved text. Compare the preview with the saved version, then keep or
replace it. If both steps were pending, save the translation first and
review the rewrite separately. Retrying never pastes text.

During live dictation, automatic translation and rewriting stop if BroScribe
cannot verify the same unprotected field before each request. When history
is enabled, you can review the recovered text in **Recent**.

If you chose to keep the recording, select **Dictation → Recent →
Transcribe again** before the audio expires. BroScribe uses the current
local speech model and language. It skips cleanup, translation and rewriting.
Compare both versions before replacing the saved text. Cancelling leaves the
history unchanged. Transcribing again never extends the recording's lifetime.

## Command line and AI tools

```sh
broscribe import ~/Recordings/planning.m4a   # add a recording
broscribe meetings                           # your most recent meetings
broscribe search "budget" --person "Iris"    # who said what, and when
broscribe mcp enable                         # let your AI tools use BroScribe
```

`broscribe --help` lists every command; add `--json` for machine-readable output.
On macOS, run
`/Applications/BroScribe.app/Contents/MacOS/broscribe agents install` once; it
links `broscribe` into `~/.local/bin` and adds the BroScribe skill for the AI
command-line tools it finds. The Linux installer creates the same link. On Windows, call `broscribe.exe` by its full path. The
[installation guide](docs/install.md#command-line-and-mcp) covers CLI and MCP
setup.

## Updates and uninstall

BroScribe downloads and installs signed updates only after you confirm, and keeps
the previous version so you can roll back until you confirm the new one works.
To remove it, run `broscribe uninstall --dry-run` to
preview the plan and `broscribe uninstall --yes` to apply it, or use
**Settings → Privacy → Uninstall BroScribe…**. It keeps your library and data
unless you choose to remove them.

Keep unrelated files outside the BroScribe installation folder: updates and
uninstall refuse to replace or remove a folder that holds anything unexpected.
The [installation guide](docs/install.md) explains where to put FFmpeg on
Windows.

## Documentation

| Document | What it covers |
| --- | --- |
| [Installation guide](docs/install.md) | Install, build, upgrade, remove, data locations, CLI and MCP |
| [Verification page](docs/acceptance.md) | What has been tested on each platform |
| [Design](docs/design.md) | Architecture and design decisions |
| [Security policy](SECURITY.md) | Security model, data flows and vulnerability reporting |
| [Changelog](CHANGELOG.md) | User-facing changes |
| [Release checklist](docs/release.md) | How releases are built and verified (maintainers) |

## Contributing

Issues and pull requests are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md)
first: it covers building, testing and the review process. Use invented names
and synthetic audio in issues and tests.

## License

BroScribe is licensed under the [Apache License 2.0](LICENSE). See
[NOTICE](NOTICE) for third-party notices.
