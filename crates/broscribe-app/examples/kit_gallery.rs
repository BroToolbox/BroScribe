//! Local preview of the design system with invented data only.
//!
//! Run with `cargo run -p broscribe-app --example kit_gallery`. The toolbar
//! toggles appearance and reading size. `--dark` and `--largest` set the
//! initial preview for screenshots. The gallery does not construct app state.

use broscribe_app::ui::{assets, brand, kit::*, theme, type_scale::*};
use broscribe_core::config::{ReadingSize, ThemeChoice};
use gpui::assets::IconName;
use gpui::component::{ActiveTheme as _, Root};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Bounds, Context, Div, FocusHandle, InteractiveElement as _,
    IntoElement, ParentElement, Render, Role, StatefulInteractiveElement as _, Styled,
    TitlebarOptions, Window, WindowBounds, WindowOptions, div, px, rems, size,
};

const TITLE: &str = "BroScribe Kit Gallery";

const PEOPLE: [AvatarIdentity<'static>; 8] = [
    AvatarIdentity::Person {
        name: "Mira Vale",
        hue: 1,
    },
    AvatarIdentity::Person {
        name: "Ivo Mott",
        hue: 2,
    },
    AvatarIdentity::Person {
        name: "Nia Wells",
        hue: 3,
    },
    AvatarIdentity::Person {
        name: "Cato Bell",
        hue: 4,
    },
    AvatarIdentity::Person {
        name: "Tess Crane",
        hue: 5,
    },
    AvatarIdentity::Person {
        name: "Lio March",
        hue: 6,
    },
    AvatarIdentity::Person {
        name: "Juno Birch",
        hue: 7,
    },
    AvatarIdentity::Me,
];
const SUGGESTED: AvatarIdentity<'static> = AvatarIdentity::Suggested { name: "Mira Vale" };
const VOICE: AvatarIdentity<'static> = AvatarIdentity::Voice { number: 17 };

struct Gallery {
    dark: bool,
    largest: bool,
    expanded: bool,
    selected: usize,
    named: bool,
    popover: KitPopover,
    opener: FocusHandle,
    fallback: FocusHandle,
    rows: [FocusHandle; 4],
    menu_focus: FocusHandle,
    menu: Option<RowPopup>,
}

impl Gallery {
    fn new(dark: bool, largest: bool, cx: &mut Context<Self>) -> Self {
        let opener = cx.focus_handle();
        Self {
            dark,
            largest,
            expanded: true,
            selected: 0,
            named: false,
            popover: KitPopover::new(opener.clone(), cx),
            opener,
            fallback: cx.focus_handle(),
            rows: std::array::from_fn(|_| cx.focus_handle()),
            menu_focus: cx.focus_handle(),
            menu: None,
        }
    }

    fn toolbar(&self, cx: &Context<Self>) -> Div {
        flow()
            .justify_between()
            .child(
                div()
                    .id("gallery-title")
                    .role(Role::Heading)
                    .aria_level(1)
                    .aria_label("Design system")
                    .text_role(TextRole::Heading)
                    .child("Design system"),
            )
            .child(
                flow()
                    .child(
                        design_button(
                            "appearance",
                            if self.dark { "Dark" } else { "Light" },
                            ActionStyle::default(),
                            cx,
                            |this, window, cx| {
                                this.dark = !this.dark;
                                theme::apply_theme_choice(
                                    if this.dark {
                                        ThemeChoice::Dark
                                    } else {
                                        ThemeChoice::Light
                                    },
                                    cx,
                                );
                                window.refresh();
                                cx.notify();
                            },
                        )
                        .track_focus(&self.fallback),
                    )
                    .child(design_button(
                        "reading-size",
                        if self.largest {
                            "Largest text"
                        } else {
                            "Standard text"
                        },
                        ActionStyle::default(),
                        cx,
                        |this, _, cx| {
                            this.largest = !this.largest;
                            cx.notify();
                        },
                    )),
            )
            .px(SPACE_6)
            .py(SPACE_3)
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(brand::brand(cx).chrome)
    }

