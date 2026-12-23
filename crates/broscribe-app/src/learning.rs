//! The background speaker recheck as the app shows it (design §4 "Review
//! queue"). Naming, correcting or forgetting someone requests it in core
//! (`broscribe_core::learning`); the agent's queue (or the app's own `queue
//! work` child) runs it, the meeting named in first, then the rest of the
//! library. These helpers read its status off the main thread and turn it
//! into text: what is still being checked, then the committed counts, the
//! meeting named in first. Counts and meeting titles only, never people's
//! names. Nothing here runs the recheck or names anybody.

use broscribe_core::learning::{
    self, AffectedMeeting, LearningCounts, LearningRequest, LearningStatus,
};
use broscribe_core::queue::JobState;
use broscribe_core::{Error, Library, MeetingId, Result};
use gpui::component::button::ButtonVariants as _;
use gpui::component::{ActiveTheme as _, Sizable as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Context, Div, Entity, FontWeight, InteractiveElement as _, ParentElement as _, Role,
    SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, Window, div,
};

use crate::i18n::{self, Key, Locale, PluralKey};
use crate::state::AppState;
use crate::ui::kit::{self, StatusKind, button};
use crate::ui::text_line;
use crate::ui::type_scale::{TextRole, TextRoleExt as _};

/// Affected meetings linked from a result (the rest are counted only).
pub const LINKED_MEETINGS: usize = 8;

/// What the app read about the recheck of one model.
#[derive(Clone, Debug, Default)]
pub struct Recheck {
    /// `None` when none was ever requested.
    pub status: Option<LearningStatus>,
    /// Titles of the first [`LINKED_MEETINGS`] meetings of its report (the
    /// meetings named in first), for links; deleted meetings are left out.
    pub titles: Vec<(MeetingId, String)>,
}

impl Recheck {
    pub fn title(&self, id: &MeetingId) -> Option<&str> {
        self.titles
            .iter()
            .find(|(m, _)| m == id)
            .map(|(_, t)| t.as_str())
    }
}

/// Reads the recheck of `model` and the titles its report links to. Reads
/// files only, takes no lock. Call it off the main thread.
pub fn read_recheck(lib: &Library, model: &str) -> Result<Recheck> {
    read_recheck_in(Locale::EnUs, lib, model)
}

