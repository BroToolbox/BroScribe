#[cfg(test)]
use gpui::AssetSource as _;
use gpui::assets::IconName;
use gpui::component::Icon;
use gpui::{Styled as _, rems};

pub(crate) const DISCLOSURE_CLOSED: IconName = IconName::ChevronRight;
pub(crate) const MOVE_EARLIER: IconName = IconName::ChevronLeft;
pub(crate) const DISCLOSURE_OPEN: IconName = IconName::ChevronDown;
pub(crate) const DISMISS: IconName = IconName::Close;
pub(crate) const DONE: IconName = IconName::Check;
pub(crate) const SEARCH: IconName = IconName::Search;
pub(crate) const PLAY: IconName = IconName::Play;
pub(crate) const PAUSE: IconName = IconName::Pause;
pub(crate) const STOP: IconName = IconName::Square;
pub(crate) const ADD: IconName = IconName::Plus;

pub(crate) const TODAY: IconName = IconName::Calendar;
pub(crate) const MEETINGS: IconName = IconName::List;
pub(crate) const REVIEW_QUEUE: IconName = IconName::Inbox;
pub(crate) const ACTIONS: IconName = IconName::SquareCheckBig;
pub(crate) const PEOPLE: IconName = IconName::Users;
pub(crate) const LIVE: IconName = IconName::Mic;
pub(crate) const IMPORT: IconName = IconName::Import;
pub(crate) const DICTATION: IconName = IconName::Type;
pub(crate) const SETUP_PROGRESS: IconName = IconName::CircleDashed;
pub(crate) const ACTIVITY: IconName = IconName::Activity;
pub(crate) const AUDIO_LINES: IconName = IconName::AudioLines;
pub(crate) const STICKY_NOTE: IconName = IconName::StickyNote;
pub(crate) const DOWNLOAD: IconName = IconName::Download;
pub(crate) const SETTINGS: IconName = IconName::SlidersHorizontal;
pub(crate) const SIDEBAR: IconName = IconName::PanelLeft;
pub(crate) const MAIN_MENU: IconName = IconName::Menu;

use crate::state::SettingsPage;

pub(crate) const fn settings_page_icon(page: SettingsPage) -> IconName {
    match page {
        SettingsPage::General => IconName::Settings,
        SettingsPage::Recording => IconName::Mic,
        SettingsPage::SpeechAndVoices => IconName::AudioLines,
        SettingsPage::SpeechModels => IconName::FileText,
        SettingsPage::Dictation => IconName::Type,
        SettingsPage::Storage => IconName::HardDrive,
        SettingsPage::SummariesAndAi => IconName::StickyNote,
        SettingsPage::SummaryTemplates => IconName::ListChecks,
        SettingsPage::Calendars => IconName::Calendar,
        SettingsPage::Notifications => IconName::Bell,
        SettingsPage::AiTools => IconName::Terminal,
        SettingsPage::Privacy => IconName::Shield,
        SettingsPage::Updates => IconName::Download,
        SettingsPage::About => IconName::Info,
    }
}

pub(crate) fn icon(name: IconName) -> Icon {
    Icon::new(name).size(rems(1.)).flex_none()
}

#[cfg(test)]
#[test]
fn every_action_icon_has_a_bundled_lucide_asset() {
    for name in [
        DISCLOSURE_CLOSED,
        MOVE_EARLIER,
        DISCLOSURE_OPEN,
        DISMISS,
        DONE,
        SEARCH,
        PLAY,
        PAUSE,
        STOP,
        ADD,
        TODAY,
        MEETINGS,
        AUDIO_LINES,
        STICKY_NOTE,
        DOWNLOAD,
        REVIEW_QUEUE,
        ACTIONS,
        PEOPLE,
        LIVE,
        IMPORT,
        DICTATION,
        SETUP_PROGRESS,
        ACTIVITY,
        SETTINGS,
        SIDEBAR,
        MAIN_MENU,
        IconName::Undo,
        IconName::Redo,
        IconName::RotateCcw,
        IconName::Trash,
        IconName::Globe,
        IconName::TriangleAlert,
        IconName::CircleCheck,
    ]
    .into_iter()
    .chain(SettingsPage::ALL.into_iter().map(settings_page_icon))
    {
        let path = name.path();
        assert!(
            super::assets::Assets.load(&path).unwrap().is_some(),
            "{path}"
        );
    }
}