    fn people(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        let sizes = [
            AvatarSize::Xs,
            AvatarSize::Sm,
            AvatarSize::Md,
            AvatarSize::Lg,
            AvatarSize::Xl,
        ];
        let ring_samples = sizes.into_iter().enumerate().map(|(index, size)| {
            flow()
                .id(("size", index))
                .child(person_avatar("known", PEOPLE[0], size, cx))
                .child(person_avatar("me", PEOPLE[7], size, cx))
                .child(person_avatar("suggested", SUGGESTED, size, cx))
                .child(person_avatar("voice", VOICE, size, cx))
        });
        let chip = if self.named {
            person_chip("named-voice", PEOPLE[0], cx).into_any_element()
        } else {
            let trigger = person_chip_trigger(
                "voice-chip",
                VOICE,
                &self.opener,
                self.popover.is_open(cx),
                cx,
                |this, window, cx| {
                    this.popover.toggle(window, cx);
                    cx.notify();
                },
            );
            self.popover
                .render(
                    "name-voice",
                    trigger,
                    "Name Voice 17",
                    || {
                        stack()
                            .child(card_header("popover-title", "Name Voice 17", None, [], cx))
                            .child("Choose who is speaking in this example.")
                            .child(design_button(
                                "assign-voice",
                                "Name as Mira Vale",
                                ActionStyle {
                                    variant: ActionVariant::Primary,
                                    ..ActionStyle::default()
                                },
                                cx,
                                |this, window, cx| {
                                    this.named = true;
                                    this.popover.dismiss_to(&this.fallback, window, cx);
                                    cx.notify();
                                },
                            ))
                            .into_any_element()
                    },
                    window,
                    cx,
                )
                .into_any_element()
        };
        gallery_card("people", "People and voices", cx)
            .child(flow().children(ring_samples))
            .child(
                flow()
                    .child(people_stack(
                        "all-person-hues",
                        &PEOPLE,
                        PEOPLE.len(),
                        AvatarSize::Sm,
                        cx,
                    ))
                    .child(people_stack(
                        "overlapping-people",
                        &PEOPLE,
                        4,
                        AvatarSize::Sm,
                        cx,
                    )),
            )
            .child(
                flow()
                    .child(person_chip("person-chip", PEOPLE[1], cx))
                    .child(person_chip("me-chip", AvatarIdentity::Me, cx))
                    .child(person_chip("suggestion-chip", SUGGESTED, cx))
                    .child(chip),
            )
            .into_any_element()
    }

    fn meetings(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        let rows = [
            (
                "Map room walkthrough",
                FlagKind::Attention,
                "2 voices to name",
            ),
            (
                "Test garden planning",
                FlagKind::Failed,
                "Transcription failed",
            ),
            ("Lantern pickup", FlagKind::Pending, "Saving"),
            ("Poster review", FlagKind::Done, "Saved"),
        ];
        gallery_card("meetings", "Meetings", cx)
            .child(as_inset(
                div()
                    .id("meetings-list")
                    .role(Role::ListBox)
                    .aria_label("Recent meetings")
                    .children(
                        rows.into_iter()
                            .enumerate()
                            .map(|(index, (title, kind, words))| {
                                meeting_row(
                                    ("meeting", index),
                                    MeetingRow {
                                        title,
                                        facts: &[
                                            "Today at 10:00",
                                            "24 min",
                                            "8 people",
                                            "Imported",
                                        ],
                                        flag: Some((kind, words)),
                                        people: &PEOPLE,
                                        selected: self.selected == index,
                                        list_focused: self
                                            .rows
                                            .iter()
                                            .any(|focus| focus.is_focused(window)),
                                    },
                                    &self.rows[index],
                                    cx,
                                    move |this, _, cx| {
                                        this.selected = index;
                                        cx.notify();
                                    },
                                )
                            }),
                    ),
                cx,
            ))
            .into_any_element()
    }