pub(crate) fn read_recheck_in(locale: Locale, lib: &Library, model: &str) -> Result<Recheck> {
    let status = learning::status(lib, model)?;
    let mut titles = Vec::new();
    if let Some(report) = status.as_ref().and_then(|s| s.report.as_ref()) {
        let lookup = lib.meeting_lookup_tolerant().ok();
        for m in ordered(&report.meetings).take(LINKED_MEETINGS) {
            let loaded = match &lookup {
                Some(lookup) => lookup.load_without_segments(&m.meeting_id),
                None => lib.load_meeting_without_segments(&m.meeting_id),
            };
            match loaded {
                Ok(meeting) => titles.push((
                    m.meeting_id.clone(),
                    format!(
                        "{} ({})",
                        meeting
                            .title
                            .as_deref()
                            .filter(|title| !title.trim().is_empty())
                            .unwrap_or(i18n::t_in(locale, Key::CommonUntitledMeeting)),
                        crate::ui::format::local_date_in(locale, &meeting.started_at)
                    ),
                )),
                Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(Recheck { status, titles })
}

/// The report's meetings, the ones named in first, then in report order.
fn ordered(meetings: &[AffectedMeeting]) -> impl Iterator<Item = &AffectedMeeting> {
    meetings
        .iter()
        .filter(|m| m.source)
        .chain(meetings.iter().filter(|m| !m.source))
}

/// Which meeting a recheck text puts first.
#[derive(Clone, Copy, Debug)]
pub struct Focus<'a> {
    pub meeting: &'a MeetingId,
    /// "This meeting", or the meeting's title.
    pub label: &'a str,
}

/// A recheck as a view shows it: how it ended ([`recheck_outcome`]),
/// [`recheck_lines`] and the [`affected_links`] (meeting, label) a view
/// turns into buttons.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RecheckText {
    pub outcome: Option<Key>,
    pub lines: Vec<String>,
    pub links: Vec<(MeetingId, String)>,
}

/// How the recheck this app asked for (`request`, its newest request)
/// ended. A completed pass can still wait for meetings held by other jobs to be
/// retried later. `None` while it still checks (the jobs footer names it
/// live then), after a failure (the footer's Alert says it), and unless the
/// last complete pass covered exactly the generation asked here: every
/// recheck of a model reuses one job, so a later request made elsewhere
/// (the CLI) that finished is not this app's to announce; its counts still
/// show as non-live lines. Fixed words, never counts, so a view can show it
/// as a live Status that speaks once when the recheck ends and never on a
/// redraw.
pub fn recheck_outcome(status: &LearningStatus, request: &LearningRequest) -> Option<Key> {
    if status.job_id != request.job_id
        || status.processed != request.generation
        || status.state == JobState::Failed
        || pending(status, None)
    {
        return None;
    }
    Some(if status.deferred.is_empty() {
        Key::PeopleRecheckFinished
    } else {
        Key::PeopleRecheckWaiting
    })
}

/// A recheck box's text as assistive technology gets it, top to bottom,
/// each node identified under `prefix` and named by its words: how the
/// recheck ended (`outcome`) as one polite Status, so a user who heard the
/// footer's "Checking other speakers" hears it end (ACC-01); every progress
/// or count line a non-live Label, since they change with each committed
/// meeting (ACC-18); and a failed newer read (`failure`) its own Alert. The
/// meeting's Speakers tab and the review queue both show it.
pub(crate) fn recheck_nodes(
    prefix: &'static str,
    outcome: Option<Key>,
    lines: Vec<String>,
    failure: Option<String>,
    cx: &App,
) -> Vec<Stateful<Div>> {
    let id = |part: &str| SharedString::from(format!("{prefix}-{part}"));
    let outcome = outcome.map(|outcome| {
        let outcome = i18n::t(outcome, cx);
        text_line(id("outcome"), Role::Status, outcome).text_role(TextRole::Caption)
    });
    let lines = lines
        .into_iter()
        .enumerate()
        .map(|(ix, line)| text_line((id("line"), ix), Role::Label, line).text_role(TextRole::Body));
    let failure = failure.map(|failure| {
        crate::ui::kit::status_line(id("error"), crate::ui::kit::StatusKind::Failed, failure, cx)
    });
    outcome.into_iter().chain(lines).chain(failure).collect()
}

/// Shared status block for the action that requested a speaker recheck.
pub(crate) fn render_recheck<V: 'static>(
    prefix: &'static str,
    text: RecheckText,
    failure: Option<String>,
    phase: StatusKind,
    state: &Entity<AppState>,
    dismiss: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    cx: &Context<V>,
) -> Stateful<Div> {
    let theme = cx.theme();
    let links = text
        .links
        .into_iter()
        .enumerate()
        .map(|(index, (id, title))| {
            let state = state.clone();
            button(
                (SharedString::from(format!("{prefix}-open")), index),
                i18n::fmt(Key::PeopleRecheckOpen, &[("title", &title)], cx),
                true,
                cx,
                move |_, _, cx| state.update(cx, |state, cx| state.open_meeting(id.clone(), cx)),
            )
            .link()
            .small()
            .max_w_full()
            .accessibility_label(i18n::fmt(
                Key::PeopleRecheckOpenLabel,
                &[("title", &title)],
                cx,
            ))
        });
    let nodes = recheck_nodes(prefix, text.outcome, text.lines, failure, cx);
    // Counts are Labels so progress stays quiet. Only the outcome and read
    // failure have announcement roles.
    div()
        .id(prefix)
        .role(Role::Group)
        .aria_label(i18n::t(Key::PeopleRecheckTitle, cx))
        .flex()
        .flex_col()
        .gap_1()
        .p_3()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .child(i18n::t(Key::PeopleRecheckTitle, cx)),
        )
        .children(nodes.into_iter().enumerate().map(|(index, line)| {
            div()
                .flex()
                .items_center()
                .gap_1()
                .when(index == 0, |row| {
                    row.child(kit::glyph(phase.glyph_path(), theme.muted_foreground))
                })
                .child(line.min_w_0().whitespace_normal())
        }))
        .child(
            div().flex().flex_wrap().gap_2().children(links).child(
                button(
                    SharedString::from(format!("{prefix}-hide")),
                    i18n::t(Key::CommonDismiss, cx),
                    true,
                    cx,
                    dismiss,
                )
                .ghost()
                .small()
                .accessibility_label(i18n::t(Key::PeopleRecheckDismiss, cx)),
            ),
        )
}

