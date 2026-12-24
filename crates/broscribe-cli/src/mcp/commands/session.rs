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
    Bookmark {
        meeting: String,
        at_s: f64,
        label: Option<String>,
        #[serde(default)]
        remove: bool,
    },
    EditTranscriptText {
        meeting: String,
        edits: Vec<TranscriptTextEditEntry>,
        fence: Option<TranscriptFence>,
    },
    ReplaceText {
        meeting: String,
        find: String,
        replace: String,
        #[serde(default = "whole_words")]
        whole_words: bool,
        /// From the preview.
        revision: Option<String>,
        #[serde(default)]
        confirm: bool,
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

fn whole_words() -> bool {
    true
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SessionEditInput {
    edit: SessionEdit,
}

#[tool_router(router = session_writes, vis = "pub(in crate::mcp)")]
impl Server {
    #[tool(
        description = "Apply, undo or redo a meeting/identity edit in this connection's session. `unconfirm`, `remove_sample` and `replace_text` preview first.",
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
                let preview = move |lib: &Library| {
                    let fence = fence.map(|f| ops::SpeakerFence {
                        speaker_namespace: f.speaker_namespace,
                        grouping_revision: f.grouping_revision,
                    });
                    let preview = ops::check_unconfirm_request(
                        lib,
                        &meeting_id(&meeting)?,
                        speaker_id(&speaker)?,
                        person.as_deref(),
                        fence.as_ref(),
                        revision.as_deref(),
                    )?;
                    let mut value = crate::to_value(&preview)?;
                    value["preview"] = json!(true);
                    Ok(value)
                };
                return self.session_preview(&ctx, preview).await;
            }
            SessionEdit::RemoveSample {
                person,
                sample_id,
                confirm: false,
            } => {
                let preview = move |lib: &Library| {
                    crate::cmd::identity_checks::remove_sample_preview(lib, &person, &sample_id)
                };
                return self.session_preview(&ctx, preview).await;
            }
            SessionEdit::ReplaceText {
                meeting,
                find,
                replace,
                whole_words,
                confirm: false,
                ..
            } => {
                let preview = move |lib: &Library| {
                    crate::cmd::replacement_preview(
                        lib,
                        &meeting_id(&meeting)?,
                        &find,
                        &replace,
                        whole_words,
                    )
                };
                return self.session_preview(&ctx, preview).await;
            }
            SessionEdit::ReplaceText { revision: None, .. } => {
                return reply::<Value>(Err(Error::InvalidInput(
                    "Preview first, then confirm with its `revision`.".into(),
                )));
            }
            SessionEdit::ReplaceText {
                meeting,
                find,
                replace,
                whole_words,
                revision,
                confirm: true,
            } => json!({
                "action": "replace_text",
                "meeting": meeting,
                "find": find,
                "replace": replace,
                "whole_words": whole_words,
                "revision": revision,
            }),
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

impl Server {
    /// A read-only preview beside the session's Undo and Redo state. A
    /// running edit holds the history while it waits for the library, so its
    /// lock is taken off the protocol thread and released before the preview
    /// reads anything. MCP may have been turned off during that wait.
    async fn session_preview(
        &self,
        ctx: &RequestContext<RoleServer>,
        preview: impl FnOnce(&Library) -> Result<Value> + Send + 'static,
    ) -> CallToolResult {
        let history = Arc::clone(&self.edit_history);
        let cancel = Cancel::of(ctx);
        let data_dir = self.data_dir.clone();
        #[cfg(test)]
        let admitted = self.hooks.admitted.clone();
        let result = self.gated(ctx, move |lib, _| {
            #[cfg(test)]
            if let Some(admitted) = &admitted {
                admitted();
            }
            let (can_undo, can_redo) = history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .status();
            cancel.check()?;
            enabled_config(&data_dir)?;
            Ok(json!({ "result": preview(&lib)?, "can_undo": can_undo, "can_redo": can_redo }))
        });
        reply_value(result.await)
    }
}
