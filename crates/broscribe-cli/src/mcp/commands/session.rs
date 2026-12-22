//! The reversible subset of CLI meeting edits, scoped to one MCP connection.

use super::input::*;
use super::*;

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum SessionActionStatus {
    Open,
    Done,
    Dropped,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SessionActionEdit {
    /// Local person ID.
    owner: Option<String>,
    #[serde(default)]
    clear_owner: bool,
    /// `YYYY-MM-DD`
    due: Option<String>,
    #[serde(default)]
    clear_due: bool,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SessionIdentityCheckDecision {
    meeting_id: String,
    speaker_id: String,
    person_id: String,
    revision: String,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SessionSampleOutlierDecision {
    person_id: String,
    sample_id: String,
    revision: String,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum SessionEdit {
    Rename {
        meeting: String,
        title: String,
    },
    Tags {
        meeting: String,
        #[serde(default)]
        add: Vec<String>,
        #[serde(default)]
        remove: Vec<String>,
    },
    AttributeLines {
        meeting: String,
        fingerprints: Vec<Fingerprint>,
        /// Person ref; omit to clear.
        person: Option<String>,
    },
    SetNotes {
        meeting: String,
        /// Saved Notes (local only); omit to clear.
        body: Option<String>,
        /// `notes_revision` from `show_meeting_record`.
        revision: Option<String>,
    },
    EditTranscriptText {
        meeting: String,
        edits: Vec<TranscriptTextEditEntry>,
        fence: Option<TranscriptFence>,
    },
    SplitTranscriptLine {
        meeting: String,
        fingerprints: Vec<Fingerprint>,
        word_index: usize,
        split_at_s: Option<f64>,
        speaker_id: Option<String>,
        fence: Option<TranscriptFence>,
    },
    MergeTranscriptLines {
        meeting: String,
        into: Vec<Fingerprint>,
        from: Vec<Fingerprint>,
        into_person: Option<String>,
        from_person: Option<String>,
        #[serde(default)]
        speaker_revisions: std::collections::BTreeMap<String, String>,
        fence: Option<TranscriptFence>,
    },
    ActionStatus {
        meeting: String,
        id: String,
        status: SessionActionStatus,
    },
    EditAction {
        meeting: String,
        id: String,
        edit: SessionActionEdit,
    },
    SpeakerReview {
        meeting: String,
        speaker: String,
        /// `true` dismisses; `false` restores.
        dismiss: bool,
        fence: Option<TranscriptFence>,
    },
    Name {
        meeting: String,
        speaker: String,
        person: String,
        fence: Option<TranscriptFence>,
    },
    Unconfirm {
        meeting: String,
        speaker: String,
        person: Option<String>,
        fence: Option<TranscriptFence>,
        revision: Option<String>,
        /// `true` to unconfirm and drop samples; omit/false to preview.
        #[serde(default)]
        confirm: bool,
    },
    RemoveSample {
        person: String,
        sample_id: String,
        /// `true` to remove sample; omit/false to preview.
        #[serde(default)]
        confirm: bool,
    },
    KeepIdentification {
        decision: SessionIdentityCheckDecision,
    },
    KeepSample {
        decision: SessionSampleOutlierDecision,
    },
    ReopenIdentification {
        person: String,
        /// With `speaker` for one alert; omit both for all.
        meeting: Option<String>,
        speaker: Option<String>,
    },
    ReopenSample {
        person: String,
        sample_id: String,
    },
    Undo,
    Redo,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SessionEditInput {
    edit: SessionEdit,
}

#[tool_router(router = session_writes, vis = "pub(in crate::mcp)")]
impl Server {
    #[tool(
        description = "Apply, undo or redo a meeting/identity edit in this connection's session. `unconfirm` and `remove_sample` preview unless `confirm: true`.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn edit_meeting_session(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SessionEditInput>,
    ) -> CallToolResult {
        let payload = match p.edit {
            SessionEdit::Unconfirm {
                meeting,
                speaker,
                person,
                fence,
                revision,
                confirm: false,
            } => {
                let (can_undo, can_redo) = self
                    .edit_history
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .status();
                let res = async {
                    let mid = meeting_id(&meeting)?;
                    let sid = speaker_id(&speaker)?;
                    let fence = fence.map(|f| ops::SpeakerFence {
                        speaker_namespace: f.speaker_namespace,
                        grouping_revision: f.grouping_revision,
                    });
                    self.gated(&ctx, move |lib, _| {
                        let preview = ops::check_unconfirm_request(
                            &lib,
                            &mid,
                            sid,
                            person.as_deref(),
                            fence.as_ref(),
                            revision.as_deref(),
                        )?;
                        let mut value = crate::to_value(&preview)?;
                        value["preview"] = json!(true);
                        Ok(json!({
                            "result": value,
                            "can_undo": can_undo,
                            "can_redo": can_redo,
                        }))
                    })
                    .await
                }
                .await;
                return reply_value(res);
            }
            SessionEdit::RemoveSample {
                person,
                sample_id,
                confirm: false,
            } => {
                let (can_undo, can_redo) = self
                    .edit_history
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .status();
                let res = self
                    .gated(&ctx, move |lib, _| {
                        let preview = crate::cmd::identity_checks::remove_sample_preview(
                            &lib, &person, &sample_id,
                        )?;
                        Ok(json!({
                            "result": preview,
                            "can_undo": can_undo,
                            "can_redo": can_redo,
                        }))
                    })
                    .await;
                return reply_value(res);
            }
            SessionEdit::Unconfirm {
                meeting,
                speaker,
                person,
                fence,
                revision,
                confirm: true,
            } => json!({
                "action": "unconfirm",
                "meeting": meeting,
                "speaker": speaker,
                "person": person,
                "fence": fence,
                "revision": revision,
            }),
            SessionEdit::RemoveSample {
                person,
                sample_id,
                confirm: true,
            } => json!({
                "action": "remove_sample",
                "person": person,
                "sample_id": sample_id,
            }),
            SessionEdit::EditTranscriptText {
                meeting,
                edits,
                fence,
            } => {
                let mut text_edits = Vec::new();
                let mut restore = Vec::new();
                for entry in edits {
                    match entry.text {
                        Some(text) => {
                            text_edits
                                .push(json!({ "fingerprint": entry.fingerprint, "text": text }));
                        }
                        None => restore.push(entry.fingerprint),
                    }
                }
                json!({
                    "action": "edit_transcript_text",
                    "meeting": meeting,
                    "edits": text_edits,
                    "restore": restore,
                    "fence": fence,
                })
            }
            SessionEdit::SplitTranscriptLine {
                meeting,
                fingerprints,
                word_index,
                split_at_s,
                speaker_id,
                fence,
            } => json!({
                "action": "split_transcript_line",
                "meeting": meeting,
                "fingerprints": fingerprints,
                "word_index": word_index,
                "split_at_s": split_at_s,
                "speaker_id": speaker_id,
                "fence": fence,
            }),
            SessionEdit::MergeTranscriptLines {
                meeting,
                into,
                from,
                into_person,
                from_person,
                speaker_revisions,
                fence,
            } => json!({
                "action": "merge_transcript_lines",
                "meeting": meeting,
                "into": into,
                "from": from,
                "into_person": into_person,
                "from_person": from_person,
                "speaker_revisions": speaker_revisions,
                "fence": fence,
            }),
            other => json!(other),
        };
        self.command_write(
            &ctx,
            Command::Identity {
                action: IdentityCmd::EditSession,
            },
            Some(payload.to_string()),
        )
        .await
    }
}
