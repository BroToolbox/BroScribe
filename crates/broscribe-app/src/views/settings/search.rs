//! Search in Settings: the pages and their sections, by the titles they show.
//! It reads the catalogue only; choosing one opens its page as the list does.

use crate::i18n::{self, Key, Locale};
use crate::ui::select::OptionItem;

use super::*;
use gpui::Pixels;
use gpui::base::ElementExt as _;
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::LazyLock;

/// What a search finds besides the pages: the page, the heading to go to and
/// the title. A page shows each of these headings also while it reads its data;
/// without one, the result goes to the top of the page.
#[rustfmt::skip]
const PLACES: &[(SettingsPage, Option<&str>, Key)] = &[
    (SettingsPage::General, None, Key::SettingsGeneralThemeTitle),
    (SettingsPage::General, None, Key::SettingsGeneralTextSizeTitle),
    (SettingsPage::General, None, Key::SettingsGeneralAppLanguageLabel),
    (SettingsPage::General, None, Key::SettingsGeneralLoginTitle),
    (SettingsPage::General, None, Key::SettingsGeneralSetupLabel),
    (SettingsPage::General, Some("settings-agent-heading"), Key::SettingsAgentHeading),
    (SettingsPage::Recording, Some("settings-mic-title"), Key::SettingsRecordingMicTitle),
    (SettingsPage::Recording, Some("settings-mic-title"), Key::SettingsRecordingChannelTitle),
    (SettingsPage::Recording, None, Key::SettingsRecordingLiveIdentityTitle),
    (SettingsPage::Recording, None, Key::SettingsRecordingConsentTitle),
    (SettingsPage::Recording, Some("recording-meeting-apps"), Key::SettingsRecordingMeetingAppsHeading),
    (SettingsPage::Recording, None, Key::SettingsRecordingBrowserCallsTitle),
    (SettingsPage::Recording, Some("recording-system-checks"), Key::SettingsRecordingSystemChecksHeading),
    (SettingsPage::SpeechAndVoices, Some("settings-speech-model-group"), Key::SettingsSpeechModelHeading),
    (SettingsPage::SpeechAndVoices, Some("settings-language-group"), Key::SettingsSpeechLanguageHeading),
    (SettingsPage::SpeechAndVoices, Some("settings-your-voice"), Key::SettingsSpeechYourVoiceHeading),
    (SettingsPage::SpeechAndVoices, Some("settings-speakers-group"), Key::SettingsSpeechSpeakersHeading),
    (SettingsPage::SpeechAndVoices, Some("settings-speakers-group"), Key::SettingsNamingTitle),
    (SettingsPage::SpeechAndVoices, Some("settings-word-list"), Key::SettingsSpeechWordListHeading),
    (SettingsPage::SpeechAndVoices, Some("settings-search-group"), Key::SettingsSpeechSearchHeading),
    (SettingsPage::SpeechModels, None, Key::SettingsSpeechSearchTitle),
    (SettingsPage::Dictation, Some("settings-dictation-shortcuts-heading"), Key::SettingsDictationShortcutsHeading),
    (SettingsPage::Dictation, Some("settings-dictation-popup-heading"), Key::SettingsDictationPopupHeading),
    (SettingsPage::Dictation, Some("settings-dictation-mic-heading"), Key::SettingsDictationMicHeading),
    (SettingsPage::Dictation, Some("settings-dictation-mic-heading"), Key::SettingsRecordingChannelTitle),
    (SettingsPage::Dictation, Some("settings-dictation-language-heading"), Key::SettingsDictationLanguageHeading),
    (SettingsPage::Dictation, Some("settings-dictation-text-heading"), Key::SettingsDictationTextHeading),
    (SettingsPage::Dictation, Some("settings-dictation-output-heading"), Key::SettingsDictationOutputHeading),
    (SettingsPage::Dictation, Some("settings-dictation-recent-heading"), Key::SettingsDictationRecentHeading),
    (SettingsPage::Dictation, Some("settings-dictation-model-heading"), Key::SettingsDictationModelTitle),
    (SettingsPage::Storage, None, Key::SettingsStorageLibraryFolderLabel),
    (SettingsPage::Storage, Some("storage-disk-use"), Key::SettingsStorageDiskUseHeading),
    (SettingsPage::Storage, Some("storage-handling-title"), Key::SettingsStorageHandlingHeading),
    (SettingsPage::Storage, Some("storage-retention-title"), Key::SettingsStorageRetentionHeading),
    (SettingsPage::Storage, Some("manual-actions-heading"), Key::SettingsStorageManualActions),
    (SettingsPage::SummariesAndAi, None, Key::SettingsProvidersDefaultHeading),
    (SettingsPage::SummariesAndAi, None, Key::SettingsProvidersSummariesHeading),
    (SettingsPage::SummariesAndAi, None, Key::SettingsProvidersSearchHeading),
    (SettingsPage::SummariesAndAi, Some("settings-summaries"), Key::SettingsSummariesSectionHeading),
    (SettingsPage::Calendars, Some("settings-calendars-in-meetings-heading"), Key::SettingsCalendarsInMeetingsHeading),
    (SettingsPage::Notifications, Some("settings-notif-when-heading"), Key::SettingsNotificationsWhenHeading),
    (SettingsPage::Notifications, Some("settings-notif-recording-heading"), Key::SettingsNotificationsRecordingHeading),
    (SettingsPage::Notifications, Some("settings-notif-appearance-heading"), Key::SettingsNotificationsAppearanceHeading),
    (SettingsPage::AiTools, None, Key::SettingsAiToolsSkillHeading),
    (SettingsPage::AiTools, None, Key::SettingsAiToolsMcpHeading),
    (SettingsPage::Privacy, Some("privacy-local"), Key::SettingsPrivacyLocalHeading),
    (SettingsPage::Privacy, Some("privacy-optional"), Key::SettingsPrivacyOptionalHeading),
    (SettingsPage::Privacy, Some("privacy-visual-context"), Key::SettingsPrivacyVisualHeading),
    (SettingsPage::Privacy, Some("privacy-visual-exclusions"), Key::SettingsPrivacyVisualExclusions),
    (SettingsPage::Privacy, Some("privacy-people-heading"), Key::SettingsPrivacyPeopleHeading),
    (SettingsPage::Privacy, Some("privacy-people-heading"), Key::SettingsPrivacyForgetTitle),
    (SettingsPage::Privacy, Some("settings-removal-heading"), Key::SettingsPrivacyUninstallHeading),
    (SettingsPage::About, Some("about-build-heading"), Key::SettingsAboutBuildHeading),
    (SettingsPage::About, Some("settings-support-heading"), Key::MaintenanceSupport),
    (SettingsPage::About, Some("settings-support-heading"), Key::ShortcutsDialogTitle),
];

