//! The observable Activity data consumed by the shell.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use broscribe_core::Library;
use broscribe_core::activity::{
    self, ActivityAction, ActivityItem, ActivityKind, ActivityProgress, ActivityState,
    ActivityVerb, CleanupDetails, RECENT_FOR, UNREADABLE_CLEANUP_LIST_ROW,
};
use broscribe_core::cleanup::LeftItem;
use broscribe_core::schema::now;
use broscribe_ipc::protocol::DiscardReceipt;
use broscribe_ipc::recording_words::UNTITLED_MEETING;
use broscribe_ipc::{Event, StoppedRecordingState};
use broscribe_platform_native::NativePlatform;
use chrono::{DateTime, FixedOffset};
use gpui::{App, Context, Entity, Subscription, Task};

use crate::daemon::{DaemonClient, DaemonEvent};

/// Implemented by state that belongs to the app, such as download progress
/// received over a child process's pipes.
pub trait ActivityProvider {
    fn activity_items(&self) -> Vec<ActivityItem>;
}

type DownloadAction = Rc<dyn Fn(&mut App) -> bool>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordingRetries {
    library: String,
    sessions: HashSet<String>,
}

fn matches_library(reported: &str, library: &Path) -> bool {
    let reported_path = Path::new(reported);
    reported_path.is_absolute()
        && !reported.contains(char::REPLACEMENT_CHARACTER)
        && library.canonicalize().ok().is_some_and(|open| {
            reported_path
                .canonicalize()
                .is_ok_and(|agent| agent == open)
        })
}

struct DownloadRow {
    name: String,
    item: ActivityItem,
}

const COMMAND_REFRESH_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandStatus {
    Sending,
    AwaitingRefresh,
}

struct CommandReceipt {
    action: ActivityAction,
    state: ActivityState,
    started_at: DateTime<FixedOffset>,
    failure_attempt: Option<String>,
    timeout: Option<Task<()>>,
}

impl CommandReceipt {
    fn matches(&self, item: &ActivityItem) -> bool {
        if self.action.verb == ActivityVerb::Cancel {
            // The cancel arguments already carry the generation run token.
            // Queued can become Running while the same run is being cancelled.
            item.actions.contains(&self.action)
        } else {
            item.state == self.state
                && item.started_at == self.started_at
                && item.failure_attempt == self.failure_attempt
        }
    }
}

#[derive(Default)]
pub struct ActivityFeed {
    queue: Vec<ActivityItem>,
    cleanup_details: HashMap<String, CleanupDetails>,
    removal_results: Vec<(ActivityItem, String, Option<std::path::PathBuf>)>,
    local: BTreeMap<&'static str, LocalActivity>,
    downloads: BTreeMap<String, DownloadRow>,
    shown: Vec<ActivityItem>,
    commands: BTreeMap<String, CommandReceipt>,
    download_actions: BTreeMap<String, (DownloadAction, Option<DownloadAction>)>,
    recording_retries: Option<RecordingRetries>,
    queue_recording_retries: Option<RecordingRetries>,
    daemon_subscription: Option<Subscription>,
    next_id: u64,
    loading: bool,
    refresh_again: bool,
    expiry: Option<(DateTime<FixedOffset>, Task<()>)>,
    lease_check: Option<Task<()>>,
}

struct LocalActivity {
    items: Vec<ActivityItem>,
    details: Option<String>,
}

impl ActivityFeed {
    /// Observe this entity for changes, then read the current rows.
    pub fn items(&self) -> &[ActivityItem] {
        &self.shown
    }

    /// The items behind a pending removal's row, with their paths: what
    /// Copy details puts on the clipboard.
    pub(crate) fn cleanup_details(&self, id: &str) -> Option<&str> {
        self.cleanup_details
            .get(id)
            .map(|details| details.text.as_str())
            .filter(|text| !text.is_empty())
            .or_else(|| {
                self.local.values().find_map(|local| {
                    local
                        .details
                        .as_deref()
                        .filter(|_| local.items.iter().any(|row| row.id == id))
                })
            })
            .or_else(|| {
                self.removal_results
                    .iter()
                    .find(|(item, _, _)| item.id == id)
                    .map(|(_, details, _)| details.as_str())
            })
    }

