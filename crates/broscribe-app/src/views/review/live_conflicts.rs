use broscribe_core::live_identity::LiveReviewItem;
use gpui::Div;

use super::*;
use crate::views::people::Clip;

#[derive(Default)]
pub(super) struct Evidence {
    names: HashMap<PersonId, Option<String>>,
    lines: HashMap<String, u32>,
}

impl Evidence {
    pub(super) fn read(
        lib: &Library,
        records: &[LiveReviewMeeting],
        files: &mut ops::ReviewFiles<'_>,
    ) -> Self {
        let mut evidence = Self::default();
        for record in records {
            let meeting = files
                .find(&record.meeting_id)
                .ok()
                .map(|(_, meeting)| meeting);
            for item in &record.items {
                if let Some(person) = &item.person_id {
                    evidence
                        .names
                        .entry(person.clone())
                        .or_insert_with(|| lib.load_person(person).ok().map(|person| person.name));
                }
                if let Some(segment) = meeting.and_then(|meeting| {
                    meeting.segments.iter().find(|segment| {
                        segment.start < item.to_s
                            && segment.end > item.from_s
                            && item.lines.contains(&ops::segment_fingerprint(segment))
                    })
                }) {
                    evidence.lines.insert(item.review_key.clone(), segment.id);
                }
            }
        }
        evidence
    }
}

impl ReviewView {
    pub(super) fn render_live_conflict(
        &self,
        meeting: &LiveReviewMeeting,
        item: &LiveReviewItem,
        at: usize,
        cx: &Context<Self>,
    ) -> Div {
        let name = item.person_id.as_ref().and_then(|id| {
            let name = self.live_evidence.names.get(id)?;
            Some(name.as_deref().map_or_else(
                || i18n::t(Key::ReviewLiveUnreadable, cx),
                |name| self.names.display(id, name, i18n::locale(cx)),
            ))
        });
        let (when, reason) =
            crate::views::meeting::live_review_text_in(item, name, i18n::locale(cx));
        let key: SharedString =
            format!("review-live/{}/{}", meeting.meeting_id, item.review_key).into();
        let clip = meeting
            .recording_sha256
            .as_ref()
            .filter(|_| {
                item.mapped
                    && item.from_s.is_finite()
                    && item.to_s.is_finite()
                    && item.from_s >= 0.
                    && item.to_s > item.from_s
            })
            .map(|sha256| Clip {
                source: ClipSource::Meeting {
                    meeting_id: meeting.meeting_id.clone(),
                    sha256: Some(sha256.clone()),
                },
                start_s: item.from_s,
                end_s: item.to_s.min(item.from_s + ops::MAX_SAMPLE_S),
            });
        let line = self.live_evidence.lines.get(&item.review_key).copied();
        let meeting_id = meeting.meeting_id.clone();
        kit::inset(cx)
            .flex()
            .flex_col()
            .gap(kit::SPACE_2)
            .p(kit::SPACE_3)
            .child(
                crate::ui::text_line(("review-live-conflict", at), Role::Label, when)
                    .text_role(TextRole::Body),
            )
            .child(
                crate::ui::text_line(("review-live-reason", at), Role::Label, reason)
                    .text_role(TextRole::Caption),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(kit::SPACE_2)
                    .children(
                        clip.map(|clip| {
                            self.identity_play(("review-live-sample", at), key, clip, cx)
                        }),
                    )
                    .children(line.map(|segment| {
                        kit::text_action(
                            ("review-live-line", at),
                            i18n::t(Key::ReviewOpenLine, cx),
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.state.update(cx, |state, cx| {
                                    state.open_meeting_at_line(meeting_id.clone(), segment, cx);
                                })
                            },
                        )
                    })),
            )
    }
}
