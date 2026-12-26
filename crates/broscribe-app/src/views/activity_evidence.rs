//! One shared explanation in Review and the meeting's speaker list. Keep
//! navigation bounded even when a long meeting has hundreds of intervals.
use broscribe_readers::{ActivityMethod, ActivitySignal, evidence::ActivityEvidence};
use gpui::{Context, Div, ParentElement as _, Role, Styled as _, Window, div};

use crate::i18n::{self, Key};
use crate::ui::{
    format::format_clock,
    kit, text_line,
    type_scale::{TextRole, TextRoleExt as _},
};

#[derive(Clone, Copy)]
pub(super) enum Action {
    Select(usize),
    Open(f64),
}

// Round once before splitting whole seconds, including across minute boundaries.
fn clock(seconds: f64, locale: i18n::Locale) -> String {
    let ticks = (seconds * 10.).round() as u64;
    let mut time = format_clock((ticks / 10) as f64);
    if !ticks.is_multiple_of(10) {
        time.push(if locale == i18n::Locale::EnUs {
            '.'
        } else {
            ','
        });
        time.push_str(&(ticks % 10).to_string());
    }
    time
}

pub(super) fn line<V: 'static>(
    id: usize,
    evidence: &ActivityEvidence,
    selected: usize,
    tab_stop: bool,
    voice: &str,
    cx: &Context<V>,
    act: impl Fn(&mut V, Action, &mut Window, &mut Context<V>) + Clone + 'static,
) -> Div {
    let labels = evidence
        .cues
        .iter()
        .map(|(signal, methods)| {
            let signal = i18n::t(
                match signal {
                    ActivitySignal::Speaking => Key::ReviewActivitySpeaking,
                    ActivitySignal::Active => Key::ReviewActivityActive,
                    ActivitySignal::Present => Key::ReviewActivityPresent,
                },
                cx,
            );
            let methods = methods
                .iter()
                .map(|method| {
                    i18n::t(
                        match method {
                            ActivityMethod::Accessibility => Key::ReviewActivityAccessibility,
                            ActivityMethod::OcrName => Key::ReviewActivityOcr,
                            ActivityMethod::VisualIndicator => Key::ReviewActivityVisual,
                            ActivityMethod::Unknown => Key::ReviewActivityUnknown,
                        },
                        cx,
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("{signal} ({methods})")
        })
        .collect::<Vec<_>>()
        .join(" · ");
    let locale = i18n::locale(cx);
    let duration = clock(evidence.overlap_s, locale);
    let summary = i18n::fmt(
        Key::ReviewActivityOverlap,
        &[("duration", &duration), ("signals", &labels)],
        cx,
    );
    let line = div().min_w_0().flex().flex_col().gap(kit::SPACE_1).child(
        text_line(("activity-summary", id), Role::Label, summary)
            .text_role(TextRole::Caption)
            .whitespace_normal(),
    );
    let total = evidence.ranges.len();
    let index = selected.min(total.saturating_sub(1));
    let Some(&[start, end]) = evidence.ranges.get(index) else {
        return line;
    };
    let label = i18n::fmt(
        Key::ReviewActivityOpen,
        &[
            ("index", &(index + 1).to_string()),
            ("total", &total.to_string()),
            ("start", &clock(start, locale)),
            ("end", &clock(end, locale)),
        ],
        cx,
    );
    let control = |kind: &'static str, text: &str, action: Action| {
        let act = act.clone();
        kit::text_action((kind, id), text.to_owned(), cx, move |this, window, cx| {
            act(this, action, window, cx);
        })
        .accessibility_label(format!("{voice} · {text}"))
        .tab_stop(tab_stop)
    };
    let mut controls = div().flex().flex_wrap().gap(kit::SPACE_2).child(control(
        "activity-open",
        &label,
        Action::Open(start),
    ));
    if total > 1 {
        controls = controls
            .child(control(
                "activity-previous",
                i18n::t(Key::ReviewActivityPrevious, cx),
                Action::Select((index + total - 1) % total),
            ))
            .child(control(
                "activity-next",
                i18n::t(Key::ReviewActivityNext, cx),
                Action::Select((index + 1) % total),
            ));
    }
    line.child(controls)
}