    pub(crate) fn cleanup_folder(&self, id: &str) -> Option<&std::path::Path> {
        self.cleanup_details
            .get(id)
            .and_then(|details| details.folder.as_deref())
            .or_else(|| {
                self.removal_results
                    .iter()
                    .find(|(item, _, _)| item.id == id)
                    .and_then(|(_, _, folder)| folder.as_deref())
            })
    }

    pub(crate) fn removal_completed(
        &mut self,
        label: String,
        result: crate::views::removal_result::LeftInPlace,
        cx: &mut Context<Self>,
    ) {
        self.next_id += 1;
        self.removal_completed_at(
            format!("removal-result:{}", self.next_id),
            label,
            result,
            now(),
            cx,
        );
    }

    fn removal_completed_at(
        &mut self,
        id: String,
        label: String,
        result: crate::views::removal_result::LeftInPlace,
        at: DateTime<FixedOffset>,
        cx: &mut Context<Self>,
    ) {
        self.removal_results.retain(|(row, _, _)| row.id != id);
        self.removal_results.push((
            ActivityItem {
                id,
                kind: ActivityKind::Other,
                label,
                meeting: None,
                state: ActivityState::DoneRecently,
                progress: ActivityProgress {
                    fraction: None,
                    words: result.words,
                },
                started_at: at,
                failure_attempt: None,
                actions: Vec::new(),
                expires_at: Some(at + RECENT_FOR),
                related_meetings: Vec::new(),
                import_path: None,
            },
            result.details,
            result.folder,
        ));
        self.publish(cx);
    }

