//! Search in Settings: the pages and their sections, by the titles they show.
//! It reads the catalogue only; choosing one opens its page as the list does.

use crate::i18n::{self, Key, Locale};
use crate::ui::select::OptionItem;

use super::*;

/// The sections a search finds: the page, the id of the heading and its text.
/// A page shows each of these headings also while it reads its data. A section
/// without an id comes with that data, so its result opens the page at the top.
#[rustfmt::skip]
const SECTIONS: [(SettingsPage, Option<&str>, Key); 36] = [
    (SettingsPage::General, Some("settings-agent-heading"), Key::SettingsAgentHeading),
    (SettingsPage::Recording, Some("recording-meeting-apps"), Key::SettingsRecordingMeetingAppsHeading),
    (SettingsPage::Recording, Some("recording-system-checks"), Key::SettingsRecordingSystemChecksHeading),
    (SettingsPage::SpeechAndVoices, Some("settings-speech-model-group"), Key::SettingsSpeechModelHeading),
    (SettingsPage::SpeechAndVoices, Some("settings-language-group"), Key::SettingsSpeechLanguageHeading),
    (SettingsPage::SpeechAndVoices, Some("settings-your-voice"), Key::SettingsSpeechYourVoiceHeading),
    (SettingsPage::SpeechAndVoices, Some("settings-speakers-group"), Key::SettingsSpeechSpeakersHeading),
    (SettingsPage::SpeechAndVoices, Some("settings-word-list"), Key::SettingsSpeechWordListHeading),
    (SettingsPage::SpeechAndVoices, Some("settings-search-group"), Key::SettingsSpeechSearchHeading),
    (SettingsPage::Dictation, Some("settings-dictation-shortcuts-heading"), Key::SettingsDictationShortcutsHeading),
    (SettingsPage::Dictation, Some("settings-dictation-popup-heading"), Key::SettingsDictationPopupHeading),
    (SettingsPage::Dictation, Some("settings-dictation-mic-heading"), Key::SettingsDictationMicHeading),
    (SettingsPage::Dictation, Some("settings-dictation-language-heading"), Key::SettingsDictationLanguageHeading),
    (SettingsPage::Dictation, Some("settings-dictation-text-heading"), Key::SettingsDictationTextHeading),
    (SettingsPage::Dictation, Some("settings-dictation-output-heading"), Key::SettingsDictationOutputHeading),
    (SettingsPage::Dictation, Some("settings-dictation-recent-heading"), Key::SettingsDictationRecentHeading),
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
    (SettingsPage::Privacy, Some("privacy-people-heading"), Key::SettingsPrivacyPeopleHeading),
    (SettingsPage::Privacy, Some("settings-removal-heading"), Key::SettingsPrivacyUninstallHeading),
    (SettingsPage::About, Some("about-build-heading"), Key::SettingsAboutBuildHeading),
    (SettingsPage::About, Some("settings-support-heading"), Key::MaintenanceSupport),
];

/// The section a search asked for, which its heading looks up when drawn.
struct SearchTarget {
    id: &'static str,
    anchor: gpui::ScrollAnchor,
    focus: FocusHandle,
}

impl gpui::Global for SearchTarget {}

/// A heading that a search in Settings can show and focus.
pub(super) fn section_heading(
    id: &'static str,
    text: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    let target = cx
        .try_global::<SearchTarget>()
        .filter(|target| target.id == id);
    heading(id, text).when_some(target, |heading, target| {
        heading
            .anchor_scroll(Some(target.anchor.clone()))
            .track_focus(&target.focus)
    })
}

/// Every page, then every section with the page it is on. An option's value
/// is its place; [`search_result`] reads it. A page is also found by the words
/// of its description.
pub(crate) fn search_options(locale: Locale) -> Vec<OptionItem> {
    let pages = SettingsPage::ALL.iter().map(|page| {
        (
            page.title_in(locale),
            None,
            Some(page.description_in(locale).to_owned()),
        )
    });
    let sections = SECTIONS.iter().map(|(page, _, title)| {
        let page = page.title_in(locale).to_owned();
        (i18n::t_in(locale, *title), Some(page), None)
    });
    pages
        .chain(sections)
        .enumerate()
        .map(|(ix, (title, page, terms))| {
            OptionItem::new(ix.to_string(), title)
                .detail(page)
                .search_terms(terms)
        })
        .collect()
}

