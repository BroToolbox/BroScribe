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
    /// New local person ID for the owner.
    owner: Option<String>,
    /// Clear the owner assignment.
    #[serde(default)]
    clear_owner: bool,
    /// New due date (YYYY-MM-DD).
    due: Option<String>,
    /// Clear the due date.
    #[serde(default)]
    clear_due: bool,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SessionIdentityCheckDecision {
    /// Meeting ID (m-…).
    meeting_id: String,
    /// Speaker ID from the meeting (S1, S2, …).
    speaker_id: String,
    /// Person ID (p-…).
    person_id: String,
    /// Evidence revision from `recheck_identifications`.
    revision: String,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SessionSampleOutlierDecision {
    /// Person ID (p-…).
    person_id: String,
    /// Stored voice sample ID from `recheck_identifications`.
    sample_id: String,
    /// Evidence revision from `recheck_identifications`.
    revision: String,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum SessionEdit {
    Rename {
        /// Meeting ID (m-…).
        meeting: String,
        /// New meeting title.
        title: String,
    },
    Tags {
        /// Meeting ID (m-…).
        meeting: String,
        /// Tags to add.
        #[serde(default)]
        add: Vec<String>,
        /// Tags to remove.
        #[serde(default)]
        remove: Vec<String>,
    },
    AttributeLines {
        /// Meeting ID (m-…).
        meeting: String,
        /// Exact fingerprints of the reviewed lines.
        fingerprints: Vec<Fingerprint>,
        /// Person reference. Omit to restore speaker attribution.
        person: Option<String>,
    },
    ActionStatus {
        /// Meeting ID (m-…).
        meeting: String,
        /// Action item ID.
        id: String,
        /// New action item status.
        status: SessionActionStatus,
    },
    EditAction {
        /// Meeting ID (m-…).
        meeting: String,
        /// Action item ID.
        id: String,
        /// New or cleared action item fields.
        edit: SessionActionEdit,
    },
    SpeakerReview {
        /// Meeting ID (m-…).
        meeting: String,
        /// Speaker ID from the meeting.
        speaker: String,
        /// True to dismiss the review; false to restore it.
        dismiss: bool,
        /// Optional speaker namespace and grouping revision from the displayed meeting.
        fence: Option<TranscriptFence>,
    },
    Name {
        /// Meeting ID (m-…).
        meeting: String,
        /// Speaker ID from the meeting.
        speaker: String,
        /// A person ID, name or e-mail.
        person: String,
        /// Optional speaker namespace and grouping revision from the displayed meeting.
        fence: Option<TranscriptFence>,
    },
    Unconfirm {
        /// Meeting ID (m-…).
        meeting: String,
        /// Speaker ID from the meeting.
        speaker: String,
        /// Optional person ID, name or e-mail the speaker must still be confirmed as.
        person: Option<String>,
        /// Optional speaker namespace and grouping revision from the displayed meeting.
        fence: Option<TranscriptFence>,
        /// Optional speaker revision from the displayed meeting.
        revision: Option<String>,
        /// Set true to unconfirm the speaker and drop its learned samples. Omit or set false for a read-only preview.
        #[serde(default)]
        confirm: bool,
    },
    RemoveSample {
        /// A person ID, name or e-mail.
        person: String,
        /// Stored voice sample ID.
        sample_id: String,
        /// Set true to remove the voice sample. Omit or set false for a read-only preview.
        #[serde(default)]
        confirm: bool,
    },
    KeepIdentification {
        /// Exact alert decision returned by `recheck_identifications`.
        decision: SessionIdentityCheckDecision,
    },
    KeepSample {
        /// Exact sample-outlier decision returned by `recheck_identifications`.
        decision: SessionSampleOutlierDecision,
    },
    ReopenIdentification {
        /// A person ID, name or e-mail.
        person: String,
        /// Optional meeting ID (m-…). Give with speaker to reopen one alert, or omit both to reopen all.
        meeting: Option<String>,
        /// Optional speaker ID from the meeting.
        speaker: Option<String>,
    },
    ReopenSample {
        /// A person ID, name or e-mail.
        person: String,
        /// Stored voice sample ID.
        sample_id: String,
    },
    Undo,
    Redo,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SessionEditInput {
    /// Reversible edit, undo or redo in this MCP connection.
    edit: SessionEdit,
}

#[tool_router(router = session_writes, vis = "pub(in crate::mcp)")]
impl Server {
    #[tool(
        description = "Apply, undo or redo an identity or meeting edit in this MCP connection. Destructive actions (`unconfirm`, `remove_sample`) return a read-only preview unless `confirm: true` is set. Returns the CLI edit-session result and whether undo and redo are available.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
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
                return reply(res);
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
                return reply(res);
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