    fn dismiss_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(menu) = self.menu.take() {
            menu.restore_focus(window, cx);
            cx.notify();
        }
    }

    fn menu(&self, cx: &Context<Self>) -> impl IntoElement {
        let opener = gpui::component::button::Button::new("menu-opener")
            .label("Meeting menu")
            .track_focus(&self.menu_focus)
            .aria_expanded(self.menu.is_some())
            .on_click(cx.listener(|this, event: &gpui::ClickEvent, window, cx| {
                this.menu = Some(RowPopup::open(
                    event.position(),
                    &this.menu_focus,
                    "Meeting menu",
                    window,
                    cx,
                    |menu| {
                        menu.item(MenuItem::new("Rename…"))
                            .item(MenuItem::new("Pin meeting").checked(true))
                            .separator()
                            .item(MenuItem::new("Export").disabled(true))
                    },
                    Self::dismiss_menu,
                ));
                cx.notify();
            }));
        div()
            .child(opener)
            .when_some(self.menu.as_ref(), |root, menu| root.child(menu.render()))
    }

    fn actions(&self, cx: &Context<Self>) -> AnyElement {
        gallery_card("actions", "Actions", cx)
            .child(
                flow()
                    .child(design_button(
                        "primary",
                        "Record",
                        ActionStyle {
                            variant: ActionVariant::Primary,
                            size: ActionSize::Large,
                            before: Some(IconName::Mic),
                            ..ActionStyle::default()
                        },
                        cx,
                        |_, _, _| {},
                    ))
                    .child(design_button(
                        "outline",
                        "Import…",
                        ActionStyle {
                            after: Some(IconName::ChevronRight),
                            ..ActionStyle::default()
                        },
                        cx,
                        |_, _, _| {},
                    ))
                    .child(design_button(
                        "ghost",
                        "Cancel",
                        ActionStyle {
                            variant: ActionVariant::Ghost,
                            size: ActionSize::Small,
                            ..ActionStyle::default()
                        },
                        cx,
                        |_, _, _| {},
                    ))
                    .child(text_action(
                        "text-action",
                        "Open transcript",
                        cx,
                        |_, _, _| {},
                    ))
                    .child(design_button(
                        "danger",
                        "Delete",
                        ActionStyle {
                            variant: ActionVariant::Danger,
                            size: ActionSize::Small,
                            ..ActionStyle::default()
                        },
                        cx,
                        |_, _, _| {},
                    ))
                    .child(design_button(
                        "disabled",
                        "Export",
                        ActionStyle {
                            disabled_reason: Some("The transcript is still saving.".into()),
                            ..ActionStyle::default()
                        },
                        cx,
                        |_, _, _| {},
                    ))
                    .child(self.menu(cx)),
            )
            .into_any_element()
    }

    fn sections(&self, cx: &Context<Self>) -> AnyElement {
        card("section-card", cx)
            .child(collapsible_section(
                section_disclosure(
                    "disclosure",
                    "Too short to tell",
                    Some(3),
                    self.expanded,
                    cx,
                    |this, _, cx| {
                        this.expanded = !this.expanded;
                        cx.notify();
                    },
                ),
                [
                    text_action("skip-all", "Can’t tell for all", cx, |_, _, _| {})
                        .into_any_element(),
                ],
                self.expanded.then(|| {
                    as_inset(
                        div()
                            .p(SPACE_3)
                            .child("Three brief voices have no usable sample."),
                        cx,
                    )
                    .into_any_element()
                }),
            ))
            .into_any_element()
    }

    fn bro_faces(&self, cx: &Context<Self>) -> AnyElement {
        let faces = [
            (Face::Logo, "Logo", "App icon · Bro_ (<24px glyph)"),
            (Face::Ready, "Idle", "Smile"),
            (Face::Recording, "Recording", "Red dot while capturing"),
            (Face::Dictating, "Dictating", "Red dot, listening"),
            (Face::Paused, "Paused", "Flat line"),
            (Face::Working, "Transcribing", "Bro_ on final pass"),
            (Face::Saved, "Saved", "Wide smile"),
            (Face::Failed, "Failed", "Red exclamation mark"),
            (Face::Sleep, "Disconnected", "Closed eyes"),
        ];
        gallery_card("bro-faces", "Bro faces (48 / 24 / 20 px)", cx)
            .child(
                flow()
                    .gap(SPACE_4)
                    .items_start()
                    .children(
                        faces
                            .into_iter()
                            .enumerate()
                            .map(|(index, (face, name, hint))| {
                                let face_48 = bro_face(face, px(48.), true, cx);
                                let face_24 = bro_face(face, px(24.), true, cx);
                                let face_20 = bro_face(face, px(20.), true, cx);
                                div()
                                    .id(("bro-face-sample", index))
                                    .w(rems(6.25))
                                    .flex_none()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .gap(SPACE_2)
                                    .child(face_48)
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(SPACE_1)
                                            .child(face_24)
                                            .child(face_20),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .items_center()
                                            .text_center()
                                            .child(
                                                div()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_role(TextRole::Caption)
                                                    .child(name),
                                            )
                                            .child(
                                                div()
                                                    .text_role(TextRole::Micro)
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(hint),
                                            ),
                                    )
                            }),
                    ),
            )
            .into_any_element()
    }

    fn visors(&self, cx: &Context<Self>) -> AnyElement {
        let faces = [
            Face::Ready,
            Face::CantRecord,
            Face::Recording,
            Face::Paused,
            Face::Waiting,
            Face::Working,
            Face::Attention,
            Face::Failed,
            Face::Saved,
        ];
        gallery_card("visors", "Visor phases", cx)
            .child(
                flow()
                    .items_stretch()
                    .children(faces.into_iter().enumerate().map(|(index, face)| {
                        let controls = match face {
                            Face::Ready => Some((
                                "visor-start",
                                "Start recording",
                                ActionVariant::VisorPrimary,
                            )),
                            Face::CantRecord => {
                                Some(("visor-settings", "Open Settings", ActionVariant::Visor))
                            }
                            _ => None,
                        }
                        .map(|(id, label, variant)| {
                            design_button(
                                id,
                                label,
                                ActionStyle {
                                    variant,
                                    size: ActionSize::Small,
                                    ..ActionStyle::default()
                                },
                                cx,
                                |_, _, _| {},
                            )
                            .into_any_element()
                        });
                        visor_status(
                            ("visor", index),
                            face,
                            None,
                            (face == Face::CantRecord)
                                .then(|| "Microphone access is needed.".into()),
                            controls,
                            cx,
                        )
                        .min_w(rems(13.))
                        .max_w_full()
                        .flex_grow(1.)
                    })),
            )
            .into_any_element()
    }
}