pub(crate) fn recheck_phase(status: Option<&LearningStatus>, since: Option<u64>) -> StatusKind {
    match status {
        Some(status) if status.state == JobState::Failed => StatusKind::Failed,
        Some(status) if !pending(status, since) => StatusKind::Done,
        _ => StatusKind::Pending,
    }
}

/// Whether the recheck still has work for a request of generation `since`
/// (or the newest request when `None`).
pub fn pending(status: &LearningStatus, since: Option<u64>) -> bool {
    status.processed < since.unwrap_or(0).max(status.requested)
}

/// A failed read of the speaker recheck, `cause` in words: with lines still
/// shown (`stale_shown`), says they are its last known state.
pub fn recheck_failure(cause: &str, stale_shown: bool) -> String {
    recheck_failure_in(Locale::EnUs, cause, stale_shown)
}

pub(crate) fn recheck_failure_in(locale: Locale, cause: &str, stale_shown: bool) -> String {
    if stale_shown {
        crate::jobs::failure_text(
            i18n::t_in(locale, Key::PeopleRecheckUpdateFailed),
            cause,
            i18n::t_in(locale, Key::PeopleRecheckLastKnown),
        )
    } else {
        crate::jobs::failure_text(i18n::t_in(locale, Key::PeopleRecheckReadFailed), cause, "")
    }
}

/// The lines describing the recheck: still checking (with the worker's
/// `progress` text), then the committed counts of the focused meeting (or
/// of the meetings named in), then of the other meetings, then the
/// meetings waiting because they are busy. Counts older than `since` (the
/// generation of a request made here) are never shown as its result.
pub fn recheck_lines(
    status: &LearningStatus,
    focus: Option<Focus<'_>>,
    since: Option<u64>,
    progress: Option<&str>,
) -> Vec<String> {
    recheck_lines_in(Locale::EnUs, status, focus, since, progress)
}

pub(crate) fn recheck_lines_in(
    locale: Locale,
    status: &LearningStatus,
    focus: Option<Focus<'_>>,
    since: Option<u64>,
    progress: Option<&str>,
) -> Vec<String> {
    let pending = pending(status, since);
    let report = status
        .report
        .as_ref()
        .filter(|r| since.is_none_or(|g| r.generation >= g));
    let mut lines = Vec::new();
    if status.state == JobState::Failed {
        let cause = status
            .error
            .as_deref()
            .and_then(crate::jobs::stored_error)
            .map(|error| crate::jobs::core_user_text_in(locale, &error))
            .unwrap_or_default();
        lines.push(crate::jobs::failure_text(
            i18n::t_in(locale, Key::PeopleRecheckStopped),
            &cause,
            i18n::t_in(locale, Key::PeopleRecheckSaved),
        ));
    } else if pending {
        let checking = i18n::t_in(
            locale,
            if focus.is_some_and(|f| status.source_meetings.contains(f.meeting)) {
                Key::PeopleRecheckCheckingFirst
            } else {
                Key::PeopleRecheckChecking
            },
        );
        // The worker emits an English summary. Use this generation's
        // committed counts in other locales, never parse the message.
        let progress = progress.and_then(|progress| match locale {
            Locale::EnUs => Some(progress.to_owned()),
            Locale::PtBr | Locale::FrFr => report.map(|report| {
                i18n::plural_in(
                    locale,
                    PluralKey::PeopleRecheckUpdated,
                    report.meetings.len() as u64,
                )
            }),
        });
        lines.push(match progress {
            Some(progress) => i18n::fmt_in(
                locale,
                Key::PeopleRecheckProgress,
                &[("checking", checking), ("progress", &progress)],
            ),
            None => format!("{checking}…"),
        });
    }
    if let Some(report) = report {
        let counts = report.counts_for(focus.map(|f| f.meeting));
        append_counts(&mut lines, locale, &counts, focus.map(|f| f.label), pending);
    } else if !pending && status.state != JobState::Failed {
        lines.push(i18n::t_in(locale, Key::PeopleRecheckCurrent).into());
    }
    append_deferred(&mut lines, locale, status.deferred.len());
    lines
}