/// The heading that a landing brings to the top, for when it is drawn.
struct LandingHeading {
    id: &'static str,
    scroll: gpui::ScrollHandle,
    /// Where the heading is in the page, whatever the page is scrolled to.
    top: Rc<Cell<Pixels>>,
    focus: FocusHandle,
}

impl gpui::Global for LandingHeading {}

/// `heading` with the id `id`, ready for a landing on it. While it has the
/// focus, rows that arrive above it do not push it out of view.
pub(super) fn landing_heading(id: &'static str, heading: Stateful<Div>, cx: &App) -> AnyElement {
    let target = cx.try_global::<LandingHeading>();
    let Some(target) = target.filter(|target| target.id == id) else {
        return heading.into_any_element();
    };
    let (scroll, top) = (target.scroll.clone(), target.top.clone());
    let side = px(-4.);
    let ring = div().absolute().inset_0().left(side).right(side);
    let ring = ring.debug_selector(|| "landing-heading-ring".into());
    let heading = heading
        .on_prepaint(move |bounds, _, _| top.set(bounds.top() - scroll.offset().y))
        .track_focus(&target.focus)
        .relative()
        // As wide as its text, so the ring is too.
        .mr_auto()
        .max_w_full()
        .child(kit::focus_ring(&target.focus, ring).rounded(kit::RADIUS_CONTROL));
    kit::focus_target(heading).into_any_element()
}