    fn show_discard(
        &mut self,
        session: &str,
        receipt: &DiscardReceipt,
        items: &[LeftItem],
        cx: &mut Context<Self>,
    ) {
        let id = format!("discard-result:{session}");
        let at = receipt.completed_at;
        if at + RECENT_FOR <= now()
            || items.is_empty()
            || self
                .removal_results
                .iter()
                .any(|(row, _, _)| row.id == id && row.started_at == at)
        {
            return;
        }
        let name = receipt
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                receipt
                    .started_at
                    .map(|at| crate::ui::format::recording_from(&at.fixed_offset()))
            })
            .unwrap_or_else(|| UNTITLED_MEETING.into());
        let outcome = if receipt.recording_remains {
            "Recording left in place"
        } else {
            "Discarded"
        };
        let has_legacy = items
            .iter()
            .any(|item| item.reason == broscribe_core::cleanup::Left::LegacyAudio);
        let words = if has_legacy {
            broscribe_core::cleanup::LEGACY_AUDIO_LEFT_MESSAGE.into()
        } else {
            match items.len() {
                1 => "One file or folder was left in place.".into(),
                count => format!("{count} files or folders were left in place."),
            }
        };
        let folder = has_legacy
            .then(|| crate::views::removal_result::legacy_folder(items))
            .flatten();
        let details = LeftItem::details(items);
        self.removal_completed_at(
            id,
            format!("{outcome} · {name}"),
            crate::views::removal_result::LeftInPlace {
                words,
                details: format!("Recording session: {session}\n{details}"),
                folder,
            },
            at,
            cx,
        );
    }

    pub(crate) fn cleanup_target_name(&self, id: &str) -> Option<&str> {
        self.cleanup_details.get(id)?.target_name.as_deref()
    }

    pub(crate) fn cleanup_interruption_warning(&self, id: &str) -> Option<&'static str> {
        self.cleanup_details.get(id)?.interruption_warning
    }

    pub(crate) fn cleanup_target(&self, id: &str) -> Option<&broscribe_core::cleanup::Target> {
        self.cleanup_details.get(id)?.target.as_ref()
    }

    pub(crate) fn pending_removals(&self) -> impl Iterator<Item = &ActivityItem> {
        self.shown
            .iter()
            .filter(|item| self.cleanup_target(&item.id).is_some())
    }

    pub(crate) fn pending_removals_problem(&self) -> Option<&str> {
        self.shown
            .iter()
            .find(|item| item.id == UNREADABLE_CLEANUP_LIST_ROW)
            .map(|item| item.progress.words.as_str())
    }

    pub(crate) fn command_status(&self, item: &ActivityItem) -> Option<CommandStatus> {
        let receipt = self.commands.get(&item.id)?;
        if receipt.timeout.is_none() {
            Some(CommandStatus::Sending)
        } else {
            receipt
                .matches(item)
                .then_some(CommandStatus::AwaitingRefresh)
        }
    }

    pub(crate) fn begin_command(
        &mut self,
        item: &ActivityItem,
        action: &ActivityAction,
        cx: &mut Context<Self>,
    ) -> bool {
        use std::collections::btree_map::Entry;

        let Entry::Vacant(slot) = self.commands.entry(item.id.clone()) else {
            return false;
        };
        slot.insert(CommandReceipt {
            action: action.clone(),
            state: item.state,
            started_at: item.started_at,
            failure_attempt: item.failure_attempt.clone(),
            timeout: None,
        });
        cx.notify();
        true
    }

    pub(crate) fn finish_command(&mut self, id: &str, succeeded: bool, cx: &mut Context<Self>) {
        let Some(receipt) = self.commands.get_mut(id) else {
            return;
        };
        if succeeded
            && self
                .queue
                .iter()
                .any(|item| item.id == id && receipt.matches(item))
        {
            let id = id.to_owned();
            receipt.timeout = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(COMMAND_REFRESH_TIMEOUT)
                    .await;
                let _ = this.update(cx, |feed, cx| {
                    feed.commands.remove(&id);
                    cx.notify();
                });
            }));
        } else {
            self.commands.remove(id);
        }
        cx.notify();
    }

    pub(crate) fn observe_daemon(
        &mut self,
        daemon: &Entity<DaemonClient>,
        library: Library,
        cx: &mut Context<Self>,
    ) {
        self.set_recording_retries(None, &library, cx);
        self.daemon_subscription = Some(cx.subscribe(daemon, move |feed, _, event, cx| {
            let retries = match event {
                DaemonEvent::Received(Event::State(state)) => {
                    if !state.discard_receipts.is_empty()
                        && matches_library(&state.library, library.root())
                    {
                        for (id, receipt) in &state.discard_receipts {
                            if let Some(items) = state.discard_left_in_place.get(id) {
                                feed.show_discard(id, receipt, items, cx);
                            }
                        }
                    }
                    let sessions: HashSet<_> = state
                        .stopped
                        .iter()
                        .filter(|recording| {
                            matches!(recording.state, StoppedRecordingState::Failed { .. })
                                && !state
                                    .journal_issues
                                    .iter()
                                    .any(|issue| issue.session_id == recording.session_id)
                        })
                        .map(|recording| recording.session_id.clone())
                        .collect();
                    (!sessions.is_empty()).then(|| RecordingRetries {
                        library: state.library.clone(),
                        sessions,
                    })
                }
                DaemonEvent::Disconnected | DaemonEvent::Received(Event::Lagged { .. }) => None,
                _ => return,
            };
            feed.set_recording_retries(retries, &library, cx);
        }));
    }

    fn set_recording_retries(
        &mut self,
        retries: Option<RecordingRetries>,
        library: &Library,
        cx: &mut Context<Self>,
    ) {
        if retries != self.recording_retries {
            self.recording_retries = retries;
            self.publish(cx);
            self.refresh(library, cx);
        }
    }

    pub(crate) fn register_download_actions(
        &mut self,
        id: String,
        cancel: DownloadAction,
        retry: Option<DownloadAction>,
    ) {
        self.download_actions.insert(id, (cancel, retry));
    }

    pub(crate) fn download_action(&self, id: &str, verb: ActivityVerb) -> Option<DownloadAction> {
        let (cancel, retry) = self.download_actions.get(id)?;
        match verb {
            ActivityVerb::Cancel => Some(cancel.clone()),
            ActivityVerb::Retry => retry.clone(),
            ActivityVerb::Open => None,
        }
    }

    pub(crate) fn set_local_items(
        &mut self,
        key: &'static str,
        items: Vec<ActivityItem>,
        cx: &mut Context<Self>,
    ) {
        self.set_local_items_with_details(key, items, None, cx);
    }

    pub(crate) fn set_local_items_with_details(
        &mut self,
        key: &'static str,
        items: Vec<ActivityItem>,
        details: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.local.insert(key, LocalActivity { items, details });
        self.publish(cx);
    }

    pub(crate) fn refresh(&mut self, lib: &Library, cx: &mut Context<Self>) {
        if self.loading {
            self.refresh_again = true;
            return;
        }
        self.loading = true;
        let library = lib.clone();
        let retries = self.recording_retries.clone();
        let read = cx.background_executor().spawn(async move {
            let mut same_library = None;
            let snapshot = activity::snapshot_with_recording_retries(
                &library,
                &*NativePlatform::process_probe(),
                now(),
                |session| {
                    retries.as_ref().is_some_and(|retries| {
                        retries.sessions.contains(session)
                            && *same_library.get_or_insert_with(|| {
                                matches_library(&retries.library, library.root())
                            })
                    })
                },
            )
            .map(|mut snapshot| {
                for item in &mut snapshot.items {
                    if let Some(error) = snapshot.generation_failures.get(&item.id) {
                        let cause = crate::generation::generation_cause(error);
                        let cause = crate::generation::generation_recovery(
                            &cause,
                            item.kind == ActivityKind::Template,
                        );
                        if !cause.is_empty() {
                            item.progress.words = format!("{}. {cause}", item.label);
                        }
                    }
                }
                snapshot
            });
            (snapshot, retries)
        });
        let lib = lib.clone();
        cx.spawn(async move |this, cx| {
            let (result, retries) = read.await;
            let _ = this.update(cx, |feed, cx| {
                feed.loading = false;
                match result {
                    Ok(snapshot) => {
                        feed.queue = snapshot.items;
                        feed.cleanup_details = snapshot.cleanup_details;
                        feed.commands.retain(|id, receipt| {
                            receipt.timeout.is_none()
                                || feed
                                    .queue
                                    .iter()
                                    .any(|item| item.id == *id && receipt.matches(item))
                        });
                        feed.queue_recording_retries = retries;
                        feed.lease_check = snapshot.next_lease_check.map(|at| {
                            let lib = lib.clone();
                            let delay =
                                at.signed_duration_since(now()).to_std().unwrap_or_default();
                            cx.spawn(async move |this, cx| {
                                cx.background_executor().timer(delay).await;
                                let _ = this.update(cx, |feed, cx| feed.refresh(&lib, cx));
                            })
                        });
                        feed.publish(cx);
                    }
                    Err(e) => tracing::debug!(code = e.code(), "reading activity"),
                }
                if std::mem::take(&mut feed.refresh_again) {
                    feed.refresh(&lib, cx);
                }
            });
        })
        .detach();
    }

    pub(crate) fn start_download(
        &mut self,
        model: &str,
        name: &str,
        cx: &mut Context<Self>,
    ) -> String {
        self.next_id += 1;
        let prefix = format!("settings-download:{model}:");
        let id = format!("{prefix}{}", self.next_id);
        self.downloads
            .retain(|id, row| !id.starts_with(&prefix) || row.item.state == ActivityState::Running);
        self.downloads.insert(
            id.clone(),
            DownloadRow {
                name: name.into(),
                item: download_item(
                    id.clone(),
                    name,
                    now(),
                    None,
                    DownloadActivity::Running(None),
                ),
            },
        );
        self.publish(cx);
        id
    }

    pub(crate) fn update_download(
        &mut self,
        id: &str,
        status: DownloadActivity,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.downloads.get_mut(id) {
            let item = &mut row.item;
            // Progress received while a cancel is in flight cannot re-enable it.
            if !item.actions.iter().any(|a| a.verb == ActivityVerb::Cancel)
                && matches!(status, DownloadActivity::Running(_))
            {
                return;
            }
            *item = download_item(
                item.id.clone(),
                &row.name,
                item.started_at,
                Some(now()),
                status,
            );
            self.publish(cx);
        }
    }

    fn publish(&mut self, cx: &mut Context<Self>) {
        let at = now();
        self.removal_results
            .retain(|(item, _, _)| visible(item, at));
        self.downloads.retain(|_, row| visible(&row.item, at));
        self.download_actions.retain(|id, _| {
            self.downloads.get(id).is_some_and(|row| {
                matches!(
                    row.item.state,
                    ActivityState::Running | ActivityState::Failed
                )
            })
        });
        let mut rows: Vec<_> = self
            .queue
            .iter()
            .filter(|item| visible(item, at))
            .cloned()
            .collect();
        for item in self
            .local
            .values()
            .flat_map(|local| &local.items)
            .filter(|item| visible(item, at))
        {
            // The import sheet can finish before a queue refresh lands.
            // While a matching job is pending, its progress is authoritative.
            // The sheet's terminal row knows its outcome and retry request.
            if item.state != ActivityState::Queued
                && let Some(path) = &item.import_path
                && let Some(row) = rows.iter_mut().find(|row| {
                    row.import_path.as_ref() == Some(path) && row.started_at >= item.started_at
                })
            {
                if item.state != ActivityState::Running
                    && !matches!(row.state, ActivityState::Running | ActivityState::Queued)
                {
                    *row = item.clone();
                }
                continue;
            }
            rows.push(item.clone());
        }
        rows.extend(self.downloads.values().map(|row| row.item.clone()));
        rows.extend(self.removal_results.iter().map(|(item, _, _)| item.clone()));
        // An in-flight queue read cannot restore Retry after disconnect or a
        // newer agent state. Only publish grants proved for the current state.
        if self.recording_retries.is_none()
            || self.recording_retries != self.queue_recording_retries
        {
            for item in &mut rows {
                item.actions.retain(|action| {
                    !matches!(action.command.as_deref(),
                        Some([record, retry, flag, _])
                            if record == "record" && retry == "retry" && flag == "--session")
                });
            }
        }
        activity::sort(&mut rows);
        let expiry = rows.iter().filter_map(|item| item.expires_at).min();
        if expiry != self.expiry.as_ref().map(|(time, _)| *time) {
            self.expiry = expiry.map(|time| {
                let delay = time.signed_duration_since(at).to_std().unwrap_or_default();
                let task = cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(delay).await;
                    let _ = this.update(cx, |feed, cx| {
                        feed.expiry = None;
                        feed.publish(cx);
                    });
                });
                (time, task)
            });
        }
        if rows != self.shown {
            self.shown = rows;
            cx.notify();
        }
    }
}