impl Render for Gallery {
    #[expect(
        clippy::disallowed_methods,
        reason = "a local preview, never shipped; the kit's scroll area is private"
    )]
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let reading = if self.largest {
            ReadingSize::Largest
        } else {
            ReadingSize::Standard
        };
        window.set_rem_size(px(16.) * reading.scale());
        let horizontal = window.viewport_size().width >= rems(55.).to_pixels(window.rem_size());
        let left = div()
            .min_w_0()
            .flex_1()
            .flex()
            .flex_col()
            .gap(SPACE_4)
            .child(self.people(window, cx))
            .child(self.meetings(window, cx))
            .child(self.sections(cx));
        let right = div()
            .min_w_0()
            .flex_1()
            .flex()
            .flex_col()
            .gap(SPACE_4)
            .child(self.actions(cx))
            .child(markers(cx))
            .child(self.visors(cx));
        div()
            .size_full()
            .flex()
            .flex_col()
            .text_role(TextRole::Body)
            .text_color(cx.theme().foreground)
            .bg(cx.theme().background)
            .child(self.toolbar(cx))
            .child(app_banner(
                "gallery-banner",
                StatusKind::Attention,
                "Low disk space.",
                "Free up space before the next recording.",
                [text_action("disk-action", "Open storage", cx, |_, _, _| {}).into_any_element()],
                cx,
            ))
            .child(
                div()
                    .id("gallery-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(SPACE_4)
                            .p(SPACE_6)
                            .child(self.bro_faces(cx))
                            .child(
                                desk_card("notice-card", cx).child(notice_line(
                                    "gallery-notice",
                                    StatusKind::Info,
                                    "Transcript ready.",
                                    "Check how a voice was named.",
                                    Some(
                                        text_action(
                                            "notice-action",
                                            "Review voices",
                                            cx,
                                            |_, _, _| {},
                                        )
                                        .into_any_element(),
                                    ),
                                    cx,
                                )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .when(!horizontal, |layout| layout.flex_col())
                                    .items_start()
                                    .gap(SPACE_4)
                                    .child(left.w_full())
                                    .child(right.w_full()),
                            )
                            .child(notice_samples(cx)),
                    ),
            )
    }
}