pub(super) fn section_heading(
    id: &'static str,
    text: impl Into<SharedString>,
    cx: &App,
) -> AnyElement {
    landing_heading(id, heading(id, text), cx)
}

/// The pages, then [`PLACES`]. A value is a place in that order after a space,
/// which no typed word has. A page is also found by its descriptions, and a
/// place by the name of its page. Each has a second line, as the list gives
/// every row the height of the first.
pub(crate) fn search_options(locale: Locale) -> Arc<[OptionItem]> {
    static OPTIONS: LazyLock<HashMap<Locale, Arc<[OptionItem]>>> = LazyLock::new(|| {
        Locale::ALL
            .map(|locale| (locale, options_in(locale)))
            .into()
    });
    Arc::clone(&OPTIONS[&locale])
}

fn options_in(locale: Locale) -> Arc<[OptionItem]> {
    let pages = SettingsPage::ALL.iter().map(|page| {
        let description = page.description_in(locale);
        let intro = super::render::pane_intro_in(locale, *page);
        (page.title_in(locale), description, intro)
    });
    let places = PLACES.iter().map(|(page, _, title)| {
        let page = page.title_in(locale);
        (i18n::t_in(locale, *title), page, "")
    });
    pages
        .chain(places)
        .enumerate()
        .map(|(ix, (title, detail, words))| {
            OptionItem::new(format!(" {ix}"), title)
                .detail(Some(detail.to_owned()))
                .search_terms([detail, words].map(str::to_owned))
        })
        .collect()
}

/// The page and the heading on it that the option `value` stands for.
pub(crate) fn search_result(value: &str) -> Option<(SettingsPage, Option<&'static str>)> {
    let ix: usize = value.trim().parse().ok()?;
    if let Some(page) = SettingsPage::ALL.get(ix) {
        return Some((*page, None));
    }
    let (page, heading, _) = PLACES.get(ix - SettingsPage::ALL.len())?;
    Some((*page, *heading))
}

/// The id of the title of `page`.
fn page_title(page: SettingsPage) -> &'static str {
    match page {
        SettingsPage::Calendars => "calendars-heading",
        SettingsPage::Updates => "updates-title",
        _ => "settings-page-title",
    }
}

/// Where a link or a search goes on the page shown.
pub(super) struct Landing {
    focus: FocusHandle,
    /// The place of the heading that goes to the top.
    heading: Option<Rc<Cell<Pixels>>>,
    /// `focus` holds the page or a card, whose first control takes the focus.
    first_control: bool,
}

impl SettingsView {
    /// Goes to `focus`, with the heading `heading` at the top. `render` takes
    /// the landing, so it ends once the page is drawn, and after the picker or
    /// the narrow sidebar that started it has put its own focus back.
    pub(super) fn land(
        &mut self,
        heading: Option<&'static str>,
        focus: FocusHandle,
        first_control: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let heading = heading.map(|id| {
            let top = Rc::default();
            cx.set_global(LandingHeading {
                id,
                scroll: self.page_scroll.clone(),
                top: Rc::clone(&top),
                focus: self.heading_focus.clone(),
            });
            top
        });
        focus.focus(window, cx);
        self.landing = Some(Landing {
            focus,
            heading,
            first_control,
        });
        cx.notify();
    }

    /// Goes to a heading and focuses it: `None` is the title of the page.
    pub(super) fn focus_heading(
        &mut self,
        id: Option<&'static str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A search result can target a hidden heading on the current page.
        self.stop_practice(cx);
        // "Choose tools" stands in for its page.
        self.agents.update(cx, |view, cx| view.reset_subview(cx));
        let id = id.unwrap_or(page_title(self.window_page));
        let focus = self.heading_focus.clone();
        self.land(Some(id), focus, false, window, cx);
    }