fn visible(item: &ActivityItem, at: DateTime<FixedOffset>) -> bool {
    item.expires_at.is_none_or(|expires| expires > at)
}

pub(crate) enum DownloadActivity {
    Running(Option<u8>),
    Cancelling,
    Done,
    Cancelled,
    Failed(String),
}

pub(crate) fn download_item(
    id: String,
    name: &str,
    started_at: DateTime<FixedOffset>,
    changed_at: Option<DateTime<FixedOffset>>,
    status: DownloadActivity,
) -> ActivityItem {
    let (state, fraction, words, action) = match status {
        DownloadActivity::Running(pct) => (
            ActivityState::Running,
            pct.map(|p| f64::from(p) / 100.0),
            pct.map_or_else(
                || "Downloading".into(),
                |p| format!("{} downloaded", crate::ui::format::percent(p)),
            ),
            Some(ActivityVerb::Cancel),
        ),
        DownloadActivity::Cancelling => (ActivityState::Running, None, "Stopping".into(), None),
        DownloadActivity::Done => (
            ActivityState::DoneRecently,
            Some(1.0),
            "Downloaded".into(),
            None,
        ),
        DownloadActivity::Cancelled => (
            ActivityState::Stopped,
            None,
            "Download stopped".into(),
            None,
        ),
        DownloadActivity::Failed(words) => (
            ActivityState::Failed,
            None,
            words,
            Some(ActivityVerb::Retry),
        ),
    };
    let kind = ActivityKind::ModelDownload;
    let label = match state {
        ActivityState::DoneRecently => kind.completed_label(name),
        ActivityState::Failed => kind.failed_label(name),
        ActivityState::Stopped => format!("Download stopped · {name}"),
        _ => format!("Downloading {name}"),
    };
    ActivityItem {
        id,
        kind,
        label,
        meeting: None,
        state,
        progress: ActivityProgress { fraction, words },
        failure_attempt: None,
        started_at,
        actions: action.map(ActivityAction::app).into_iter().collect(),
        expires_at: changed_at
            .filter(|_| matches!(state, ActivityState::Stopped | ActivityState::DoneRecently))
            .and_then(|at| at.checked_add_signed(RECENT_FOR)),
        related_meetings: Vec::new(),
        import_path: None,
    }
}