/// Activity uses the report's own deferred count. Review and Speakers use
/// the current worklist, which can change independently of the report.
pub(crate) fn activity_recheck_in(
    locale: Locale,
    counts: &LearningCounts,
    pending: bool,
) -> String {
    let mut lines = Vec::new();
    append_counts(&mut lines, locale, counts, None, pending);
    append_deferred(&mut lines, locale, counts.deferred);
    lines.join(" ")
}

fn append_counts(
    lines: &mut Vec<String>,
    locale: Locale,
    counts: &LearningCounts,
    focus: Option<&str>,
    pending: bool,
) {
    let first = focus.unwrap_or_else(|| i18n::t_in(locale, Key::PeopleRecheckNamedIn));
    let others = i18n::t_in(locale, Key::PeopleRecheckOthers);
    for (here, label, totals) in [(true, first, counts.first), (false, others, counts.others)] {
        if let Some(changes) = counts_in(locale, totals) {
            let key = if pending {
                Key::PeopleRecheckSoFar
            } else {
                Key::PeopleRecheckCounts
            };
            let line = i18n::fmt_in(locale, key, &[("label", label), ("counts", &changes)]);
            lines.push(format!("{line}."));
        } else if !pending && !here {
            lines.push(i18n::t_in(locale, Key::PeopleRecheckOthersUnchanged).into());
        } else if !pending && focus.is_some() {
            lines.push(i18n::fmt_in(
                locale,
                Key::PeopleRecheckUnchanged,
                &[("label", label)],
            ));
        }
    }
    if counts.unreadable > 0 {
        lines.push(i18n::plural_in(
            locale,
            PluralKey::PeopleRecheckUnreadable,
            counts.unreadable as u64,
        ));
    }
}

fn append_deferred(lines: &mut Vec<String>, locale: Locale, count: usize) {
    if count > 0 {
        lines.push(i18n::plural_in(
            locale,
            PluralKey::PeopleRecheckDeferred,
            count as u64,
        ));
    }
}