fn flow() -> Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(SPACE_2)
        .min_w_0()
}

fn gallery_card(id: &'static str, title: &'static str, cx: &App) -> gpui::Stateful<Div> {
    card(id, cx).child(card_header("heading", title, None, [], cx))
}

fn markers(cx: &App) -> AnyElement {
    let badges = [
        (BadgeTone::Preview, "Preview"),
        (BadgeTone::Unresolved, "Unresolved"),
        (BadgeTone::Voice, "Voice 17"),
        (BadgeTone::Suggested, "Suggested"),
        (BadgeTone::Named, "Named"),
        (BadgeTone::Quiet, "Quiet"),
        (BadgeTone::Likely, "Likely"),
    ];
    gallery_card("markers", "Badges and flags", cx)
        .child(
            flow().children(
                badges
                    .into_iter()
                    .enumerate()
                    .map(|(index, (tone, label))| state_badge(("badge", index), tone, label, cx)),
            ),
        )
        .child(
            flow().children(
                [
                    (FlagKind::Attention, "Needs attention"),
                    (FlagKind::Failed, "Failed"),
                    (FlagKind::Pending, "Pending"),
                    (FlagKind::Done, "Done"),
                ]
                .into_iter()
                .enumerate()
                .map(|(index, (kind, label))| flag(("flag", index), kind, label, cx)),
            ),
        )
        .into_any_element()
}

fn notice_samples(cx: &App) -> impl IntoElement {
    let notices = [
        (
            StatusKind::Attention,
            "Two voices need names.",
            "Review the suggestions.",
        ),
        (
            StatusKind::Failed,
            "Couldn’t transcribe.",
            "The recording is safe.",
        ),
        (
            StatusKind::Pending,
            "Saving.",
            "Waiting for the transcript.",
        ),
        (StatusKind::Done, "Saved.", "The transcript is ready."),
        (StatusKind::Paused, "Paused.", "Resume to keep recording."),
    ];
    gallery_card("notice-samples", "Notice and banner states", cx)
        .children(
            notices
                .into_iter()
                .enumerate()
                .map(|(index, (kind, lead, text))| {
                    notice_line(("notice-sample", index), kind, lead, text, None, cx)
                }),
        )
        .child(app_banner(
            "failed-banner",
            StatusKind::Failed,
            "Background work stopped.",
            "Retry when you’re ready.",
            [],
            cx,
        ))
        .child(app_banner(
            "information-banner",
            StatusKind::Info,
            "Library index rebuilt.",
            "Search is ready to use.",
            [],
            cx,
        ))
}

fn main() {
    let dark = std::env::args().any(|arg| arg == "--dark");
    let largest = std::env::args().any(|arg| arg == "--largest");
    gpui::application()
        .with_assets(assets::Assets)
        .run(move |cx| {
            theme::init(cx);
            theme::apply_theme_choice(
                if dark {
                    ThemeChoice::Dark
                } else {
                    ThemeChoice::Light
                },
                cx,
            );
            let available = cx
                .primary_display()
                .map(|display| display.bounds().size)
                .unwrap_or(size(px(1280.), px(900.)));
            let dimensions = size(
                px(1280.).min(available.width - px(64.)),
                px(1000.).min(available.height - px(120.)),
            );
            cx.open_window_sync(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                        None, dimensions, cx,
                    ))),
                    titlebar: Some(TitlebarOptions {
                        title: Some(TITLE.into()),
                        ..TitlebarOptions::default()
                    }),
                    ..WindowOptions::default()
                },
                move |window, cx| {
                    let gallery = cx.new(|cx| Gallery::new(dark, largest, cx));
                    cx.new(|cx| Root::new(gallery, window, cx))
                },
            )
            .expect("open the kit gallery");
            cx.activate(true);
        });
}