#[cfg(test)]
mod tests {
    use gpui::AppContext as _;

    use super::*;

    #[gpui::test]
    fn af_library_discard_receipts_keep_identity_and_expiry_through_an_alias(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::daemon::SocketTransport;

        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path().join("library")).unwrap();
        let alias = temp.path().join("other");
        std::fs::create_dir(&alias).unwrap();
        let alternate_spelling = alias.join("..").join("library");
        assert_eq!(
            alternate_spelling.canonicalize().unwrap(),
            library.root().canonicalize().unwrap()
        );
        let transport = SocketTransport::new(temp.path().join("data"));
        let daemon = cx.update(|cx| DaemonClient::detached(std::sync::Arc::new(transport), cx));
        let items =
            serde_json::json!([{"path": "/synthetic/.queue/j-synthetic", "reason": "changed"}]);
        let completed = now() - RECENT_FOR / 2;
        let state: broscribe_ipc::DaemonState = serde_json::from_value(serde_json::json!({
            "pid": 123, "version": "synthetic", "protocol": broscribe_ipc::PROTOCOL_VERSION,
            "library": alternate_spelling, "recording": null,
            "jobs": { "running": null, "waiting": 0, "deferred": 0 },
            "preview": { "state": "off" },
            "discard_left_in_place": {"s-recent": items, "s-old": items},
            "discard_receipts": {
                "s-recent": {"title": "Lunar planning", "completed_at": completed},
                "s-old": {"started_at": completed, "completed_at": completed - RECENT_FOR},
            },
        }))
        .unwrap();
        // A fresh Activity feed receives the same daemon snapshot on relaunch.
        for _ in 0..2 {
            let feed = cx.new(|_| ActivityFeed::default());
            feed.update(cx, |feed, cx| {
                feed.observe_daemon(&daemon, library.clone(), cx)
            });
            for _ in 0..2 {
                daemon.update(cx, |daemon, cx| {
                    daemon.received(Event::State(Box::new(state.clone())), cx)
                });
                cx.run_until_parked();
                feed.read_with(cx, |feed, _| {
                    let [row] = feed.items() else {
                        panic!("expected only the recent receipt")
                    };
                    assert_eq!(row.label, "Discarded · Lunar planning");
                    assert_eq!(row.started_at, completed);
                    assert_eq!(row.expires_at, Some(completed + RECENT_FOR));
                    assert!(!row.progress.words.contains("j-synthetic"));
                    assert!(
                        feed.cleanup_details(&row.id)
                            .unwrap()
                            .contains("/synthetic/.queue/j-synthetic")
                    );
                });
            }
        }
    }

    #[test]
    fn download_activity_titles_follow_running_done_and_failed() {
        for (status, state, title) in [
            (
                DownloadActivity::Running(Some(30)),
                ActivityState::Running,
                "Downloading Synthetic model",
            ),
            (
                DownloadActivity::Done,
                ActivityState::DoneRecently,
                "Downloaded · Synthetic model",
            ),
            (
                DownloadActivity::Failed("Synthetic failure".into()),
                ActivityState::Failed,
                "Download failed · Synthetic model",
            ),
        ] {
            let item = download_item("synthetic".into(), "Synthetic model", now(), None, status);
            assert_eq!((item.state, item.label.as_str()), (state, title));
        }
    }

    #[gpui::test]
    fn downloads_keep_their_id_and_fence_late_progress_during_cancel(
        cx: &mut gpui::TestAppContext,
    ) {
        let feed = cx.new(|_| ActivityFeed::default());
        feed.update(cx, |feed, cx| {
            let done = feed.start_download("synthetic-done", "Second model", cx);
            feed.update_download(&done, DownloadActivity::Done, cx);
            assert_eq!(feed.items()[0].label, "Downloaded · Second model");

            let id = feed.start_download("synthetic-model", "Synthetic model", cx);
            assert_eq!(feed.items()[0].kind, ActivityKind::ModelDownload);
            assert_eq!(feed.items()[0].progress.fraction, None);
            assert_eq!(feed.items()[0].actions[0].verb, ActivityVerb::Cancel);
            feed.update_download(&id, DownloadActivity::Running(Some(45)), cx);
            assert_eq!(feed.items()[0].progress.fraction, Some(0.45));
            feed.update_download(&id, DownloadActivity::Cancelling, cx);
            feed.update_download(&id, DownloadActivity::Running(Some(55)), cx);
            assert_eq!(feed.items()[0].progress.words, "Stopping");
            assert!(feed.items()[0].actions.is_empty());
            feed.update_download(&id, DownloadActivity::Cancelled, cx);
            let stopped = feed.items().iter().find(|item| item.id == id).unwrap();
            assert_eq!(stopped.state, ActivityState::Stopped);
            assert_eq!(stopped.label, "Download stopped · Synthetic model");
            assert!(stopped.expires_at.is_some());
        });
    }

    #[gpui::test]
    fn recording_retry_requires_the_matching_agents_failed_session(cx: &mut gpui::TestAppContext) {
        use std::sync::Arc;

        use broscribe_core::queue::{Queue, RECORD_FINAL_KIND};
        use broscribe_ipc::{Call, DaemonState, IpcError, JournalIssue, StoppedRecording};
        use serde_json::{Value, json};

        use crate::daemon::{EventStream, Transport};

        struct Detached;
        impl Transport for Detached {
            fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
                unreachable!("the detached client does not subscribe")
            }

            fn call(&self, _: Call) -> Result<Value, IpcError> {
                Err(IpcError::new("offline", "Synthetic agent is offline"))
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path()).unwrap();
        let queue = Queue::open(library.root()).unwrap();
        let session = "synthetic-session";
        let id = library
            .write(|tx| {
                let id = queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    json!({"session_id": session}),
                )?;
                assert!(queue.keep_file(
                    tx,
                    &id,
                    queue.job_dir(&id).join("synthetic"),
                    "failed".into(),
                    &*NativePlatform::process_probe(),
                )?);
                Ok(id)
            })
            .unwrap();

        let daemon = cx.update(|cx| DaemonClient::detached(Arc::new(Detached), cx));
        let feed = cx.new(|_| ActivityFeed::default());
        feed.update(cx, |feed, cx| {
            feed.observe_daemon(&daemon, library.clone(), cx);
            feed.refresh(&library, cx);
        });
        let state: DaemonState = serde_json::from_value(json!({
            "pid": 123,
            "version": "synthetic",
            "protocol": broscribe_ipc::PROTOCOL_VERSION,
            // Report the canonical spelling, which can differ from temp.path().
            "library": library.root().canonicalize().unwrap(),
            "recording": null,
            "jobs": { "running": null, "waiting": 0, "deferred": 0 },
            "preview": { "state": "off" }
        }))
        .unwrap();
        let failed = StoppedRecording {
            session_id: session.into(),
            title: None,
            tags: Vec::new(),
            stopped_at: chrono::Utc::now(),
            stop_reason: None,
            frozen_journal_folder: None,
            state: StoppedRecordingState::Failed { error: None },
        };
        let retry = ActivityAction::cli(
            ActivityVerb::Retry,
            ["record", "retry", "--session", session],
        );
        let assert_rows = |cx: &mut gpui::TestAppContext, actions: &[ActivityAction]| {
            cx.run_until_parked();
            feed.read_with(cx, |feed, _| {
                assert_eq!(feed.items().len(), 1);
                assert_eq!(feed.items()[0].id, id.as_str());
                assert_eq!(feed.items()[0].state, ActivityState::Failed);
                assert_eq!(feed.items()[0].actions, actions);
            });
        };
        let send = |cx: &mut gpui::TestAppContext, state| {
            daemon.update(cx, |daemon, cx| {
                daemon.received(Event::State(Box::new(state)), cx)
            });
        };

        assert_rows(cx, &[]);
        let mut reported = state.clone();
        reported.stopped = vec![StoppedRecording {
            session_id: "synthetic-other".into(),
            ..failed.clone()
        }];
        send(cx, reported.clone());
        assert_rows(cx, &[]);
        reported.stopped = vec![failed.clone()];
        let other = tempfile::tempdir().unwrap();
        reported.library = other.path().to_string_lossy().into_owned();
        send(cx, reported);
        assert_rows(cx, &[]);

        let mut reported = state;
        reported.stopped.push(failed);
        reported.journal_issues.push(JournalIssue {
            session_id: session.into(),
            code: "synthetic-corrupt".into(),
            corrupt: true,
        });
        send(cx, reported.clone());
        assert_rows(cx, &[]);
        reported.journal_issues.clear();
        send(cx, reported.clone());
        assert_rows(cx, std::slice::from_ref(&retry));
        reported.stopped[0].state = StoppedRecordingState::Discarding {
            inspection_error: None,
        };
        send(cx, reported.clone());
        assert_rows(cx, &[]);
        reported.stopped[0].state = StoppedRecordingState::Failed { error: None };
        send(cx, reported.clone());
        assert_rows(cx, std::slice::from_ref(&retry));
        daemon.update(cx, |daemon, cx| {
            daemon.received(Event::Lagged { dropped: 1 }, cx)
        });
        assert_rows(cx, &[]);
        send(cx, reported);
        assert_rows(cx, std::slice::from_ref(&retry));
        daemon.update(cx, |daemon, cx| daemon.lost(None, cx));
        // The previous queue projection is still cached at disconnect.
        feed.read_with(cx, |feed, _| assert!(feed.items()[0].actions.is_empty()));
        assert_rows(cx, &[]);
    }

    #[gpui::test]
    fn the_app_merges_local_providers_with_the_queue_without_duplicating_running_imports(
        cx: &mut gpui::TestAppContext,
    ) {
        let feed = cx.new(|_| ActivityFeed::default());
        feed.update(cx, |feed, cx| {
            let at = now();
            let mut local = ActivityItem {
                id: "import-sheet:1".into(),
                kind: ActivityKind::Import,
                label: "Importing synthetic.wav".into(),
                meeting: None,
                state: ActivityState::Running,
                failure_attempt: None,
                started_at: at,
                progress: ActivityProgress {
                    fraction: None,
                    words: "Importing".into(),
                },
                actions: Vec::new(),
                expires_at: None,
                related_meetings: Vec::new(),
                import_path: Some("synthetic.wav".into()),
            };
            feed.set_local_items("imports", vec![local.clone()], cx);
            assert_eq!(feed.items()[0].id, "import-sheet:1");
            let queue = ActivityItem {
                id: "queue-import".into(),
                progress: ActivityProgress {
                    fraction: Some(0.4),
                    words: "40% complete".into(),
                },
                ..local.clone()
            };
            feed.queue = vec![queue];
            let _ = feed.start_download("synthetic", "Synthetic model", cx);
            assert_eq!(feed.items().len(), 2);
            assert!(feed.items().iter().any(|row| row.id == "queue-import"));
            local.state = ActivityState::DoneRecently;
            local.expires_at = Some(at);
            feed.queue.clear();
            feed.set_local_items("imports", vec![local], cx);
            assert_eq!(feed.items().len(), 1, "only the model download remains");
        });
    }
}