    pub(super) fn arrive_when_drawn(
        &self,
        landing: Landing,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page = self.window_page;
        let scroll = self.page_scroll.clone();
        let view = cx.weak_entity();
        window.on_next_frame(move |window, cx| {
            let shown = view.update(cx, |this, cx| {
                this.active
                    && this.window_page == page
                    && this.landing.is_none()
                    && !this.has_blocking_guard_or_dialog(window, cx)
            });
            if !shown.unwrap_or(false) {
                return;
            }
            if let Some(top) = &landing.heading {
                // As far below the edge as the title of a page at its top.
                let edge = scroll.bounds().top() + kit::DESK_PADDING.to_pixels(window.rem_size());
                let y = (edge - top.get()).min(px(0.));
                scroll.set_offset(gpui::point(scroll.offset().x, y));
            }
            let focus = &landing.focus;
            focus.focus(window, cx);
            if landing.first_control {
                window.focus_next(cx);
                if !focus.contains_focused(window, cx) {
                    focus.focus(window, cx);
                }
            }
            window.refresh();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{settings_host_window_with, settings_root_window_with};
    use super::*;
    use crate::ui::kit::dialog_gate::click;
    use crate::ui::{MainWindow, a11y_tree::draw_and_read};
    use gpui::component::searchable_list::SearchableListItem as _;
    use gpui::{TestAppContext, VisualTestContext};

    /// The window's next frame: what waits for it, then the drawing.
    fn frame(window: &mut Window, cx: &mut App) {
        window.simulate_next_frame(cx);
        window.draw(cx).clear(cx);
    }

    /// The id of the focused element, as assistive technology gets it.
    fn focused(visual: &mut VisualTestContext) -> String {
        visual.update(|window, cx| {
            window.activate_a11y_for_tests();
            window.draw(cx).clear(cx);
            let tree: serde_json::Value =
                serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
            let focus = tree["gpui_focus"].as_str().unwrap_or_default();
            let id = tree["nodes"][focus]["element_id"].as_str();
            let id = id.unwrap_or_default().trim_start_matches("Name(\"");
            id.trim_end_matches("\")").to_owned()
        })
    }

    fn heading_of((page, heading): (SettingsPage, Option<&'static str>)) -> &'static str {
        heading.unwrap_or(page_title(page))
    }

    /// Opens the sidebar over a narrow window, where it starts closed.
    fn show_sidebar(main: &Entity<MainWindow>, visual: &mut VisualTestContext) {
        main.update_in(visual, |main, window, cx| {
            main.show_sidebar_for_test(window, cx)
        });
        visual.run_until_parked();
        visual.update(frame);
        visual.run_until_parked();
    }

    /// In the order of the app: the result, the focus that the picker takes
    /// back, and only then a frame.
    #[gpui::test]
    fn every_result_lands_on_its_heading_in_a_wide_and_a_narrow_window(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("synthetic-cli");
        let (_, main, view, visual) =
            settings_host_window_with(cx, dir.path(), Config::default(), cli);
        for width in [1280., 800.] {
            crate::ui::kit::resize(visual, width, 500.);
            for option in search_options(Locale::EnUs).iter() {
                let result = search_result(&option.value).unwrap();
                if width < 1000. {
                    show_sidebar(&main, visual);
                }
                visual.update(|window, cx| {
                    main.update(cx, |main, cx| {
                        main.open_settings_result(&option.value, window, cx);
                        main.settings_list_focus().clone().focus(window, cx);
                    });
                    (0..3).for_each(|_| frame(window, cx));
                });
                assert_eq!(
                    (
                        focused(visual).as_str(),
                        view.read_with(visual, |v, _| v.current_page())
                    ),
                    (heading_of(result), result.0),
                    "{} at {width}",
                    option.label
                );
            }
        }
    }

    #[gpui::test]
    fn the_keyboard_finds_a_place_and_lands_on_its_heading(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("synthetic-cli");
        let mut config = Config::default();
        config.app.language = broscribe_core::config::AppLanguage::Fixed(Locale::PtBr);
        let (_, main, view, visual) = settings_host_window_with(cx, dir.path(), config, cli);
        visual.update(|_, cx| i18n::apply_locale(Locale::PtBr, cx));
        let options = search_options(Locale::PtBr);
        for (width, step) in [(1280., 3), (800., 7)] {
            crate::ui::kit::resize(visual, width, 500.);
            let voice = i18n::t_in(Locale::PtBr, Key::SettingsSpeechYourVoiceHeading);
            let titles = options.iter().map(|option| option.label.as_ref());
            for typed in titles.step_by(step).chain([voice]) {
                if width < 1000. {
                    show_sidebar(&main, visual);
                }
                // Without its accents, as the picker compares them.
                let typed = broscribe_core::names::folded_name(typed);
                // Not a page that only has these words in its description.
                let titled = |option: &&OptionItem| {
                    broscribe_core::names::folded_name(&option.label) == typed
                };
                let first = options.iter().find(titled).unwrap();
                click(visual, "settings-search", Role::ComboBox);
                visual.simulate_input(&typed);
                visual.run_until_parked();
                let rows = ["option-row-box-0", "option-row-box-1", "option-row-box-2"];
                let rows = rows.map(|row| visual.debug_bounds(row));
                for pair in rows.windows(2) {
                    if let [Some(above), Some(below)] = pair {
                        assert!(above.bottom() <= below.top(), "{typed}: rows overlap");
                    }
                }
                visual.simulate_keystrokes("enter");
                visual.run_until_parked();
                for _ in 0..3 {
                    visual.update(frame);
                    visual.run_until_parked();
                }
                let result = search_result(&first.value).unwrap();
                assert_eq!(focused(visual), heading_of(result), "{typed} at {width}");
                if result.1.is_none() {
                    view.read_with(visual, |view, _| {
                        assert_eq!(view.page_scroll.offset().y, px(0.))
                    });
                }
            }
        }
    }

    #[gpui::test]
    fn rows_that_arrive_late_do_not_push_the_heading_out_of_view(cx: &mut TestAppContext) {
        use broscribe_core::config::ReadingSize;
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("synthetic-cli");
        let mut config = Config::default();
        config.appearance.reading_size = ReadingSize::Largest;
        let (_, main, view, visual) = settings_host_window_with(cx, dir.path(), config, cli);
        crate::ui::kit::resize(visual, 800., 500.);
        crate::ui::kit::use_text_size(visual, ReadingSize::Largest);
        view.update_in(visual, |view, window, cx| {
            view.set_page(SettingsPage::Recording, window, cx)
        });
        visual.run_until_parked();
        // Detection has not answered: one line stands in for the rows.
        view.update(visual, |view, cx| {
            view.meeting_apps = None;
            cx.notify();
        });
        let checks = PLACES
            .iter()
            .position(|(_, id, _)| *id == Some("recording-system-checks"));
        let checks = (SettingsPage::ALL.len() + checks.unwrap()).to_string();
        main.update_in(visual, |main, window, cx| {
            main.open_settings_result(&checks, window, cx)
        });
        // Where the heading is in the page, and whether all of its ring is
        // in view.
        let settle = |visual: &mut VisualTestContext| {
            for _ in 0..3 {
                visual.run_until_parked();
                visual.update(frame);
            }
            assert_eq!(focused(visual), "recording-system-checks");
            let ring = visual.debug_bounds("landing-heading-ring").unwrap();
            let ring = ring.dilate(crate::ui::kit::RING_OUTSET);
            view.read_with(visual, |view, cx| {
                let pane = view.page_scroll.bounds();
                let shown = pane.top() <= ring.top() && ring.bottom() <= pane.bottom();
                (cx.global::<LandingHeading>().top.get(), shown)
            })
        };
        let (before, shown) = settle(visual);
        assert!(shown, "the landing shows the heading");
        view.update(visual, |view, cx| {
            let apps = ["zoom", "teams", "meet", "slack", "webex", "facetime"].map(
                |id| serde_json::json!({"app_id": id, "name": id, "policy": "ask", "installed": true}),
            );
            let apps = setup::parse_meeting_apps(&serde_json::json!({ "apps": apps }));
            assert_eq!(apps.len(), 6);
            view.meeting_apps = Some(Ok(apps));
            cx.notify();
        });
        let (after, shown) = settle(visual);
        assert!(after > before + px(500.), "{before:?} to {after:?}");
        assert!(shown, "the rows pushed the heading out of view");
    }

    #[gpui::test]
    fn a_result_leaves_choose_tools(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("synthetic-cli");
        let (_, main, view, visual) =
            settings_host_window_with(cx, dir.path(), Config::default(), cli);
        view.update_in(visual, |view, window, cx| {
            view.set_page(SettingsPage::AiTools, window, cx);
            view.agents
                .update(cx, |agents, _| agents.choose_tools_for_test());
        });
        let choosing = |visual: &mut VisualTestContext| {
            visual.update(|window, cx| draw_and_read(window, cx).all("mcp-tools-title").len())
        };
        assert_eq!(choosing(visual), 1);
        let access = PLACES
            .iter()
            .position(|(_, _, title)| *title == Key::SettingsAiToolsMcpHeading);
        let access = (SettingsPage::ALL.len() + access.unwrap()).to_string();
        main.update_in(visual, |main, window, cx| {
            main.open_settings_result(&access, window, cx)
        });
        visual.run_until_parked();
        visual.update(frame);
        assert_eq!(choosing(visual), 0);
        assert_eq!(focused(visual), "settings-page-title");
    }

    /// A heading that came with the data would leave nothing to land on.
    #[gpui::test]
    fn every_heading_is_on_its_page_before_and_after_the_page_has_read_its_data(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("synthetic-cli");
        let (_, view, visual) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        let mut missing = Vec::new();
        let results: Vec<_> = search_options(Locale::EnUs)
            .iter()
            .map(|option| search_result(&option.value).unwrap())
            .collect();
        for page in SettingsPage::ALL {
            view.update_in(visual, |view, window, cx| view.set_page(page, window, cx));
            for state in ["opened", "read"] {
                visual.update(|window, cx| {
                    let tree = draw_and_read(window, cx);
                    for &result in results.iter().filter(|(target, _)| *target == page) {
                        let id = heading_of(result);
                        if tree
                            .all(id)
                            .first()
                            .is_none_or(|node| tree.nodes[*node].role != "Heading")
                        {
                            missing.push((id, state));
                        }
                    }
                });
                visual.run_until_parked();
            }
        }
        assert_eq!(missing, []);
    }

    #[test]
    fn everyday_words_find_their_pages_in_three_languages() {
        use SettingsPage::{Dictation, General, Recording, Storage};
        let pages = |locale, typed: &str| -> Vec<SettingsPage> {
            let options = search_options(locale);
            let found = options.iter().filter(|option| option.matches(typed));
            found
                .map(|option| search_result(&option.value).unwrap().0)
                .collect()
        };
        for (locale, microphone, short, theme, text_size, folder) in [
            (
                Locale::EnUs,
                "microphone",
                "micro",
                "theme",
                "text size",
                "folder",
            ),
            (
                Locale::PtBr,
                "microfone",
                "micro",
                "tema",
                "tamanho do texto",
                "pasta",
            ),
            (
                Locale::FrFr,
                "microphone",
                "micro",
                "theme",
                "taille du texte",
                "dossier",
            ),
        ] {
            for typed in [microphone, short] {
                let found = pages(locale, typed);
                assert!(
                    found.contains(&Recording) && found.contains(&Dictation),
                    "{typed}: {found:?}"
                );
            }
            for (typed, page) in [(theme, General), (text_size, General), (folder, Storage)] {
                assert!(pages(locale, typed).contains(&page), "{locale:?}: {typed}");
            }
        }
        assert_eq!(pages(Locale::EnUs, "dictation microphone"), [Dictation]);
        // A number is no place in the list.
        assert_eq!(pages(Locale::EnUs, "30"), []);
    }
}
