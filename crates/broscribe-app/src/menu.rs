//! The menu-bar status item and the app's native menus.
//!
//! Both are owned by GPUI's foreground executor. The status item's clicks
//! arrive through a channel; the native menu bar and its shortcuts are GPUI
//! actions dispatched on the same single event loop ([`install_app_menu`]).
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;

use broscribe_core::config::{Config, ReadingSize};
use broscribe_core::dictation::{DictationEntry, DictationStore};
use broscribe_core::ids::{MeetingId, PersonId};
use broscribe_ipc::recording_words::{JOURNAL_LIBRARY_MISMATCH, JOURNAL_LIBRARY_UNKNOWN};
use broscribe_ipc::{JournalIssue, RecordingStatus};
use broscribe_platform::{MenuItemSpec, StatusIcon, StatusItem, TaskbarState};
use futures::StreamExt as _;
use futures::channel::mpsc::UnboundedReceiver;
use gpui::component::WindowExt as _;
use gpui::{
    App, Entity, InteractiveElement as _, Menu, MenuItem, OsAction, ParentElement as _, Role,
    Styled as _, SystemMenuType, Window, actions, div, rems,
};

use crate::daemon::DaemonClient;
use crate::i18n::{self, Key, Locale, MenuKey, PluralKey};
use crate::launch::{AgentStartStatus, AgentStarter};
use crate::notify::{NotificationEvent, NotificationHost};
use crate::state::{AppEvent, AppState};