pub(crate) fn search_result(value: &str) -> Option<(SettingsPage, SettingsPageFollowUp)> {
    let ix: usize = value.parse().ok()?;
    if let Some(page) = SettingsPage::ALL.get(ix) {
        return Some((*page, SettingsPageFollowUp::None));
    }
    let (page, id, _) = SECTIONS.get(ix - SettingsPage::ALL.len())?;
    let follow_up = id.map_or(SettingsPageFollowUp::None, SettingsPageFollowUp::Section);
    Some((*page, follow_up))
}

impl SettingsView {
    /// Shows the section and focuses its first control, once it is drawn.
    pub(super) fn focus_section(
        &mut self,
        id: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.first_control_pending = false;
        let anchor = gpui::ScrollAnchor::for_handle(self.page_scroll.clone());
        let focus = cx.focus_handle();
        cx.set_global(SearchTarget {
            id,
            anchor: anchor.clone(),
            focus: focus.clone(),
        });
        window.on_next_frame(move |window, cx| {
            anchor.scroll_to(window, cx);
            focus.focus(window, cx);
            window.focus_next(cx);
            window.refresh();
        });
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{settings_host_window_with, settings_root_window_with};
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn every_section_is_on_its_page_before_and_after_the_page_has_read_its_data(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (_, view, visual) = settings_root_window_with(
            cx,
            dir.path(),
            Config::default(),
            dir.path().join("synthetic-cli"),
        );
        let results = search_options(Locale::EnUs).len();
        assert_eq!(results, SettingsPage::ALL.len() + SECTIONS.len());
        let mut missing: Vec<(&str, &str)> = Vec::new();
        for (ix, (page, id, title)) in SECTIONS.iter().enumerate() {
            let result = search_result(&(SettingsPage::ALL.len() + ix).to_string());
            let Some((found, follow_up)) = result else {
                panic!("no result for {id:?}");
            };
            assert_eq!(found, *page);
            visual.update(|window, cx| {
                view.update(cx, |view, cx| {
                    assert!(view.request_page_with_follow_up(*page, true, follow_up, window, cx));
                    assert_eq!(view.current_page(), *page);
                });
            });
            let Some(id) = *id else { continue };
            for state in ["opened", "read"] {
                visual.update(|window, cx| {
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    let shown = tree.all(id).first().map(|node| tree.read(*node));
                    if shown != Some(("Heading", i18n::t(*title, cx))) {
                        missing.push((id, state));
                    }
                });
                visual.run_until_parked();
            }
        }
        assert_eq!(missing, []);
        assert!(search_result("99").is_none());
    }

    /// Typed without its accent and in part, a section opens its page, scrolls
    /// to it and takes the focus.
    #[gpui::test]
    fn the_keyboard_finds_a_section_and_lands_in_it(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (_, main, view, visual) = settings_host_window_with(
            cx,
            dir.path(),
            Config::default(),
            dir.path().join("synthetic-cli"),
        );
        visual.simulate_resize(gpui::size(px(1200.), px(500.)));
        visual.update(|_, cx| i18n::apply_locale(Locale::PtBr, cx));
        visual.run_until_parked();
        crate::ui::kit::dialog_gate::click(visual, "settings-search", Role::ComboBox);
        // "Guardar o áudio" is on Armazenamento.
        visual.simulate_input("audio guardar");
        visual.run_until_parked();
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        visual.update(|window, cx| {
            window.simulate_next_frame(cx);
            crate::ui::a11y_tree::draw_and_read(window, cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(view.read(cx).current_page(), SettingsPage::Storage);
            assert!(view.read(cx).page_scroll.offset().y < px(0.));
            assert!(view.read(cx).pane_focus.contains_focused(window, cx));
            assert!(main.read(cx).is_settings_open());
        });
    }
}