/// Same categories and order as core's counts_text. Keep zero counts silent.
fn counts_in(locale: Locale, totals: [usize; 5]) -> Option<String> {
    let keys = [
        PluralKey::PeopleRecheckNamed,
        PluralKey::PeopleRecheckReplaced,
        PluralKey::PeopleRecheckReturned,
        PluralKey::PeopleRecheckSuggestions,
        PluralKey::PeopleRecheckWithdrawn,
    ];
    let parts: Vec<_> = keys
        .into_iter()
        .zip(totals)
        .filter(|(_, count)| *count != 0)
        .map(|(key, count)| i18n::plural_in(locale, key, count as u64))
        .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// Links to the meetings a result changed, the ones named in first: the
/// meeting, its title and its counts ("2 named automatically"). At most
/// [`LINKED_MEETINGS`]; meetings without a read title are left out.
pub fn affected_links(recheck: &Recheck, since: Option<u64>) -> Vec<(MeetingId, String)> {
    affected_links_in(Locale::EnUs, recheck, since)
}

pub(crate) fn affected_links_in(
    locale: Locale,
    recheck: &Recheck,
    since: Option<u64>,
) -> Vec<(MeetingId, String)> {
    let Some(report) = recheck
        .status
        .as_ref()
        .and_then(|s| s.report.as_ref())
        .filter(|r| since.is_none_or(|g| r.generation >= g))
    else {
        return Vec::new();
    };
    ordered(&report.meetings)
        .filter_map(|m| {
            let title = recheck.title(&m.meeting_id)?;
            let counts = counts_in(locale, learning::change_counts([m]))?;
            let label = i18n::fmt_in(
                locale,
                Key::PeopleRecheckCounts,
                &[("label", title), ("counts", &counts)],
            );
            Some((m.meeting_id.clone(), label))
        })
        .take(LINKED_MEETINGS)
        .collect()
}

#[cfg(test)]
mod tests {
    use broscribe_core::learning::{LearningReport, UnreadableMeeting};
    use broscribe_core::queue::JobId;

    use super::*;

    fn id(n: u32) -> MeetingId {
        MeetingId::parse(&format!("m-{n:06x}")).unwrap()
    }

    fn affected(n: u32, source: bool, counts: [usize; 5]) -> AffectedMeeting {
        let [newly_named, replaced, demoted, suggested, cleared] = counts;
        AffectedMeeting {
            meeting_id: id(n),
            source,
            newly_named,
            replaced,
            demoted,
            suggested,
            cleared,
            changes: Vec::new(),
        }
    }

    fn status(
        requested: u64,
        processed: u64,
        report: Option<(u64, Vec<AffectedMeeting>)>,
    ) -> LearningStatus {
        LearningStatus {
            job_id: JobId::parse("j-0123456789abcdef").unwrap(),
            model: "synthetic-model".into(),
            state: if processed < requested {
                JobState::Queued
            } else {
                JobState::Done
            },
            running: false,
            requested,
            processed,
            requested_source: None,
            source_meetings: if processed < requested {
                vec![id(1)]
            } else {
                Vec::new()
            },
            deferred: Vec::new(),
            not_before: None,
            error: None,
            report: report.map(|(generation, meetings)| {
                let sum = |f: fn(&AffectedMeeting) -> usize| meetings.iter().map(f).sum();
                LearningReport {
                    generation,
                    newly_named: sum(|m| m.newly_named),
                    replaced: sum(|m| m.replaced),
                    demoted: sum(|m| m.demoted),
                    suggested: sum(|m| m.suggested),
                    cleared: sum(|m| m.cleared),
                    deferred: 0,
                    unreadable: Vec::new(),
                    meetings,
                }
            }),
        }
    }

    #[test]
    fn persisted_recheck_links_keep_the_same_date_for_the_same_instant() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let mut meeting: broscribe_core::schema::Meeting =
            serde_json::from_value(serde_json::json!({
                "schema_version": 2, "id": "m-000001", "source": "import",
                "title": "Synthetic recheck", "started_at": "2026-01-01T12:00:00Z",
                "created_at": "2026-01-01T12:00:00Z", "updated_at": "2026-01-01T12:00:00Z",
                "tracks": [], "speakers": [], "segments": []
            }))
            .unwrap();
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();
        let report = status(1, 1, Some((1, vec![affected(1, true, [1, 0, 0, 0, 0])])))
            .report
            .unwrap();
        lib.write(|tx| {
            broscribe_core::queue::Queue::open(tx.root())?.enqueue(
                tx,
                learning::REIDENTIFY_KIND,
                "synthetic-model",
                serde_json::json!({
                    "model": "synthetic-model", "requested": 1, "processed": 1,
                    "report": report
                }),
            )?;
            Ok(())
        })
        .unwrap();
        let first = affected_links(&read_recheck(&lib, "synthetic-model").unwrap(), Some(1));
        meeting.started_at =
            chrono::DateTime::parse_from_rfc3339("2026-01-02T02:00:00+14:00").unwrap();
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        let second = affected_links(&read_recheck(&lib, "synthetic-model").unwrap(), Some(1));
        assert_eq!(first.len(), 1);
        assert!(first[0].1.contains("Synthetic recheck"));
        assert_eq!(
            first, second,
            "the stored offset must not change a recheck link's date"
        );

        meeting.title = Some("   ".into());
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        for locale in Locale::ALL {
            let recheck = read_recheck_in(locale, &lib, "synthetic-model").unwrap();
            let links = affected_links_in(locale, &recheck, Some(1));
            assert!(links.len() == 1);
            assert!(links[0].0 == meeting.id);
            assert!(
                links[0]
                    .1
                    .starts_with(i18n::t_in(locale, Key::CommonUntitledMeeting))
            );
        }
    }

    #[test]
    fn counts_distinguish_new_names_replacements_demotions_and_suggestions() {
        let m = [
            affected(1, true, [1, 0, 0, 0, 0]),
            affected(2, false, [1, 1, 1, 2, 1]),
        ];
        assert_eq!(
            counts_in(Locale::EnUs, learning::change_counts(&m)),
            learning::counts_text(&m)
        );
        assert_eq!(counts_in(Locale::EnUs, [0; 5]), None);
    }

    #[test]
    fn activity_recheck_relabels_the_same_committed_counts() {
        let report = LearningReport {
            meetings: vec![
                affected(1, false, [0, 0, 0, 2, 0]),
                affected(2, true, [1, 0, 0, 0, 0]),
            ],
            unreadable: vec![UnreadableMeeting {
                meeting_id: id(3),
                code: "schema".into(),
            }],
            deferred: 1,
            ..Default::default()
        };
        let counts = report.counts();
        for pending in [true, false] {
            let mut expected = report.result_lines(None, pending);
            expected.push("1 meeting waits until its other jobs finish.".into());
            assert_eq!(
                activity_recheck_in(Locale::EnUs, &counts, pending),
                expected.join(" ")
            );
            for (locale, so_far, suggestions) in [
                (Locale::PtBr, "até agora", "2 sugestões"),
                (Locale::FrFr, "jusqu’ici", "2 suggestions"),
            ] {
                let words = activity_recheck_in(locale, &counts, pending);
                assert!(words.starts_with(i18n::t_in(locale, Key::PeopleRecheckNamedIn)));
                assert_eq!(words.contains(so_far), pending);
                assert!(words.contains(suggestions));
                assert!(words.ends_with(&i18n::plural_in(
                    locale,
                    PluralKey::PeopleRecheckDeferred,
                    1
                )));
            }
        }
    }

    #[test]
    fn translated_recheck_uses_committed_counts_only_for_the_current_request() {
        let s = status(2, 1, Some((2, vec![affected(1, true, [1, 0, 0, 2, 0])])));
        for (locale, progress, suggestions) in [
            (Locale::PtBr, "1 reunião atualizada", "2 sugestões"),
            (Locale::FrFr, "1 réunion mise à jour", "2 suggestions"),
        ] {
            let lines = |generation| {
                recheck_lines_in(locale, &s, None, Some(generation), Some("worker summary"))
            };
            let current = lines(2);
            assert!(current[0].contains(progress));
            assert!(current[1].contains(suggestions));
            assert!(!current.join(" ").contains("worker summary"));
            assert_eq!(
                lines(3),
                [format!(
                    "{}…",
                    i18n::t_in(locale, Key::PeopleRecheckChecking)
                )]
            );
        }
    }

    /// Right after a naming, the previous run's counts are not presented as
    /// its result: only "checking", this meeting first.
    #[test]
    fn a_new_request_hides_older_counts_and_says_this_meeting_comes_first() {
        let old = status(3, 2, Some((2, vec![affected(9, false, [4, 0, 0, 0, 0])])));
        let focus = Focus {
            meeting: &id(1),
            label: "This meeting",
        };
        assert_eq!(
            recheck_lines(&old, Some(focus), Some(3), None),
            vec!["Checking other speakers, this meeting first…".to_owned()]
        );
        // Read before the request reached the file: still pending for it.
        let stale = status(2, 2, Some((2, Vec::new())));
        assert!(pending(&stale, Some(3)));
        assert_eq!(
            recheck_lines(&stale, Some(focus), Some(3), Some("1 of 4 meetings")),
            vec!["Checking other speakers: 1 of 4 meetings".to_owned()]
        );
    }

    #[test]
    fn the_focused_meeting_comes_first_then_other_meetings_then_waiting_ones() {
        let mut s = status(
            3,
            3,
            Some((
                3,
                vec![
                    affected(2, false, [1, 0, 1, 0, 0]),
                    affected(1, true, [1, 0, 0, 0, 0]),
                ],
            )),
        );
        s.deferred = vec![id(5), id(6)];
        let focus = Focus {
            meeting: &id(1),
            label: "This meeting",
        };
        assert_eq!(
            recheck_lines(&s, Some(focus), Some(3), None),
            vec![
                "This meeting: 1 named automatically.".to_owned(),
                "Other meetings: 1 named automatically, 1 returned to review.".to_owned(),
                "2 meetings wait until their other jobs finish.".to_owned(),
            ]
        );
        // Without a focus, the meetings named in come first.
        assert_eq!(
            recheck_lines(&s, None, None, None)[0],
            "Meetings named in: 1 named automatically."
        );
        let quiet = status(1, 1, Some((1, vec![affected(1, true, [0; 5])])));
        assert_eq!(
            recheck_lines(&quiet, Some(focus), None, None),
            vec![
                "This meeting: no other speaker changed.".to_owned(),
                "Other meetings: nothing changed.".to_owned(),
            ]
        );
        let mut unreadable = status(1, 1, Some((1, Vec::new())));
        let report = unreadable.report.as_mut().unwrap();
        for n in [7, 8] {
            report.unreadable.push(UnreadableMeeting {
                meeting_id: id(n),
                code: "schema".into(),
            });
        }
        assert_eq!(
            recheck_lines(&unreadable, None, None, None),
            vec![
                "Other meetings: nothing changed.".to_owned(),
                "2 meetings couldn't be read. Their speakers didn't change.".to_owned(),
            ]
        );
    }

    #[test]
    fn links_list_changed_meetings_named_in_first() {
        let recheck = Recheck {
            status: Some(status(
                1,
                1,
                Some((
                    1,
                    vec![
                        affected(2, false, [0, 1, 0, 0, 0]),
                        affected(3, false, [0; 5]),
                        affected(1, true, [1, 0, 0, 0, 0]),
                    ],
                )),
            )),
            titles: vec![
                (id(1), "Synthetic sync (2026-11-02)".into()),
                (id(2), "Synthetic review (2026-11-01)".into()),
                (id(3), "Synthetic quiet (2026-10-30)".into()),
            ],
        };
        assert_eq!(
            affected_links(&recheck, Some(1)),
            vec![
                (
                    id(1),
                    "Synthetic sync (2026-11-02): 1 named automatically".into()
                ),
                (id(2), "Synthetic review (2026-11-01): 1 replaced".into()),
            ]
        );
        assert!(affected_links(&recheck, Some(2)).is_empty());
    }

    /// The end is said in fixed words, only once the request asked here is
    /// the one processed: never while checking, never after a failure (the
    /// footer's Alert says that), never for a later request made elsewhere
    /// on the same job or for another model's job, and as waiting while
    /// meetings other jobs hold stay.
    #[test]
    fn a_recheck_says_how_it_ended_only_once_its_request_is_processed() {
        let asked = |generation| LearningRequest {
            job_id: JobId::parse("j-0123456789abcdef").unwrap(),
            generation,
            source_meeting: None,
        };
        let done = status(2, 2, Some((2, Vec::new())));
        assert_eq!(
            recheck_outcome(&done, &asked(2)),
            Some(Key::PeopleRecheckFinished)
        );
        // A newer request made here, not read back yet: still checking.
        assert_eq!(recheck_outcome(&done, &asked(3)), None);
        assert_eq!(recheck_outcome(&status(3, 2, None), &asked(3)), None);
        // This app's request was processed, then one made elsewhere waits.
        assert_eq!(recheck_outcome(&status(3, 2, None), &asked(2)), None);
        // A later request made elsewhere finished: not this app's to say.
        assert_eq!(recheck_outcome(&done, &asked(1)), None);
        let other = LearningRequest {
            job_id: JobId::parse("j-fedcba9876543210").unwrap(),
            ..asked(2)
        };
        assert_eq!(recheck_outcome(&done, &other), None);
        let mut waiting = done.clone();
        waiting.deferred = vec![id(4)];
        assert_eq!(
            recheck_outcome(&waiting, &asked(2)),
            Some(Key::PeopleRecheckWaiting)
        );
        let mut failed = done;
        failed.state = JobState::Failed;
        assert_eq!(recheck_outcome(&failed, &asked(2)), None);
    }
}
