//! People and unnamed voices in the design system.

use broscribe_core::schema::Person;
use gpui::component::ActiveTheme as _;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AbsoluteLength, App, Context, Div, ElementId, FocusHandle, FontWeight, InteractiveElement as _,
    IntoElement as _, ParentElement, Rems, Role, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled, Window, div, px, rems,
};

use super::layout::*;
use super::{Disc, disc_style};
use crate::i18n::{self, Key, Locale};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};

/// The five avatar sizes used in people lists, chips and headlines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AvatarSize {
    Xs,
    Sm,
    #[default]
    Md,
    Lg,
    Xl,
}

impl AvatarSize {
    fn metrics(self) -> (Rems, Rems) {
        match self {
            Self::Xs => (rems(1.), rems(0.625)),
            Self::Sm => (rems(1.25), rems(0.625)),
            Self::Md => (rems(1.75), rems(0.6875)),
            Self::Lg => (rems(2.5), rems(0.875)),
            Self::Xl => (rems(4.), rems(1.25)),
        }
    }
}

/// The identity represented by an avatar or chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvatarIdentity<'a> {
    Person { name: &'a str, hue: u8 },
    Me,
    Suggested { name: &'a str },
    Voice { number: u32 },
}

impl<'a> From<&'a Person> for AvatarIdentity<'a> {
    fn from(person: &'a Person) -> Self {
        if person.is_self {
            Self::Me
        } else {
            Self::Person {
                name: &person.name,
                hue: person.hue(),
            }
        }
    }
}

impl AvatarIdentity<'_> {
    /// The spoken name including identity status where it is still uncertain.
    pub fn accessible_name(self, cx: &App) -> SharedString {
        match self {
            Self::Suggested { name } => {
                i18n::fmt(Key::IdentitySuggestedPerson, &[("name", name)], cx).into()
            }
            _ => self.label(i18n::locale(cx)),
        }
    }

    fn label(self, locale: Locale) -> SharedString {
        match self {
            Self::Person { name, .. } => name.to_owned().into(),
            Self::Me => i18n::t_in(locale, Key::PeopleListMe).into(),
            Self::Suggested { name } => {
                i18n::fmt_in(locale, Key::IdentitySuggestedName, &[("name", name)]).into()
            }
            Self::Voice { number } => crate::ui::format::voice_number_in(locale, number).into(),
        }
    }

    fn avatar_mark(self, size: AvatarSize, locale: Locale) -> SharedString {
        match self {
            Self::Voice { number } => number.to_string().into(),
            _ if size == AvatarSize::Xs => "".into(),
            Self::Person { name, .. } | Self::Suggested { name } => initials(name).into(),
            Self::Me => self.label(locale),
        }
    }

    fn disc(self) -> Disc {
        match self {
            Self::Person { hue, .. } => Disc::Person(hue),
            Self::Me => Disc::Me,
            Self::Suggested { .. } => Disc::Suggested,
            Self::Voice { number } => Disc::Voice(Some(number.to_string().into())),
        }
    }
}

pub(super) fn initials(name: &str) -> String {
    name.split_whitespace()
        .take(2)
        .filter_map(|word| word.chars().next())
        .map(|letter| letter.to_uppercase().next().unwrap_or(letter))
        .collect()
}

/// The design-system avatar with a spoken name. Chips use its decorative
/// disc internally since the chip already names its identity.
pub fn person_avatar(
    id: impl Into<ElementId>,
    person: AvatarIdentity<'_>,
    size: AvatarSize,
    cx: &App,
) -> Stateful<Div> {
    avatar_disc(person, size, cx)
        .id(id)
        .role(Role::Image)
        .aria_label(person.accessible_name(cx))
}

/// A decorative identity disc with an optional cached photo. The row
/// or profile header already names the person.
pub(crate) fn profile_avatar(
    person: AvatarIdentity<'_>,
    size: AvatarSize,
    photo: Option<&std::sync::Arc<gpui::Image>>,
    cx: &App,
) -> Div {
    photo.map_or_else(
        || avatar_disc(person, size, cx),
        |photo| photo_avatar(photo, size),
    )
}

