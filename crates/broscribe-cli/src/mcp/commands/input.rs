//! Request fields shared by the command routers.

use super::*;

pub(super) fn switch(enabled: bool) -> SwitchArg {
    if enabled {
        SwitchArg::On
    } else {
        SwitchArg::Off
    }
}

pub(super) fn on_off(enabled: bool) -> OnOff {
    if enabled { OnOff::On } else { OnOff::Off }
}

pub(super) fn session(id: String) -> SessionArg {
    SessionArg { session: Some(id) }
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum AppSetting {
    OpenAtLogin,
    StatusItem,
    HideControlsFromScreenSharing,
    LiveIdentity,
    UncalibratedMeSuggestions,
    VisualFallback,
    BrowserCalls,
}

impl AppSetting {
    pub(super) fn command(self, state: SwitchArg) -> Command {
        let value = match state {
            SwitchArg::On => Some(crate::cli::OnOff::On),
            SwitchArg::Off => Some(crate::cli::OnOff::Off),
            SwitchArg::Status => None,
        };
        match self {
            Self::OpenAtLogin => Command::App {
                action: AppCmd::OpenAtLogin { state },
            },
            Self::StatusItem => Command::App {
                action: AppCmd::StatusItem { state },
            },
            Self::HideControlsFromScreenSharing => Command::App {
                action: AppCmd::HideControlsFromScreenSharing { state },
            },
            Self::LiveIdentity => Command::App {
                action: AppCmd::LiveIdentity { state },
            },
            Self::UncalibratedMeSuggestions => Command::App {
                action: AppCmd::UncalibratedMeSuggestions { state },
            },
            Self::VisualFallback => Command::Settings {
                action: SettingsCmd::VisualFallback { value },
            },
            Self::BrowserCalls => Command::Settings {
                action: SettingsCmd::BrowserCalls { value },
            },
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum CompletableStep {
    Languages,
    MeetingApps,
    Summaries,
    Assistant,
}

impl CompletableStep {
    pub(super) fn into_cli(self) -> SetupCmd {
        match self {
            Self::Languages => SetupCmd::Languages,
            Self::MeetingApps => SetupCmd::MeetingApps {
                app: None,
                policy: None,
            },
            Self::Summaries => SetupCmd::Summaries,
            Self::Assistant => SetupCmd::Finish,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum GroupingPreset {
    Standard,
    Conservative,
    Custom {
        /// Suggest threshold (0–100%); omit to disable.
        suggest_at: Option<f32>,
        /// Auto-group threshold (0–100%); omit to disable.
        auto_merge_at: Option<f32>,
    },
}

impl GroupingPreset {
    pub(super) fn into_cli(self) -> SpeakerGroupingCmd {
        match self {
            Self::Standard => SpeakerGroupingCmd::Standard,
            Self::Conservative => SpeakerGroupingCmd::Conservative,
            Self::Custom {
                suggest_at,
                auto_merge_at,
            } => SpeakerGroupingCmd::Custom {
                suggest_at,
                auto_merge_at,
            },
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum NamingPreset {
    Standard,
    Conservative,
    Custom {
        /// Auto-name threshold (0–100%); omit to disable.
        name_at: Option<f32>,
        /// Suggest threshold (0–100%); omit for none.
        suggest_at: Option<f32>,
        /// Minimum lead in percentage points (0–100).
        minimum_lead: Option<f32>,
    },
}

impl NamingPreset {
    pub(super) fn into_cli(self) -> SpeakerNamingCmd {
        match self {
            Self::Standard => SpeakerNamingCmd::Standard,
            Self::Conservative => SpeakerNamingCmd::Conservative,
            Self::Custom {
                name_at,
                suggest_at,
                minimum_lead,
            } => SpeakerNamingCmd::Custom {
                name_at,
                suggest_at,
                minimum_lead,
            },
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum AudioSetup {
    Headphones,
    SpeakerphoneAec,
    SpeakersMic,
    BluetoothCall,
    HybridRoom,
    InPerson,
}

impl From<AudioSetup> for broscribe_dsp::Setup {
    fn from(setup: AudioSetup) -> Self {
        match setup {
            AudioSetup::Headphones => Self::Headphones,
            AudioSetup::SpeakerphoneAec => Self::SpeakerphoneAec,
            AudioSetup::SpeakersMic => Self::SpeakersMic,
            AudioSetup::BluetoothCall => Self::BluetoothCall,
            AudioSetup::HybridRoom => Self::HybridRoom,
            AudioSetup::InPerson => Self::InPerson,
        }
    }
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Fingerprint {
    pub(super) track: String,
    pub(super) start: f64,
    pub(super) end: f64,
    pub(super) text_sha256: String,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TranscriptFence {
    pub(super) speaker_namespace: String,
    pub(super) grouping_revision: String,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TemplateBaseline {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) description: String,
    pub(super) body: String,
    pub(super) builtin: bool,
    pub(super) overridden: bool,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum CalendarRoute {
    Own {
        calendar_id: String,
    },
    RecipientShared {
        calendar_id: String,
    },
    Delegated {
        mailbox: String,
        /// Omit for mailbox default.
        calendar_id: Option<String>,
    },
    Group {
        group_id: String,
    },
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct EnrollVoiceInput {
    /// Saved meeting ID (requires `speaker_id`).
    pub(super) meeting_id: Option<String>,
    pub(super) speaker_id: Option<String>,
    /// Capture from microphone.
    #[serde(default)]
    pub(super) microphone: bool,
    /// Microphone capture duration in seconds (1–45, default 30).
    pub(super) seconds: Option<f64>,
    /// Input device ID.
    pub(super) device: Option<String>,
    /// Keep local audio copy of a microphone reading.
    #[serde(default)]
    pub(super) keep_reading: bool,
    /// Setup voice session fence (microphone only).
    pub(super) session_id: Option<String>,
    /// BCP 47 language tag.
    pub(super) language: Option<String>,
    /// Display name for Me.
    pub(super) name: Option<String>,
    #[serde(default)]
    pub(super) emails: Vec<String>,
    /// `true` to enroll; omit to preview plan.
    #[serde(default)]
    pub(super) confirm: bool,
}

impl EnrollVoiceInput {
    fn capture_seconds(&self) -> f64 {
        self.seconds.unwrap_or(30.0)
    }

    /// What a confirmed call would do, returned while `confirm` is false.
    pub(super) fn plan(&self) -> Value {
        let source = if let Some(meeting) = &self.meeting_id {
            json!({"kind": "meeting", "meeting_id": meeting, "speaker_id": self.speaker_id})
        } else {
            json!({"kind": "microphone", "seconds": self.capture_seconds(), "device": self.device})
        };
        json!({
            "confirmed": false,
            "plan": {
                "source": source,
                "keeps_reading": self.keep_reading,
                "name": self.name,
                "emails": self.emails,
            },
            "next": "Nothing was recorded or saved. Call enroll_voice again with confirm: true to enroll this voice as yours.",
        })
    }

    pub(super) fn validate(&self) -> Result<()> {
        let meeting = self.meeting_id.is_some();
        let mic = self.microphone;
        if meeting == mic
            || meeting != self.speaker_id.is_some()
            || (!mic && self.seconds.is_some())
            || (meeting
                && (self.device.is_some() || self.session_id.is_some() || self.keep_reading))
            || self.seconds.is_some_and(|s| !(1.0..=45.0).contains(&s))
        {
            return Err(Error::InvalidInput(
                "choose one enrollment source and supply options that apply to it".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn into_voice(self) -> VoiceArgs {
        VoiceArgs {
            seconds: self.capture_seconds(),
            mic: self.microphone,
            from: self.meeting_id,
            speaker: self.speaker_id,
            device: self.device,
            session: self.session_id,
            keep_as_enrollment: self.keep_reading,
            lang: self.language,
            name: self.name,
            emails: self.emails,
            ..Default::default()
        }
    }
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PersonRevisionInput {
    pub(super) revision: String,
    pub(super) name: String,
    pub(super) aliases: String,
    pub(super) emails: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) company: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) role: Option<String>,
    pub(super) notes: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct MeetingInput {
    pub(super) meeting_id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PersonInput {
    /// Person ID/name/alias/email.
    pub(super) person: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SpeakerInput {
    pub(super) meeting_id: String,
    /// `S1`, `S2`, …
    pub(super) speaker_id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ProviderInput {
    /// From list_providers.
    pub(super) id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TemplateInputId {
    /// From list_templates.
    pub(super) template_id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct IntegrationFilter {
    pub(super) integration: Option<IntegrationArg>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionInput {
    /// From get_recording_status or get_daemon_status.state.stopped[].session_id.
    pub(super) session_id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct OptionalMeetingInput {
    pub(super) meeting_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ModelHealthInput {
    /// Also run live models on synthetic audio.
    #[serde(default)]
    pub(super) live: bool,
    /// Profile for live check (requires `live`).
    pub(super) profile: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct FindTranscriptInput {
    pub(super) meeting_id: String,
    /// Literal text or speaker label.
    pub(super) query: String,
    pub(super) speaker: Option<String>,
    /// Start offset (`HH:MM:SS` or seconds).
    pub(super) from: Option<String>,
    /// End offset (`HH:MM:SS` or seconds).
    pub(super) to: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ReaderDumpInput {
    /// App ID (exactly one of `app` or `pid`).
    pub(super) app: Option<String>,
    /// Process ID, instead of `app`.
    pub(super) pid: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PassageInput {
    /// BCP 47 tag (default: configured language).
    pub(super) language: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CalendarCatalogInput {
    pub(super) integration: IntegrationArg,
    /// Corporate account ID (required for Microsoft).
    pub(super) account: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct LoginAttemptInput {
    pub(super) integration: IntegrationArg,
    pub(super) attempt: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DirectoryInput {
    /// Name or email.
    pub(super) query: String,
    pub(super) integration: Option<IntegrationArg>,
    /// Qualified account (`provider/account_id`).
    pub(super) account: Option<String>,
}

// Only the user can change visual_context in Privacy settings or via the CLI.
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ReadAppSetting {
    VisualContext,
    #[serde(untagged)]
    Switch(AppSetting),
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct AppSettingInput {
    pub(super) setting: ReadAppSetting,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct StartRecordingInput {
    pub(super) app: Option<String>,
    pub(super) title: Option<String>,
    pub(super) setup: Option<AudioSetup>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct BookmarkRecordingInput {
    /// Active ID from get_recording_status.
    pub(super) session_id: String,
    pub(super) label: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct NoteRecordingInput {
    /// Active ID from get_recording_status.
    pub(super) session_id: String,
    pub(super) text: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct LangRecordingInput {
    /// Active ID from get_recording_status.
    pub(super) session_id: String,
    /// BCP 47 tag.
    pub(super) language: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TagRecordingInput {
    /// Active ID from get_recording_status.
    pub(super) session_id: String,
    /// `+tag`/`tag` adds, `-tag` removes.
    #[serde(default)]
    pub(super) changes: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ParticipantRecordingInput {
    /// Active ID from get_recording_status.
    pub(super) session_id: String,
    pub(super) action: ParticipantArg,
    /// Person ID/email/name.
    pub(super) person: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TitleRecordingInput {
    /// From get_recording_status or get_daemon_status.state.stopped[].session_id.
    pub(super) session_id: String,
    /// Single non-empty line.
    pub(super) title: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct AutoStopRecordingInput {
    /// Active ID from get_recording_status.
    pub(super) session_id: String,
    pub(super) enabled: bool,
    /// Detected app ID (requires `enabled: true`).
    pub(super) app: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RecordingPromptInput {
    /// From list_recording_prompts.
    pub(super) prompt_id: String,
    pub(super) action: RecordingAnswer,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct LiveAttributeInput {
    /// Active ID from get_recording_status.
    pub(super) session_id: String,
    /// Turn ID from get_live_preview.
    pub(super) turn_id: String,
    pub(super) revision: u64,
    pub(super) epoch: u64,
    pub(super) evidence: String,
    /// Manual person name/ref.
    pub(super) name: Option<String>,
    /// Person ID of suggestion to confirm.
    pub(super) confirm: Option<String>,
    /// Clear live name.
    #[serde(default)]
    pub(super) clear: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct LiveDismissInput {
    pub(super) meeting_id: String,
    /// From list_live_speaker_reviews.
    pub(super) decision: u64,
    /// From list_live_speaker_reviews.
    pub(super) review_key: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TranscriptAttributeInput {
    pub(super) meeting_id: String,
    #[serde(default)]
    pub(super) fingerprints: Vec<Fingerprint>,
    /// Person ID/email/name; omit when clearing.
    pub(super) person: Option<String>,
    /// Restore speaker attribution.
    #[serde(default)]
    pub(super) clear: bool,
    pub(super) fence: Option<TranscriptFence>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TranscriptTextEditEntry {
    pub(super) fingerprint: Fingerprint,
    /// Replacement text; omit to restore original.
    pub(super) text: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct EditTranscriptTextInput {
    pub(super) meeting_id: String,
    pub(super) edits: Vec<TranscriptTextEditEntry>,
    pub(super) fence: Option<TranscriptFence>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SplitTranscriptLineInput {
    pub(super) meeting_id: String,
    pub(super) fingerprints: Vec<Fingerprint>,
    /// 0-based word index where second voice starts (>= 1).
    pub(super) word_index: usize,
    pub(super) split_at_s: Option<f64>,
    /// Existing speaker ID (`S2`); omit for new voice.
    pub(super) speaker_id: Option<String>,
    pub(super) fence: Option<TranscriptFence>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct MergeTranscriptLinesInput {
    pub(super) meeting_id: String,
    pub(super) into: Vec<Fingerprint>,
    pub(super) from: Vec<Fingerprint>,
    pub(super) into_person: Option<String>,
    pub(super) from_person: Option<String>,
    /// Expected speaker revisions by ID (e.g. S1).
    #[serde(default)]
    pub(super) speaker_revisions: std::collections::BTreeMap<String, String>,
    pub(super) fence: Option<TranscriptFence>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ReprocessInput {
    pub(super) meeting_id: String,
    /// Model profile (default: active).
    pub(super) profile: Option<String>,
    /// Re-run ASR only, keeping diarization.
    #[serde(default)]
    pub(super) asr_only: bool,
    /// BCP 47 tag or auto; omit to keep.
    pub(super) language: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ImportInput {
    /// File or folder, instead of manifest.
    pub(super) path: Option<PathBuf>,
    /// Inline meeting manifest.
    pub(super) manifest: Option<serde_json::Map<String, Value>>,
    pub(super) kind: Option<ImportKindArg>,
    /// false selects other_audio.
    pub(super) diarize: Option<bool>,
    pub(super) title: Option<String>,
    /// Local date/time or RFC 3339.
    pub(super) date: Option<String>,
    #[serde(default)]
    pub(super) participants: Vec<String>,
    /// Defaults to config unless Move.
    pub(super) handling: Option<McpHandling>,
    /// BCP 47 tag.
    pub(super) language: Option<String>,
    /// Auto-detect language.
    #[serde(default)]
    pub(super) auto_language: bool,
}

impl ImportInput {
    pub(super) fn into_args(self, dry_run: bool) -> Result<ImportArgs> {
        if self.path.is_some() == self.manifest.is_some() {
            return Err(Error::InvalidInput(
                "supply exactly one of path or an inline manifest".into(),
            ));
        }
        if self.auto_language && self.language.is_some() {
            return Err(Error::InvalidInput(
                "choose language or auto_language".into(),
            ));
        }
        if matches!(
            (self.kind, self.diarize),
            (Some(ImportKindArg::OtherAudio), Some(true))
                | (Some(ImportKindArg::Meeting), Some(false))
        ) {
            return Err(Error::InvalidInput("kind and diarize disagree".into()));
        }
        if self.manifest.is_some()
            && (self.language.is_some()
                || self.auto_language
                || self.date.is_some()
                || self.title.is_some()
                || !self.participants.is_empty())
        {
            return Err(Error::InvalidInput(
                "supply the title, date, language and participants inside the manifest".into(),
            ));
        }
        Ok(ImportArgs {
            action: None,
            kind: self.kind,
            no_diarize: self.diarize == Some(false),
            transcribe_only: false,
            out: None,
            dry_run,
            path: self.path,
            manifest: None,
            manifest_content: self.manifest.map(Value::Object),
            handling: self.handling.map(Into::into),
            lang: self.language,
            auto_language: self.auto_language,
            title: self.title,
            date: self.date,
            participants: self.participants,
            spec_stdin: false,
            enrich: false,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum McpHandling {
    Copy,
    Reference,
}

impl From<McpHandling> for HandlingArg {
    fn from(handling: McpHandling) -> Self {
        match handling {
            McpHandling::Copy => Self::Copy,
            McpHandling::Reference => Self::Reference,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct MeetingClipInput {
    pub(super) meeting_id: String,
    /// Start (`HH:MM:SS` or seconds).
    pub(super) from: String,
    /// End (`HH:MM:SS` or seconds).
    pub(super) to: String,
    /// New `.wav` path outside library/data dir.
    pub(super) out: PathBuf,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PersonClipInput {
    /// Person ID/name/alias/email.
    pub(super) person: String,
    /// From list_person_samples.
    pub(super) sample_id: String,
    /// New `.wav` path outside library/data dir.
    pub(super) out: PathBuf,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UndoPersonInput {
    /// Person ID/name/alias/email.
    pub(super) person: String,
    pub(super) undo_id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct AppPermissionInput {
    pub(super) permission: AppPermissionArg,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SetAppSettingInput {
    pub(super) setting: AppSetting,
    pub(super) enabled: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TextSizeInput {
    pub(super) size: ReadingSizeArg,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ThemeInput {
    /// Theme choice.
    pub(super) theme: ThemeArg,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct AppLanguageInput {
    /// App UI language.
    pub(super) language: AppLanguageArg,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct GroupingInput {
    pub(super) preset: GroupingPreset,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct NamingInput {
    pub(super) preset: NamingPreset,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DefaultLanguageInput {
    /// BCP 47 tag or `auto`.
    pub(super) language: String,
}

const _: () = assert!(broscribe_core::config::MAX_PREFERRED_LANGUAGES == 32);

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PreferredLanguagesInput {
    /// Ordered BCP 47 language tags (1–32 entries).
    #[schemars(length(min = 1, max = 32))]
    pub(super) languages: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WordsInput {
    /// Up to 1,000 single-line hints (<=256 UTF-8 B each).
    #[schemars(length(max = 1000))]
    pub(super) words: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ReplaceWordsInput {
    /// Exact array from `get_word_list`.
    #[schemars(length(max = 1000))]
    pub(super) baseline: Vec<String>,
    /// New full list (`[]` clears; <=1,000, <=256 B each).
    #[schemars(length(max = 1000))]
    pub(super) words: Vec<String>,
    /// `true` to confirm replacement, including any omitted terms.
    #[serde(default)]
    pub(super) confirm: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RemoveWordInput {
    /// Word from get_word_list.
    pub(super) word: String,
    /// `true` to confirm removal.
    #[serde(default)]
    pub(super) confirm: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SetHandlingInput {
    pub(super) handling: McpHandling,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct EnableConsentReminderInput {}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ToggleInput {
    pub(super) enabled: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct AutomaticSummariesInput {
    pub(super) enabled: Option<bool>,
    pub(super) recorded: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct MicrophoneChannelInput {
    pub(super) device: String,
    pub(super) channel: Option<std::num::NonZeroU16>,
    #[serde(default)]
    pub(super) average: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PinInput {
    /// Device ID (exactly one of `device` or `clear`).
    pub(super) device: Option<String>,
    /// Restore system default.
    #[serde(default)]
    pub(super) clear: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PullModelInput {
    pub(super) id: String,
    /// Reinstall even if present.
    #[serde(default)]
    pub(super) force: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UseModelInput {
    /// Registry model ID, text-embedding provider ID, or `"off"` for `text_embedding`
    /// to disable semantic search (keyword search stays on).
    pub(super) id: String,
    /// Role (e.g. `asr`, `speaker_embedding`, `text_embedding`).
    pub(super) role: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ProfileInput {
    /// Profile ID (omit with `pull: true` for active profile).
    pub(super) profile: Option<String>,
    /// Download required models.
    #[serde(default)]
    pub(super) pull: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ContactsInput {
    /// Up to 1,000 contacts (<=16 emails each, <=256 B/line).
    #[schemars(length(max = 1000))]
    pub(super) contacts: Vec<SetupContact>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SelfInput {
    pub(super) name: Option<String>,
    #[serde(default)]
    pub(super) emails: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TrySetupInput {
    /// Use bundled example instead of mic.
    #[serde(default)]
    pub(super) model_example: bool,
    /// Time only the ASR model (needs model_example).
    #[serde(default)]
    pub(super) asr_only: bool,
    /// Mic duration in seconds (1–25).
    pub(super) seconds: Option<f64>,
    pub(super) device: Option<String>,
    pub(super) language: Option<String>,
    #[serde(default)]
    pub(super) save_as_meeting: bool,
    pub(super) session_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DeferInput {
    /// `true` defers; `false` resumes.
    pub(super) enabled: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RecordingPermissionInput {
    /// Permission to request; omit to check only.
    pub(super) permission: Option<SetupAudioPermission>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct AudioCheckInput {
    /// Save result and complete setup step.
    #[serde(default)]
    pub(super) save: bool,
    /// Override echo handling (requires `save: true`).
    pub(super) echo_handling: Option<EchoHandlingArg>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SetupStepInput {
    pub(super) step: CompletableStep,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct NewTemplateInput {
    pub(super) template_id: String,
    pub(super) name: String,
    pub(super) description: Option<String>,
    pub(super) body: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct EditTemplateInput {
    /// From list_templates.
    pub(super) template_id: String,
    pub(super) name: Option<String>,
    pub(super) description: Option<String>,
    pub(super) body: Option<String>,
    /// Displayed definition to fence conflicting edits.
    pub(super) baseline: Option<TemplateBaseline>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TemplateAutoInput {
    /// From list_templates.
    pub(super) template_id: String,
    pub(super) enabled: bool,
}

pub(super) struct RequiredNullableString(pub(super) Option<String>);

impl schemars::JsonSchema for RequiredNullableString {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("RequiredNullableString")
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({ "type": ["string", "null"] })
    }
}

fn required_nullable<'de, D>(de: D) -> std::result::Result<RequiredNullableString, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(de).map(RequiredNullableString)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DefaultTemplateInput {
    /// From list_templates; null for standard summary.
    #[serde(deserialize_with = "required_nullable")]
    pub(super) template: RequiredNullableString,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct InstructionsInput {
    /// Up to 4,000 chars (`""` clears).
    pub(super) instructions: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ProviderConfigurationInput {
    /// From list_providers.
    pub(super) id: String,
    /// Base URL (no credentials).
    pub(super) base_url: String,
    pub(super) model: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ProviderModelInput {
    pub(super) id: String,
    #[serde(deserialize_with = "required_nullable")]
    pub(super) model: RequiredNullableString,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PersonPhotoInput {
    /// Person ID/name/alias/email.
    pub(super) person: String,
    /// Qualified Microsoft account (Google is provider-wide).
    pub(super) account: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CalendarClientInput {
    pub(super) client_id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SystemCalendarsInput {
    pub(super) calendar_ids: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SelectCalendarsInput {
    pub(super) integration: IntegrationArg,
    /// Corporate account ID (Microsoft).
    pub(super) account: Option<String>,
    /// Account generation from `list_calendars`.
    pub(super) generation: u64,
    /// From `list_calendars`.
    pub(super) selection_generation: u64,
    /// Microsoft routing targets (`[]` clears).
    pub(super) targets: Option<Vec<CalendarRoute>>,
    /// Google calendar IDs (`[]` clears).
    pub(super) calendar_ids: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RemoveCalendarInput {
    pub(super) account: String,
    pub(super) generation: u64,
    pub(super) selection_generation: u64,
    pub(super) target: CalendarRoute,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SyncAccountInput {
    pub(super) account: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PeopleQueryInput {
    pub(super) query: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct LibraryMeetingsInput {
    pub(super) query: Option<String>,
    pub(super) person: Option<String>,
    pub(super) tag: Option<String>,
    pub(super) topic: Option<String>,
    pub(super) app: Option<String>,
    pub(super) source: Option<MeetingSourceArg>,
    pub(super) needs_names: Option<bool>,
    pub(super) has_summary: Option<bool>,
    pub(super) order: Option<MeetingOrderArg>,
    /// `30d`, `YYYY-MM-DD`, RFC 3339.
    pub(super) since: Option<String>,
    /// End bound.
    pub(super) until: Option<String>,
    /// Max rows, 1–500 (default 20; not with `page_size`).
    pub(super) limit: Option<usize>,
    /// Page size, 1–500 (not with `include_transcripts`).
    pub(super) page_size: Option<usize>,
    /// Cursor from previous page (requires `page_size`).
    pub(super) cursor: Option<String>,
    /// Include top transcript match per meeting.
    #[serde(default)]
    pub(super) include_transcripts: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DirectoryEmailInput {
    pub(super) person: String,
    pub(super) email: String,
    /// `google:N` or `provider/account_id:N`.
    pub(super) account_generation: String,
    /// Optional field hashes from `get_person`.
    pub(super) expected: Option<PersonRevisionInput>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct NoticeInput {
    pub(super) notice_id: String,
    pub(super) action: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ExportFileInput {
    pub(super) meeting_id: String,
    pub(super) format: ExportFormatArg,
    /// Sections; omit for all except Saved Notes.
    #[serde(default)]
    pub(super) include: Vec<String>,
    /// Off by default. Needs notes.
    pub(super) include_saved_notes: Option<bool>,
    /// Timed notes and bookmarks (default true).
    pub(super) include_timed_notes: Option<bool>,
    #[serde(default)]
    pub(super) no_timestamps: bool,
    /// Transcript translation tag (md, srt).
    pub(super) translation: Option<String>,
    pub(super) out: PathBuf,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct UpcomingCalendarArgs {
    /// Include earlier events today.
    pub(super) include_today: Option<bool>,
    /// 1–100, default 10.
    pub(super) limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DismissFailedJobInput {
    /// Failed job from list_activity.
    pub(super) job_id: String,
    /// Optional attempt token to fence newer failures.
    pub(super) attempt: Option<String>,
}