use broscribe_platform::shell::{
    DockCommand, DockItem, JumpList, parse_recording_generation, recording_link,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DockRecording {
    Unavailable,
    Idle(u64),
    Active(u64),
}

impl DockRecording {
    fn from_agent(daemon: &DaemonClient) -> Self {
        if !daemon.connected {
            Self::Unavailable
        } else if daemon.panel.recording.is_some() {
            Self::Active(daemon.recording_menu_generation)
        } else {
            Self::Idle(daemon.recording_menu_generation)
        }
    }

    fn items(self, locale: Locale) -> impl Iterator<Item = DockItem> {
        let recording = match self {
            Self::Unavailable => None,
            Self::Idle(generation) => Some(DockItem {
                command: DockCommand::StartRecording(generation),
                label: i18n::t_in(locale, Key::RecordButtonStart),
            }),
            Self::Active(generation) => Some(DockItem {
                command: DockCommand::StopRecording(generation),
                label: i18n::t_menu_in(locale, MenuKey::MenuRecordingStopAndSave, false),
            }),
        };
        recording.into_iter().chain([
            DockItem {
                command: DockCommand::ShowRecordingControls,
                label: i18n::t_menu_in(locale, MenuKey::MenuRecordingShowControls, false),
            },
            DockItem {
                command: DockCommand::ReviewQueue,
                label: i18n::t_in(locale, Key::NavReview),
            },
        ])
    }
}

#[derive(Default)]
struct DockMenu(Option<(Locale, DockRecording)>);

impl DockMenu {
    fn update(&mut self, locale: Locale, state: DockRecording) -> Option<Vec<DockItem>> {
        if self.0 == Some((locale, state)) {
            return None;
        }
        self.0 = Some((locale, state));
        Some(state.items(locale).collect())
    }
}

pub fn install_dock_menu(
    mac: bool,
    jump_list: Option<Box<dyn JumpList>>,
    daemon: &Entity<DaemonClient>,
    cx: &mut App,
) {
    if !mac && jump_list.is_none() {
        return;
    }
    // Serialize writes to Explorer. Otherwise a slow idle update could
    // finish after one for an active recording and overwrite its tasks.
    let jump_updates = jump_list.map(|jump_list| {
        let (tx, mut updates) = futures::channel::mpsc::unbounded::<Vec<DockItem>>();
        cx.background_executor()
            .spawn(async move {
                while let Some(items) = updates.next().await {
                    if let Err(error) = jump_list.replace(&items) {
                        tracing::warn!(code = error.code(), "updating the taskbar jump list");
                    }
                }
            })
            .detach();
        tx
    });
    let menu = Rc::new(RefCell::new(DockMenu::default()));
    let update = {
        let menu = menu.clone();
        let jump_updates = jump_updates.clone();
        move |daemon: &DaemonClient, cx: &App| {
            let Some(items) = menu
                .borrow_mut()
                .update(i18n::locale(cx), DockRecording::from_agent(daemon))
            else {
                return;
            };
            if let Some(tx) = &jump_updates {
                let _ = tx.unbounded_send(items);
            } else {
                cx.set_dock_menu(dock_actions(items));
            }
        }
    };
    update(daemon.read(cx), cx);
    let update_daemon = update.clone();
    cx.observe(daemon, move |daemon, cx| update_daemon(daemon.read(cx), cx))
        .detach();
    let daemon = daemon.clone();
    cx.observe_global::<i18n::ActiveLocale>(move |cx| update(daemon.read(cx), cx))
        .detach();
}

fn dock_actions(items: Vec<DockItem>) -> Vec<MenuItem> {
    items
        .into_iter()
        .map(|item| match item.command {
            DockCommand::ShowRecordingControls => {
                MenuItem::action(item.label, ShowRecordingControlsFromStatus)
            }
            DockCommand::ReviewQueue => MenuItem::action(item.label, ShowReviewQueue),
            recording => MenuItem::action(item.label, DockRecordingSelection(recording)),
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq, gpui::Action)]
#[action(namespace = broscribe, no_json)]
struct DockRecordingSelection(DockCommand);

pub const TITLE: &str = "BroScribe";

pub(crate) fn has_copyable_selection(window: &mut Window, cx: &mut App) -> bool {
    use gpui::component::{Root, input::AnyInputState};

    let input = window
        .root::<Root>()
        .flatten()
        .and_then(|_| window.focused_input(cx));
    let input_selection = match input {
        Some(AnyInputState::Input(input)) => input.read(cx).is_copyable(),
        Some(AnyInputState::Textarea(input)) => input.read(cx).is_copyable(),
        Some(AnyInputState::Editor(input)) => input.read(cx).is_copyable(),
        Some(AnyInputState::Otp(_)) | None => false,
    };
    input_selection || gpui::base::TextSelection::has_selection(window, cx)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TrayItem {
    OpenApp,
    ReviewQueue,
    Settings,
    FinishSetup,
    About,
    OpenPanel,
    Recording(RecordingOperation),
    StartAgent,
    CopyAgentDetails,
    Updates,
    Prompt { id: String, action: &'static str },
    Quit,
}

const TRAY_GROUPS: &[&[TrayItem]] = &[
    &[
        TrayItem::Recording(RecordingOperation::Start),
        TrayItem::Recording(RecordingOperation::PauseOrResume),
        TrayItem::Recording(RecordingOperation::Bookmark),
        TrayItem::Recording(RecordingOperation::Stop),
        TrayItem::StartAgent,
        TrayItem::CopyAgentDetails,
        TrayItem::OpenPanel,
    ],
    &[TrayItem::OpenApp, TrayItem::ReviewQueue],
    &[
        TrayItem::FinishSetup,
        TrayItem::Settings,
        TrayItem::About,
        TrayItem::Updates,
    ],
    &[TrayItem::Quit],
];

#[derive(Clone, Copy)]
enum PromptAction {
    Record,
    Ignore,
}

impl PromptAction {
    const ALL: [Self; 2] = [Self::Record, Self::Ignore];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Record => "record",
            Self::Ignore => "ignore",
        }
    }

    const fn tray_key(self) -> Key {
        match self {
            Self::Record => Key::TrayPromptRecord,
            Self::Ignore => Key::TrayPromptIgnore,
        }
    }

    const fn menu_key(self) -> Key {
        match self {
            Self::Record => Key::MenuPromptRecord,
            Self::Ignore => Key::MenuPromptIgnore,
        }
    }
}

impl TrayItem {
    fn id(&self) -> String {
        match self {
            Self::OpenApp => "open-app",
            Self::ReviewQueue => "review-queue",
            Self::Settings => "settings",
            Self::FinishSetup => "finish-setup",
            Self::About => "about",
            Self::OpenPanel => "open-panel",
            Self::Recording(operation) => operation.tray_word(),
            Self::StartAgent => "agent-start",
            Self::CopyAgentDetails => "agent-copy-details",
            Self::Updates => "update",
            Self::Prompt { id, action } => return format!("prompt:{id}:{action}"),
            Self::Quit => "quit",
        }
        .into()
    }

    fn from_id(id: &str) -> Option<Self> {
        if let Some(prompt) = id.strip_prefix("prompt:") {
            let (id, action) = prompt.rsplit_once(':')?;
            if id.is_empty() {
                return None;
            }
            let action = match action {
                "record" => "record",
                "ignore" => "ignore",
                _ => return None,
            };
            return Some(Self::Prompt {
                id: id.into(),
                action,
            });
        }
        TRAY_GROUPS
            .iter()
            .flat_map(|group| group.iter())
            .find(|command| !matches!(command, Self::Recording(_)) && command.id() == id)
            .cloned()
    }

    fn dispatch(self, cx: &mut App) {
        let action: Box<dyn gpui::Action> = match self {
            Self::Quit => Box::new(QuitApp),
            Self::OpenPanel => Box::new(ShowRecordingControlsFromStatus),
            Self::StartAgent => Box::new(StartRecordingAgent),
            Self::CopyAgentDetails => Box::new(CopyAgentDetails),
            Self::Recording(_) => return,
            Self::OpenApp => Box::new(OpenBroScribe),
            Self::FinishSetup => Box::new(ShowSetupAssistant),
            Self::About => Box::new(ShowAbout),
            Self::ReviewQueue => Box::new(ShowReviewQueue),
            Self::Settings => Box::new(OpenSettings),
            Self::Updates => Box::new(CheckForUpdatesFromStatus),
            Self::Prompt { .. } => return,
        };
        cx.dispatch_action(action.as_ref());
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum UpdateMenu {
    #[default]
    Check,
    Available(String),
    Finish(String),
    Recover,
}

impl UpdateMenu {
    fn holding(&self) -> bool {
        matches!(self, Self::Finish(_) | Self::Recover)
    }

    pub(crate) fn label_in(&self, locale: Locale, mac: bool, tray: bool) -> Option<String> {
        Some(match self {
            Self::Check if tray => return None,
            Self::Check => i18n::t_menu_in(locale, MenuKey::MenuUpdateCheck, mac).into(),
            Self::Available(version) => {
                let label = i18n::t_menu_in(locale, MenuKey::MenuUpdateAvailable, mac);
                if mac && !tray {
                    label.to_string()
                } else {
                    format!("{label} · {version}")
                }
            }
            Self::Finish(version) if tray => {
                i18n::fmt_in(locale, Key::TrayUpdateKeepVersion, &[("version", version)])
            }
            Self::Finish(_) | Self::Recover => {
                i18n::t_menu_in(locale, MenuKey::MenuUpdateFinish, mac).into()
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn label(&self, mac: bool, tray: bool) -> Option<String> {
        self.label_in(Locale::EnUs, mac, tray)
    }
}

fn controls_label(locale: Locale, mac: bool) -> &'static str {
    i18n::t_menu_in(locale, MenuKey::MenuRecordingShowControls, mac)
}

fn pause_label(locale: Locale, recording: Option<RecordingStatus>, mac: bool) -> &'static str {
    i18n::t_menu_in(
        locale,
        if recording == Some(RecordingStatus::Paused) {
            MenuKey::MenuRecordingResume
        } else {
            MenuKey::MenuRecordingPause
        },
        mac,
    )
}

fn agent_label(locale: Locale, status: Option<&AgentStartStatus>, mac: bool) -> String {
    let status = status.unwrap_or(&AgentStartStatus::Idle);
    status
        .recovery()
        .map(|action| action.label_in(locale, mac).to_owned())
        .or_else(|| status.message_in(locale))
        .unwrap_or_default()
}

#[derive(Default)]
struct TrayMenu<'a> {
    mac: bool,
    locale: Locale,
    copy_dictation: Option<u64>,
    reviews: Option<usize>,
    recording: Option<RecordingStatus>,
    recording_name: Option<&'a str>,
    recording_generation: u64,
    agent: Option<&'a AgentStartStatus>,
    unfinished_setup: bool,
    start_pending: bool,
    prompts: Vec<&'a broscribe_ipc::NotificationRequest>,
    journal_issues: &'a [JournalIssue],
    update: UpdateMenu,
}

fn recording_menu(state: TrayMenu<'_>) -> Vec<MenuItemSpec> {
    let TrayMenu {
        mac,
        locale,
        copy_dictation,
        reviews,
        recording,
        recording_name,
        recording_generation,
        agent,
        unfinished_setup,
        start_pending,
        prompts,
        journal_issues,
        update,
    } = state;
    let mut caption = match (agent, recording, &update) {
        (_, None, UpdateMenu::Finish(_)) => {
            i18n::t_in(locale, Key::TrayStatusUpdateHeld).to_owned()
        }
        (_, None, UpdateMenu::Recover) => {
            i18n::t_in(locale, Key::TrayStatusUpdateRecover).to_owned()
        }
        (Some(status @ AgentStartStatus::Connecting), _, _) => {
            status.message_in(locale).unwrap_or_default()
        }
        (Some(_), _, _) => AgentStartStatus::Idle
            .message_in(locale)
            .unwrap_or_default(),
        (None, Some(RecordingStatus::Recording), _) => {
            i18n::t_in(locale, Key::RecordStatusRecording).to_owned()
        }
        (None, Some(RecordingStatus::Paused), _) => {
            i18n::t_in(locale, Key::RecordStatusPaused).to_owned()
        }
        (None, None, _) => i18n::t_in(locale, Key::TrayStatusNotRecording).to_owned(),
    };
    if agent.is_none()
        && recording.is_some()
        && let Some(name) = recording_name
    {
        caption.push_str(" · ");
        caption.push_str(name);
    }
    let mut status = MenuItemSpec::new("recording-status", caption);
    status.enabled = false;
    let mut items = vec![status];
    if let Some(message) = agent.and_then(|status| status.message_in(locale))
        && !matches!(
            agent,
            Some(
                AgentStartStatus::Idle | AgentStartStatus::Connecting | AgentStartStatus::Starting
            )
        )
    {
        let mut line = MenuItemSpec::new("agent-status", message);
        line.enabled = false;
        items.push(line);
    }
    for (code, label) in [
        (
            JOURNAL_LIBRARY_MISMATCH,
            i18n::t_in(locale, Key::TrayJournalLibraryMismatch),
        ),
        (
            JOURNAL_LIBRARY_UNKNOWN,
            i18n::t_in(locale, Key::TrayJournalLibraryUnknown),
        ),
    ] {
        if journal_issues.iter().any(|issue| issue.code == code) {
            let mut line = MenuItemSpec::new(code, label);
            line.enabled = false;
            items.push(line);
        }
    }
    for (index, group) in TRAY_GROUPS.iter().enumerate() {
        if index == 1 && !prompts.is_empty() {
            items.push(MenuItemSpec::separator());
            for prompt in &prompts {
                let mut caption = MenuItemSpec::new(
                    format!("prompt-caption:{}", prompt.id),
                    crate::notify::localize_notice(prompt, locale).body,
                );
                caption.enabled = false;
                items.push(caption);
                for action in PromptAction::ALL {
                    let command = TrayItem::Prompt {
                        id: prompt.id.clone(),
                        action: action.as_str(),
                    };
                    items.push(MenuItemSpec::new(
                        command.id(),
                        i18n::t_in(locale, action.tray_key()),
                    ));
                }
            }
        }
        items.push(MenuItemSpec::separator());
        for command in *group {
            let title = match command {
                TrayItem::OpenApp => i18n::t_in(locale, Key::TrayOpenBroscribe).into(),
                TrayItem::Settings => i18n::t_in(locale, Key::NavSettings).into(),
                TrayItem::FinishSetup if !unfinished_setup => continue,
                TrayItem::FinishSetup => {
                    i18n::t_menu_in(locale, MenuKey::TrayFinishSetup, mac).into()
                }
                TrayItem::About => i18n::t_in(locale, Key::MenuAppAbout).into(),
                TrayItem::OpenPanel => controls_label(locale, mac).into(),
                TrayItem::Recording(RecordingOperation::Start) => {
                    i18n::t_menu_in(locale, MenuKey::MenuRecordingStart, mac).into()
                }
                TrayItem::Recording(RecordingOperation::PauseOrResume) => {
                    pause_label(locale, recording, mac).into()
                }
                TrayItem::Recording(RecordingOperation::Stop) => {
                    i18n::t_menu_in(locale, MenuKey::MenuRecordingStopAndSave, mac).into()
                }
                TrayItem::Recording(RecordingOperation::Bookmark) => {
                    i18n::t_menu_in(locale, MenuKey::MenuRecordingAddBookmark, mac).into()
                }
                TrayItem::Recording(_) => unreachable!("a note needs its text field"),
                TrayItem::StartAgent
                    if matches!(agent, None | Some(AgentStartStatus::Connecting)) =>
                {
                    continue;
                }
                TrayItem::StartAgent => agent_label(locale, agent, mac),
                TrayItem::CopyAgentDetails
                    if agent.and_then(AgentStartStatus::copy_details).is_none() =>
                {
                    continue;
                }
                TrayItem::CopyAgentDetails => {
                    i18n::t_menu_in(locale, MenuKey::TrayCopyDetails, mac).into()
                }
                TrayItem::Updates => match update.label_in(locale, mac, true) {
                    Some(label) => label,
                    None => continue,
                },
                TrayItem::Prompt { .. } => {
                    unreachable!("prompt actions are added with their caption")
                }
                TrayItem::Quit => i18n::t_in(locale, Key::CommonQuitBroscribe).into(),
                TrayItem::ReviewQueue => {
                    let label = i18n::t_in(locale, Key::NavReview);
                    reviews
                        .filter(|count| *count > 0)
                        .map_or_else(|| label.into(), |count| format!("{label} ({count})"))
                }
            };
            let mut item = MenuItemSpec::new(command.id(), title);
            item.default = matches!(command, TrayItem::OpenApp);
            item.enabled = match command {
                TrayItem::Recording(RecordingOperation::Start) => {
                    agent.is_none() && recording.is_none() && !start_pending && !update.holding()
                }
                TrayItem::Recording(_) => agent.is_none() && recording.is_some(),
                TrayItem::StartAgent => agent.and_then(AgentStartStatus::recovery).is_some(),
                _ => true,
            };
            if item.enabled
                && let TrayItem::Recording(operation) = command
            {
                item.id = recording_link(operation.tray_word(), recording_generation).into_owned();
            }
            items.push(item);
            if matches!(command, TrayItem::ReviewQueue)
                && let Some(revision) = copy_dictation
            {
                items.push(MenuItemSpec::new(
                    format!("copy-dictation:{revision}"),
                    i18n::t_in(locale, Key::TrayCopyDictation),
                ));
            }
        }
    }
    items
}

/// The status item's words and glyph for the recording state: the waveform
/// with a dot while audio is captured, two bars while paused; the words say
/// the same, so the state never rests on the glyph alone.
fn status_look_in(
    locale: Locale,
    recording: Option<RecordingStatus>,
) -> (&'static str, StatusIcon) {
    match recording {
        Some(RecordingStatus::Recording) => (
            i18n::t_in(locale, Key::TrayLookRecording),
            StatusIcon::Recording,
        ),
        Some(RecordingStatus::Paused) => {
            (i18n::t_in(locale, Key::TrayLookPaused), StatusIcon::Paused)
        }
        None => (TITLE, StatusIcon::Idle),
    }
}

#[cfg(test)]
fn status_look(recording: Option<RecordingStatus>) -> (&'static str, StatusIcon) {
    status_look_in(Locale::EnUs, recording)
}

#[derive(PartialEq, Eq)]
struct StatusPresentation {
    title: String,
    icon: StatusIcon,
    badge: usize,
    menu: Vec<MenuItemSpec>,
}

impl StatusPresentation {
    fn new(state: TrayMenu<'_>) -> Self {
        let locale = state.locale;
        let recording = state.recording;
        let (_, icon) = status_look_in(locale, recording);
        let badge = state.prompts.len();
        let reviews = state.reviews.unwrap_or(0);
        let mut parts = vec![TITLE.to_owned()];
        if state.update.holding() {
            parts.push(i18n::t_in(locale, Key::TrayTooltipUpdateWaiting).to_owned());
        } else if state.agent.is_some() {
            parts.push(i18n::t_in(locale, Key::TrayTooltipAgentUnreachable).to_owned());
        }
        match recording {
            Some(RecordingStatus::Recording) => {
                parts.push(i18n::t_in(locale, Key::RecordStatusRecording).to_owned());
            }
            Some(RecordingStatus::Paused) => {
                parts.push(i18n::t_in(locale, Key::RecordStatusPaused).to_owned());
            }
            None => {}
        }
        if badge > 0 {
            parts.push(i18n::plural_in(
                locale,
                PluralKey::TrayTooltipMeetingsToAnswer,
                badge as u64,
            ));
        }
        if reviews > 0 {
            parts.push(i18n::plural_in(
                locale,
                PluralKey::NavReviewDecisions,
                reviews as u64,
            ));
        }
        let title = parts.join(" · ");
        Self {
            title,
            icon,
            badge,
            menu: recording_menu(state),
        }
    }

    fn apply(
        &self,
        item: &mut dyn StatusItem,
        previous: Option<&Self>,
    ) -> broscribe_platform::Result<()> {
        if previous.is_none_or(|old| old.icon != self.icon) {
            item.set_icon(self.icon)?;
        }
        if previous.is_none_or(|old| old.title != self.title) {
            item.set_title(&self.title)?;
        }
        if previous.is_none_or(|old| old.menu != self.menu) {
            item.set_menu(self.menu.clone())?;
        }
        if previous.is_none_or(|old| old.badge != self.badge) {
            item.set_badge_count(self.badge)?;
        }
        Ok(())
    }
}

/// The entities the status item reflects.
#[derive(Clone)]
pub struct StatusSources {
    pub state: Entity<AppState>,
    pub daemon: Entity<DaemonClient>,
    pub notifications: Entity<NotificationHost>,
    pub agent: Entity<AgentStarter>,
}

struct InstalledStatus {
    item: Option<Box<dyn StatusItem>>,
    mac_factory: Option<StatusFactory>,
    wanted: bool,
    shown: Option<StatusPresentation>,
    taskbars: HashMap<gpui::WindowId, (TaskbarState, &'static str)>,
    #[cfg(test)]
    builds: usize,
}

struct TaskbarStatus(Rc<RefCell<InstalledStatus>>);
impl gpui::Global for TaskbarStatus {}

pub fn sync_taskbar(
    handle: gpui::WindowHandle<gpui::component::Root>,
    recording: Option<RecordingStatus>,
    cx: &mut App,
) {
    let Some(status) = cx
        .try_global::<TaskbarStatus>()
        .map(|status| status.0.clone())
    else {
        return;
    };
    let state = match recording {
        Some(RecordingStatus::Recording) => TaskbarState::Recording,
        Some(RecordingStatus::Paused) => TaskbarState::Paused,
        None => TaskbarState::None,
    };
    let id = handle.window_id();
    let description = match state {
        TaskbarState::Recording => i18n::t(Key::RecordStatusRecording, cx),
        TaskbarState::Paused => i18n::t(Key::RecordStatusPaused, cx),
        TaskbarState::None => "",
    };
    if status.borrow().taskbars.get(&id) == Some(&(state, description)) {
        return;
    }
    let _ = handle.update(cx, |_, window, _| {
        let mut status = status.borrow_mut();
        let Some(item) = status.item.as_mut() else {
            return;
        };
        match item.set_taskbar_state(&*window, state, description) {
            Ok(()) => {
                status.taskbars.insert(id, (state, description));
            }
            Err(error) => {
                status.taskbars.remove(&id);
                tracing::warn!(code = error.code(), "setting taskbar recording overlay");
            }
        }
    });
}

impl StatusSources {
    fn offered_dictation<'a>(&'a self, cx: &'a App) -> Option<(u64, &'a DictationEntry)> {
        // A tray click cannot give GPUI a focused Wayland window and press
        // serial. Both Wayland without focus and headless can silently skip a copy.
        if matches!(cx.compositor_name(), "Wayland" | "headless") {
            return None;
        }
        let state = self.state.read(cx);
        let ctl = state.dictation()?.read(cx);
        let entry =
            DictationEntry::last_delivered(ctl.recents()?, state.config().dictation.history_max)?;
        Some((ctl.recents_revision(), entry))
    }

    fn copy_dictation(&self, revision: u64, cx: &mut App) {
        let state = self.state.read(cx);
        let store = DictationStore::new(&state.paths().data_dir);
        let read = state.cli().spawn(
            cx.background_executor(),
            async move { store.last_delivered() },
        );
        let sources = self.clone();
        cx.spawn(async move |cx| {
            let current = read.await;
            cx.update(|cx| {
                // Recheck the menu generation and the exact on-disk entry.
                // A different text must never inherit an earlier click.
                if let Ok(Some(copy)) = &current
                    && sources.offered_dictation(cx) == Some((revision, &copy.entry))
                {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy.entry.text.clone()));
                    return;
                }
                drop(current);
                if let Some(ctl) = sources.state.read(cx).dictation().cloned() {
                    ctl.update(cx, |ctl, cx| ctl.refresh_recents(cx));
                }
                cx.dispatch_action(&StaleStatusMenu);
            });
        })
        .detach();
    }

    fn presentation(&self, cx: &App) -> StatusPresentation {
        let state = self.state.read(cx);
        let daemon = self.daemon.read(cx);
        let recording = daemon.panel.recording.as_ref();
        let recording_name = recording.and_then(|r| {
            let app_name = r.auto_stop.app.as_ref().map(|app| app.app_name.as_str());
            [r.shown_title(), app_name.or(r.app.as_deref())]
                .into_iter()
                .flatten()
                .find(|name| !name.trim().is_empty())
        });
        let status = recording.map(|r| r.status);
        let agent = AgentStartStatus::unavailable(daemon, self.agent.read(cx).status());
        let update = crate::views::update::UpdateNotices::current(cx)
            .map_or_else(UpdateMenu::default, |notices| {
                notices.menu_state(status.is_some())
            });
        StatusPresentation::new(TrayMenu {
            mac: has_global_menu_bar(broscribe_platform_native::NativePlatform::host_platform()),
            locale: i18n::locale(cx),
            reviews: state.review_count(),
            copy_dictation: self.offered_dictation(cx).map(|(revision, _)| revision),
            recording: status,
            recording_name,
            recording_generation: daemon.recording_menu_generation,
            agent: agent.as_ref(),
            unfinished_setup: crate::views::setup::unfinished_essentials(state.config()).is_some(),
            start_pending: daemon.record_start_pending(),
            prompts: if !state.config().show_status_item()
                && has_global_menu_bar(broscribe_platform_native::NativePlatform::host_platform())
            {
                self.notifications.read(cx).pending_asks().collect()
            } else {
                self.notifications.read(cx).meeting_prompts().collect()
            },
            journal_issues: &daemon.panel.journal_issues,
            update,
        })
    }

    fn refresh(&self, item: &RefCell<InstalledStatus>, cx: &mut App) {
        let mut status = item.borrow_mut();
        if let Some(factory) = status.mac_factory.as_ref() {
            let preference = self.state.read(cx).config().show_status_item();
            crate::ui::windows::keep_dock_icon(!preference, cx);
            let wanted = preference || self.notifications.read(cx).pending_asks().next().is_some();
            if wanted != status.wanted {
                status.item = wanted.then(factory).and_then(|result| {
                    result
                        .inspect_err(|error| tracing::warn!(%error, "menu-bar item unavailable"))
                        .ok()
                });
                status.wanted = wanted;
                status.shown = None;
            }
        }
        let InstalledStatus {
            item,
            shown,
            #[cfg(test)]
            builds,
            ..
        } = &mut *status;
        let Some(item) = item.as_mut() else { return };
        #[cfg(test)]
        {
            *builds += 1;
        }
        let next = self.presentation(cx);
        // A refused update may be half applied: the next refresh sets everything.
        *shown = match next.apply(item.as_mut(), shown.as_ref()) {
            Ok(()) => Some(next),
            Err(error) => {
                tracing::warn!(%error, "status item");
                None
            }
        };
    }

    fn config_presentation(&self, cx: &App) -> (bool, bool, u16) {
        let config = self.state.read(cx).config();
        (
            config.show_status_item(),
            crate::views::setup::unfinished_essentials(config).is_some(),
            config.dictation.history_max,
        )
    }
}

type StatusFactory = Box<dyn Fn() -> broscribe_platform::Result<Box<dyn StatusItem>>>;

pub(crate) fn status_item_hidden(cx: &App) -> bool {
    cx.try_global::<TaskbarStatus>()
        .is_some_and(|status| status.0.borrow().item.is_none())
}

#[cfg(test)]
pub(crate) fn tray_record_start_enabled(cx: &App) -> bool {
    let status = cx.global::<TaskbarStatus>().0.borrow();
    status.shown.as_ref().is_some_and(|shown| {
        shown
            .menu
            .iter()
            .any(|item| item.id.starts_with("record-start") && item.enabled)
    })
}

pub fn install(
    item: Option<Box<dyn StatusItem>>,
    mut clicks: UnboundedReceiver<String>,
    sources: StatusSources,
    mac_factory: Option<StatusFactory>,
    cx: &mut App,
) {
    let item = Rc::new(RefCell::new(InstalledStatus {
        item,
        mac_factory,
        wanted: sources.state.read(cx).config().show_status_item(),
        shown: None,
        taskbars: HashMap::new(),
        #[cfg(test)]
        builds: 0,
    }));
    cx.set_global(TaskbarStatus(item.clone()));
    cx.on_window_closed(|cx, id| {
        if let Some(status) = cx.try_global::<TaskbarStatus>() {
            status.0.borrow_mut().taskbars.remove(&id);
        }
    })
    .detach();
    let updates = crate::views::update::UpdateNotices::global(cx);
    sources.refresh(&item, cx);
    if let Some(controller) = sources.state.read(cx).dictation().cloned() {
        let item = item.clone();
        let sources = sources.clone();
        let revision = |ctl: &crate::dictation::DictationController| {
            ctl.recents().map(|_| ctl.recents_revision())
        };
        let mut last = revision(controller.read(cx));
        cx.observe(&controller, move |controller, cx| {
            let next = revision(controller.read(cx));
            if next != last {
                last = next;
                sources.refresh(&item, cx);
            }
        })
        .detach();
    }
    cx.observe(&updates, {
        let item = item.clone();
        let sources = sources.clone();
        move |_, cx| sources.refresh(&item, cx)
    })
    .detach();
    cx.subscribe(&sources.state, {
        let item = item.clone();
        let sources = sources.clone();
        move |_, event: &AppEvent, cx| {
            if matches!(event, AppEvent::ReviewCountChanged(_)) {
                sources.refresh(&item, cx);
            }
        }
    })
    .detach();
    cx.observe(&sources.state, {
        let item = item.clone();
        let sources = sources.clone();
        let mut config = sources.config_presentation(cx);
        move |_, cx| {
            let next = sources.config_presentation(cx);
            if config != next {
                config = next;
                sources.refresh(&item, cx);
            }
        }
    })
    .detach();
    cx.observe(&sources.daemon, {
        let item = item.clone();
        let sources = sources.clone();
        let mut updates = sources.daemon.read(cx).activity_updates();
        move |daemon, cx| {
            let needs_retry = {
                let s = item.borrow();
                s.item.is_some() && s.shown.is_none()
            };
            if updates.changed(daemon.read(cx)) || needs_retry {
                sources.refresh(&item, cx);
            }
        }
    })
    .detach();
    // Hiding titles updates pending prompts without reopening the panel.
    cx.observe(&sources.notifications, {
        let item = item.clone();
        let sources = sources.clone();
        move |_, cx| sources.refresh(&item, cx)
    })
    .detach();
    cx.observe(&sources.agent, {
        let item = item.clone();
        let sources = sources.clone();
        move |_, cx| sources.refresh(&item, cx)
    })
    .detach();
    cx.observe_global::<i18n::ActiveLocale>({
        let item = item.clone();
        let sources = sources.clone();
        move |cx| sources.refresh(&item, cx)
    })
    .detach();
    cx.spawn(async move |cx| {
        while let Some(id) = clicks.next().await {
            if id == broscribe_platform::ui::STATUS_MENU_CHANGED {
                cx.update(|cx| cx.dispatch_action(&StaleStatusMenu));
            } else if let Some(revision) = id.strip_prefix("copy-dictation:")
                && let Ok(revision) = revision.parse::<u64>()
            {
                cx.update(|cx| sources.copy_dictation(revision, cx));
            } else if let Some((word, generation)) = id.split_once(':')
                && let Some(operation) = RecordingOperation::from_tray_word(word)
                && let Some(generation) = parse_recording_generation(generation)
            {
                cx.update(|cx| {
                    let selection =
                        recording_from_link(operation, generation, sources.daemon.read(cx));
                    cx.dispatch_action(&LinkedRecordingSelection(selection));
                });
            } else if let Some(command) = TrayItem::from_id(&id) {
                cx.update(|cx| match command {
                    TrayItem::Prompt { id, action } => {
                        cx.dispatch_action(&AnswerRecordingPrompt { id, action });
                    }
                    _ => command.dispatch(cx),
                });
            }
        }
    })
    .detach();
}

actions!(
    broscribe,
    [
        /// Opens the About window (version, build, signing, licences).
        ShowAbout,
        OpenSettings,
        /// Quits the app; recordings continue in the recording agent.
        QuitApp,
        HideApp,
        HideOtherApps,
        ShowAllApps,
        /// Closes the focused window (closing the panel never stops capture).
        CloseWindow,
        MinimizeWindow,
        ZoomWindow,
        ShowToday,
        ShowLibrary,
        ShowReviewQueue,
        ShowPeople,
        ShowActionItems,
        ShowLive,
        ShowDictation,
        ShowActivity,
        ShowRecordingControls,
        ShowRecordingControlsFromStatus,
        /// The Live view's Compact: the recording controls, compact.
        ShowCompactRecordingControls,
        /// The Live view's Floating controls: the recording controls, full.
        ShowFullRecordingControls,
        ShowSetupAssistant,
        CheckForUpdates,
        CheckForUpdatesFromStatus,
        BeginRecording,
        PauseOrResumeRecording,
        StaleStatusMenu,
        NavigateBack,
        NavigateForward,
        FocusNextArea,
        FocusPreviousArea,
        ToggleSidebar,
        ToggleFullScreen,
        KeyboardShortcuts,
        SearchMeetings,
        FindInView,
        FindNext,
        FindPrevious,
        AddBookmark,
        AddRecordingNote,
        OpenBroScribe,
        BringAllToFront,
        StartRecordingAgent,
        CopyAgentDetails,
        ExportMeeting,
        ShowDiagnostics,
        ShowLicences,
        RenameMeeting,
        CopyTranscript,
        RevealRecording,
        ToggleMeetingPlayback,
        BackFifteenSeconds,
        ForwardFifteenSeconds,
        ToggleMeetingPlaybackShortcut,
        BackFifteenSecondsShortcut,
        ForwardFifteenSecondsShortcut,
        GenerateMeetingSummary,
        CopyMeetingSummary,
        IdentifyMeetingVoices,
        RetranscribeMeeting,
        KeepMeetingRecording,
        PreviousMeeting,
        NextMeeting,
        DeleteMeeting,
        ShowMainMenu,
        LargerText,
        SmallerText,
        StandardTextSize,
    ]
);

#[derive(Clone, Debug, PartialEq, Eq, gpui::Action)]
#[action(namespace = broscribe, no_json)]
struct KeepRecording {
    target: ActiveRecordingTarget,
    generation: u64,
}

// A catalog identity for the disabled row and shortcut lookup. There is
// no Stop shortcut or handler that accepts this marker.
#[derive(Clone, PartialEq, gpui::Action)]
#[action(namespace = broscribe, no_json)]
pub(crate) struct StopAndSaveRecording;

/// The status bridge may reject a token before it can recover the session.
#[derive(Clone, Debug, PartialEq, Eq, gpui::Action)]
#[action(namespace = broscribe, no_json)]
struct LinkedRecordingSelection(Option<RecordingCommand>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveRecordingTarget {
    pub session_id: String,
    status: RecordingStatus,
    generation: u64,
}

impl ActiveRecordingTarget {
    fn from_agent(daemon: &DaemonClient) -> Option<Self> {
        let active = daemon.panel.recording.as_ref()?;
        Some(Self {
            session_id: active.session_id.clone(),
            status: active.status,
            generation: daemon.recording_menu_generation,
        })
    }
}

/// A recording command from any shell route. Active commands always hold
/// the session and status seen by the menu or keyboard handler.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordingCommand {
    Start(u64),
    PauseOrResume(ActiveRecordingTarget),
    Stop(ActiveRecordingTarget),
    Bookmark(ActiveRecordingTarget),
    Note(ActiveRecordingTarget),
}

impl RecordingCommand {
    pub fn is_current(&self, daemon: &DaemonClient, cx: &App) -> bool {
        if !daemon.connected {
            return false;
        }
        let current = ActiveRecordingTarget::from_agent(daemon);
        match self {
            Self::Start(generation) => {
                current.is_none()
                    && *generation == daemon.recording_menu_generation
                    && !daemon.record_start_pending()
                    && !update_waiting(cx)
            }
            Self::PauseOrResume(target)
            | Self::Stop(target)
            | Self::Bookmark(target)
            | Self::Note(target) => current.as_ref() == Some(target),
        }
    }

    pub fn call(&self) -> Option<broscribe_ipc::Call> {
        use broscribe_ipc::Call;
        Some(match self {
            Self::Start(_) => Call::RecordStart(Default::default()),
            Self::PauseOrResume(target) if target.status == RecordingStatus::Paused => {
                Call::RecordResume {
                    session_id: target.session_id.clone(),
                }
            }
            Self::PauseOrResume(target) => Call::RecordPause {
                session_id: target.session_id.clone(),
            },
            Self::Stop(target) => Call::RecordStop {
                session_id: target.session_id.clone(),
            },
            Self::Bookmark(target) => Call::RecordBookmark {
                session_id: target.session_id.clone(),
                label: None,
            },
            Self::Note(_) => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordingOperation {
    Start,
    PauseOrResume,
    Stop,
    Bookmark,
    Note,
}

impl RecordingOperation {
    fn for_snapshot(
        self,
        idle: Option<u64>,
        active: Option<ActiveRecordingTarget>,
    ) -> Option<RecordingCommand> {
        Some(match self {
            Self::Start => RecordingCommand::Start(idle?),
            Self::PauseOrResume => RecordingCommand::PauseOrResume(active?),
            Self::Stop => RecordingCommand::Stop(active?),
            Self::Bookmark => RecordingCommand::Bookmark(active?),
            Self::Note => RecordingCommand::Note(active?),
        })
    }

    fn bind_to_agent(self, daemon: &DaemonClient) -> Option<RecordingCommand> {
        if !daemon.connected {
            return None;
        }
        let active = ActiveRecordingTarget::from_agent(daemon);
        let idle = active.is_none().then_some(daemon.recording_menu_generation);
        self.for_snapshot(idle, active)
    }

    fn tray_word(self) -> &'static str {
        match self {
            Self::Start => "record-start",
            Self::PauseOrResume => "record-pause-resume",
            Self::Stop => "record-stop",
            Self::Bookmark => "record-bookmark",
            Self::Note => unreachable!("not a tray command"),
        }
    }

    fn from_tray_word(word: &str) -> Option<Self> {
        match word {
            "record-start" => Some(Self::Start),
            "record-pause-resume" => Some(Self::PauseOrResume),
            "record-stop" => Some(Self::Stop),
            "record-bookmark" => Some(Self::Bookmark),
            _ => None,
        }
    }

    fn shortcut(self) -> Box<dyn gpui::Action> {
        match self {
            Self::Start => Box::new(BeginRecording),
            Self::PauseOrResume => Box::new(PauseOrResumeRecording),
            Self::Stop => Box::new(StopAndSaveRecording),
            Self::Bookmark => Box::new(AddBookmark),
            Self::Note => Box::new(AddRecordingNote),
        }
    }
}

fn recording_from_link(
    operation: RecordingOperation,
    generation: u64,
    daemon: &DaemonClient,
) -> Option<RecordingCommand> {
    if daemon.recording_menu_generation != generation {
        return None;
    }
    operation.bind_to_agent(daemon)
}

pub fn dock_recording_command(
    command: DockCommand,
    daemon: &DaemonClient,
    cold_launch: bool,
) -> Option<RecordingCommand> {
    let (operation, generation) = match command {
        // A Windows jump-list Start can launch a new app process. The
        // previous process's idle generation cannot describe this agent.
        DockCommand::StartRecording(_) if cold_launch => {
            return RecordingOperation::Start.bind_to_agent(daemon);
        }
        DockCommand::StartRecording(generation) => (RecordingOperation::Start, generation),
        DockCommand::StopRecording(generation) => (RecordingOperation::Stop, generation),
        _ => return None,
    };
    recording_from_link(operation, generation, daemon)
}

#[derive(Clone, PartialEq, gpui::Action)]
#[action(namespace = broscribe, no_json)]
struct AnswerRecordingPrompt {
    id: String,
    action: &'static str,
}

/// A native menu command the shell carries out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppCommand {
    About,
    Diagnostics,
    Licences,
    OpenMain,
    Search,
    Import {
        folder: bool,
    },
    Shortcuts,
    Settings,
    Today,
    Library,
    People,
    ReviewQueue,
    ActionItems,
    Live,
    Dictation,
    Activity,
    RecordingControls,
    RecordingControlsFromStatus,
    /// The recording controls in a layout the Live view asked for.
    RecordingControlsLayout(crate::views::panel::PanelLayout),
    Setup,
    Updates,
    UpdatesFromStatus,
    Record(RecordingCommand),
    MenuRefused(Key),
    StartAgent,
    CopyAgentRecovery,
    Quit,
    TextSize(TextSizeChange),
}

/// A View-menu step of the saved reading size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextSizeChange {
    Larger,
    Smaller,
    Standard,
}

impl TextSizeChange {
    /// The size after this step; the ends stay where they are.
    pub fn apply(self, size: ReadingSize) -> ReadingSize {
        match self {
            Self::Larger => size.larger().unwrap_or(size),
            Self::Smaller => size.smaller().unwrap_or(size),
            Self::Standard => ReadingSize::Standard,
        }
    }
}

pub use crate::ui::keymap::key_bindings;

pub(crate) fn has_global_menu_bar(host: broscribe_platform::HostPlatform) -> bool {
    matches!(host, broscribe_platform::HostPlatform::MacOs)
}

#[derive(Clone, Copy)]
enum SharedCommand {
    ImportRecordings,
    ImportFolder,
    ShowControls,
    Settings,
    Setup,
    Updates,
    Larger,
    Smaller,
    Standard,
    Shortcuts,
    About,
    Quit,
}

impl SharedCommand {
    fn item(self, mac: bool, state: &NativeMenuState) -> MenuItem {
        use crate::views::library::{ImportFolder, ImportRecordings};
        let locale = state.locale;
        let variant = state.reading.is_none();
        let size = state.reading.unwrap_or_default();
        match self {
            Self::ImportRecordings => MenuItem::action(
                i18n::t_menu_in(locale, MenuKey::MenuFileImportRecordings, mac),
                ImportRecordings,
            )
            .disabled(variant || state.main.dialog),
            Self::ImportFolder => MenuItem::action(
                i18n::t_menu_in(locale, MenuKey::MenuFileImportFolder, mac),
                ImportFolder,
            )
            .disabled(variant || state.main.dialog),
            Self::ShowControls => {
                MenuItem::action(controls_label(locale, mac), ShowRecordingControls)
                    .disabled(variant)
            }
            Self::Settings => MenuItem::action(
                i18n::t_menu_in(locale, MenuKey::MenuSettings, mac),
                OpenSettings,
            )
            .disabled(variant),
            Self::Setup => MenuItem::action(
                i18n::t_menu_in(locale, MenuKey::MenuSetupAssistant, mac),
                ShowSetupAssistant,
            )
            .disabled(variant),
            Self::Updates => {
                MenuItem::action(update_label(&state.update, locale, mac), CheckForUpdates)
                    .disabled(variant)
            }
            Self::Larger => MenuItem::action(
                i18n::t_menu_in(locale, MenuKey::MenuViewLargerText, mac),
                LargerText,
            )
            .disabled(variant || size.larger().is_none()),
            Self::Smaller => MenuItem::action(
                i18n::t_menu_in(locale, MenuKey::MenuViewSmallerText, mac),
                SmallerText,
            )
            .disabled(variant || size.smaller().is_none()),
            Self::Standard => MenuItem::action(
                i18n::t_menu_in(locale, MenuKey::MenuViewStandardTextSize, mac),
                StandardTextSize,
            )
            .disabled(variant || size == ReadingSize::Standard),
            Self::Shortcuts => MenuItem::action(
                i18n::t_menu_in(locale, MenuKey::MenuHelpShortcuts, mac),
                KeyboardShortcuts,
            )
            .disabled(variant),
            Self::About => MenuItem::action(i18n::t_in(locale, Key::MenuAppAbout), ShowAbout),
            Self::Quit => MenuItem::action(i18n::t_in(locale, Key::CommonQuitBroscribe), QuitApp),
        }
    }
}

pub(crate) fn toolbar_menu(
    state: &AppState,
    main: MainMenuState,
    host: broscribe_platform::HostPlatform,
    cx: &App,
) -> crate::ui::kit::MenuItems {
    use crate::ui::kit::MenuItems;

    let state = NativeMenuState::for_popup(state, main, cx);
    let shortcuts = crate::ui::keymap::shortcuts(host);
    let convert = |items| append_popup_entries(MenuItems::new(), items, &state, &shortcuts, cx);
    let mut groups = command_menus(&state, host).into_iter();
    let app = groups.next().expect("the app's menu");
    let mut menu = MenuItems::new().width(gpui::rems(18.));
    for group in groups {
        menu = menu.page(group.name, convert(group.items));
    }
    append_popup_entries(menu.separator(), app.items, &state, &shortcuts, cx)
}

fn append_popup_entries(
    mut menu: crate::ui::kit::MenuItems,
    items: Vec<MenuItem>,
    state: &NativeMenuState,
    shortcuts: &[crate::ui::keymap::Shortcut],
    cx: &App,
) -> crate::ui::kit::MenuItems {
    use crate::ui::kit;
    use gpui::component::kbd::Kbd;
    use gpui::prelude::FluentBuilder as _;

    for item in items {
        menu = match item {
            MenuItem::Action {
                name,
                action,
                disabled,
                checked,
                ..
            } => {
                let keys = command_shortcuts(action.as_ref(), shortcuts)
                    .next_back()
                    .and_then(|row| row.keystroke(cx))
                    .map(|key| Kbd::format(&key));
                let reason = disabled.then(|| unavailable_command(action.as_ref(), state));
                menu.item(
                    kit::MenuItem::new(name)
                        .action(action)
                        .disabled(disabled)
                        .when(checked, |item| item.checked(true))
                        .when_some(keys, kit::MenuItem::shortcut_hint)
                        .when_some(reason, kit::MenuItem::detail),
                )
            }
            MenuItem::Separator => menu.separator(),
            MenuItem::Submenu(submenu) => menu.submenu(submenu.name, |items| {
                append_popup_entries(items, submenu.items, state, shortcuts, cx)
            }),
            MenuItem::SystemMenu(_) => menu,
        };
    }
    menu
}

fn playback_shortcut(action: &dyn gpui::Action) -> &dyn gpui::Action {
    if action.partial_eq(&ToggleMeetingPlayback) {
        &ToggleMeetingPlaybackShortcut
    } else if action.partial_eq(&BackFifteenSeconds) {
        &BackFifteenSecondsShortcut
    } else if action.partial_eq(&ForwardFifteenSeconds) {
        &ForwardFifteenSecondsShortcut
    } else {
        action
    }
}

fn command_shortcuts<'a>(
    action: &'a dyn gpui::Action,
    shortcuts: &'a [crate::ui::keymap::Shortcut],
) -> impl DoubleEndedIterator<Item = &'a crate::ui::keymap::Shortcut> {
    // AppKit playback actions have no native menu equivalents. Both the
    // in-window menu and the dialog can show their scoped shortcuts.
    let action = playback_shortcut(catalog_action(action));
    shortcuts
        .iter()
        .filter(move |row| row.action.partial_eq(action))
}

fn unavailable_command(action: &dyn gpui::Action, state: &NativeMenuState) -> String {
    let locale = state.locale;
    if let Some(reason) = unavailable_reason(action, state, locale) {
        return reason.into();
    }
    state
        .agent
        .as_ref()
        .and_then(|status| status.message_in(locale))
        .unwrap_or_else(|| i18n::t_in(locale, Key::MenuReasonUnavailableInView).into())
}

fn unavailable_reason(
    action: &dyn gpui::Action,
    state: &NativeMenuState,
    locale: Locale,
) -> Option<&'static str> {
    let is = |other: &dyn gpui::Action| catalog_action(action).partial_eq(other);
    let capture_action = is(&BeginRecording)
        || is(&PauseOrResumeRecording)
        || is(&StopAndSaveRecording)
        || is(&AddBookmark)
        || is(&AddRecordingNote)
        || action.as_any().is::<KeepRecording>();
    let key = if is(&LargerText) {
        Key::MenuReasonLargestText
    } else if is(&SmallerText) {
        Key::MenuReasonSmallestText
    } else if is(&StandardTextSize) {
        Key::MenuReasonStandardText
    } else if is(&NavigateBack) {
        Key::MenuReasonNoPreviousPage
    } else if is(&NavigateForward) {
        Key::MenuReasonNoNextPage
    } else if is(&BeginRecording) {
        if state.recording.is_some() {
            Key::MenuReasonAlreadyRecording
        } else if state.start_pending {
            Key::MenuReasonRecordingStarting
        } else if state.update.holding() {
            Key::RecordUpdateHeld
        } else {
            return None;
        }
    } else if capture_action {
        if state.recording.is_none() {
            Key::MenuReasonNothingRecording
        } else {
            return None;
        }
    } else if is(&gpui::component::input::Undo) {
        Key::MenuReasonNothingToUndo
    } else if is(&gpui::component::input::Redo) {
        Key::MenuReasonNothingToRedo
    } else if is(&FindInView) {
        Key::MenuReasonNothingToFind
    } else if is(&FindNext) || is(&FindPrevious) {
        Key::MenuReasonNoSearchMatches
    } else if is(&IdentifyMeetingVoices) {
        return state.main.meeting.map_or(
            Some(i18n::t_in(locale, Key::MenuReasonRequiresMeeting)),
            |meeting| meeting.name_voices_block.map(|key| i18n::t_in(locale, key)),
        );
    } else if is(&ExportMeeting)
        || is(&RenameMeeting)
        || is(&DeleteMeeting)
        || is(&GenerateMeetingSummary)
    {
        Key::MenuReasonRequiresMeeting
    } else if is(&PreviousMeeting) || is(&NextMeeting) {
        Key::MenuReasonNoNeighbourMeeting
    } else if is(&CopyTranscript) {
        Key::MenuReasonNoTranscript
    } else if is(&CopyMeetingSummary) {
        Key::MenuReasonNoSummary
    } else if is(&RetranscribeMeeting) {
        state
            .main
            .meeting
            .and_then(|meeting| meeting.transcribe_block)
            .unwrap_or(Key::MenuReasonRecordingRequired)
    } else if is(&KeepMeetingRecording) {
        return state.main.meeting.map_or(
            Some(i18n::t_in(locale, Key::MenuReasonRequiresMeeting)),
            |meeting| {
                meeting
                    .recording_keep_reason
                    .map(|reason| i18n::t_in(locale, reason))
            },
        );
    } else if is(&RevealRecording)
        || is(&ToggleMeetingPlayback)
        || is(&BackFifteenSeconds)
        || is(&ForwardFifteenSeconds)
    {
        Key::MenuReasonRecordingRequired
    } else if is(&gpui::component::input::Copy) {
        Key::MenuReasonNothingSelected
    } else if is(&gpui::component::input::Cut)
        || is(&gpui::component::input::Paste)
        || is(&gpui::component::input::SelectAll)
    {
        Key::MenuReasonNoActiveEditor
    } else {
        Key::MenuReasonUnavailableInView
    };
    Some(i18n::t_in(locale, key))
}

pub fn show_shortcuts(active: gpui::AnyWindowHandle, cx: &mut App) {
    show_shortcut_dialog(active, false, cx);
}

pub(crate) fn show_meeting_shortcuts(active: gpui::AnyWindowHandle, cx: &mut App) {
    show_shortcut_dialog(active, true, cx);
}

fn show_shortcut_dialog(active: gpui::AnyWindowHandle, meeting: bool, cx: &mut App) {
    cx.defer(move |cx| {
        let _ = active.update(cx, |_, window, cx| {
            if window.has_active_dialog(cx) {
                return;
            }
            window.open_dialog(cx, move |dialog, window, cx| {
                let locale = i18n::locale(cx);
                // BroScribe's dialogs stand on the popover ground, not the
                // desk; 28 rem wide, as the design's, so the list keeps its
                // room at every text size (the toolkit's 448 px did not).
                let dialog = dialog
                    .bg(gpui::component::ActiveTheme::theme(cx).popover)
                    .width(window.rem_size() * 28.)
                    .close_button(false);
                use gpui::component::kbd::Kbd;
                let mut last_group = gpui::SharedString::default();
                // The list holds only text: the dialog's body is one text
                // region that the keyboard scrolls (one area, not a list
                // area inside a body area). Its text stands a little inside
                // the region, clear of the region's focus ring.
                let mut list = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px(crate::ui::kit::SPACE_1)
                    .debug_selector(|| "shortcuts-list".into());
                let host = broscribe_platform_native::NativePlatform::host_platform();
                let rows = if meeting {
                    meeting_shortcut_rows(host, cx)
                } else {
                    shortcut_rows(host, cx)
                };
                for (index, (group, label, keys)) in rows.into_iter().enumerate() {
                    if !meeting && group != last_group {
                        list = list.child(
                            crate::ui::heading(("shortcut-group", index), group.clone())
                                .debug_selector(move || format!("shortcut-group-{index}")),
                        );
                        last_group = group;
                    }
                    // The label takes the room the keycap leaves and wraps
                    // there (GPUI measures text unwrapped at its smallest, so
                    // a label that could not shrink pushed the keycap past
                    // the dialog's edge at Largest); the keycap keeps its
                    // own height, centred on the label.
                    list = list.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                crate::ui::text_line(("shortcut", index), Role::Label, label)
                                    .flex_1()
                                    .min_w_0(),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .items_center()
                                    .gap_1()
                                    .children(keys.into_iter().map(Kbd::new)),
                            ),
                    );
                }
                use crate::ui::kit::{self, DialogBody as _};
                dialog
                    .title(crate::ui::kit::dialog_heading(
                        "shortcuts-title",
                        i18n::t_in(
                            locale,
                            if meeting {
                                Key::ShortcutsDialogMeetingTitle
                            } else {
                                Key::ShortcutsDialogTitle
                            },
                        ),
                    ))
                    .scroll_text_body(
                        "shortcuts-dialog-body",
                        i18n::t_in(locale, Key::ShellRegionKeyboardShortcutList),
                        Some(rems(24.)),
                        list,
                    )
                    .footer(
                        div().flex().justify_end().child(kit::primary(
                            kit::Button::new(if meeting {
                                "meeting-shortcuts-close"
                            } else {
                                "shortcuts-close"
                            })
                            .label(i18n::t_in(locale, Key::CommonClose))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                            false,
                            cx,
                        )),
                    )
            });
        });
    });
}