fn photo_avatar(photo: &std::sync::Arc<gpui::Image>, size: AvatarSize) -> Div {
    use gpui::StyledImage as _;
    div()
        .size(size.metrics().0)
        .flex_none()
        .rounded_full()
        .overflow_hidden()
        .child(
            gpui::img(photo.clone())
                .size_full()
                .object_fit(gpui::ObjectFit::Cover),
        )
}

/// Contact cards use initials on a neutral ground. Speech discs still
/// follow the timeline palette, including the person's stored hue.
pub(crate) fn contact_avatar(
    name: &str,
    me: bool,
    size: AvatarSize,
    photo: Option<&std::sync::Arc<gpui::Image>>,
    cx: &App,
) -> Div {
    if let Some(photo) = photo {
        return photo_avatar(photo, size);
    }
    let (diameter, text) = size.metrics();
    let theme = cx.theme();
    avatar_frame(diameter, text)
        .bg(if me { theme.primary } else { theme.muted })
        .text_color(if me {
            theme.primary_foreground
        } else {
            theme.foreground
        })
        .child(initials(name))
}

fn avatar_disc(person: AvatarIdentity<'_>, size: AvatarSize, cx: &App) -> Div {
    let disc = person.disc();
    let (diameter, text_size) = size.metrics();
    let text_size = match &disc {
        Disc::Voice(Some(marker)) => {
            let marker_width = marker.chars().count().max(2) as f32 * 0.65;
            rems(text_size.0.min(diameter.0 * 0.85 / marker_width))
        }
        _ => text_size,
    };
    avatar_visual(
        avatar_frame(diameter, text_size),
        &disc,
        diameter / 2.,
        if size == AvatarSize::Xs {
            SPACE_HALF / 2.
        } else {
            SPACE_3 / 8.
        },
        cx,
    )
    .child(person.avatar_mark(size, i18n::locale(cx)))
}

pub(super) fn avatar_visual(
    element: Div,
    disc: &Disc,
    radius: impl Into<AbsoluteLength>,
    stroke: Rems,
    cx: &App,
) -> Div {
    let (ground, ink, dashed) = disc_style(disc, cx);
    element
        .flex_none()
        .rounded(radius.into())
        .flex()
        .items_center()
        .justify_center()
        .text_color(ink)
        .when_some(ground, |element, ground| element.bg(ground))
        .when(dashed, |element| {
            // The renderer's dashed quad stays a dotted hairline at Largest.
            // A scaled path keeps the dash and gap legible at each diameter.
            element
                .relative()
                .child(dashed_pill(cx.theme().input, stroke))
        })
}

fn avatar_frame(diameter: Rems, text: Rems) -> Div {
    super::super::type_scale::avatar_text(div(), text)
        .relative()
        .flex_none()
        .size(diameter)
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .whitespace_nowrap()
}

/// The design-system people stack. When the limit is reached, the last
/// mark shows the remaining count and names those people to a screen reader.
pub fn people_stack(
    id: impl Into<ElementId>,
    people: &[AvatarIdentity<'_>],
    max: usize,
    size: AvatarSize,
    cx: &App,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Group)
        .aria_label(i18n::t(Key::NavPeople, cx))
        .child(stack(people, max, size, true, cx))
}