type ShortcutRow = (gpui::SharedString, &'static str, Vec<gpui::Keystroke>);

fn meeting_shortcut_rows(host: broscribe_platform::HostPlatform, cx: &App) -> Vec<ShortcutRow> {
    use crate::views::meeting::{NameTranscriptLine, PlayTranscriptLine};
    use gpui::component::input::{Copy, Redo, Undo};

    let locale = i18n::locale(cx);
    let shortcuts = crate::ui::keymap::shortcuts(host);
    let bound = |action: &dyn gpui::Action| {
        shortcuts
            .iter()
            .filter(|row| row.action.partial_eq(action))
            .filter_map(|row| row.keystroke(cx))
            .collect::<Vec<_>>()
    };
    // The transcript list and its context menu also handle these native keys.
    let keys = |names: &[&'static str]| {
        names
            .iter()
            .map(|name| gpui::Keystroke::parse(name).expect("valid help key"))
            .collect::<Vec<_>>()
    };
    let combine = |first: &dyn gpui::Action, second: &dyn gpui::Action| {
        bound(first).into_iter().chain(bound(second)).collect()
    };
    let line_menu = if has_global_menu_bar(host) {
        keys(&["ctrl-click"])
    } else {
        bound(&crate::ui::kit::OpenRowMenu)
    };
    vec![
        (
            i18n::t_in(locale, Key::MenuMeetingPlayOrPause),
            bound(&ToggleMeetingPlaybackShortcut),
        ),
        (
            i18n::t_in(locale, Key::ShortcutsMeetingBackOrForward15s),
            combine(&BackFifteenSecondsShortcut, &ForwardFifteenSecondsShortcut),
        ),
        (
            i18n::t_in(locale, Key::ShortcutsMeetingFindTranscript),
            bound(&FindInView),
        ),
        (
            i18n::t_in(locale, Key::ShortcutsMeetingNextMatch),
            bound(&FindNext),
        ),
        (
            i18n::t_in(locale, Key::ShortcutsMeetingPreviousMatch),
            bound(&FindPrevious),
        ),
        (
            i18n::t_in(locale, Key::ShortcutsMeetingMoveLines),
            keys(&["up", "down", "home", "end"]),
        ),
        (
            i18n::t_in(locale, Key::ShortcutsMeetingPlayLine),
            bound(&PlayTranscriptLine),
        ),
        (
            i18n::t_in(locale, Key::ShortcutsMeetingNameLine),
            bound(&NameTranscriptLine),
        ),
        (
            i18n::t_in(locale, Key::ShortcutsMeetingCopyLine),
            bound(&Copy),
        ),
        (
            i18n::t_in(locale, Key::ShortcutsMeetingOpenLineMenu),
            line_menu,
        ),
        (
            i18n::t_in(locale, Key::ShortcutsMeetingUndoEdits),
            bound(&Undo),
        ),
        (
            i18n::t_in(locale, Key::ShortcutsMeetingRedoEdits),
            bound(&Redo),
        ),
        (
            i18n::t_in(locale, Key::MenuMeetingRename),
            bound(&RenameMeeting),
        ),
        (
            i18n::t_menu_in(locale, MenuKey::MenuMeetingDelete, false),
            bound(&DeleteMeeting),
        ),
        (
            i18n::t_in(locale, Key::ShortcutsMeetingCloseTransient),
            keys(&["escape"]),
        ),
    ]
    .into_iter()
    .filter(|(_, keys)| !keys.is_empty())
    .map(|(label, keys)| (gpui::SharedString::default(), label, keys))
    .collect()
}

/// Menu commands appear in their menu groups. The keymap also lists scoped
/// shortcuts for view controls, grouped by the surface they belong to.
fn shortcut_rows(host: broscribe_platform::HostPlatform, cx: &App) -> Vec<ShortcutRow> {
    fn collect_commands<'a>(items: &'a [MenuItem], actions: &mut Vec<&'a dyn gpui::Action>) {
        for item in items {
            match item {
                MenuItem::Action { action, .. } => actions.push(action.as_ref()),
                MenuItem::Submenu(menu) => collect_commands(&menu.items, actions),
                _ => {}
            }
        }
    }

    let locale = i18n::locale(cx);
    let mac = has_global_menu_bar(host);
    let shortcuts = crate::ui::keymap::shortcuts(host);
    let menus = command_menus(
        &NativeMenuState {
            locale,
            ..NativeMenuState::default()
        },
        host,
    );
    let mut listed = std::collections::HashSet::new();
    let mut rows = Vec::new();
    for menu in &menus {
        let group: gpui::SharedString = if mac
            && menu.items.iter().any(|item| {
                matches!(
                    item,
                    MenuItem::Action { action, .. }
                        if catalog_action(action.as_ref()).partial_eq(&BringAllToFront)
                )
            }) {
            i18n::t_in(locale, Key::MenuTopWindow).into()
        } else {
            menu.name.clone()
        };
        let mut actions = Vec::new();
        collect_commands(&menu.items, &mut actions);
        for action in actions {
            let mut bindings = command_shortcuts(action, &shortcuts);
            let Some(first) = bindings.next() else {
                continue;
            };
            let keys = std::iter::once(first)
                .chain(bindings)
                .filter_map(|row| row.keystroke(cx))
                .collect::<Vec<_>>();
            if !keys.is_empty() && listed.insert((first.group, first.label)) {
                rows.push((group.clone(), i18n::t_in(locale, first.label), keys));
            }
        }
    }

    for shortcut in &shortcuts {
        if listed.insert((shortcut.group, shortcut.label)) {
            let keys = shortcuts
                .iter()
                .filter(|row| row.group == shortcut.group && row.label == shortcut.label)
                .filter_map(|row| row.keystroke(cx))
                .collect::<Vec<_>>();
            if !keys.is_empty() {
                rows.push((
                    i18n::t_in(locale, shortcut.group).into(),
                    i18n::t_in(locale, shortcut.label),
                    keys,
                ));
            }
        }
    }
    rows
}

pub fn update_waiting(cx: &App) -> bool {
    crate::views::update::UpdateNotices::current(cx)
        .is_some_and(crate::views::update::UpdateNotices::holding)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ViewMenuTarget {
    pub(crate) window: gpui::WindowId,
    pub(crate) library: std::path::PathBuf,
    pub(crate) route: crate::state::Route,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MainMenuTarget {
    pub(crate) view: ViewMenuTarget,
    pub(crate) recording: Option<broscribe_core::schema::Recording>,
    pub(crate) person: Option<PersonId>,
}

#[derive(Clone, PartialEq)]
enum ContextScope {
    View,
    Line(usize, broscribe_core::transcript::TranscriptLine),
    FocusedLine,
    History {
        redo: bool,
        id: u64,
    },
    ActionUndo(u64),
    Playback {
        pause: bool,
    },
    Retention {
        meeting: MeetingId,
        recording: broscribe_core::schema::Recording,
        keep: bool,
    },
    Person(PersonId),
}

#[derive(Clone, PartialEq)]
enum SelectionTarget {
    Unavailable,
    Recording(RecordingCommand),
    Window(gpui::WindowId),
    Context {
        view: ViewMenuTarget,
        scope: Box<ContextScope>,
    },
    Installed(u64, Option<Key>),
}

impl SelectionTarget {
    fn retired_reason(&self) -> Option<Key> {
        Some(match self {
            Self::Recording(_) => Key::NoticeMenuRefusalRecordingChanged,
            Self::Window(_) => Key::NoticeMenuRefusalWindowChanged,
            Self::Context { scope, .. } => match **scope {
                ContextScope::Line(..) | ContextScope::FocusedLine => {
                    Key::NoticeMenuRefusalLineChanged
                }
                ContextScope::History { .. } | ContextScope::ActionUndo(_) => {
                    Key::NoticeMenuRefusalHistoryChanged
                }
                ContextScope::Playback { .. } => return None,
                ContextScope::Retention { .. } => Key::NoticeMenuRefusalRetentionChanged,
                _ => Key::NoticeMenuRefusalViewChanged,
            },
            Self::Unavailable | Self::Installed(..) => return None,
        })
    }

    fn resolve<'a>(&'a self, cx: &'a App) -> Result<&'a Self, Option<Key>> {
        let Self::Installed(id, reason) = *self else {
            return Ok(self);
        };
        cx.try_global::<InstalledMenus>()
            .and_then(|menus| menus.targets.current.iter().find(|(key, _)| *key == id))
            .map(|(_, target)| target)
            .ok_or(reason)
    }
}

#[derive(gpui::Action)]
#[action(namespace = broscribe, no_json)]
struct CatalogSelection {
    command: Box<dyn gpui::Action>,
    target: SelectionTarget,
}

impl Clone for CatalogSelection {
    fn clone(&self) -> Self {
        Self {
            command: self.command.boxed_clone(),
            target: self.target.clone(),
        }
    }
}

impl PartialEq for CatalogSelection {
    fn eq(&self, other: &Self) -> bool {
        // AppKit matches key equivalents with GPUI's action equality.
        // The keymap carries a keyboard selector, and each actual menu item
        // still dispatches its own immutable target.
        self.command.partial_eq(other.command.as_ref())
    }
}

fn catalog_action(action: &dyn gpui::Action) -> &dyn gpui::Action {
    action
        .as_any()
        .downcast_ref::<CatalogSelection>()
        .map_or(action, |selection| selection.command.as_ref())
}

pub(crate) fn catalog_key_binding(action: &dyn gpui::Action) -> Option<Box<dyn gpui::Action>> {
    use gpui::component::input::{Copy, Redo, Undo};
    if [
        &BeginRecording as &dyn gpui::Action,
        &PauseOrResumeRecording,
        &AddBookmark,
        &AddRecordingNote,
        &RenameMeeting,
        &DeleteMeeting,
        &ExportMeeting,
        &PreviousMeeting,
        &NextMeeting,
        &FindInView,
        &FindNext,
        &FindPrevious,
        &Copy,
        &Redo,
        &Undo,
        &NavigateBack,
        &NavigateForward,
        &ToggleSidebar,
        &ToggleFullScreen,
        &CloseWindow,
        &MinimizeWindow,
    ]
    .iter()
    .any(|command| command.partial_eq(action))
    {
        return Some(Box::new(CatalogSelection {
            command: action.boxed_clone(),
            target: SelectionTarget::Unavailable,
        }));
    }
    None
}

pub fn show_menu_refusal(handle: gpui::AnyWindowHandle, reason: Key, cx: &mut App) -> bool {
    handle
        .update(cx, |root, window, cx| {
            window.is_visible()
                && root.downcast::<gpui::component::Root>().is_ok_and(|root| {
                    let view = root.read(cx).view().clone();
                    crate::ui::MainWindow::show_command_notice_keys(
                        view,
                        Key::NoticeMenuRefusalTitle,
                        reason,
                        cx,
                    )
                })
        })
        .unwrap_or(false)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct MainMenuState {
    pub(crate) target: Option<MainMenuTarget>,
    pub(crate) popup_line: Option<(usize, broscribe_core::transcript::TranscriptLine)>,
    pub(crate) back: bool,
    pub(crate) forward: bool,
    pub(crate) sidebar: bool,
    pub(crate) fullscreen: bool,
    pub(crate) meeting: Option<crate::views::meeting::MeetingMenuState>,
    pub(crate) people_undo: Option<MenuKey>,
    pub(crate) review_undo: bool,
    pub(crate) actions_undo: Option<u64>,
    pub(crate) find: bool,
    pub(crate) edit_text: bool,
    pub(crate) copy_selection: bool,
    pub(crate) matches: bool,
    pub(crate) dialog: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct NativeMenuState {
    locale: Locale,
    reading: Option<ReadingSize>,
    main: MainMenuState,
    main_active: bool,
    recording: Option<RecordingStatus>,
    recording_target: Option<ActiveRecordingTarget>,
    idle_recording: Option<u64>,
    keep_recording: Option<KeepRecording>,
    prompts: Vec<(String, String)>,
    start_pending: bool,
    agent: Option<AgentStartStatus>,
    update: UpdateMenu,
    window: bool,
    window_target: Option<gpui::WindowId>,
    minimize: bool,
    zoom: bool,
}

impl NativeMenuState {
    fn from_app(app: &AppState, cx: &App) -> Self {
        let daemon = app.daemon().map(|daemon| daemon.read(cx));
        let recording = daemon
            .and_then(|daemon| daemon.panel.recording.as_ref())
            .map(|recording| recording.status);
        let started = app.agent_starter();
        let status = started
            .as_ref()
            .map_or(&AgentStartStatus::Idle, |agent| agent.read(cx).status());
        let mut state = Self {
            locale: i18n::locale(cx),
            reading: Some(app.config().appearance.reading_size),
            recording,
            recording_target: daemon.and_then(ActiveRecordingTarget::from_agent),
            idle_recording: daemon
                .filter(|daemon| daemon.connected && recording.is_none())
                .map(|daemon| daemon.recording_menu_generation),
            start_pending: daemon.is_some_and(DaemonClient::record_start_pending),
            agent: daemon.map_or_else(
                || Some(status.clone()),
                |daemon| AgentStartStatus::unavailable(daemon, status),
            ),
            update: crate::views::update::UpdateNotices::current(cx)
                .map(|notices| notices.menu_state(recording.is_some()))
                .unwrap_or_default(),
            ..Self::default()
        };
        if let Some(recording) = daemon.and_then(|daemon| daemon.panel.recording.as_ref())
            && let Some(target) = state.recording_target.clone()
            && recording.auto_stop.pending.is_some()
        {
            state.keep_recording = Some(KeepRecording {
                target,
                generation: recording.auto_stop.generation,
            });
        }
        if let Some(host) = app.notifications() {
            state.prompts = host
                .read(cx)
                .pending_asks()
                .map(|prompt| {
                    (
                        prompt.id.clone(),
                        crate::notify::prompt_subject(prompt, state.locale),
                    )
                })
                .collect();
        }
        state
    }

    fn for_popup(app: &AppState, main: MainMenuState, cx: &App) -> Self {
        Self {
            window_target: main.target.as_ref().map(|target| target.view.window),
            main,
            main_active: true,
            window: true,
            ..Self::from_app(app, cx)
        }
    }

    fn recording_item(
        &self,
        label: &'static str,
        operation: RecordingOperation,
        enabled: bool,
    ) -> MenuItem {
        let target = operation.for_snapshot(self.idle_recording, self.recording_target.clone());
        let action = CatalogSelection {
            command: operation.shortcut(),
            target: target.map_or(SelectionTarget::Unavailable, SelectionTarget::Recording),
        };
        MenuItem::action(label, action).disabled(!enabled)
    }
}

fn app_menus(state: &NativeMenuState) -> Vec<Menu> {
    command_menus(state, broscribe_platform::HostPlatform::MacOs)
}

fn same_native_menu(left: &Menu, right: &Menu) -> bool {
    fn target(action: &dyn gpui::Action) -> Option<&SelectionTarget> {
        action
            .as_any()
            .downcast_ref::<CatalogSelection>()
            .map(|selection| &selection.target)
    }

    left.name == right.name
        && left.disabled == right.disabled
        && left.items.len() == right.items.len()
        && left.items.iter().zip(&right.items).all(|(left, right)| {
            match (left, right) {
                (MenuItem::Separator, MenuItem::Separator) => true,
                (MenuItem::Submenu(left), MenuItem::Submenu(right)) => {
                    same_native_menu(left, right)
                }
                (MenuItem::SystemMenu(left), MenuItem::SystemMenu(right)) => {
                    left.name == right.name && left.menu_type == right.menu_type
                }
                (
                    MenuItem::Action {
                        name,
                        action,
                        os_action,
                        checked,
                        disabled,
                    },
                    MenuItem::Action {
                        name: other_name,
                        action: other_action,
                        os_action: other_os_action,
                        checked: other_checked,
                        disabled: other_disabled,
                    },
                ) => {
                    name == other_name
                        && os_action == other_os_action
                        && checked == other_checked
                        && disabled == other_disabled
                        && action.partial_eq(other_action.as_ref())
                        // Keymap equality omits the item’s captured target.
                        && (*disabled || target(action.as_ref()) == target(other_action.as_ref()))
                }
                _ => false,
            }
        })
}

fn bind_item(mut item: MenuItem, target: Option<SelectionTarget>) -> MenuItem {
    if let MenuItem::Action {
        action, disabled, ..
    } = &mut item
    {
        let target = if *disabled {
            SelectionTarget::Unavailable
        } else {
            target.unwrap_or(SelectionTarget::Unavailable)
        };
        *action = Box::new(CatalogSelection {
            command: action.boxed_clone(),
            target,
        });
    }
    item
}

fn context_item(
    item: MenuItem,
    target: Option<&MainMenuTarget>,
    scope: Option<ContextScope>,
) -> MenuItem {
    let target = target
        .zip(scope)
        .map(|(target, scope)| SelectionTarget::Context {
            view: target.view.clone(),
            scope: Box::new(scope),
        });
    bind_item(item, target)
}

fn command_menus(state: &NativeMenuState, host: broscribe_platform::HostPlatform) -> Vec<Menu> {
    use SharedCommand::*;
    use gpui::component::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};

    let mac = has_global_menu_bar(host);
    let locale = state.locale;
    let variant = state.reading.is_none();
    let main = &state.main;
    let main_active = !variant && state.main_active;
    let view_target = main.target.as_ref().filter(|_| main_active);
    let active_meeting = main.meeting.filter(|_| main_active && !main.dialog);
    let meeting_typing = active_meeting.is_some_and(|meeting| meeting.typing);
    let editing_text = main.edit_text || meeting_typing;
    let view_edit = main_active && !main.dialog && !editing_text;
    let people_undo = main.people_undo.filter(|_| view_edit);
    let review_undo = view_edit && main.review_undo;
    let actions_undo = main.actions_undo.filter(|_| view_edit);
    let edit_step = |redo| active_meeting.and_then(|m| if redo { m.redo } else { m.undo });
    let meeting_edit_label = |redo| {
        if meeting_typing {
            Some(i18n::t_in(locale, Key::MenuEditTyping))
        } else if view_edit {
            edit_step(redo).map(|step| step.kind.label_in(locale))
        } else {
            None
        }
    };
    let bind_view = |item| context_item(item, view_target, Some(ContextScope::View));
    let bind_window = |item| bind_item(item, state.window_target.map(SelectionTarget::Window));
    let bind_edit = |item, redo| {
        if !view_edit {
            return item;
        }
        let scope = if let Some(step) = edit_step(redo) {
            Some(ContextScope::History { redo, id: step.id })
        } else if !redo && people_undo.is_some() {
            view_target
                .and_then(|target| target.person.clone())
                .map(ContextScope::Person)
        } else if !redo && review_undo {
            Some(ContextScope::View)
        } else if !redo && let Some(generation) = actions_undo {
            Some(ContextScope::ActionUndo(generation))
        } else {
            return item;
        };
        context_item(item, view_target, scope)
    };
    let can_capture = !variant && state.agent.is_none();
    let active_capture = can_capture && state.recording.is_some();
    let copy_line = active_meeting.is_some_and(|meeting| meeting.copy_line);
    let can_copy = main.copy_selection || copy_line;
    let separator = MenuItem::separator;
    let shared = |command: SharedCommand| command.item(mac, state);
    let mut app = vec![shared(About)];
    if mac {
        app.push(separator());
    }
    app.extend([shared(Settings), shared(Updates), shared(Setup)]);
    if mac {
        app.extend([
            separator(),
            MenuItem::os_submenu(
                i18n::t_in(locale, Key::MenuAppServices),
                SystemMenuType::Services,
            ),
            separator(),
            MenuItem::action(i18n::t_in(locale, Key::MenuAppHide), HideApp),
            MenuItem::action(i18n::t_in(locale, Key::MenuAppHideOthers), HideOtherApps),
            MenuItem::action(i18n::t_in(locale, Key::MenuAppShowAll), ShowAllApps),
        ]);
    }
    app.extend([separator(), shared(Quit)]);

    let file = [
        shared(ImportRecordings),
        shared(ImportFolder),
        separator(),
        bind_view(
            MenuItem::action(
                i18n::t_menu_in(locale, MenuKey::MenuFileExportMeeting, mac),
                ExportMeeting,
            )
            .disabled(!main_active || main.meeting.is_none() || main.dialog),
        ),
        separator(),
        bind_window(
            MenuItem::action(
                i18n::t_menu_in(locale, MenuKey::MenuFileClose, mac),
                CloseWindow,
            )
            .disabled(!state.window),
        ),
    ];
    let find = [
        MenuItem::action(
            i18n::t_in(locale, Key::MenuFindSearchBroscribe),
            SearchMeetings,
        )
        .disabled(variant),
        bind_view(
            MenuItem::action(
                i18n::t_menu_in(locale, MenuKey::MenuFindInView, mac),
                FindInView,
            )
            .disabled(!main_active || !main.find || main.dialog),
        ),
        bind_view(
            MenuItem::action(
                i18n::t_menu_in(locale, MenuKey::MenuFindNext, mac),
                FindNext,
            )
            .disabled(!main_active || !main.matches || main.dialog),
        ),
        bind_view(
            MenuItem::action(
                i18n::t_menu_in(locale, MenuKey::MenuFindPrevious, mac),
                FindPrevious,
            )
            .disabled(!main_active || !main.matches || main.dialog),
        ),
    ];
    let mut view = vec![
        bind_view(
            MenuItem::action(
                i18n::t_menu_in(
                    locale,
                    if main.sidebar {
                        MenuKey::MenuViewHideSidebar
                    } else {
                        MenuKey::MenuViewShowSidebar
                    },
                    mac,
                ),
                ToggleSidebar,
            )
            .disabled(!main_active),
        ),
        separator(),
        shared(Larger),
        shared(Smaller),
        shared(Standard),
    ];
    if mac {
        view.extend([
            separator(),
            bind_view(
                MenuItem::action(
                    i18n::t_in(
                        locale,
                        if main.fullscreen {
                            Key::MenuViewExitFullScreen
                        } else {
                            Key::MenuViewEnterFullScreen
                        },
                    ),
                    ToggleFullScreen,
                )
                .disabled(!main_active),
            ),
        ]);
    }

    let go = vec![
        bind_view(
            MenuItem::action(i18n::t_in(locale, Key::NavBack), NavigateBack)
                .disabled(!main_active || !main.back || main.dialog),
        ),
        bind_view(
            MenuItem::action(i18n::t_in(locale, Key::NavForward), NavigateForward)
                .disabled(!main_active || !main.forward || main.dialog),
        ),
        separator(),
        MenuItem::action(i18n::t_in(locale, Key::NavToday), ShowToday).disabled(variant),
        MenuItem::action(i18n::t_in(locale, Key::NavMeetings), ShowLibrary).disabled(variant),
        MenuItem::action(i18n::t_in(locale, Key::NavReview), ShowReviewQueue).disabled(variant),
        MenuItem::action(i18n::t_in(locale, Key::NavActions), ShowActionItems).disabled(variant),
        MenuItem::action(i18n::t_in(locale, Key::NavPeople), ShowPeople).disabled(variant),
        MenuItem::action(i18n::t_in(locale, Key::NavLive), ShowLive).disabled(variant),
        MenuItem::action(i18n::t_in(locale, Key::NavDictation), ShowDictation).disabled(variant),
        MenuItem::action(i18n::t_in(locale, Key::NavActivity), ShowActivity).disabled(variant),
    ];

    use RecordingOperation::*;
    let pause = match &state.keep_recording {
        Some(keep) => MenuItem::action(
            i18n::t_menu_in(locale, MenuKey::MenuRecordingKeep, mac),
            keep.clone(),
        )
        .disabled(!active_capture),
        None => state.recording_item(
            pause_label(locale, state.recording, mac),
            PauseOrResume,
            active_capture,
        ),
    };
    let mut recording = vec![
        state.recording_item(
            i18n::t_menu_in(locale, MenuKey::MenuRecordingStart, mac),
            Start,
            can_capture && !active_capture && !state.start_pending && !state.update.holding(),
        ),
        pause,
        state.recording_item(
            i18n::t_menu_in(locale, MenuKey::MenuRecordingStopAndSave, mac),
            Stop,
            active_capture,
        ),
        separator(),
        state.recording_item(
            i18n::t_menu_in(locale, MenuKey::MenuRecordingAddBookmark, mac),
            Bookmark,
            active_capture,
        ),
        state.recording_item(
            i18n::t_menu_in(locale, MenuKey::MenuRecordingAddNote, mac),
            Note,
            active_capture,
        ),
    ];
    if !mac {
        recording.extend([
            separator(),
            MenuItem::action(
                i18n::t_in(locale, Key::MenuRecordingShowWindow),
                ShowRecordingControls,
            )
            .disabled(variant),
        ]);
    }
    if !state.prompts.is_empty() {
        recording.push(separator());
        for (id, meeting) in &state.prompts {
            for prompt_action in PromptAction::ALL {
                recording.push(MenuItem::action(
                    i18n::fmt_in(locale, prompt_action.menu_key(), &[("target", meeting)]),
                    AnswerRecordingPrompt {
                        id: id.clone(),
                        action: prompt_action.as_str(),
                    },
                ));
            }
        }
    }
    for (available, action) in [
        (
            state
                .agent
                .as_ref()
                .and_then(AgentStartStatus::recovery)
                .is_some(),
            MenuItem::action(
                agent_label(locale, state.agent.as_ref(), mac),
                StartRecordingAgent,
            ),
        ),
        (
            state
                .agent
                .as_ref()
                .and_then(AgentStartStatus::copy_details)
                .is_some(),
            MenuItem::action(
                i18n::t_menu_in(locale, MenuKey::MenuRecordingCopyAgentDetails, mac),
                CopyAgentDetails,
            ),
        ),
    ] {
        if mac || available {
            if matches!(recording.last(), Some(MenuItem::Action { action, .. }) if
                !action.partial_eq(&StartRecordingAgent))
            {
                recording.push(separator());
            }
            recording.push(action.disabled(variant || !available));
        }
    }

    let undo_label = meeting_edit_label(false)
        .or_else(|| people_undo.map(|key| i18n::t_menu_in(locale, key, mac)))
        .or_else(|| {
            review_undo.then_some(i18n::t_menu_in(locale, MenuKey::MenuEditUndoCantTell, mac))
        })
        .or_else(|| {
            actions_undo.map(|_| i18n::t_menu_in(locale, MenuKey::MenuEditUndoActionStatus, mac))
        })
        .map_or_else(
            || i18n::t_in(locale, Key::MenuEditUndo).to_owned(),
            |step| i18n::fmt_in(locale, Key::MenuEditUndoNamed, &[("step", step)]),
        );
    let redo_label = meeting_edit_label(true).map_or_else(
        || i18n::t_in(locale, Key::MenuEditRedo).to_owned(),
        |step| i18n::fmt_in(locale, Key::MenuEditRedoNamed, &[("step", step)]),
    );

    let mut menus = vec![
        Menu::new(TITLE).items(app),
        Menu::new(i18n::t_in(locale, Key::MenuTopFile)).items(file),
        Menu::new(i18n::t_in(locale, Key::MenuTopEdit)).items([
            bind_edit(
                MenuItem::os_action(undo_label, Undo, OsAction::Undo).disabled(
                    variant
                        || (!mac
                            && !editing_text
                            && people_undo.is_none()
                            && !review_undo
                            && actions_undo.is_none()
                            && edit_step(false).is_none()),
                ),
                false,
            ),
            bind_edit(
                MenuItem::os_action(redo_label, Redo, OsAction::Redo)
                    .disabled(variant || (!mac && !editing_text && edit_step(true).is_none())),
                true,
            ),
            separator(),
            MenuItem::os_action(i18n::t_in(locale, Key::MenuEditCut), Cut, OsAction::Cut)
                .disabled(!mac && !main.edit_text),
            if !main.copy_selection && copy_line {
                context_item(
                    MenuItem::action(i18n::t_in(locale, Key::MenuEditCopy), Copy),
                    view_target,
                    if mac {
                        Some(ContextScope::FocusedLine)
                    } else {
                        main.popup_line
                            .clone()
                            .map(|(index, line)| ContextScope::Line(index, line))
                    },
                )
            } else {
                MenuItem::os_action(i18n::t_in(locale, Key::MenuEditCopy), Copy, OsAction::Copy)
                    .disabled((!mac || main_active) && !can_copy)
            },
            MenuItem::os_action(
                i18n::t_in(locale, Key::MenuEditPaste),
                Paste,
                OsAction::Paste,
            )
            .disabled(!mac && !main.edit_text),
            MenuItem::os_action(
                i18n::t_menu_in(locale, MenuKey::MenuEditSelectAll, mac),
                SelectAll,
                OsAction::SelectAll,
            )
            .disabled(!mac && !main.edit_text),
            separator(),
            MenuItem::submenu(Menu::new(i18n::t_in(locale, Key::MenuTopFind)).items(find)),
        ]),
        Menu::new(i18n::t_in(locale, Key::MenuTopView)).items(view),
        Menu::new(i18n::t_in(locale, Key::MenuTopGo)).items(go),
        Menu::new(i18n::t_in(locale, Key::NavMeeting)).items(
            crate::views::meeting::command_menu(active_meeting, host, locale)
                .into_iter()
                .map(|item| {
                    let scope = match &item {
                        MenuItem::Action { action, .. }
                            if action.partial_eq(&KeepMeetingRecording) =>
                        {
                            view_target.and_then(|target| {
                                let meeting = target.view.route.selected_meeting()?;
                                let recording = target.recording.as_ref()?;
                                let keep = !main.meeting.is_some_and(|state| state.recording_kept);
                                Some(ContextScope::Retention {
                                    meeting: meeting.clone(),
                                    recording: recording.clone(),
                                    keep,
                                })
                            })
                        }
                        MenuItem::Action { action, .. }
                            if mac && action.partial_eq(&ToggleMeetingPlayback) =>
                        {
                            active_meeting.map(|meeting| ContextScope::Playback {
                                pause: meeting.playing,
                            })
                        }
                        _ => Some(ContextScope::View),
                    };
                    context_item(item, view_target, scope)
                }),
        ),
        Menu::new(i18n::t_in(locale, Key::MenuTopRecording)).items(recording),
    ];
    if mac {
        // Keep GPUI's special AppKit Window-menu identifier literal; items inside are localized.
        menus.push(
            Menu::new("Window").items([
                bind_window(
                    MenuItem::action(
                        i18n::t_in(locale, Key::WindowControlMinimize),
                        MinimizeWindow,
                    )
                    .disabled(!state.minimize),
                ),
                bind_window(
                    MenuItem::action(i18n::t_in(locale, Key::MenuWindowZoom), ZoomWindow)
                        .disabled(!state.zoom),
                ),
                separator(),
                shared(ShowControls),
                separator(),
                MenuItem::action(
                    i18n::t_in(locale, Key::MenuWindowBringAllToFront),
                    BringAllToFront,
                ),
                separator(),
                MenuItem::action(TITLE, OpenBroScribe).disabled(variant),
            ]),
        );
    }
    menus.push(Menu::new(i18n::t_in(locale, Key::MenuTopHelp)).items([
        shared(Shortcuts),
        separator(),
        MenuItem::action(i18n::t_in(locale, Key::CommonDiagnostics), ShowDiagnostics),
        MenuItem::action(
            i18n::t_menu_in(locale, MenuKey::MenuThirdPartyLicenses, mac),
            ShowLicences,
        ),
    ]));
    menus
}

fn update_label(update: &UpdateMenu, locale: Locale, mac: bool) -> String {
    update
        .label_in(locale, mac, false)
        .expect("app menus always show updates")
}

struct InstalledMenus {
    app: Option<Entity<AppState>>,
    main: Option<(gpui::WindowId, MainMenuState)>,
    shown: Option<NativeMenuState>,
    targets: NativeMenuTargets,
    refresh_scheduled: bool,
    #[cfg(test)]
    refreshes: usize,
    #[cfg(test)]
    replacements: usize,
}
impl gpui::Global for InstalledMenus {}

#[derive(Default)]
struct NativeMenuTargets {
    next_id: u64,
    current: Vec<(u64, SelectionTarget)>,
}

impl NativeMenuTargets {
    fn replace(&mut self, menus: &mut [Menu]) {
        let previous = std::mem::take(&mut self.current);
        for menu in menus {
            self.bind(&mut menu.items, &previous);
        }
    }

    fn bind(&mut self, items: &mut [MenuItem], previous: &[(u64, SelectionTarget)]) {
        for item in items {
            match item {
                MenuItem::Submenu(menu) => self.bind(&mut menu.items, previous),
                MenuItem::Action { action, .. } => {
                    if let Some(selection) = action.as_any().downcast_ref::<CatalogSelection>()
                        && selection.target != SelectionTarget::Unavailable
                    {
                        let target = &selection.target;
                        let id = self.id_for(target, previous);
                        // GPUI retains old AppKit actions. Store only a small
                        // lookup key there and release retired targets here.
                        *action = Box::new(CatalogSelection {
                            command: selection.command.boxed_clone(),
                            target: SelectionTarget::Installed(id, target.retired_reason()),
                        });
                    }
                }
                _ => {}
            }
        }
    }

    fn id_for(&mut self, target: &SelectionTarget, previous: &[(u64, SelectionTarget)]) -> u64 {
        if let Some((id, _)) = self.current.iter().find(|(_, value)| value == target) {
            return *id;
        }
        let id = previous
            .iter()
            .find(|(_, value)| value == target)
            .map_or_else(
                || {
                    self.next_id += 1;
                    self.next_id
                },
                |(id, _)| *id,
            );
        self.current.push((id, target.clone()));
        id
    }
}

fn schedule_native_menu_refresh(cx: &mut App) {
    if let Some(installed) = cx.try_global::<InstalledMenus>()
        && !installed.refresh_scheduled
    {
        cx.global_mut::<InstalledMenus>().refresh_scheduled = true;
        cx.defer(refresh_native_menus);
    }
}

fn refresh_native_menus(cx: &mut App) {
    if !cx.has_global::<InstalledMenus>() {
        return;
    }
    let (app, main) = {
        let installed = cx.global_mut::<InstalledMenus>();
        installed.refresh_scheduled = false;
        #[cfg(test)]
        {
            installed.refreshes += 1;
        }
        (installed.app.clone(), installed.main.clone())
    };
    let mut state = app.as_ref().map_or_else(NativeMenuState::default, |app| {
        NativeMenuState::from_app(app.read(cx), cx)
    });
    state.locale = i18n::locale(cx);
    if let Some(active) = crate::ui::windows::key_window(cx) {
        state.window = true;
        state.window_target = Some(active.window_id());
        state.main_active = main
            .as_ref()
            .is_some_and(|(id, _)| *id == active.window_id());
        let _ = active.update(cx, |_, window, cx| {
            state.minimize = window.is_minimizable();
            state.zoom = window.is_resizable();
            if state.main_active {
                if let Some((_, main)) = main {
                    state.main = main;
                }
                state.main.edit_text = window.root::<gpui::component::Root>().flatten().is_some()
                    && window.has_focused_input(cx);
                state.main.copy_selection = has_copyable_selection(window, cx);
                state.main.dialog |= window.root::<gpui::component::Root>().flatten().is_some()
                    && window.has_active_dialog(cx);
            }
        });
    }
    let previous = cx.global::<InstalledMenus>().shown.as_ref();
    if previous == Some(&state) {
        return;
    }
    let mut menus = app_menus(&state);
    let unchanged = previous.is_some_and(|previous| {
        let previous = app_menus(previous);
        menus.len() == previous.len()
            && menus
                .iter()
                .zip(&previous)
                .all(|(a, b)| same_native_menu(a, b))
    });
    let installed = cx.global_mut::<InstalledMenus>();
    installed.shown = Some(state);
    if unchanged {
        return;
    }
    installed.targets.replace(&mut menus);
    #[cfg(test)]
    {
        installed.replacements += 1;
    }
    cx.set_menus(menus);
}

pub(crate) fn publish_main_menu(window: gpui::WindowId, mut state: MainMenuState, cx: &mut App) {
    state.popup_line = None;
    if let Some(installed) = cx.try_global::<InstalledMenus>() {
        let changed = installed
            .main
            .as_ref()
            .is_none_or(|(id, current)| *id != window || *current != state);
        if changed {
            cx.global_mut::<InstalledMenus>().main = Some((window, state));
        }
        schedule_native_menu_refresh(cx);
    }
}

pub(crate) fn window_activation_changed(cx: &mut App) {
    schedule_native_menu_refresh(cx);
}

/// Applies `act` to the focused BroScribe window, if any. Shortcuts and
/// menu commands are dispatched while GPUI holds that window, so the
/// window is updated once the dispatch has returned it.
fn active_window(cx: &mut App, act: impl FnOnce(&mut Window) + 'static) {
    if let Some(handle) = cx.active_window() {
        cx.defer(move |cx| {
            if let Err(error) = handle.update(cx, |_, window, _| act(window)) {
                tracing::debug!(%error, "window command");
            }
        });
    }
}

fn apply_context_selection(
    active: gpui::AnyWindowHandle,
    selection: CatalogSelection,
    on_command: impl Fn(AppCommand, &mut App),
    cx: &mut App,
) {
    let refuse = |reason, cx: &mut App| {
        if !crate::ui::windows::key_window(cx)
            .is_some_and(|window| show_menu_refusal(window, reason, cx))
        {
            on_command(AppCommand::MenuRefused(reason), cx);
        }
    };
    let SelectionTarget::Context { view: shown, scope } = selection.target else {
        return;
    };
    if cx.active_window() != Some(active) {
        refuse(Key::NoticeMenuRefusalViewChanged, cx);
        return;
    }
    let outcome = active
        .update(cx, |root, window, cx| {
            let root = root.downcast::<gpui::component::Root>().ok()?;
            let view = root
                .read(cx)
                .view()
                .clone()
                .downcast::<crate::ui::MainWindow>()
                .ok()?;
            let current = view.read(cx).menu_target(window, cx);
            if current.view != shown || window.has_active_dialog(cx) {
                return Some(Err(Key::NoticeMenuRefusalViewChanged));
            }
            match *scope {
                ContextScope::Line(index, ref line)
                    if view.read(cx).menu_transcript_line(window, cx) != Some((index, line)) =>
                {
                    return Some(Err(Key::NoticeMenuRefusalLineChanged));
                }
                ContextScope::FocusedLine
                    if view.read(cx).menu_transcript_line(window, cx).is_none() =>
                {
                    return Some(Err(Key::NoticeMenuRefusalLineChanged));
                }
                ContextScope::History { redo, id } => {
                    if window.has_focused_input(cx) {
                        return Some(Err(Key::NoticeMenuRefusalHistoryChanged));
                    }
                    let applied =
                        crate::ui::MainWindow::apply_menu_history(&view, redo, id, window, cx);
                    return Some(
                        applied
                            .then_some(())
                            .ok_or(Key::NoticeMenuRefusalHistoryChanged),
                    );
                }
                ContextScope::ActionUndo(generation) => {
                    if window.has_focused_input(cx) {
                        return Some(Err(Key::NoticeMenuRefusalHistoryChanged));
                    }
                    let applied = view.update(cx, |main, cx| {
                        main.actions_surface().undo_shown(generation, window, cx)
                    });
                    return Some(
                        applied
                            .then_some(())
                            .ok_or(Key::NoticeMenuRefusalHistoryChanged),
                    );
                }
                ContextScope::Playback { pause } => {
                    crate::ui::MainWindow::apply_menu_playback(&view, pause, window, cx);
                    return Some(Ok(()));
                }
                ContextScope::Person(ref person) if current.person.as_ref() != Some(person) => {
                    return Some(Err(Key::NoticeMenuRefusalViewChanged));
                }
                ContextScope::Retention {
                    meeting,
                    recording,
                    keep,
                } => {
                    if current.view.route.selected_meeting() != Some(&meeting)
                        || current.recording.as_ref() != Some(&recording)
                    {
                        return Some(Err(Key::NoticeMenuRefusalRetentionChanged));
                    }
                    crate::ui::MainWindow::apply_menu_retention(&view, keep, window, cx);
                    return Some(Ok(()));
                }
                _ => {}
            }
            let focus = view.read(cx).menu_dispatch_focus(window, cx);
            focus.dispatch_action(selection.command.as_ref(), window, cx);
            Some(Ok(()))
        })
        .ok()
        .flatten();
    if let Err(reason) = outcome.unwrap_or(Err(Key::NoticeMenuRefusalViewChanged)) {
        refuse(reason, cx);
    }
}

fn apply_window_selection(
    window_id: gpui::WindowId,
    command: Box<dyn gpui::Action>,
    on_command: impl Fn(AppCommand, &mut App),
    cx: &mut App,
) {
    let Some(active) =
        crate::ui::windows::key_window(cx).filter(|active| active.window_id() == window_id)
    else {
        on_command(
            AppCommand::MenuRefused(Key::NoticeMenuRefusalWindowChanged),
            cx,
        );
        return;
    };
    let _ = active.update(cx, |_, window, cx| {
        if command.partial_eq(&CloseWindow) {
            crate::ui::windows::close_window_checked(window, cx);
        } else if command.partial_eq(&MinimizeWindow) && window.is_minimizable() {
            window.minimize_window();
        } else if command.partial_eq(&ZoomWindow) && window.is_resizable() {
            window.zoom_window();
        }
    });
}

#[cfg(test)]
pub(crate) fn select_file_close(cx: &mut App) {
    let active = cx.active_window().expect("a key window for File → Close");
    apply_window_selection(
        active.window_id(),
        Box::new(CloseWindow),
        |_, _| panic!("the key window changed"),
        cx,
    );
}

fn choose_recording_prompt(
    host: &mut NotificationHost,
    id: &str,
    action: &str,
    cx: &mut gpui::Context<NotificationHost>,
) -> bool {
    if !host.pending_asks().any(|prompt| prompt.id == id) {
        return false;
    }
    host.act_on_prompt(id, action, cx);
    true
}

/// Installs the menu bar and shortcuts. With `state` (a running app) the
/// View menu follows the saved reading size; without it this is the startup
/// error's menu bar. Window, Hide and Edit commands are handled here; the
/// rest go to `on_command`.
pub fn install_app_menu(
    state: Option<&Entity<AppState>>,
    on_command: impl Fn(AppCommand, &mut App) + 'static,
    cx: &mut App,
) {
    let on_command = Rc::new(on_command);
    let bindings = key_bindings(cx);
    cx.bind_keys(bindings);
    let send = |command: AppCommand| {
        let on_command = on_command.clone();
        move |cx: &mut App| {
            // GPUI holds the dispatch window until this action returns.
            let on_command = on_command.clone();
            let command = command.clone();
            cx.defer(move |cx| on_command(command, cx));
        }
    };
    let about = send(AppCommand::About);
    cx.on_action(move |_: &ShowAbout, cx| about(cx));
    let diagnostics = send(AppCommand::Diagnostics);
    cx.on_action(move |_: &ShowDiagnostics, cx| diagnostics(cx));
    let licences = send(AppCommand::Licences);
    cx.on_action(move |_: &ShowLicences, cx| licences(cx));
    let open = send(AppCommand::OpenMain);
    cx.on_action(move |_: &OpenBroScribe, cx| open(cx));
    let search = send(AppCommand::Search);
    cx.on_action(move |_: &SearchMeetings, cx| search(cx));
    let import = send(AppCommand::Import { folder: false });
    cx.on_action(move |_: &crate::views::library::ImportRecordings, cx| import(cx));
    let folder = send(AppCommand::Import { folder: true });
    cx.on_action(move |_: &crate::views::library::ImportFolder, cx| folder(cx));
    let shortcuts = send(AppCommand::Shortcuts);
    cx.on_action(move |_: &KeyboardShortcuts, cx| shortcuts(cx));
    let settings = send(AppCommand::Settings);
    cx.on_action(move |_: &OpenSettings, cx| settings(cx));
    let quit = send(AppCommand::Quit);
    cx.on_action(move |_: &QuitApp, cx| quit(cx));
    let today = send(AppCommand::Today);
    cx.on_action(move |_: &ShowToday, cx| today(cx));
    let library = send(AppCommand::Library);
    cx.on_action(move |_: &ShowLibrary, cx| library(cx));
    let review = send(AppCommand::ReviewQueue);
    cx.on_action(move |_: &ShowReviewQueue, cx| review(cx));
    let action_items = send(AppCommand::ActionItems);
    cx.on_action(move |_: &ShowActionItems, cx| action_items(cx));
    let people = send(AppCommand::People);
    cx.on_action(move |_: &ShowPeople, cx| people(cx));
    let live = send(AppCommand::Live);
    cx.on_action(move |_: &ShowLive, cx| live(cx));
    let dictation = send(AppCommand::Dictation);
    cx.on_action(move |_: &ShowDictation, cx| dictation(cx));
    let activity = send(AppCommand::Activity);
    cx.on_action(move |_: &ShowActivity, cx| activity(cx));
    let setup = send(AppCommand::Setup);
    cx.on_action(move |_: &ShowSetupAssistant, cx| setup(cx));
    let updates = send(AppCommand::Updates);
    cx.on_action(move |_: &CheckForUpdates, cx| updates(cx));
    let updates_from_status = send(AppCommand::UpdatesFromStatus);
    cx.on_action(move |_: &CheckForUpdatesFromStatus, cx| updates_from_status(cx));
    if let Some(state) = state {
        let app = state.downgrade();
        let recording_handler = |operation| {
            let app = app.clone();
            let on_command = on_command.clone();
            move |cx: &mut App| {
                let Some(command) = app.upgrade().and_then(|app| {
                    let daemon = app.read(cx).daemon()?.read(cx);
                    RecordingOperation::bind_to_agent(operation, daemon)
                }) else {
                    return;
                };
                let app = app.clone();
                let on_command = on_command.clone();
                cx.defer(move |cx| {
                    if app
                        .upgrade()
                        .and_then(|app| app.read(cx).daemon().cloned())
                        .is_some_and(|daemon| command.is_current(daemon.read(cx), cx))
                    {
                        on_command(AppCommand::Record(command), cx);
                    }
                });
            }
        };
        let start = recording_handler(RecordingOperation::Start);
        cx.on_action(move |_: &BeginRecording, cx| start(cx));
        let pause = recording_handler(RecordingOperation::PauseOrResume);
        cx.on_action(move |_: &PauseOrResumeRecording, cx| pause(cx));
        let bookmark = recording_handler(RecordingOperation::Bookmark);
        cx.on_action(move |_: &AddBookmark, cx| bookmark(cx));
        let note = recording_handler(RecordingOperation::Note);
        cx.on_action(move |_: &AddRecordingNote, cx| note(cx));

        let recording = {
            let app = app.clone();
            let on_command = on_command.clone();
            move |selection: Option<RecordingCommand>, cx: &mut App| {
                let app = app.clone();
                let on_command = on_command.clone();
                cx.defer(move |cx| {
                    let command = selection.filter(|selection| {
                        app.upgrade()
                            .and_then(|app| app.read(cx).daemon().cloned())
                            .is_some_and(|daemon| selection.is_current(daemon.read(cx), cx))
                    });
                    on_command(
                        command.map_or(
                            AppCommand::MenuRefused(Key::NoticeMenuRefusalRecordingChanged),
                            AppCommand::Record,
                        ),
                        cx,
                    );
                });
            }
        };
        let linked_recording = recording.clone();
        cx.on_action(move |action: &LinkedRecordingSelection, cx| {
            linked_recording(action.0.clone(), cx)
        });
        let dock_recording = recording.clone();
        let dock_app = app.clone();
        cx.on_action(move |action: &DockRecordingSelection, cx| {
            let command = dock_app.upgrade().and_then(|app| {
                let daemon = app.read(cx).daemon()?.read(cx);
                dock_recording_command(action.0, daemon, false)
            });
            dock_recording(command, cx);
        });
        let report_refusal = on_command.clone();
        cx.on_action(
            move |selection: &CatalogSelection, cx| match selection.target.resolve(cx) {
                Ok(SelectionTarget::Recording(command)) => recording(Some(command.clone()), cx),
                Ok(target @ SelectionTarget::Context { .. }) => {
                    let Some(active) = cx.active_window() else {
                        report_refusal(
                            AppCommand::MenuRefused(Key::NoticeMenuRefusalViewChanged),
                            cx,
                        );
                        return;
                    };
                    let selection = CatalogSelection {
                        command: selection.command.boxed_clone(),
                        target: target.clone(),
                    };
                    let on_command = report_refusal.clone();
                    cx.defer(move |cx| {
                        apply_context_selection(active, selection, on_command.as_ref(), cx)
                    });
                }
                Err(Some(reason)) => {
                    let on_command = report_refusal.clone();
                    cx.defer(move |cx| {
                        if !crate::ui::windows::key_window(cx)
                            .is_some_and(|active| show_menu_refusal(active, reason, cx))
                        {
                            on_command(AppCommand::MenuRefused(reason), cx);
                        }
                    });
                }
                _ => {}
            },
        );

        let recording_changed = send(AppCommand::MenuRefused(
            Key::NoticeMenuRefusalRecordingChanged,
        ));
        let keep_app = app.clone();
        cx.on_action(move |action: &KeepRecording, cx| {
            let Some(daemon) = keep_app
                .upgrade()
                .and_then(|app| app.read(cx).daemon().cloned())
            else {
                return;
            };
            let current = daemon.update(cx, |daemon, cx| {
                if daemon.connected
                    && ActiveRecordingTarget::from_agent(daemon).as_ref() == Some(&action.target)
                    && let Some(recording) = daemon.panel.recording.as_ref()
                    && let stop = &recording.auto_stop
                    && stop.generation == action.generation
                    && stop.pending.is_some()
                {
                    let call = crate::views::panel::auto_stop_call(
                        &action.target.session_id,
                        stop,
                        false,
                        None,
                    );
                    daemon.send(call, cx);
                    true
                } else {
                    false
                }
            });
            if !current {
                recording_changed(cx);
            }
        });
        let prompt_changed = send(AppCommand::MenuRefused(Key::NoticeMenuRefusalPromptChanged));
        cx.on_action(move |action: &AnswerRecordingPrompt, cx| {
            if let Some(host) = app.upgrade().and_then(|app| app.read(cx).notifications()) {
                let current = host.update(cx, |host, cx| {
                    choose_recording_prompt(host, &action.id, action.action, cx)
                });
                if !current {
                    prompt_changed(cx);
                }
            }
        });
    }
    let window_command = on_command.clone();
    cx.on_action(move |selection: &CatalogSelection, cx| {
        if let Ok(SelectionTarget::Window(id)) = selection.target.resolve(cx) {
            let id = *id;
            let command = selection.command.boxed_clone();
            let on_command = window_command.clone();
            cx.defer(move |cx| apply_window_selection(id, command, on_command.as_ref(), cx));
        } else {
            cx.propagate();
        }
    });
    let stale_status = send(AppCommand::MenuRefused(Key::NoticeMenuRefusalStatusChanged));
    cx.on_action(move |_: &StaleStatusMenu, cx| stale_status(cx));
    let start_agent = send(AppCommand::StartAgent);
    cx.on_action(move |_: &StartRecordingAgent, cx| start_agent(cx));
    let copy_agent = send(AppCommand::CopyAgentRecovery);
    cx.on_action(move |_: &CopyAgentDetails, cx| copy_agent(cx));
    let controls = send(AppCommand::RecordingControls);
    cx.on_action(move |_: &ShowRecordingControls, cx| controls(cx));
    let controls_from_status = send(AppCommand::RecordingControlsFromStatus);
    cx.on_action(move |_: &ShowRecordingControlsFromStatus, cx| controls_from_status(cx));
    let compact_controls = send(AppCommand::RecordingControlsLayout(
        crate::views::panel::PanelLayout::Compact,
    ));
    cx.on_action(move |_: &ShowCompactRecordingControls, cx| compact_controls(cx));
    let full_controls = send(AppCommand::RecordingControlsLayout(
        crate::views::panel::PanelLayout::Full,
    ));
    cx.on_action(move |_: &ShowFullRecordingControls, cx| full_controls(cx));
    let larger = send(AppCommand::TextSize(TextSizeChange::Larger));
    cx.on_action(move |_: &LargerText, cx| larger(cx));
    let smaller = send(AppCommand::TextSize(TextSizeChange::Smaller));
    cx.on_action(move |_: &SmallerText, cx| smaller(cx));
    let standard = send(AppCommand::TextSize(TextSizeChange::Standard));
    cx.on_action(move |_: &StandardTextSize, cx| standard(cx));
    cx.on_action(|_: &HideApp, cx| cx.hide());
    cx.on_action(|_: &HideOtherApps, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAllApps, cx| cx.unhide_other_apps());
    cx.on_action(|_: &CloseWindow, cx| {
        // The key dispatch holds its window until the action returns.
        cx.defer(|cx| {
            if let Some(handle) = crate::ui::windows::key_window(cx) {
                let _ = handle.update(cx, |_, window, cx| {
                    crate::ui::windows::close_window_checked(window, cx);
                });
            }
        });
    });
    // About and the recording controls can't be minimized, also not with
    // the shortcut (SHL-53).
    cx.on_action(|_: &MinimizeWindow, cx| {
        active_window(cx, |window| {
            if window.is_minimizable() {
                window.minimize_window();
            }
        })
    });
    cx.on_action(|_: &ZoomWindow, cx| active_window(cx, |window| window.zoom_window()));
    cx.on_action(|_: &BringAllToFront, cx| crate::ui::windows::bring_all_to_front(cx));
    if !cfg!(test)
        && !has_global_menu_bar(broscribe_platform_native::NativePlatform::host_platform())
    {
        return;
    }
    cx.set_global(InstalledMenus {
        app: state.cloned(),
        main: None,
        shown: None,
        targets: NativeMenuTargets::default(),
        refresh_scheduled: false,
        #[cfg(test)]
        refreshes: 0,
        #[cfg(test)]
        replacements: 0,
    });
    if let Some(state) = state {
        cx.observe(state, |_, cx| window_activation_changed(cx))
            .detach();
        if let Some(daemon) = state.read(cx).daemon().cloned() {
            let mut updates = daemon.read(cx).activity_updates();
            cx.observe(&daemon, move |daemon, cx| {
                if updates.changed(daemon.read(cx)) {
                    window_activation_changed(cx);
                }
            })
            .detach();
        }
        if let Some(host) = state.read(cx).notifications() {
            cx.subscribe(&host, |_, _: &NotificationEvent, cx| {
                window_activation_changed(cx)
            })
            .detach();
        }
        if let Some(agent) = state.read(cx).agent_starter() {
            cx.observe(&agent, |_, cx| window_activation_changed(cx))
                .detach();
        }
        let updates = crate::views::update::UpdateNotices::global(cx);
        cx.observe(&updates, |_, cx| window_activation_changed(cx))
            .detach();
    }
    cx.observe_global::<i18n::ActiveLocale>(window_activation_changed)
        .detach();
    cx.on_window_closed(|cx, id| {
        if let Some(installed) = cx.try_global::<InstalledMenus>()
            && installed
                .main
                .as_ref()
                .is_some_and(|(window, _)| *window == id)
        {
            cx.global_mut::<InstalledMenus>().main = None;
        }
        refresh_native_menus(cx);
    })
    .detach();
    refresh_native_menus(cx);
}

/// Steps the saved reading size under the config lock, from the file as it
/// is now (two quick presses make two steps), and returns the saved config.
pub fn change_reading_size(
    data_dir: &Path,
    change: TextSizeChange,
) -> broscribe_core::Result<Config> {
    Config::update(data_dir, |config| {
        config.appearance.reading_size = change.apply(config.appearance.reading_size);
        Ok(())
    })
    .map(|(config, ())| config.into_effective(data_dir))
}

/// [`change_reading_size`] off the UI loop; the saved config then goes to
/// the app state, which applies configs in revision order.
pub fn apply_text_size(state: &Entity<AppState>, change: TextSizeChange, cx: &mut App) {
    let data_dir = state.read(cx).paths().data_dir.clone();
    let saved = state
        .read(cx)
        .cli()
        .spawn(cx.background_executor(), async move {
            change_reading_size(&data_dir, change)
        });
    let state = state.downgrade();
    cx.spawn(async move |cx| match saved.await {
        Ok(config) => {
            state
                .update(cx, |state, cx| state.apply_saved_config(config, cx))
                .ok();
        }
        Err(error) => tracing::warn!(%error, "changing the reading size"),
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use broscribe_core::Library;
    use gpui::{AppContext as _, Context, IntoElement, OwnedMenuItem, Render, TestAppContext, div};

    use super::*;

    #[gpui::test]
    fn tray_copy_rechecks_history_and_requires_a_new_click_after_a_change(cx: &mut TestAppContext) {
        use crate::test_support::{FakeOverlay, attach_dictation, dictation_state, recent_entry};
        use broscribe_core::dictation::{DictationDeliveryRecord, DictationStage};
        use broscribe_platform::fakes::{FakeNotifier, FakeStatusItem};
        let dir = tempfile::tempdir().unwrap();
        let app = dictation_state(cx, dir.path(), |_| {});
        let store = app.read_with(cx, |s, _| DictationStore::new(&s.paths().data_dir));
        let append = |text| {
            let mut entry = recent_entry(text, Some("Example Editor"), None);
            entry.stage = Some(DictationStage::Finished);
            entry.outcome = DictationDeliveryRecord::Pasted;
            store
                .append(entry, None, chrono::Local::now().fixed_offset())
                .unwrap()
        };
        append("First note.");
        let fakes = attach_dictation(&app, Rc::new(FakeOverlay::default()), cx);
        let (tx, clicks) = futures::channel::mpsc::unbounded();
        let refusals = Rc::new(std::cell::Cell::new(0));
        cx.update(|cx| {
            let daemon = DaemonClient::detached(unreachable_transport(), cx);
            let agent = cx.new(|cx| AgentStarter::new(app.clone(), daemon.clone(), cx));
            let notifications = NotificationHost::attach(
                daemon.clone(),
                Box::new(FakeNotifier::default()),
                dir.path().into(),
                cx,
            );
            let count = refusals.clone();
            cx.on_action(move |_: &StaleStatusMenu, _| count.set(count.get() + 1));
            install(
                Some(Box::new(FakeStatusItem::new(tx.clone()))),
                clicks,
                StatusSources {
                    state: app,
                    daemon,
                    notifications,
                    agent,
                },
                None,
                cx,
            );
            cx.write_to_clipboard(gpui::ClipboardItem::new_string("Unrelated".into()));
        });
        cx.run_until_parked();
        let offered = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                let item = cx.global::<TaskbarStatus>().0.borrow();
                let menu = &item.shown.as_ref().unwrap().menu;
                let command = menu
                    .iter()
                    .find(|item| item.id.starts_with("copy-dictation:"))
                    .unwrap();
                assert_eq!(command.title, "Copy last delivered dictation");
                command.id.clone()
            })
        };
        let click = |cx: &mut TestAppContext, id: String| {
            tx.unbounded_send(id).unwrap();
            cx.run_until_parked();
            cx.update(|cx| cx.read_from_clipboard().unwrap().text().unwrap())
        };
        let first = offered(cx);
        let second = append("Second note.");
        assert_eq!(click(cx, first.clone()), "Unrelated");
        let updated = offered(cx);
        assert_ne!(updated, first);
        assert_eq!(click(cx, first), "Unrelated");
        assert_eq!(click(cx, updated.clone()), "Second note.");
        store.remove(&second.id).unwrap();
        assert_eq!(click(cx, updated), "Second note.");
        assert_eq!(refusals.get(), 3);
        assert!(fakes.output.take_deliveries().is_empty());
    }

    #[gpui::test]
    fn taskbar_overlay_projects_recording_paused_and_clear_once_per_window(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::fakes::FakeStatusItem;
        let (send, _receive) = futures::channel::mpsc::unbounded();
        let item = FakeStatusItem::new(send);
        let calls = item.taskbar_states.clone();
        let descriptions = item.taskbar_descriptions.clone();
        cx.update(|cx| {
            cx.set_global(TaskbarStatus(Rc::new(RefCell::new(InstalledStatus {
                item: Some(Box::new(item)),
                mac_factory: None,
                wanted: true,
                shown: None,
                taskbars: HashMap::new(),
                builds: 0,
            }))));
            let windows = std::array::from_fn::<_, 2, _>(|_| {
                cx.open_window_sync(gpui::WindowOptions::default(), |window, cx| {
                    let view = cx.new(|_| gpui::Empty);
                    cx.new(|cx| gpui::component::Root::new(view, window, cx))
                })
                .unwrap()
            });
            for (locale, recording) in [
                (Locale::EnUs, Some(RecordingStatus::Recording)),
                (Locale::EnUs, Some(RecordingStatus::Recording)),
                (Locale::FrFr, Some(RecordingStatus::Recording)),
                (Locale::PtBr, Some(RecordingStatus::Paused)),
                (Locale::PtBr, None),
                (Locale::FrFr, None),
            ] {
                i18n::apply_locale(locale, cx);
                for window in windows {
                    sync_taskbar(window, recording, cx);
                }
            }
        });
        assert_eq!(
            *descriptions.lock().unwrap(),
            [
                "Recording",
                "Recording",
                i18n::t_in(Locale::FrFr, Key::RecordStatusRecording),
                i18n::t_in(Locale::FrFr, Key::RecordStatusRecording),
                i18n::t_in(Locale::PtBr, Key::RecordStatusPaused),
                i18n::t_in(Locale::PtBr, Key::RecordStatusPaused),
                "",
                ""
            ]
        );
        assert_eq!(
            *calls.lock().unwrap(),
            [
                TaskbarState::Recording,
                TaskbarState::Recording,
                TaskbarState::Recording,
                TaskbarState::Recording,
                TaskbarState::Paused,
                TaskbarState::Paused,
                TaskbarState::None,
                TaskbarState::None
            ]
        );
    }

    fn publish_meeting_menu(
        id: gpui::WindowId,
        app: &Entity<AppState>,
        meeting: crate::views::meeting::MeetingMenuState,
        cx: &mut App,
    ) {
        let app = app.read(cx);
        publish_main_menu(
            id,
            MainMenuState {
                meeting: Some(meeting),
                target: Some(MainMenuTarget {
                    view: ViewMenuTarget {
                        window: id,
                        library: app.library().root().to_path_buf(),
                        route: app.route().clone(),
                    },
                    person: None,
                    recording: None,
                }),
                ..Default::default()
            },
            cx,
        );
    }

    #[gpui::test]
    fn r20_mac_edit_leaves_copy_and_history_to_the_key_auxiliary_window(cx: &mut TestAppContext) {
        use crate::views::meeting::{MeetingEditMenuStep, MeetingMenuState};
        use gpui::component::input::{Copy, Redo, Undo};

        let dir = tempfile::tempdir().unwrap();
        let app = state(cx, dir.path());
        let content = |window: &mut Window, cx: &mut gpui::Context<Blank>| {
            cx.observe_window_activation(window, |_, _, cx| window_activation_changed(cx))
                .detach();
            Blank
        };
        let main = cx.add_window(content);
        let auxiliary = cx.add_window(content);
        let mut meeting = MeetingMenuState::transcribing_for_test();
        meeting.copy_line = true;
        meeting.undo = Some(MeetingEditMenuStep {
            kind: crate::views::meeting::MeetingEditKind::Rename,
            id: 1,
        });
        meeting.redo = Some(MeetingEditMenuStep {
            kind: crate::views::meeting::MeetingEditKind::AddTag,
            id: 2,
        });
        main.update(cx, |_, window, cx| {
            window.activate_window();
            let id = window.window_handle().window_id();
            install_app_menu(Some(&app), |_, _| {}, cx);
            publish_meeting_menu(id, &app, meeting, cx);
        })
        .unwrap();
        cx.run_until_parked();
        let edit_menu = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                cx.get_menus()
                    .unwrap()
                    .into_iter()
                    .find(|menu| menu.name == "Edit")
                    .unwrap()
            })
        };
        let edit = edit_menu(cx);
        assert!(edit.items.iter().any(|item| matches!(
            item, OwnedMenuItem::Action { name, os_action: None, disabled: false, .. }
                if name == "Copy"
        )));
        assert!(edit.items.iter().any(|item| matches!(
            item, OwnedMenuItem::Action { name, disabled: false, .. }
                if name == "Undo Rename"
        )));

        auxiliary
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.active_window()), Some(auxiliary.into()));
        cx.update(|cx| {
            let (_, main) = cx.global::<InstalledMenus>().main.as_ref().unwrap();
            assert_eq!(main.meeting, Some(meeting));
        });
        let edit = edit_menu(cx);
        for expected in [&Copy as &dyn gpui::Action, &Undo, &Redo] {
            assert!(
                edit.items.iter().any(|item| matches!(
                    item,
                    OwnedMenuItem::Action { action, disabled: false, os_action: Some(_), .. }
                        if action.partial_eq(expected)
                )),
                "the key window needs the native responder for {}",
                expected.name()
            );
        }
    }

    #[gpui::test]
    fn r20_native_catalog_does_not_change_with_each_focused_line(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let app = state(cx, dir.path());
        let (_, visual) = crate::ui::kit::root_window(cx, 640., 420., |_, cx| {
            gpui::AppContext::new(cx, |_| Blank)
        });
        let window = visual.update(|window, cx| {
            install_app_menu(Some(&app), |_, _| {}, cx);
            window.window_handle()
        });
        let publish_row = |visual: &mut gpui::VisualTestContext, index| {
            visual.update(|window, cx| {
                window.activate_window();
                let id = window.window_handle().window_id();
                let mut meeting = crate::views::meeting::MeetingMenuState::transcribing_for_test();
                meeting.copy_line = true;
                let app = app.read(cx);
                let target = MainMenuTarget {
                    view: ViewMenuTarget {
                        window: id,
                        library: app.library().root().to_path_buf(),
                        route: app.route().clone(),
                    },
                    person: None,
                    recording: None,
                };
                publish_main_menu(
                    id,
                    MainMenuState {
                        meeting: Some(meeting),
                        target: Some(target),
                        popup_line: Some((
                            index,
                            broscribe_core::transcript::TranscriptLine {
                                edited: false,
                                start: index as f64,
                                end: index as f64 + 0.5,
                                speaker: None,
                                person_id: None,
                                line_person: None,
                                overlapping_speech: false,
                                label: "Synthetic voice".into(),
                                text: format!("Synthetic line {index}"),
                                segment_ids: vec![index as u32],
                            },
                        )),
                        ..Default::default()
                    },
                    cx,
                );
            });
            visual.run_until_parked();
            visual.update(|_, cx| {
                let installed = cx.global::<InstalledMenus>();
                (
                    installed.shown.clone().unwrap(),
                    installed.targets.next_id,
                    installed.replacements,
                )
            })
        };
        let first = publish_row(visual, 0);
        assert_eq!(first.0.window_target, Some(window.window_id()));
        assert!(first.1 > 0);
        for row in 1..16 {
            assert_eq!(
                publish_row(visual, row),
                first,
                "arrow navigation rebuilt the menu"
            );
        }
    }

    #[gpui::test]
    fn r21_native_menu_replacements_require_a_catalog_change(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let app = state(cx, dir.path());
        let main = cx.add_window(|_, _| Blank);
        let window_id = gpui::AnyWindowHandle::from(main).window_id();
        let replacements =
            |cx: &mut TestAppContext| cx.update(|cx| cx.global::<InstalledMenus>().replacements);
        let publish = |state: MainMenuState, cx: &mut TestAppContext| {
            cx.update(|cx| publish_main_menu(window_id, state, cx));
            cx.run_until_parked();
        };
        main.update(cx, |_, window, cx| {
            window.activate_window();
            install_app_menu(Some(&app), |_, _| {}, cx);
        })
        .unwrap();
        cx.run_until_parked();
        let initial = replacements(cx);

        let mut menu = MainMenuState {
            target: Some(MainMenuTarget {
                view: ViewMenuTarget {
                    window: window_id,
                    library: dir.path().to_path_buf(),
                    route: crate::state::Route::Today,
                },
                person: None,
                recording: None,
            }),
            dialog: true,
            ..Default::default()
        };
        publish(menu.clone(), cx);
        let dialog_open = replacements(cx);
        assert_eq!(dialog_open - initial, 1);
        for has_matches in [true, false, true] {
            // The dialog disables both Find Next and Find Previous.
            menu.matches = has_matches;
            publish(menu.clone(), cx);
        }
        assert_eq!(replacements(cx), dialog_open);

        menu.dialog = false;
        menu.meeting = Some(crate::views::meeting::MeetingMenuState::transcribing_for_test());
        publish(menu.clone(), cx);
        let meeting_open = replacements(cx);
        assert_eq!(meeting_open - dialog_open, 1);
        for id in 1..=4 {
            // The label stays the same, but the menu must name the exact edit.
            menu.meeting.as_mut().unwrap().undo =
                Some(crate::views::meeting::MeetingEditMenuStep {
                    kind: crate::views::meeting::MeetingEditKind::AddTag,
                    id,
                });
            publish(menu.clone(), cx);
        }
        assert_eq!(replacements(cx) - meeting_open, 4);
    }

    fn synthetic_prompt(id: &str) -> broscribe_ipc::NotificationRequest {
        broscribe_ipc::NotificationRequest {
            notice: None,
            id: id.into(),
            title: "Meeting detected".into(),
            body: "A synthetic meeting is using the microphone.".into(),
            actions: ["record", "ignore"]
                .into_iter()
                .map(|id| broscribe_ipc::NotificationButton {
                    id: id.into(),
                    label: id.into(),
                })
                .collect(),
            meeting_id: None,
        }
    }

    fn status_title(
        recording: Option<RecordingStatus>,
        review_count: usize,
        meeting_prompts: usize,
    ) -> String {
        let prompts: Vec<_> = (0..meeting_prompts)
            .map(|index| synthetic_prompt(&format!("ask-{index}")))
            .collect();
        StatusPresentation::new(TrayMenu {
            locale: Locale::EnUs,
            recording,
            reviews: Some(review_count),
            prompts: prompts.iter().collect(),
            ..Default::default()
        })
        .title
    }

    #[test]
    fn the_status_item_says_its_state_in_words_and_glyph() {
        assert_eq!(status_look(None), ("BroScribe", StatusIcon::Idle));
        assert_eq!(
            status_look(Some(RecordingStatus::Recording)),
            ("BroScribe · Recording", StatusIcon::Recording)
        );
        assert_eq!(
            status_look(Some(RecordingStatus::Paused)),
            ("BroScribe · Paused", StatusIcon::Paused)
        );
        assert_eq!(status_title(None, 0, 0), "BroScribe");
        assert_eq!(
            status_title(Some(RecordingStatus::Recording), 3, 0),
            "BroScribe · Recording · 3 decisions to review"
        );
        assert_eq!(
            status_title(Some(RecordingStatus::Paused), 1, 0),
            "BroScribe · Paused · 1 decision to review"
        );
        let mixed = status_title(Some(RecordingStatus::Recording), 2, 1);
        assert_eq!(
            mixed,
            "BroScribe · Recording · 1 meeting to answer · 2 decisions to review"
        );
        assert!(mixed.len() < 128);
        assert_eq!(status_title(None, 0, 2), "BroScribe · 2 meetings to answer");
    }

    #[test]
    fn recording_menu_entrypoints_never_dispatch_a_payload_free_capture_command() {
        let session = ActiveRecordingTarget {
            session_id: "synthetic".into(),
            status: RecordingStatus::Recording,
            generation: 41,
        };
        let state = NativeMenuState {
            reading: Some(ReadingSize::Standard),
            recording: Some(session.status),
            recording_target: Some(session.clone()),
            ..Default::default()
        };
        for host in [
            broscribe_platform::HostPlatform::MacOs,
            broscribe_platform::HostPlatform::Windows,
            broscribe_platform::HostPlatform::Linux,
        ] {
            let recording = command_menus(&state, host)
                .into_iter()
                .find(|group| group.name.as_ref() == "Recording")
                .unwrap();
            let selections: Vec<_> = recording
                .items
                .iter()
                .filter_map(|item| match item {
                    MenuItem::Action {
                        action,
                        disabled: false,
                        ..
                    } => {
                        let command = catalog_action(action.as_ref());
                        let targets_session = [
                            RecordingOperation::PauseOrResume,
                            RecordingOperation::Stop,
                            RecordingOperation::Bookmark,
                            RecordingOperation::Note,
                        ]
                        .into_iter()
                        .any(|operation| operation.shortcut().partial_eq(command));
                        targets_session.then(|| {
                            let selected =
                                action.as_any().downcast_ref::<CatalogSelection>().unwrap();
                            let SelectionTarget::Recording(command) = &selected.target else {
                                panic!("capture command missing its session");
                            };
                            command.clone()
                        })
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                selections,
                [
                    RecordingCommand::PauseOrResume(session.clone()),
                    RecordingCommand::Stop(session.clone()),
                    RecordingCommand::Bookmark(session.clone()),
                    RecordingCommand::Note(session.clone()),
                ]
            );
        }
        let status = include_str!("../../broscribe-platform-macos/src/status_item.rs");
        assert!(status.contains("setRepresentedObject") && status.contains("representedObject()"));
        assert!(!status.contains("sender.tag()"));
        for bare in [
            "record-start",
            "record-pause-resume",
            "record-bookmark",
            "record-stop",
        ] {
            assert!(TrayItem::from_id(bare).is_none());
        }
    }

    #[gpui::test]
    fn r19_mac_recording_menu_keeps_its_session(cx: &mut TestAppContext) {
        recording_menu_keeps_its_session("macOS bar", STOP, cx);
    }

    #[gpui::test]
    fn r19_dock_menu_keeps_its_session(cx: &mut TestAppContext) {
        recording_menu_keeps_its_session("Dock", STOP, cx);
    }

    #[gpui::test]
    fn r19_status_item_keeps_its_session(cx: &mut TestAppContext) {
        recording_menu_keeps_its_session("status item", STOP, cx);
    }

    #[gpui::test]
    fn status_item_bookmark_keeps_its_session(cx: &mut TestAppContext) {
        recording_menu_keeps_its_session("status item", "Add bookmark", cx);
    }

    const STOP: &str = "Stop and save recording";

    fn recording_menu_keeps_its_session(
        surface: &str,
        command: &'static str,
        cx: &mut TestAppContext,
    ) {
        use broscribe_ipc::Call;
        use broscribe_platform::fakes::{FakeNotifier, FakeStatusItem};

        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let transport = crate::test_support::FakeTransport::ok(serde_json::json!({}));
        let refusals = Rc::new(std::cell::Cell::new(0));
        let (tx, clicks) = futures::channel::mpsc::unbounded();
        let sources = cx.update(|cx| {
            let daemon = DaemonClient::detached(transport.clone(), cx);
            state.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));
            let commands = daemon.clone();
            let refusals = refusals.clone();
            install_app_menu(
                Some(&state),
                move |command, cx| match command {
                    AppCommand::Record(command) => {
                        if let Some(call) = command.call() {
                            commands.update(cx, |daemon, cx| daemon.send(call, cx));
                        }
                    }
                    AppCommand::MenuRefused(reason) => {
                        assert_eq!(reason, Key::NoticeMenuRefusalRecordingChanged);
                        refusals.set(refusals.get() + 1);
                    }
                    _ => {}
                },
                cx,
            );
            let notifications = NotificationHost::attach(
                daemon.clone(),
                Box::new(FakeNotifier::default()),
                dir.path().into(),
                cx,
            );
            let agent = cx.new(|cx| AgentStarter::new(state.clone(), daemon.clone(), cx));
            let sources = StatusSources {
                state,
                daemon,
                notifications,
                agent,
            };
            install(
                Some(Box::new(FakeStatusItem::new(tx.clone()))),
                clicks,
                sources.clone(),
                None,
                cx,
            );
            sources
        });
        let set_recording = |cx: &mut TestAppContext, session_id, status| {
            let state = serde_json::from_value(serde_json::json!({
                "pid": 42, "version": "test", "protocol": broscribe_ipc::PROTOCOL_VERSION,
                "library": "/synthetic/library",
                "recording": {
                    "session_id": session_id, "status": status, "started_at": "2026-11-23T09:00:00Z",
                    "elapsed_s": 14., "health": { "tracks": [] }
                },
                "jobs": { "running": null, "waiting": 0, "deferred": 0 },
                "preview": { "state": "off" }
            })).unwrap();
            sources.daemon.update(cx, |daemon, cx| {
                daemon.received(broscribe_ipc::Event::State(Box::new(state)), cx);
            });
            cx.run_until_parked();
            transport.clear_calls();
        };
        let choose = |cx: &mut TestAppContext| -> Box<dyn FnOnce(&mut TestAppContext)> {
            if surface == "status item" {
                let mut shown = FakeStatusItem::new(tx.clone());
                cx.update(|cx| sources.presentation(cx).apply(&mut shown, None))
                    .unwrap();
                let id = shown
                    .menu
                    .iter()
                    .find(|item| item.enabled && item.title.eq_ignore_ascii_case(command))
                    .unwrap()
                    .id
                    .clone();
                return Box::new(move |_| assert!(shown.click(&id)));
            }
            let actions = cx.update(|cx| {
                if surface == "Dock" {
                    dock_actions(
                        DockRecording::from_agent(sources.daemon.read(cx))
                            .items(Locale::EnUs)
                            .collect(),
                    )
                } else {
                    app_menus(&NativeMenuState::from_app(sources.state.read(cx), cx))
                        .into_iter()
                        .find(|group| group.name.as_ref() == "Recording")
                        .unwrap()
                        .items
                }
            });
            let old = actions
                .into_iter()
                .find_map(|item| match item {
                    MenuItem::Action {
                        name,
                        action,
                        disabled: false,
                        ..
                    } if name.eq_ignore_ascii_case(command) => Some(action),
                    _ => None,
                })
                .unwrap();
            Box::new(move |cx| cx.update(|cx| cx.dispatch_action(old.as_ref())))
        };
        set_recording(cx, "synthetic-a", "recording");
        let before_pause = choose(cx);
        set_recording(cx, "synthetic-a", "paused");
        set_recording(cx, "synthetic-a", "recording");
        before_pause(cx);
        cx.run_until_parked();
        assert!(
            transport.calls().is_empty(),
            "{surface} revived a menu from before the pause"
        );

        let old = choose(cx);
        set_recording(cx, "synthetic-b", "recording");
        old(cx);
        cx.run_until_parked();
        assert!(
            transport.calls().is_empty(),
            "{surface} targeted the replacement"
        );
        assert_eq!(refusals.get(), 2, "{surface} explains both stale clicks");
        choose(cx)(cx);
        cx.run_until_parked();
        let calls = transport.calls();
        let sent = match calls.as_slice() {
            [Call::RecordStop { session_id }] if command == STOP => session_id,
            [
                Call::RecordBookmark {
                    session_id,
                    label: None,
                },
            ] if command != STOP => session_id,
            calls => panic!("{surface}: {calls:?}"),
        };
        assert_eq!(sent, "synthetic-b", "{surface}");
    }

    #[gpui::test]
    fn r19_native_catalog_shows_pending_capture_decisions_and_title_case(cx: &mut TestAppContext) {
        use broscribe_platform::HostPlatform;
        let directory = tempfile::tempdir().unwrap();
        let app = self::state(cx, directory.path());
        let _host = cx.update(|cx| {
            let daemon = DaemonClient::detached(unreachable_transport(), cx);
            let host = NotificationHost::attach(
                daemon.clone(),
                Box::new(broscribe_platform::fakes::FakeNotifier::default()),
                directory.path().into(),
                cx,
            );
            app.update(cx, |app, cx| {
                app.attach_daemon(daemon.clone(), cx);
                app.attach_notifications(&host);
            });
            daemon.update(cx, |daemon, cx| {
                daemon.connected = true;
                daemon.panel.recording = Some(
                    serde_json::from_value(serde_json::json!({
                        "session_id": "synthetic", "status": "recording",
                        "started_at": "2026-11-23T09:00:00Z", "elapsed_s": 14.,
                        "health": { "tracks": [] },
                        "auto_stop": {
                            "enabled": true, "generation": 1, "reader_available": false,
                            "pending": { "reason": "call_ended", "remaining_s": 5 }
                        }
                    }))
                    .unwrap(),
                );
                daemon.received(
                    broscribe_ipc::Event::Notification(broscribe_ipc::NotificationRequest {
                        notice: Some(broscribe_ipc::NoticeKind::MeetingDetected {
                            title: None,
                            app: Some("Synthetic meeting".into()),
                        }),
                        id: "synthetic-ask".into(),
                        title: "Meeting detected".into(),
                        body: "Synthetic meeting is using the microphone.".into(),
                        actions: ["record", "ignore"]
                            .into_iter()
                            .map(|action| broscribe_ipc::NotificationButton {
                                id: action.into(),
                                label: action.into(),
                            })
                            .collect(),
                        meeting_id: None,
                    }),
                    cx,
                );
            });
            host
        });
        cx.run_until_parked();
        let (mut state, popup_state) = cx.update(|cx| {
            let app = app.read(cx);
            (
                NativeMenuState::from_app(app, cx),
                NativeMenuState::for_popup(app, MainMenuState::default(), cx),
            )
        });
        let labels = |state: &NativeMenuState, host, group| {
            command_menus(state, host)
                .into_iter()
                .find(|menu| menu.name.as_ref() == group)
                .unwrap()
                .items
                .into_iter()
                .filter_map(|item| match item {
                    MenuItem::Action { name, .. } => Some(name.to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let mac = labels(&state, HostPlatform::MacOs, "Recording");
        let popup = labels(&popup_state, HostPlatform::Linux, "Recording");
        for (mac_label, popup_label) in [
            ("Keep Recording", "Keep recording"),
            ("Record Synthetic meeting", "Record Synthetic meeting"),
            ("Ignore Synthetic meeting", "Ignore Synthetic meeting"),
        ] {
            assert!(mac.iter().any(|label| label == mac_label), "{mac_label}");
            assert!(
                popup.iter().any(|label| label == popup_label),
                "{popup_label}"
            );
        }
        state.main.meeting = Some(crate::views::meeting::MeetingMenuState::transcribing_for_test());
        let mac = labels(&state, HostPlatform::MacOs, "Meeting");
        for label in ["Name Voices", "Transcribe Again…", "Keep This Recording"] {
            assert!(mac.iter().any(|name| name == label), "{label}");
        }
        assert!(labels(&state, HostPlatform::MacOs, "Go").contains(&"Actions".into()));
    }

    #[test]
    fn menu_ids_and_recording_state() {
        for command in TRAY_GROUPS.iter().flat_map(|group| group.iter()) {
            let expected = (!matches!(command, TrayItem::Recording(_))).then(|| command.clone());
            assert_eq!(TrayItem::from_id(&command.id()), expected);
        }
        assert_eq!(TrayItem::from_id("nope"), None);
        let idle = recording_menu(TrayMenu {
            reviews: Some(3),
            ..Default::default()
        });
        assert!(
            idle.iter().all(|item| item.id != "agent-start"),
            "a connected agent is not offered a start"
        );
        assert_eq!(
            idle.iter()
                .find(|item| item.id == "review-queue")
                .unwrap()
                .title,
            "Review (3)"
        );
        let paused = recording_menu(TrayMenu {
            recording: Some(RecordingStatus::Paused),
            ..Default::default()
        });
        assert_eq!(paused[0].title, "Paused");
        let stop = paused
            .iter()
            .find(|item| item.id.starts_with("record-stop"))
            .unwrap();
        assert!(stop.enabled);
        assert_eq!(stop.title, "Stop and save recording");
        assert!(
            !paused.iter().any(|item| item.title.contains("Discard")),
            "the menu never discards"
        );
    }

    #[test]
    fn tray_explains_both_kinds_of_blocked_journal() {
        let issues = [JOURNAL_LIBRARY_UNKNOWN, JOURNAL_LIBRARY_MISMATCH].map(|code| JournalIssue {
            session_id: "s-synthetic".into(),
            code: code.into(),
            corrupt: false,
        });
        let menu = recording_menu(TrayMenu {
            journal_issues: &issues,
            ..TrayMenu::default()
        });
        for (code, words) in [
            (JOURNAL_LIBRARY_MISMATCH, "Open the original library"),
            (JOURNAL_LIBRARY_UNKNOWN, "Older recordings"),
        ] {
            assert!(
                menu.iter()
                    .any(|item| item.id == code && item.title.starts_with(words) && !item.enabled)
            );
        }
    }

    #[test]
    fn tray_disables_start_and_offers_update_recovery_for_every_hold() {
        for (update, caption, command) in [
            (
                UpdateMenu::Finish("1.2.0".into()),
                "Recording off until the update is kept",
                "Keep BroScribe 1.2.0",
            ),
            (
                UpdateMenu::Recover,
                "Recording off until update recovery finishes",
                "Finish updating",
            ),
        ] {
            let menu = recording_menu(TrayMenu {
                update,
                ..Default::default()
            });
            let item = |id| menu.iter().find(|item| item.id == id).unwrap();
            assert!(!item("record-start").enabled);
            assert_eq!(item("recording-status").title, caption);
            assert!(item("update").enabled);
            assert_eq!(item("update").title, command);
        }
    }

    #[test]
    fn tray_groups_keep_recording_commands_and_use_platform_copy() {
        let expected = [
            "recording-status",
            "",
            "record-start",
            "record-pause-resume",
            "record-bookmark",
            "record-stop",
            "open-panel",
            "",
            "open-app",
            "review-queue",
            "",
            "settings",
            "about",
            "",
            "quit",
        ];
        for mac in [false, true] {
            for recording in [
                None,
                Some(RecordingStatus::Recording),
                Some(RecordingStatus::Paused),
            ] {
                let menu = recording_menu(TrayMenu {
                    mac,
                    reviews: Some(3),
                    recording,
                    recording_name: Some("Synthetic orbit review"),
                    ..Default::default()
                });
                assert_eq!(
                    menu.iter()
                        .map(|item| item.id.split(':').next().unwrap())
                        .collect::<Vec<_>>(),
                    expected
                );
                let item = |id| {
                    menu.iter()
                        .find(|item| item.id.split(':').next() == Some(id))
                        .unwrap()
                };
                assert_eq!(item("record-start").enabled, recording.is_none());
                assert_eq!(item("record-stop").enabled, recording.is_some());
                assert_eq!(item("record-pause-resume").enabled, recording.is_some());
                assert_eq!(item("record-bookmark").enabled, recording.is_some());
                assert_eq!(
                    item("open-panel").title,
                    if mac {
                        "Show Recording Controls"
                    } else {
                        "Show recording controls"
                    }
                );
                assert_eq!(item("review-queue").title, "Review (3)");
                if recording == Some(RecordingStatus::Paused) {
                    assert_eq!(
                        item("recording-status").title,
                        "Paused · Synthetic orbit review"
                    );
                    assert_eq!(
                        item("record-pause-resume").title,
                        if mac {
                            "Resume Recording"
                        } else {
                            "Resume recording"
                        }
                    );
                }
            }
        }
        let no_reviews = recording_menu(TrayMenu {
            reviews: Some(0),
            ..Default::default()
        });
        assert!(no_reviews.iter().any(|item| item.title == "Review"));
    }

    #[test]
    fn recording_menu_has_stable_commands_and_session_fenced_actions() {
        use broscribe_ipc::Call;
        let mut menu = NativeMenuState {
            reading: Some(ReadingSize::Standard),
            ..Default::default()
        };
        let commands = |state: &NativeMenuState| {
            app_menus(state)
                .remove(6)
                .items
                .into_iter()
                .filter_map(|item| match item {
                    MenuItem::Action { name, disabled, .. } => Some((name.to_string(), !disabled)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let enabled = |state: &NativeMenuState| {
            commands(state)
                .into_iter()
                .map(|(_, enabled)| enabled)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            enabled(&menu),
            [true, false, false, false, false, false, false]
        );
        menu.start_pending = true;
        assert_eq!(enabled(&menu), [false; 7]);
        menu.start_pending = false;
        menu.agent = Some(AgentStartStatus::NotInstalled);
        assert_eq!(
            enabled(&menu),
            [false, false, false, false, false, true, false]
        );
        assert_eq!(commands(&menu)[5].0, "Set Up BroScribe Agent");
        menu.agent = None;
        menu.recording = Some(RecordingStatus::Paused);
        assert_eq!(
            enabled(&menu),
            [false, true, true, true, true, false, false]
        );
        assert_eq!(commands(&menu)[1].0, "Resume Recording");
        menu.recording = Some(RecordingStatus::Recording);
        assert_eq!(commands(&menu)[1].0, "Pause Recording");
        assert_eq!(commands(&menu)[2].0, "Stop and Save Recording");

        let mut target = ActiveRecordingTarget {
            session_id: "s-synthetic".into(),
            status: RecordingStatus::Recording,
            generation: 1,
        };
        assert!(matches!(
            RecordingCommand::Start(1).call(),
            Some(Call::RecordStart(_))
        ));
        assert_eq!(
            RecordingCommand::PauseOrResume(target.clone()).call(),
            Some(Call::RecordPause {
                session_id: target.session_id.clone()
            })
        );
        target.status = RecordingStatus::Paused;
        assert_eq!(
            RecordingCommand::PauseOrResume(target.clone()).call(),
            Some(Call::RecordResume {
                session_id: target.session_id.clone()
            })
        );
        assert_eq!(
            RecordingCommand::Bookmark(target.clone()).call(),
            Some(Call::RecordBookmark {
                session_id: target.session_id.clone(),
                label: None
            })
        );
        let session_id = target.session_id.clone();
        assert_eq!(
            RecordingCommand::Stop(target).call(),
            Some(Call::RecordStop { session_id })
        );
    }

    #[test]
    fn r18_transcribe_again_explains_the_current_job_when_audio_is_playable() {
        let state = NativeMenuState {
            reading: Some(ReadingSize::Standard),
            main_active: true,
            main: MainMenuState {
                meeting: Some(crate::views::meeting::MeetingMenuState::transcribing_for_test()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            unavailable_reason(&RetranscribeMeeting, &state, Locale::EnUs),
            Some("This meeting is being processed")
        );
        assert_eq!(
            unavailable_reason(&IdentifyMeetingVoices, &state, Locale::EnUs),
            Some("There are no voices waiting for names")
        );
    }

    #[test]
    fn r18_portable_menu_commands_match_on_macos_windows_and_linux() {
        use broscribe_platform::HostPlatform;
        use gpui::Action as _;
        use std::collections::BTreeSet;

        fn actions(items: &[MenuItem], names: &mut BTreeSet<&'static str>) {
            for item in items {
                match item {
                    MenuItem::Action { action, .. } => {
                        names.insert(catalog_action(action.as_ref()).name());
                    }
                    MenuItem::Submenu(menu) => actions(&menu.items, names),
                    _ => {}
                }
            }
        }

        let state = NativeMenuState {
            reading: Some(ReadingSize::Standard),
            agent: Some(AgentStartStatus::NotInstalled),
            ..Default::default()
        };
        let commands = |host| {
            let mut names = BTreeSet::new();
            for menu in command_menus(&state, host) {
                actions(&menu.items, &mut names);
            }
            names
        };
        let windows = commands(HostPlatform::Windows);
        assert_eq!(commands(HostPlatform::Linux), windows);
        let mac = commands(HostPlatform::MacOs);
        let native_only = [
            HideApp.name(),
            HideOtherApps.name(),
            ShowAllApps.name(),
            ToggleFullScreen.name(),
            CopyAgentDetails.name(),
            MinimizeWindow.name(),
            ZoomWindow.name(),
            BringAllToFront.name(),
            OpenBroScribe.name(),
        ];
        assert_eq!(
            mac.difference(&windows).copied().collect::<BTreeSet<_>>(),
            BTreeSet::from(native_only)
        );
        assert_eq!(
            windows.difference(&mac).copied().collect::<Vec<_>>(),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn r18_in_window_commands_follow_the_ellipsis_contract() {
        let state = NativeMenuState {
            reading: Some(ReadingSize::Standard),
            ..Default::default()
        };
        let labels: std::collections::BTreeSet<_> =
            command_menus(&state, broscribe_platform::HostPlatform::Linux)
                .into_iter()
                .flat_map(|menu| menu.items)
                .filter_map(|item| match item {
                    MenuItem::Action { name, .. } => Some(name.to_string()),
                    _ => None,
                })
                .collect();
        let missing: Vec<_> = [
            "Delete meeting",
            "Rename",
            "Settings",
            "Setup assistant",
            "Name voices",
            "Diagnostics",
            "Import recordings…",
            "Export meeting…",
            "Generate summary…",
            "Transcribe again…",
            "Check for updates",
        ]
        .into_iter()
        .filter(|label| !labels.contains(*label))
        .collect();
        assert!(
            missing.is_empty(),
            "commands with incorrect copy: {missing:?}"
        );
    }

    #[test]
    fn file_go_view_window_and_help_follow_the_main_window() {
        let mut state = NativeMenuState {
            reading: Some(ReadingSize::Standard),
            window: true,
            minimize: true,
            zoom: true,
            ..Default::default()
        };
        let rows = |state: &NativeMenuState, menu: &str| {
            let menus: Vec<_> = app_menus(state).into_iter().map(Menu::owned).collect();
            menu_titles(&menus)
                .into_iter()
                .find(|(name, _)| name == menu)
                .unwrap()
                .1
        };
        assert_eq!(
            rows(&state, "File"),
            [
                "Import Recordings…",
                "Import Folder…",
                "Export Meeting…",
                "Close"
            ]
            .map(|label| (label.to_owned(), label == "Export Meeting…"))
        );
        let native_edit = app_menus(&state)
            .into_iter()
            .find(|menu| menu.name == "Edit")
            .unwrap();
        let Some(MenuItem::Submenu(find)) = native_edit.items.last() else {
            panic!("native Edit must contain the Find submenu");
        };
        assert_eq!(find.name, "Find");
        let search = &find.items[0];
        assert!(
            matches!(search, MenuItem::Action { action, .. } if action.partial_eq(&SearchMeetings))
        );
        assert_eq!(
            rows(&state, "Window"),
            [
                "Minimize",
                "Zoom",
                "Show Recording Controls",
                "Bring All to Front",
                "BroScribe"
            ]
            .map(|label| (label.to_owned(), false))
        );
        assert_eq!(
            rows(&state, "Help"),
            ["Keyboard Shortcuts", "Diagnostics", "Third-Party Licenses"]
                .map(|label| (label.to_owned(), false))
        );
        assert_eq!(
            rows(&state, "Go"),
            [
                "Back",
                "Forward",
                "Today",
                "Meetings",
                "Review",
                "Actions",
                "People",
                "Live",
                "Dictation",
                "Activity",
            ]
            .map(|label| (label.to_owned(), ["Back", "Forward"].contains(&label)))
        );
        assert_eq!(rows(&state, "View")[0], ("Show Sidebar".into(), true));

        state.main_active = true;
        state.main.back = true;
        state.main.sidebar = true;
        assert_eq!(rows(&state, "Go")[0], ("Back".into(), false));
        assert_eq!(rows(&state, "Go")[1], ("Forward".into(), true));
        assert_eq!(rows(&state, "View")[0], ("Hide Sidebar".into(), false));
        assert_eq!(rows(&state, "View")[4], ("Enter Full Screen".into(), false));
        state.main.forward = true;
        state.main.fullscreen = true;
        state.main.back = false;
        assert_eq!(rows(&state, "Go")[0], ("Back".into(), true));
        assert_eq!(rows(&state, "Go")[1], ("Forward".into(), false));
        assert_eq!(rows(&state, "View")[4], ("Exit Full Screen".into(), false));
        state.main.dialog = true;
        assert!(rows(&state, "File")[0].1);
        assert!(rows(&state, "File")[1].1);
        state.main_active = false;
        assert!(rows(&state, "Go")[1].1);
        assert!(rows(&state, "View")[0].1);
    }

    #[gpui::test]
    fn popup_menu_actions_resolve_the_bound_accelerators(cx: &mut TestAppContext) {
        use broscribe_platform::HostPlatform;
        use gpui::AsKeystroke as _;

        for (host, os) in [
            (HostPlatform::Windows, gpui::OperatingSystem::Windows),
            (HostPlatform::Linux, gpui::OperatingSystem::Linux),
        ] {
            cx.set_platform_info(gpui::PlatformInfo {
                os,
                target: gpui::PlatformTarget::Native,
            });
            cx.update(|cx| {
                cx.clear_key_bindings();
                cx.bind_keys(crate::ui::keymap::key_bindings_for(host, cx));
            });
            let window = cx.add_window(|_, _| Blank);
            let state = NativeMenuState {
                reading: Some(ReadingSize::Standard),
                ..Default::default()
            };
            window
                .update(cx, |_, window, _| {
                    let rows = crate::ui::keymap::shortcuts(host);
                    for item in command_menus(&state, host)
                        .into_iter()
                        .flat_map(|group| group.items)
                    {
                        let MenuItem::Action { action, name, .. } = item else {
                            continue;
                        };
                        let action = catalog_action(action.as_ref());
                        let expected: Vec<_> = rows
                            .iter()
                            .filter(|row| row.action.partial_eq(action))
                            .map(|row| gpui::Keystroke::parse_with_os(row.keys, os).unwrap())
                            .collect();
                        let actual = window.highest_precedence_binding_for_action_in_context(
                            action,
                            gpui::KeyContext::parse("BroScribeMain MeetingView").unwrap(),
                        );
                        if expected.is_empty() {
                            assert!(actual.is_none(), "{host:?} {name}");
                        } else {
                            let binding = actual
                                .unwrap_or_else(|| panic!("{host:?} {name} lost its accelerator"));
                            assert!(
                                expected.contains(binding.keystrokes()[0].as_keystroke()),
                                "{host:?} {name}"
                            );
                        }
                    }
                })
                .unwrap();
        }
    }

    #[test]
    fn setup_resume_is_available_from_the_app_menu_and_from_an_unfinished_tray() {
        let menus = app_menus(&NativeMenuState {
            reading: Some(ReadingSize::Standard),
            ..Default::default()
        });
        let names: Vec<_> = menus[0]
            .items
            .iter()
            .filter_map(|item| {
                if let MenuItem::Action { name, .. } = item {
                    Some(name.as_str())
                } else {
                    None
                }
            })
            .collect();
        assert!(
            names
                .windows(3)
                .any(|group| group == ["Settings…", "Check for Updates", "Setup Assistant"])
        );
        let unfinished = recording_menu(TrayMenu {
            unfinished_setup: true,
            ..Default::default()
        });
        assert!(
            unfinished
                .iter()
                .any(|item| item.id == TrayItem::FinishSetup.id()
                    && item.title == "Finish setup"
                    && item.enabled)
        );
        assert!(
            !recording_menu(TrayMenu::default())
                .iter()
                .any(|item| item.id == TrayItem::FinishSetup.id())
        );
    }

    #[test]
    fn a_disconnected_agent_is_offered_one_start_with_its_feedback() {
        let find = |items: &[MenuItemSpec], id: &str| {
            items.iter().find(|item| item.id == id).cloned().unwrap()
        };
        let offered = recording_menu(TrayMenu {
            agent: Some(&AgentStartStatus::Idle),
            ..Default::default()
        });
        assert_eq!(offered[0].title, "Can't reach BroScribe Agent.");
        assert!(find(&offered, "agent-start").enabled);
        assert!(!find(&offered, "record-start").enabled);
        assert!(!find(&offered, "record-stop").enabled);

        let starting = recording_menu(TrayMenu {
            agent: Some(&AgentStartStatus::Starting),
            ..Default::default()
        });
        let start = find(&starting, "agent-start");
        assert!(!start.enabled, "a start in flight takes no second click");
        assert_eq!(start.title, "Starting BroScribe Agent…");

        let failed = recording_menu(TrayMenu {
            agent: Some(&AgentStartStatus::Failed(crate::jobs::CliError::answered(
                "invalid_input",
                "synthetic refusal",
            ))),
            ..Default::default()
        });
        let line = find(&failed, "agent-status");
        assert!(!line.enabled);
        assert!(line.title.contains("Synthetic refusal."));
        assert!(
            find(&failed, "agent-start").enabled,
            "a failure can be retried"
        );
    }

    #[test]
    fn tray_uses_the_shared_agent_recovery_actions() {
        for (state, label, mac_label) in [
            (
                AgentStartStatus::NotInstalled,
                "Set up BroScribe Agent",
                "Set Up BroScribe Agent",
            ),
            (
                AgentStartStatus::Stopped,
                "Start BroScribe Agent",
                "Start BroScribe Agent",
            ),
            (
                AgentStartStatus::NeedsApproval,
                "Open Login Items",
                "Open Login Items",
            ),
            (
                AgentStartStatus::Outdated {
                    agent_protocol: Some(6),
                },
                "Reinstall",
                "Reinstall",
            ),
            (AgentStartStatus::DidNotConnect, "Try again", "Try Again"),
        ] {
            for (mac, label) in [(false, label), (true, mac_label)] {
                let items = recording_menu(TrayMenu {
                    mac,
                    agent: Some(&state),
                    ..Default::default()
                });
                let action = items.iter().find(|item| item.id == "agent-start").unwrap();
                assert!(action.enabled);
                assert_eq!(action.title, label);
                assert_eq!(
                    items
                        .iter()
                        .find(|item| item.id == "agent-status")
                        .unwrap()
                        .title,
                    state.message().unwrap()
                );
                assert_eq!(
                    items.iter().any(|item| item.id == "agent-copy-details"),
                    state.copy_details().is_some()
                );
            }
        }
        let items = recording_menu(TrayMenu {
            agent: Some(&AgentStartStatus::Connecting),
            ..Default::default()
        });
        assert!(items.iter().all(|item| item.id != "agent-start"));
        assert_eq!(items[0].title, "Connecting to BroScribe Agent…");
    }

    #[test]
    fn tray_activation_opens_the_app_in_every_state_and_never_acts_on_capture() {
        use broscribe_platform::fakes::FakeStatusItem;

        let states: [(&str, Option<RecordingStatus>, Option<&AgentStartStatus>); 6] = [
            ("idle", None, None),
            ("recording", Some(RecordingStatus::Recording), None),
            ("paused", Some(RecordingStatus::Paused), None),
            ("agent down", None, Some(&AgentStartStatus::Idle)),
            ("agent starting", None, Some(&AgentStartStatus::Starting)),
            (
                "agent failed",
                None,
                Some(&AgentStartStatus::Failed(crate::jobs::CliError::answered(
                    "invalid_input",
                    "synthetic",
                ))),
            ),
        ];

        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let mut status = FakeStatusItem::new(tx);
        for (name, recording, agent) in states {
            let menu = recording_menu(TrayMenu {
                reviews: Some(2),
                recording,
                agent,
                ..Default::default()
            });
            let defaults: Vec<&str> = menu
                .iter()
                .filter(|item| item.default)
                .map(|item| item.id.as_str())
                .collect();
            assert_eq!(defaults, ["open-app"], "{name}: only open-app is default");
            let open = menu.iter().find(|item| item.id == "open-app").unwrap();
            assert_eq!(open.title, "Open BroScribe");
            assert!(open.enabled, "{name}: open-app must stay enabled");

            status.set_menu(menu).unwrap();
            assert!(status.activate(), "{name}");
            let first = rx.try_recv().unwrap();
            assert_eq!(first, "open-app", "{name}");
            assert!(status.secondary_activate(), "{name}");
            let second = rx.try_recv().unwrap();
            assert_eq!(second, "open-app", "{name}");
            assert!(rx.try_recv().is_err(), "{name}");
        }

        // Removing the default flag makes activation do nothing instead of
        // falling back to record-start / record-stop / agent-start.
        let mut without_default = recording_menu(TrayMenu::default());
        for item in &mut without_default {
            item.default = false;
        }
        status.set_menu(without_default).unwrap();
        assert!(!status.activate());
        assert!(!status.secondary_activate());
        assert!(rx.try_recv().is_err());
    }

    fn unreachable_transport() -> std::sync::Arc<crate::test_support::FakeTransport> {
        crate::test_support::FakeTransport::unreachable("agent_unreachable", "synthetic: no agent")
    }

    /// "N meetings to answer" counts only asks among the notifications that
    /// fell back to the status item, in both words and the badge number.
    #[gpui::test]
    fn only_asks_count_in_the_status_badge_and_title(cx: &mut TestAppContext) {
        use broscribe_ipc::{Event, NotificationButton, NotificationRequest};
        use broscribe_platform::fakes::{FakeNotifier, FakeStatusItem};

        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let daemon = cx.update(|cx| DaemonClient::detached(unreachable_transport(), cx));
        // The fake notifier denies every banner, so each one falls back.
        let notifications = cx.update(|cx| {
            NotificationHost::attach(
                daemon.clone(),
                Box::new(FakeNotifier::default()),
                dir.path().join("data"),
                cx,
            )
        });
        let agent = cx.new(|cx| AgentStarter::new(state.clone(), daemon.clone(), cx));
        daemon.update(cx, |daemon, _| daemon.connected = true);
        let button = |id: &str, label: &str| NotificationButton {
            id: id.into(),
            label: label.into(),
        };
        let notice = |id: &str, title: &str, actions: Vec<NotificationButton>, meeting: bool| {
            NotificationRequest {
                notice: None,
                id: id.into(),
                title: title.into(),
                body: "Synthetic".into(),
                actions,
                meeting_id: meeting.then(|| "m-0000a1".into()),
            }
        };
        let ask = |id: &str| {
            notice(
                id,
                "Meeting detected",
                vec![button("record", "Record"), button("ignore", "Ignore")],
                false,
            )
        };
        let from_agent = |request: NotificationRequest, cx: &mut TestAppContext| {
            daemon.update(cx, |daemon, cx| {
                daemon.received(Event::Notification(request), cx)
            });
            cx.run_until_parked();
        };
        let (tx, _clicks) = futures::channel::mpsc::unbounded();
        let mut item = FakeStatusItem::new(tx);
        let sources = StatusSources {
            state,
            daemon: daemon.clone(),
            notifications: notifications.clone(),
            agent,
        };
        let mut refresh_item = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                sources.presentation(cx).apply(&mut item, None).unwrap();
            });
            (item.display_title(), item.badge_count)
        };

        // Notices that ask nothing: a stop, a tip, finished results, a sign-in.
        from_agent(
            notice("stopped-0000abcd", "Recording stopped", Vec::new(), false),
            cx,
        );
        from_agent(
            notice(
                "ready-synthetic",
                "Final transcript ready",
                vec![button("open", "Open")],
                true,
            ),
            cx,
        );
        from_agent(
            notice(
                "integration-reauth-synthetic",
                "Sign-in required",
                vec![button("open", "Sign in")],
                false,
            ),
            cx,
        );
        notifications.update(cx, |host, cx| {
            host.post_local(
                notice("caption-tip", "Captions help with names", Vec::new(), false),
                cx,
            );
            host.post_local(
                notice(
                    "generation-synthetic-1",
                    "Summary ready — Synthetic sync",
                    vec![button("open", "Open")],
                    true,
                ),
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            notifications.read_with(cx, |host, _| host.fallbacks().len()),
            5
        );
        assert_eq!(refresh_item(cx), ("BroScribe".to_owned(), 0));

        // One ask among them is one meeting to answer, two are two.
        from_agent(ask("ask-synthetic-1"), cx);
        assert_eq!(
            refresh_item(cx),
            ("BroScribe · 1 meeting to answer".to_owned(), 1)
        );
        from_agent(ask("ask-synthetic-2"), cx);
        assert_eq!(
            refresh_item(cx),
            ("BroScribe · 2 meetings to answer".to_owned(), 2)
        );
    }

    struct SharedStatusItem(Rc<RefCell<broscribe_platform::fakes::FakeStatusItem>>);
    impl StatusItem for SharedStatusItem {
        fn set_title(&mut self, title: &str) -> broscribe_platform::Result<()> {
            self.0.borrow_mut().set_title(title)
        }
        fn set_icon(&mut self, icon: StatusIcon) -> broscribe_platform::Result<()> {
            self.0.borrow_mut().set_icon(icon)
        }
        fn set_menu(&mut self, items: Vec<MenuItemSpec>) -> broscribe_platform::Result<()> {
            self.0.borrow_mut().set_menu(items)
        }
        fn set_badge_count(&mut self, n: usize) -> broscribe_platform::Result<()> {
            self.0.borrow_mut().set_badge_count(n)
        }
        fn set_taskbar_state(
            &mut self,
            window: &dyn broscribe_platform::overlay::HasWindowHandle,
            state: TaskbarState,
            description: &'static str,
        ) -> broscribe_platform::Result<()> {
            self.0
                .borrow_mut()
                .set_taskbar_state(window, state, description)
        }
    }

    /// A tray or taskbar that took the recording mark and then failed must
    /// lose the mark again when the recording ends.
    #[gpui::test]
    fn a_half_applied_recording_indicator_goes_away_with_the_recording(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::{FakeNotifier, FakeStatusItem};

        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let (tx, _clicks) = futures::channel::mpsc::unbounded();
        let tray = Rc::new(RefCell::new(FakeStatusItem::new(tx)));
        cx.update(|cx| {
            let daemon = DaemonClient::detached(unreachable_transport(), cx);
            let notifications = NotificationHost::attach(
                daemon.clone(),
                Box::new(FakeNotifier::default()),
                dir.path().into(),
                cx,
            );
            let sources = StatusSources {
                agent: cx.new(|cx| AgentStarter::new(state.clone(), daemon.clone(), cx)),
                state,
                daemon: daemon.clone(),
                notifications,
            };
            let status = Rc::new(RefCell::new(InstalledStatus {
                item: Some(Box::new(SharedStatusItem(tray.clone()))),
                mac_factory: None,
                wanted: true,
                shown: None,
                taskbars: HashMap::new(),
                builds: 0,
            }));
            cx.set_global(TaskbarStatus(status.clone()));
            let window = cx
                .open_window_sync(gpui::WindowOptions::default(), |window, cx| {
                    let view = cx.new(|_| gpui::Empty);
                    cx.new(|cx| gpui::component::Root::new(view, window, cx))
                })
                .unwrap();
            daemon.update(cx, |daemon, _| daemon.connected = true);
            sources.refresh(&status, cx);
            sync_taskbar(window, None, cx);
            let idle = tray.borrow().title.clone();

            daemon.update(cx, |daemon, _| {
                daemon.panel.recording = Some(
                    serde_json::from_value(serde_json::json!({
                        "session_id": "synthetic", "status": "recording",
                        "started_at": "2026-11-23T09:00:00Z", "elapsed_s": 14.,
                        "health": { "tracks": [] },
                    }))
                    .unwrap(),
                );
            });
            tray.borrow_mut().refuse_next = true;
            sources.refresh(&status, cx);
            tray.borrow_mut().refuse_next = true;
            sync_taskbar(window, Some(RecordingStatus::Recording), cx);
            assert_eq!(tray.borrow().icon, StatusIcon::Recording);

            daemon.update(cx, |daemon, _| daemon.panel.recording = None);
            sources.refresh(&status, cx);
            sync_taskbar(window, None, cx);
            let tray = tray.borrow();
            assert_eq!((tray.icon, &tray.title), (StatusIcon::Idle, &idle));
            assert_eq!(
                *tray.taskbar_states.lock().unwrap(),
                [
                    TaskbarState::None,
                    TaskbarState::Recording,
                    TaskbarState::None
                ]
            );
        });
    }

    #[gpui::test]
    fn menus_route_record_and_ignore_to_their_exact_pending_requests(cx: &mut TestAppContext) {
        use broscribe_ipc::{Call, Event, NotificationButton, NotificationRequest};
        use broscribe_platform::fakes::{FakeNotifier, FakeStatusItem};
        use broscribe_platform::system::NotificationDelivery;

        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let transport =
            crate::test_support::FakeTransport::ok(serde_json::json!({ "answered": true }));
        let (tx, clicks) = futures::channel::mpsc::unbounded();
        let notifier = FakeNotifier::default();
        let tray = Rc::new(RefCell::new(FakeStatusItem::new(tx.clone())));
        let sources = cx.update(|cx| {
            let daemon = DaemonClient::detached(transport.clone(), cx);
            let notifications = NotificationHost::attach(
                daemon.clone(),
                Box::new(notifier.clone()),
                dir.path().into(),
                cx,
            );
            state.update(cx, |state, _| state.attach_notifications(&notifications));
            install_app_menu(Some(&state), |_, _| {}, cx);
            let agent = cx.new(|cx| AgentStarter::new(state.clone(), daemon.clone(), cx));
            let sources = StatusSources {
                state,
                daemon,
                notifications,
                agent,
            };
            install(
                Some(Box::new(SharedStatusItem(tray.clone()))),
                clicks,
                sources.clone(),
                None,
                cx,
            );
            sources
        });
        let ids = ["ask-z-synthetic", "ask-a-synthetic"];
        // One prompt is already on the tray. The other still awaits native delivery.
        for (id, delivery) in ids
            .into_iter()
            .zip([NotificationDelivery::Denied, NotificationDelivery::Pending])
        {
            *notifier.delivery.lock().unwrap() = Some(delivery);
            sources.daemon.update(cx, |daemon, cx| {
                daemon.connected = true;
                daemon.received(
                    Event::Notification(NotificationRequest {
                        notice: Some(broscribe_ipc::NoticeKind::MeetingDetected {
                            title: Some("Atlas".into()),
                            app: Some(format!("Synthetic meeting {id}")),
                        }),
                        id: id.into(),
                        title: "Meeting detected".into(),
                        body: format!("Atlas in Synthetic meeting {id} is using the microphone."),
                        actions: ["record", "ignore"]
                            .map(|action| NotificationButton {
                                id: action.into(),
                                label: action.into(),
                            })
                            .into(),
                        meeting_id: None,
                    }),
                    cx,
                );
            });
        }
        cx.run_until_parked();
        let prompts = || {
            tray.borrow()
                .menu
                .iter()
                .filter(|item| item.id.starts_with("prompt"))
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(tray.borrow().badge_count, 1);
        let titled = prompts();
        assert!(titled[0].title.contains("Atlas"));
        sources.state.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config.notifications.show_meeting_title = false;
            state.set_config(config, cx);
        });
        cx.run_until_parked();
        // Inspect the installed menu before any unrelated redraw or language change.
        let menu = prompts();
        assert!(menu.iter().all(|item| !item.title.contains("Atlas")));
        assert_eq!(tray.borrow().badge_count, 2);
        assert_eq!(notifier.actions.lock().unwrap().len(), 2);
        assert!(!notifier.act(ids[1], "__delivered"));
        assert_eq!(
            menu.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
            [
                "prompt-caption:ask-z-synthetic",
                "prompt:ask-z-synthetic:record",
                "prompt:ask-z-synthetic:ignore",
                "prompt-caption:ask-a-synthetic",
                "prompt:ask-a-synthetic:record",
                "prompt:ask-a-synthetic:ignore",
            ]
        );
        assert!(menu[0].title.contains("Synthetic meeting ask-z-synthetic"));
        assert!(!menu[0].enabled);
        for locale in [Locale::FrFr, Locale::PtBr, Locale::EnUs] {
            cx.update(|cx| i18n::apply_locale(locale, cx));
            cx.run_until_parked();
            let status = tray.borrow();
            assert_eq!(status.badge_count, 2);
            let prompt = |id: &str| &status.menu.iter().find(|item| item.id == id).unwrap().title;
            assert_eq!(
                prompt("prompt-caption:ask-z-synthetic"),
                &i18n::fmt_in(
                    locale,
                    Key::NotifyDetectedBody,
                    &[("meeting", "Synthetic meeting ask-z-synthetic")]
                )
            );
            assert_eq!(
                prompt("prompt:ask-z-synthetic:record"),
                i18n::t_in(locale, Key::TrayPromptRecord)
            );
        }
        assert!(transport.calls().is_empty());

        let record = cx.update(|cx| {
            let state =
                NativeMenuState::for_popup(sources.state.read(cx), MainMenuState::default(), cx);
            let recording = command_menus(&state, broscribe_platform::HostPlatform::Linux)
                .into_iter()
                .find(|group| group.name.as_ref() == "Recording")
                .unwrap();
            recording
                .items
                .into_iter()
                .find_map(|item| match item {
                    MenuItem::Action {
                        name,
                        action,
                        disabled: false,
                        ..
                    } if name.as_ref() == "Record Synthetic meeting ask-a-synthetic" => {
                        Some(action)
                    }
                    _ => None,
                })
                .expect("the Recording group offers the pending prompt by name")
        });
        assert!(tray.borrow().click("prompt:ask-z-synthetic:ignore"));
        cx.run_until_parked();
        cx.update(|cx| cx.dispatch_action(record.as_ref()));
        cx.run_until_parked();
        assert_eq!(
            transport.calls(),
            [
                Call::NotificationAction {
                    notification_id: ids[0].into(),
                    action: "ignore".into()
                },
                Call::NotificationAction {
                    notification_id: ids[1].into(),
                    action: "record".into()
                },
            ]
        );
        assert_eq!(tray.borrow().badge_count, 0);
        assert!(!tray.borrow().click("prompt:ask-a-synthetic:record"));
        tx.unbounded_send("prompt:ask-z-synthetic:record".into())
            .unwrap();
        cx.update(|cx| cx.dispatch_action(record.as_ref()));
        cx.run_until_parked();
        assert_eq!(transport.calls().len(), 2, "stale clicks cannot answer");
    }

    #[test]
    fn reading_size_steps_stop_at_the_ends_and_keep_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.app.open_at_login = Some(false);
        config.appearance.reading_size = ReadingSize::Larger;
        config.save(dir.path()).unwrap();

        let saved = change_reading_size(dir.path(), TextSizeChange::Larger).unwrap();
        assert_eq!(saved.appearance.reading_size, ReadingSize::Largest);
        let saved = change_reading_size(dir.path(), TextSizeChange::Larger).unwrap();
        assert_eq!(saved.appearance.reading_size, ReadingSize::Largest);
        assert_eq!(saved.app.open_at_login, Some(false));

        // Steps start from the saved file, not from a stale copy.
        change_reading_size(dir.path(), TextSizeChange::Standard).unwrap();
        change_reading_size(dir.path(), TextSizeChange::Smaller).unwrap();
        let saved = change_reading_size(dir.path(), TextSizeChange::Smaller).unwrap();
        assert_eq!(saved.appearance.reading_size, ReadingSize::Small);
        let loaded = Config::load(dir.path()).unwrap();
        assert_eq!(loaded.appearance.reading_size, ReadingSize::Small);
        assert_eq!(loaded.app.open_at_login, Some(false));
        assert!(loaded.revision() > config.revision());
    }

    /// The shortcuts dialog scrolls only text: its body is one text region
    /// that Tab reaches as a whole and the keys scroll, at both sizes (round
    /// 14: before, nothing in it was a Tab stop, so the keyboard could not
    /// scroll it, and its list scrolled inside its body).
    #[gpui::test]
    fn shortcuts_dialog_scrolls_only_text(cx: &mut TestAppContext) {
        let (_, visual) = crate::ui::kit::root_window(cx, 640., 420., |_, cx| {
            gpui::AppContext::new(cx, |_| Blank)
        });
        let handle = visual.update(|window, _| window.window_handle());
        visual.update(|_, cx| show_shortcuts(handle, cx));
        visual.run_until_parked();
        for size in [ReadingSize::Standard, ReadingSize::Largest] {
            crate::ui::kit::use_text_size(visual, size);
            assert!(crate::ui::kit::assert_text_region(
                visual,
                &format!("Shortcuts at {size:?}"),
                "shortcuts-dialog-body",
                "Keyboard shortcut list",
            ));
        }
    }

    #[gpui::test]
    fn meeting_shortcuts_show_a_scrollbar_at_largest(cx: &mut TestAppContext) {
        let (_, visual) = crate::ui::kit::root_window(cx, 1440., 900., |_, cx| {
            gpui::AppContext::new(cx, |_| Blank)
        });
        crate::ui::kit::use_text_size(visual, ReadingSize::Largest);
        let handle = visual.update(|window, _| window.window_handle());
        visual.update(|_, cx| show_meeting_shortcuts(handle, cx));
        visual.run_until_parked();
        let bounds = visual.debug_bounds("kit-dialog-text-scroll").unwrap();
        visual.update(|window, _| {
            let scale = window.scale_factor();
            let gutter = crate::ui::kit::LIST_SCROLLBAR_GUTTER.scale(scale);
            let edge = bounds.right().scale(scale);
            assert!(
                window.painted_quads().iter().any(|quad| {
                    quad.background
                        .as_solid()
                        .is_some_and(|colour| colour.a > 0.)
                        && quad.bounds.left() >= edge - gutter
                        && quad.bounds.left() <= edge + gutter
                        && quad.bounds.size.width <= gutter
                        && quad.bounds.size.height > gutter
                }),
                "the shortcut list shows a scroll thumb before scrolling"
            );
        });
    }

    /// Round 14, part 4 (K3): at Largest the shortcuts dialog cut the E and
    /// N keycaps at its right edge (a long label did not wrap and pushed
    /// them out), and each keycap was stretched to its row with its text at
    /// the top. At both sizes, in the capture's window and a narrow one,
    /// every keycap is whole inside the dialog's body and one line high.
    #[gpui::test]
    fn shortcuts_dialog_keycaps_fit_and_hold_one_line(cx: &mut TestAppContext) {
        use gpui::component::ActiveTheme as _;
        for (width, height) in [(1440., 900.), (640., 420.)] {
            let (_, visual) = crate::ui::kit::root_window(cx, width, height, |_, cx| {
                gpui::AppContext::new(cx, |_| Blank)
            });
            let handle = visual.update(|window, _| window.window_handle());
            visual.update(|_, cx| show_shortcuts(handle, cx));
            visual.run_until_parked();
            for size in [ReadingSize::Standard, ReadingSize::Largest] {
                crate::ui::kit::use_text_size(visual, size);
                visual.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    let keycap = cx.theme().tokens.muted;
                    let scale = window.scale_factor();
                    let rem = window.rem_size();
                    let keycaps = crate::ui::kit::painted_boxes(window, keycap.background);
                    // Keycaps scrolled out of the body are not painted.
                    assert!(
                        !keycaps.is_empty(),
                        "{size:?} {width}×{height}: the keycaps are painted"
                    );
                    for (b, mask) in keycaps {
                        // Only the keycaps in view: the body scrolls.
                        if b.origin.y.0 >= mask.origin.y.0 + mask.size.height.0
                            || b.origin.y.0 + b.size.height.0 <= mask.origin.y.0
                        {
                            continue;
                        }
                        assert!(
                            b.origin.x.0 >= mask.origin.x.0 - 0.5
                                && b.origin.x.0 + b.size.width.0
                                    <= mask.origin.x.0 + mask.size.width.0 + 0.5,
                            "{size:?} {width}×{height}: a keycap at {b:?} is cut by {mask:?}"
                        );
                        assert!(
                            b.size.height.0 / scale <= f32::from(rem) * 1.25,
                            "{size:?} {width}×{height}: a keycap {b:?} is stretched past one line"
                        );
                    }
                });
            }
        }
    }

    /// Round 15, council (Fable #4): the shortcuts listed a command once
    /// per key ("Generate summary" with Enter, then again with Ctrl+Enter;
    /// "Larger text", "Find next", "Find previous" and "Redo" too), so one
    /// command read as two. Every command is one row in its group, with
    /// all its keys; and the list's text stands clear of the region's ring.
    #[gpui::test]
    fn r15_each_shortcut_command_is_one_row_with_all_its_keys(cx: &mut TestAppContext) {
        let (_, visual) = crate::ui::kit::root_window(cx, 1440., 900., |_, cx| {
            gpui::AppContext::new(cx, |_| Blank)
        });
        let handle = visual.update(|window, _| window.window_handle());
        visual.update(|_, cx| show_shortcuts(handle, cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let mut group = String::new();
            let mut seen = std::collections::BTreeSet::new();
            let mut rows = 0;
            for node in &tree.nodes {
                let Some(id) = node.element_id.as_deref() else {
                    continue;
                };
                if id.starts_with("shortcut-group-") {
                    group = node.name.clone();
                } else if id.starts_with("shortcut-") && node.role == "Label" {
                    rows += 1;
                    assert!(
                        seen.insert((group.clone(), node.name.clone())),
                        "{group}: {:?} is listed twice",
                        node.name
                    );
                }
            }
            assert!(rows > 20, "the list is drawn: {rows} rows");
        });
        let list = visual
            .debug_bounds("shortcuts-list")
            .expect("the list is drawn");
        let first = visual
            .debug_bounds("shortcut-group-0")
            .expect("the first group's heading is drawn");
        assert!(
            first.left() - list.left() >= gpui::px(4.),
            "the text stands clear of the region's edge: {first:?} in {list:?}"
        );
    }

    struct Blank;
    impl Render for Blank {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    fn state(cx: &mut TestAppContext, dir: &Path) -> Entity<AppState> {
        cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    crate::test_support::test_paths(dir),
                    Config::default(),
                    Library::open(dir.join("lib")).unwrap(),
                    dir.join("no-such-cli"),
                ),
                cx,
            )
        })
    }

    #[test]
    fn dock_menu_publishes_only_when_recording_actions_change() {
        use broscribe_platform::fakes::FakeJumpList;
        let mut menu = DockMenu::default();
        let jump = FakeJumpList::default();
        for state in [
            DockRecording::Unavailable,
            DockRecording::Unavailable,
            DockRecording::Idle(1),
            DockRecording::Idle(1),
            DockRecording::Active(2),
            DockRecording::Active(2),
            DockRecording::Idle(3),
        ] {
            if let Some(items) = menu.update(Locale::EnUs, state) {
                jump.replace(&items).unwrap();
            }
        }
        let lists = jump.0.lock().unwrap();
        let commands = |at: usize| {
            lists[at]
                .iter()
                .map(|item| item.command)
                .collect::<Vec<_>>()
        };
        let routes = [DockCommand::ShowRecordingControls, DockCommand::ReviewQueue];
        assert_eq!(lists.len(), 4);
        assert_eq!(commands(0), routes);
        assert_eq!(
            commands(1),
            [vec![DockCommand::StartRecording(1)], routes.to_vec()].concat()
        );
        assert_eq!(
            commands(2),
            [vec![DockCommand::StopRecording(2)], routes.to_vec()].concat()
        );
        assert_eq!(
            commands(3),
            [vec![DockCommand::StartRecording(3)], routes.to_vec()].concat()
        );
    }

    #[gpui::test]
    fn hidden_menu_bar_item_leaves_dock_recovery_and_returns_for_an_ask(cx: &mut TestAppContext) {
        use broscribe_platform::ActivationPolicy;
        use broscribe_platform::fakes::{
            ActivationCall, FakeActivation, FakeNotifier, FakeStatusItem,
        };
        use broscribe_platform::system::NotificationDelivery;
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let activation = Rc::new(FakeActivation::new());
        let created = Rc::new(std::cell::Cell::new(0));
        let transport = crate::test_support::FakeTransport::no_calls();
        let (daemon, _) = cx.update(|cx| {
            crate::ui::windows::install_presence(true, false, activation.clone(), cx);
            let daemon = DaemonClient::detached(transport, cx);
            let notifier = FakeNotifier::default();
            *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
            let notifications =
                NotificationHost::attach(daemon.clone(), Box::new(notifier), dir.path().into(), cx);
            let agent = cx.new(|cx| AgentStarter::new(state.clone(), daemon.clone(), cx));
            let (tx, clicks) = futures::channel::mpsc::unbounded();
            install(
                Some(Box::new(FakeStatusItem::new(tx.clone()))),
                clicks,
                StatusSources {
                    state: state.clone(),
                    daemon: daemon.clone(),
                    notifications: notifications.clone(),
                    agent,
                },
                Some(Box::new({
                    let created = created.clone();
                    move || {
                        created.set(created.get() + 1);
                        Ok(Box::new(FakeStatusItem::new(tx.clone())))
                    }
                })),
                cx,
            );
            (daemon, notifications)
        });
        let set = |on: bool, cx: &mut TestAppContext| {
            state.update(cx, |state, cx| {
                let (config, ()) = Config::update(&state.paths().data_dir, |config| {
                    config.app.show_status_item = Some(on);
                    Ok(())
                })
                .unwrap();
                state.set_config(config, cx);
            });
            cx.run_until_parked();
        };
        assert!(!cx.update(|cx| status_item_hidden(cx)));
        set(false, cx);
        assert!(cx.update(|cx| status_item_hidden(cx)));
        cx.update(crate::ui::windows::settle_presence);
        assert_eq!(
            activation.calls(),
            [
                ActivationCall::Policy(ActivationPolicy::Accessory),
                ActivationCall::Policy(ActivationPolicy::Regular),
            ]
        );

        daemon.update(cx, |daemon, cx| {
            daemon.received(
                broscribe_ipc::Event::Notification(synthetic_prompt("ask-synthetic")),
                cx,
            )
        });
        cx.run_until_parked();
        assert!(!cx.update(|cx| status_item_hidden(cx)));
        daemon.update(cx, |daemon, cx| {
            daemon.received(
                broscribe_ipc::Event::NotificationDismissed {
                    id: "ask-synthetic".into(),
                },
                cx,
            )
        });
        cx.run_until_parked();
        assert!(cx.update(|cx| status_item_hidden(cx)));

        set(true, cx);
        assert!(!cx.update(|cx| status_item_hidden(cx)));
        assert_eq!(created.get(), 2);
        assert_eq!(
            activation.calls().last(),
            Some(&ActivationCall::Policy(ActivationPolicy::Accessory))
        );
    }

    type MenuTitles = (String, Vec<(String, bool)>);

    fn menu_titles(menus: &[gpui::OwnedMenu]) -> Vec<MenuTitles> {
        menus
            .iter()
            .map(|menu| {
                let items = menu
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        OwnedMenuItem::Action { name, disabled, .. } => {
                            Some((name.clone(), *disabled))
                        }
                        _ => None,
                    })
                    .collect();
                (menu.name.to_string(), items)
            })
            .collect()
    }

    fn assert_english_menu_order(menus: &[MenuTitles]) {
        let names: Vec<&str> = menus.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "BroScribe",
                "File",
                "Edit",
                "View",
                "Go",
                "Meeting",
                "Recording",
                "Window",
                "Help"
            ]
        );
    }

    #[gpui::test]
    fn shortcuts_and_menus_reach_the_shell_and_follow_the_reading_size(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let commands = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let commands = commands.clone();
            install_app_menu(
                Some(&state),
                move |command, _| commands.borrow_mut().push(command),
                cx,
            )
        });
        let menus = menu_titles(&cx.update(|cx| cx.get_menus()).unwrap());
        assert_english_menu_order(&menus);
        assert!(
            menus
                .iter()
                .find(|(name, _)| name == "Recording")
                .unwrap()
                .1
                .contains(&("Add Note".into(), true))
        );
        cx.update(|cx| {
            for host in [
                broscribe_platform::HostPlatform::MacOs,
                broscribe_platform::HostPlatform::Linux,
                broscribe_platform::HostPlatform::Windows,
            ] {
                assert!(
                    shortcut_rows(host, cx)
                        .iter()
                        .any(|(group, label, _)| group == "Recording" && *label == "Add note")
                );
            }
        });
        let view = &menus.iter().find(|(name, _)| name == "View").unwrap().1[1..4];
        assert_eq!(
            view,
            &[
                ("Larger Text".to_owned(), false),
                ("Smaller Text".to_owned(), false),
                ("Standard Text Size".to_owned(), true),
            ]
        );

        let window = cx.add_window(|_, _| Blank);
        window
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.simulate_keystrokes(
            window.into(),
            "secondary-, secondary-= secondary-- secondary-0 secondary-q",
        );
        assert_eq!(
            *commands.borrow(),
            [
                AppCommand::Settings,
                AppCommand::TextSize(TextSizeChange::Larger),
                AppCommand::TextSize(TextSizeChange::Smaller),
                AppCommand::TextSize(TextSizeChange::Standard),
                AppCommand::Quit,
            ]
        );

        // A saved size at the largest step disables only Larger Text.
        cx.update(|cx| apply_text_size(&state, TextSizeChange::Standard, cx));
        cx.run_until_parked();
        for _ in 0..4 {
            cx.update(|cx| apply_text_size(&state, TextSizeChange::Larger, cx));
            cx.run_until_parked();
        }
        state.read_with(cx, |state, _| {
            assert_eq!(state.config().appearance.reading_size, ReadingSize::Largest)
        });
        let menus = menu_titles(&cx.update(|cx| cx.get_menus()).unwrap());
        assert_eq!(
            menus.iter().find(|(name, _)| name == "View").unwrap().1[1..4],
            [
                ("Larger Text".to_owned(), true),
                ("Smaller Text".to_owned(), false),
                ("Standard Text Size".to_owned(), false),
            ]
        );

        // Close Window closes the focused window; nothing else is asked.
        cx.simulate_keystrokes(window.into(), "secondary-w");
        assert!(cx.update(|cx| cx.windows().is_empty()));
        assert_eq!(commands.borrow().len(), 5);
    }

    /// SHL-53: Minimize (⌘M, Ctrl+M) minimizes the window in front unless
    /// it can't be minimized (About, the recording controls).
    #[gpui::test]
    fn minimize_skips_windows_that_cannot_be_minimized(cx: &mut TestAppContext) {
        cx.update(|cx| install_app_menu(None, |_, _| {}, cx));
        for minimizable in [true, false] {
            let window = cx
                .update(|cx| {
                    cx.open_window_sync(
                        gpui::WindowOptions {
                            is_minimizable: minimizable,
                            ..Default::default()
                        },
                        |_, cx| cx.new(|_| Blank),
                    )
                })
                .unwrap();
            window
                .update(cx, |_, window, _| window.activate_window())
                .unwrap();
            cx.simulate_keystrokes(window.into(), "secondary-m");
            cx.run_until_parked();
            assert_eq!(
                cx.window_requests(window.into()).minimizes,
                usize::from(minimizable),
                "minimizable: {minimizable}"
            );
        }
    }

    #[gpui::test]
    fn startup_variant_preserves_menus_and_disables_unavailable_actions(cx: &mut TestAppContext) {
        cx.update(|cx| install_app_menu(None, |_, _| {}, cx));
        let menus = menu_titles(&cx.update(|cx| cx.get_menus()).unwrap());
        assert_english_menu_order(&menus);
        assert!(menus[0].1.contains(&("Settings…".into(), true)));
        assert!(menus[0].1.contains(&("Quit BroScribe".into(), false)));
        for index in [3, 4, 5, 6] {
            assert!(menus[index].1.iter().all(|(_, disabled)| *disabled));
        }
        assert!(
            menus[7]
                .1
                .contains(&("Show Recording Controls".into(), true))
        );

        let dir = tempfile::tempdir().unwrap();
        let window = cx.update(|cx| {
            gpui::init(cx);
            crate::ui::open_maintenance_window(dir.path().into(), cx).unwrap()
        });
        window
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        let menus = menu_titles(&cx.update(|cx| cx.get_menus()).unwrap());
        assert!(menus[1].1.contains(&("Close".into(), false)));
        assert!(menus[7].1.contains(&("Minimize".into(), false)));
        assert!(menus[7].1.contains(&("Zoom".into(), false)));
    }

    #[gpui::test]
    fn native_app_menu_relabels_live_on_locale_change_without_duplicate_actions(
        cx: &mut TestAppContext,
    ) {
        use crate::views::meeting::{MeetingEditKind, MeetingEditMenuStep, MeetingMenuState};
        use std::cell::Cell;
        use std::rc::Rc;

        let dir = tempfile::tempdir().unwrap();
        let app = state(cx, dir.path());
        let about_count = Rc::new(Cell::new(0usize));
        let main = cx.add_window(|_, _| Blank);
        let mut meeting = MeetingMenuState::transcribing_for_test();
        meeting.undo = Some(MeetingEditMenuStep {
            id: 1,
            kind: MeetingEditKind::Rename,
        });
        main.update(cx, |_, window, cx| {
            window.activate_window();
            let id = window.window_handle().window_id();
            let count = about_count.clone();
            install_app_menu(
                Some(&app),
                move |command, _| {
                    if matches!(command, AppCommand::About) {
                        count.set(count.get() + 1);
                    }
                },
                cx,
            );
            publish_meeting_menu(id, &app, meeting, cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| i18n::apply_locale(Locale::FrFr, cx));
        cx.run_until_parked();

        let menus = cx.update(|cx| cx.get_menus()).unwrap();
        let top_names: Vec<_> = menus.iter().map(|menu| menu.name.as_str()).collect();
        assert_eq!(
            top_names,
            [
                "BroScribe",
                "Fichier",
                "Édition",
                "Présentation",
                "Aller",
                "Réunion",
                "Enregistrement",
                "Window",
                "Aide",
            ]
        );
        let item_names = |menu_name: &str| -> Vec<String> {
            menus
                .iter()
                .find(|menu| menu.name == menu_name)
                .unwrap()
                .items
                .iter()
                .filter_map(|item| match item {
                    OwnedMenuItem::Action { name, .. } => Some(name.clone()),
                    _ => None,
                })
                .collect()
        };
        assert!(item_names("BroScribe").contains(&"Réglages…".to_owned()));
        let window_items = item_names("Window");
        assert!(
            window_items.contains(&"Réduire".to_owned()),
            "{window_items:?}"
        );
        assert!(
            window_items.contains(&"Tout ramener au premier plan".to_owned()),
            "{window_items:?}"
        );
        let edit_items = item_names("Édition");
        assert!(
            edit_items.contains(&"Annuler\u{00a0}: Renommer".to_owned()),
            "{edit_items:?}"
        );

        cx.update(|cx| cx.dispatch_action(&ShowAbout));
        cx.run_until_parked();
        assert_eq!(about_count.get(), 1);
    }

    #[gpui::test]
    fn tray_and_dock_menus_relabel_live_on_locale_change(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::{FakeJumpList, FakeNotifier, FakeStatusItem};

        let dir = tempfile::tempdir().unwrap();
        let app = state(cx, dir.path());
        let (tx, clicks) = futures::channel::mpsc::unbounded();
        let status = Rc::new(RefCell::new(FakeStatusItem::new(tx)));
        let jump = FakeJumpList::default();
        let daemon = cx.update(|cx| {
            DaemonClient::detached(crate::test_support::FakeTransport::no_calls(), cx)
        });
        daemon.update(cx, |daemon, cx| {
            daemon.connected = true;
            cx.notify();
        });
        cx.update(|cx| {
            let notifications = NotificationHost::attach(
                daemon.clone(),
                Box::new(FakeNotifier::default()),
                dir.path().into(),
                cx,
            );
            let agent = cx.new(|cx| AgentStarter::new(app.clone(), daemon.clone(), cx));
            install(
                Some(Box::new(SharedStatusItem(status.clone()))),
                clicks,
                StatusSources {
                    state: app,
                    daemon: daemon.clone(),
                    notifications,
                    agent,
                },
                None,
                cx,
            );
            install_dock_menu(false, Some(Box::new(jump.clone())), &daemon, cx);
        });
        cx.run_until_parked();

        cx.update(|cx| i18n::apply_locale(Locale::FrFr, cx));
        cx.run_until_parked();

        let tray_titles: Vec<_> = status
            .borrow()
            .menu
            .iter()
            .map(|item| item.title.clone())
            .collect();
        for expected in [
            "Ouvrir BroScribe",
            "Démarrer l’enregistrement",
            "Réglages",
            "Quitter BroScribe",
        ] {
            assert!(
                tray_titles.iter().any(|title| title == expected),
                "missing French tray item {expected:?} in {tray_titles:?}"
            );
        }
        let dock_labels: Vec<_> = jump
            .0
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .iter()
            .map(|item| item.label)
            .collect();
        assert_eq!(
            dock_labels,
            [
                "Démarrer l’enregistrement",
                "Ouvrir les contrôles d’enregistrement",
                "Révision",
            ]
        );
    }

    #[gpui::test]
    fn shortcuts_dialog_and_menu_refusals_relabel_live_in_french(cx: &mut TestAppContext) {
        use broscribe_platform::HostPlatform;
        use broscribe_platform::fakes::{FakeMicCapture, FakeSystemInfo};
        use std::sync::Arc;

        let (_, visual) = crate::ui::kit::root_window(cx, 640., 420., |_, cx| {
            gpui::AppContext::new(cx, |_| Blank)
        });
        let handle = visual.update(|window, _| window.window_handle());
        visual.update(|_, cx| i18n::apply_locale(Locale::FrFr, cx));
        visual.update(|_, cx| show_shortcuts(handle, cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("shortcuts-title")).1,
                "Raccourcis clavier"
            );
            assert_eq!(tree.read(tree.find("shortcuts-close")).1, "Fermer");
            assert!(!tree.nodes.iter().any(|node| node.name == "Close"));
            let rows = shortcut_rows(HostPlatform::MacOs, cx);
            assert!(rows.iter().any(|(group, _, _)| group == "Fenêtre"));
            assert!(!rows.iter().any(|(group, _, _)| group == "Window"));
        });
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();

        visual.update(|_, cx| show_meeting_shortcuts(handle, cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("shortcuts-title")).1,
                "Raccourcis clavier d’une réunion"
            );
            assert_eq!(tree.read(tree.find("meeting-shortcuts-close")).1, "Fermer");
            assert!(!tree.nodes.iter().any(|node| node.name == "Close"));
        });

        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config
            .setup
            .completed_steps
            .push(crate::views::setup::ASSISTANT_DONE.into());
        let app = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    crate::test_support::test_paths(dir.path()),
                    config,
                    Library::open(dir.path().join("lib")).unwrap(),
                    dir.path().join("no-such-cli"),
                ),
                cx,
            )
        });
        crate::test_support::open_meetings(&app, cx);
        let deps = crate::views::setup::SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        let main_handle = cx
            .update(|cx| {
                i18n::apply_locale(Locale::EnUs, cx);
                crate::ui::theme::init(cx);
                crate::ui::open_main_window(&app, &deps, cx)
            })
            .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(show_menu_refusal(
                main_handle.into(),
                Key::NoticeMenuRefusalViewChanged,
                cx,
            ));
        });
        let mut main_visual = gpui::VisualTestContext::from_window(main_handle.into(), cx);
        main_visual.run_until_parked();
        main_visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let notice = &tree.read(tree.find("command-notice")).1;
            assert!(
                notice.contains("Menu command unavailable.")
                    && notice.contains("The view changed."),
                "{notice}"
            );
        });
        main_visual.update(|_, cx| i18n::apply_locale(Locale::FrFr, cx));
        main_visual.run_until_parked();
        main_visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let notice = &tree.read(tree.find("command-notice")).1;
            assert!(
                notice.contains("Commande du menu indisponible.")
                    && notice.contains(
                        "La vue a changé. Rouvrez le menu pour voir les commandes actuelles."
                    ),
                "{notice}"
            );
        });
    }

    #[gpui::test]
    fn native_menu_refresh_coalesces_bursts_in_one_turn(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let app = state(cx, dir.path());
        let main = cx.add_window(|_, _| Blank);
        let window_id = gpui::AnyWindowHandle::from(main).window_id();
        main.update(cx, |_, window, cx| {
            window.activate_window();
            install_app_menu(Some(&app), |_, _| {}, cx);
        })
        .unwrap();
        cx.run_until_parked();
        let before = cx.update(|cx| cx.global::<InstalledMenus>().refreshes);

        cx.update(|cx| {
            for _ in 0..5 {
                window_activation_changed(cx);
                publish_main_menu(window_id, MainMenuState::default(), cx);
            }
        });
        cx.run_until_parked();
        let after = cx.update(|cx| cx.global::<InstalledMenus>().refreshes);
        assert_eq!(
            after - before,
            1,
            "multiple triggers in one turn must coalesce into one native menu refresh"
        );
    }

    #[gpui::test]
    fn tray_skips_transcript_only_updates_and_retries_after_apply_failure(cx: &mut TestAppContext) {
        use broscribe_ipc::{DaemonState, Event, LiveSegment, LiveSpeaker, Track};
        use broscribe_platform::fakes::{FakeNotifier, FakeStatusItem};

        let dir = tempfile::tempdir().unwrap();
        let app = state(cx, dir.path());
        let daemon = cx.update(|cx| DaemonClient::detached(unreachable_transport(), cx));
        let agent = cx.new(|cx| AgentStarter::new(app.clone(), daemon.clone(), cx));
        let notifications = cx.update(|cx| {
            NotificationHost::attach(
                daemon.clone(),
                Box::new(FakeNotifier::default()),
                dir.path().to_path_buf(),
                cx,
            )
        });
        let (send, clicks) = futures::channel::mpsc::unbounded();
        let item = FakeStatusItem::new(send);
        let builds = |cx: &mut TestAppContext| {
            cx.update(|cx| cx.global::<TaskbarStatus>().0.borrow().builds)
        };
        cx.update(|cx| {
            install(
                Some(Box::new(item)),
                clicks,
                StatusSources {
                    state: app.clone(),
                    daemon: daemon.clone(),
                    notifications: notifications.clone(),
                    agent: agent.clone(),
                },
                None,
                cx,
            );
        });
        cx.run_until_parked();

        let rec = |status| {
            let state: DaemonState = serde_json::from_value(serde_json::json!({
                "pid": 42,
                "version": "test",
                "protocol": broscribe_ipc::PROTOCOL_VERSION,
                "library": "/synthetic/library",
                "recording": {
                    "session_id": "s-tray",
                    "status": status,
                    "started_at": "2026-11-23T09:00:00Z",
                    "elapsed_s": 1.0,
                    "title": "Synthetic sync",
                    "health": { "tracks": [] }
                },
                "jobs": { "running": null, "waiting": 0, "deferred": 0 },
                "preview": { "state": "off" }
            }))
            .unwrap();
            Event::State(Box::new(state))
        };
        let transcript = |seq| Event::LiveTranscript {
            session_id: "s-tray".into(),
            segment: LiveSegment {
                track: Track::Mic,
                start_s: seq as f64,
                end_s: seq as f64 + 1.0,
                text: format!("word {seq}"),
                speaker: LiveSpeaker::Me,
                words: Vec::new(),
            },
        };

        // Start recording -> tray builds once.
        daemon.update(cx, |d, cx| d.received(rec(RecordingStatus::Recording), cx));
        cx.run_until_parked();
        let after_start = builds(cx);

        // Transcript-only updates must NOT rebuild the tray presentation.
        for seq in 1..=5 {
            daemon.update(cx, |d, cx| d.received(transcript(seq), cx));
            cx.run_until_parked();
        }
        assert_eq!(builds(cx), after_start);

        // Pause + transcript in one flush -> tray rebuilds once.
        daemon.update(cx, |d, cx| {
            d.received(rec(RecordingStatus::Paused), cx);
            d.received(transcript(6), cx);
        });
        cx.run_until_parked();
        assert_eq!(builds(cx), after_start + 1);

        // A previously failed apply (shown == None) still retries on the next daemon notify.
        cx.update(|cx| {
            cx.global::<TaskbarStatus>().0.borrow_mut().shown = None;
        });
        daemon.update(cx, |d, cx| d.received(transcript(7), cx));
        cx.run_until_parked();
        assert_eq!(builds(cx), after_start + 2);
    }
}