// A meeting option names all attendees in its own description, so the
// stack inside it is decorative.
pub(super) fn stack_marks(
    people: &[AvatarIdentity<'_>],
    max: usize,
    size: AvatarSize,
    cx: &App,
) -> Div {
    stack(people, max, size, false, cx)
}

fn stack(
    people: &[AvatarIdentity<'_>],
    max: usize,
    size: AvatarSize,
    named: bool,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    let shown = people.len().min(max);
    let remaining = &people[shown..];
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .max_w_full()
        .gap_y(SPACE_HALF)
        .children(people[..shown].iter().enumerate().map(|(index, person)| {
            let disc = avatar_disc(*person, size, cx)
                .shadow(vec![
                    gpui::BoxShadow::new(px(0.), px(0.), theme.background).spread_radius(px(1.)),
                ])
                .when(index > 0, |disc| disc.ml(SPACE_HALF * -1.));
            if named {
                disc.id(("person", index))
                    .role(Role::Image)
                    .aria_label(person.accessible_name(cx))
                    .into_any_element()
            } else {
                disc.into_any_element()
            }
        }))
        .when(!remaining.is_empty(), |stack| {
            let count = crate::ui::format::integer_in(i18n::locale(cx), remaining.len());
            let (diameter, text) = size.metrics();
            let more = avatar_frame(diameter, text)
                .w_auto()
                .min_w(diameter)
                .px(SPACE_HALF)
                .bg(theme.background)
                .text_color(theme.muted_foreground)
                .border_1()
                .border_color(theme.input)
                .when(shown > 0, |disc| disc.ml(SPACE_HALF * -1.))
                .child(format!("+{count}"));
            if named {
                let names = remaining
                    .iter()
                    .map(|person| person.accessible_name(cx).to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                stack.child(more.id("more").role(Role::Label).aria_value(i18n::fmt(
                    Key::IdentityStackMore,
                    &[("count", &count), ("names", &names)],
                    cx,
                )))
            } else {
                stack.child(more)
            }
        })
}

fn chip_content(person: AvatarIdentity<'_>, name_selector: &'static str, cx: &App) -> Div {
    let theme = cx.theme();
    let dashed = matches!(
        person,
        AvatarIdentity::Suggested { .. } | AvatarIdentity::Voice { .. }
    );
    div()
        .relative()
        .flex()
        .items_center()
        .gap(SPACE_1)
        .min_w_0()
        .max_w_full()
        .min_h(CONTROL_SM)
        .pl(SPACE_HALF)
        .pr(SPACE_2)
        .py(SPACE_HALF)
        .rounded_full()
        .border_1()
        .border_color(if dashed {
            gpui::transparent_black()
        } else {
            theme.border
        })
        .text_color(theme.foreground)
        .text_role(TextRole::Caption)
        .font_weight(FontWeight::MEDIUM)
        .when(dashed, |chip| {
            chip.child(dashed_pill(theme.input, SPACE_HALF / 2.))
        })
        .child(avatar_disc(person, AvatarSize::Sm, cx))
        .child(
            div()
                .debug_selector(move || name_selector.into())
                .min_w_0()
                .whitespace_normal()
                .child(person.label(i18n::locale(cx))),
        )
}

/// The design-system static person chip for labels and read-only facts.
pub fn person_chip(
    id: impl Into<ElementId>,
    person: AvatarIdentity<'_>,
    cx: &App,
) -> Stateful<Div> {
    chip_content(person, "static-person-chip-name", cx)
        .id(id)
        .role(Role::Label)
        .aria_value(person.accessible_name(cx))
}

/// An action on a person chip with its own focus and accessible button name.
pub fn person_chip_button<V: 'static>(
    id: impl Into<ElementId>,
    person: AvatarIdentity<'_>,
    label: impl Into<SharedString>,
    focus: &FocusHandle,
    cx: &Context<V>,
    on_activate: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> super::focus_scroll::FocusScroll {
    focus_person_chip(
        person_chip_control(id, person, label, cx, on_activate),
        focus,
    )
}

fn person_chip_control<V: 'static>(
    id: impl Into<ElementId>,
    person: AvatarIdentity<'_>,
    label: impl Into<SharedString>,
    cx: &Context<V>,
    on_activate: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Stateful<Div> {
    let theme = cx.theme();
    let hover = theme.muted;
    chip_content(person, "interactive-person-chip-name", cx)
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .hover(move |style| style.bg(hover))
        .on_click(cx.listener(move |view, _, window, cx| {
            on_activate(view, window, cx);
            cx.stop_propagation();
        }))
}

fn focus_person_chip(chip: Stateful<Div>, focus: &FocusHandle) -> super::focus_scroll::FocusScroll {
    #[cfg(test)]
    let chip = gpui::base::TestSupportExt::test_support(chip);
    // The chip has no fill of its own: its focus is the kit ring.
    super::focus_target(
        super::focus_ring(focus, chip.track_focus(&focus.clone().tab_stop(true))).rounded_full(),
    )
}

/// The design-system person chip that opens a popover from its callback.
/// Pass the same opener handle to the popover to restore focus on Escape.
pub fn person_chip_trigger<V: 'static>(
    id: impl Into<ElementId>,
    person: AvatarIdentity<'_>,
    opener: &FocusHandle,
    expanded: bool,
    cx: &Context<V>,
    on_open: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> super::focus_scroll::FocusScroll {
    focus_person_chip(
        person_chip_control(id, person, person.accessible_name(cx), cx, on_open)
            .aria_expanded(expanded),
        opener,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggested_avatar_uses_name_for_initials() {
        let person = AvatarIdentity::Suggested { name: "Mira " };
        assert!(person.label(Locale::EnUs).ends_with('?'));
        assert_eq!(
            person.avatar_mark(AvatarSize::Sm, Locale::EnUs).as_ref(),
            "M"
        );
    }

    #[gpui::test]
    fn unnamed_and_suggested_avatars_keep_their_identity_on_locale_switch(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            let voice = AvatarIdentity::Voice { number: 12 };
            let suggestion = AvatarIdentity::Suggested { name: "Mira" };
            for (locale, title, label, spoken) in [
                (Locale::EnUs, "Voice 12", "Mira?", "Suggested person, Mira"),
                (Locale::PtBr, "Voz 12", "Mira?", "Pessoa sugerida, Mira"),
                (Locale::FrFr, "Voix 12", "Mira ?", "Personne suggérée, Mira"),
            ] {
                i18n::apply_locale(locale, cx);
                assert_eq!(voice.accessible_name(cx).as_ref(), title);
                assert_eq!(voice.avatar_mark(AvatarSize::Sm, locale).as_ref(), "12");
                assert_eq!(suggestion.label(locale).as_ref(), label);
                assert_eq!(suggestion.accessible_name(cx).as_ref(), spoken);
            }
        });
    }

    #[gpui::test]
    fn people_stack_names_the_group_and_remaining_people_on_locale_switch(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{AppContext as _, IntoElement, Render};

        struct Stack;
        impl Render for Stack {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                people_stack(
                    "stack",
                    &[
                        AvatarIdentity::Me,
                        AvatarIdentity::Person {
                            name: "Mira {count}",
                            hue: 1,
                        },
                        AvatarIdentity::Voice { number: 3 },
                    ],
                    1,
                    AvatarSize::Md,
                    cx,
                )
            }
        }
        let (_stack, visual) =
            crate::ui::kit::root_window(cx, 880., 720., |_, cx| cx.new(|_| Stack));
        for (locale, group, me, more) in [
            (
                Locale::EnUs,
                "People",
                "Me",
                "2 more: Mira {count}, Voice 3",
            ),
            (Locale::PtBr, "Pessoas", "Eu", "Mais 2: Mira {count}, Voz 3"),
            (
                Locale::FrFr,
                "Personnes",
                "Moi",
                "2 de plus : Mira {count}, Voix 3",
            ),
        ] {
            visual.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                for (id, name) in [("stack", group), ("person-0", me), ("more", more)] {
                    assert_eq!(tree.nodes[tree.find(id)].name, name);
                }
            });
        }
    }

    #[gpui::test]
    fn suggested_chip_has_no_fill(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::ui::theme::init(cx);
            let person = AvatarIdentity::Suggested { name: "Mira Vale" };
            let mut chip = chip_content(person, "suggested-chip-name", cx);
            assert_eq!(chip.style().background, None);
            assert_eq!(chip.style().border_color, Some(gpui::transparent_black()));
        });
    }
}
