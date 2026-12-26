//! `broscribe-app`: wires the native platform into the GPUI app.
//!
//! GPUI owns the main loop. The status item is created inside the launch
//! callback, on that loop; its clicks arrive through a channel drained on the
//! foreground executor. The native menu bar and shortcuts are GPUI actions on
//! the same loop. `cx.quit()` never returns from `run` (AppKit exits inside
//! `terminate:`), so everything that must happen at exit is in
//! `cx.on_app_quit`. The recording agent owns capture. The guarded Quit
//! command can ask it to stop and save the session the person confirmed.
//!
//! A launch that cannot start (unreadable settings, unusable library or data
//! folder, no CLI) shows a startup error window and then exits with a
//! failure status; stderr alone is invisible to an app opened from the
//! Finder.
//!
//! A second launch on the same data folder hands over to the running app
//! through the app's own single-instance channel, which brings its main
//! window forward (`Shell::show(None)`); when that fails it shows where the
//! running app is ("BroScribe is already running") and exits.

use std::cell::RefCell;
use std::process::ExitCode;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use crate::daemon::{DaemonClient, DaemonEvent};
use crate::launch::{self, AgentStarter, Args, Prepared, StartupFailure};
use crate::menu::{self, AppCommand, StatusSources};
use crate::notify::{NotificationEvent, NotificationHost};
use crate::state::{AppState, AppStateInit, Route};
use crate::ui;
use crate::ui::windows;
use crate::ui_state;
use crate::views::about;
use crate::views::panel::{self, PanelReason, PanelWindow};
use crate::views::people;
use crate::views::setup::{self, SetupDeps, SetupRuns};
use broscribe_platform::about::Packaging;
use broscribe_platform::overlay::RecordingOverlay;
use broscribe_platform::shell::DockCommand;
use broscribe_platform::{HandoffReceiver, HandoffRequest, StatusIconPlace};
use broscribe_platform_native::NativePlatform;
use clap::Parser as _;
use futures::channel::mpsc;
use gpui::component::Root;
use gpui::{App, AppContext as _, Entity, WindowHandle};

/// What the menu-bar item, the menu bar and the Dock's reopen act on.
struct Shell {
    owner: Weak<RefCell<Option<Shell>>>,
    state: Entity<AppState>,
    deps: SetupDeps,
    window: Option<WindowHandle<Root>>,
    panel: Option<PanelWindow>,
    about: Option<WindowHandle<Root>>,
    /// Presents the recording panel without activating the app (design §4).
    overlay: Rc<dyn RecordingOverlay>,
    daemon: Entity<DaemonClient>,
    notifications: Entity<NotificationHost>,
    agent: Entity<AgentStarter>,
    quit_prompt: Rc<std::cell::Cell<bool>>,
    panel_after_quit: Option<PanelReason>,
    pending_dock_recording: Option<(DockCommand, bool)>,
    _update_checks: gpui::Task<()>,
}

impl Shell {
    fn app_command(&mut self, command: AppCommand, cx: &mut App) {
        match command {
            AppCommand::Quit => self.request_quit(Self::try_finish_quit, cx),
            AppCommand::TextSize(change) => menu::apply_text_size(&self.state, change, cx),
            AppCommand::About => self.show_about(cx),
            AppCommand::Diagnostics | AppCommand::Licences => {
                self.show_about(cx);
                if let Some(window) = self.about {
                    about::help_destination(window, command == AppCommand::Diagnostics, cx);
                }
            }
            AppCommand::OpenMain => self.show(None, cx),
            AppCommand::Search
            | AppCommand::Import { .. }
            | AppCommand::Today
            | AppCommand::Library
            | AppCommand::ReviewQueue
            | AppCommand::ActionItems
            | AppCommand::People
            | AppCommand::Live
            | AppCommand::Dictation
            | AppCommand::Activity => {
                self.show(None, cx);
                if let Some(window) = self.window {
                    ui::main_window_command(window, command, cx);
                }
            }
            AppCommand::Shortcuts => {
                self.show(None, cx);
                if let Some(window) = self.window {
                    menu::show_shortcuts(window.into(), cx);
                }
            }
            AppCommand::Settings => self.show_settings(None, cx),
            AppCommand::RecordingControls => self.show_panel(PanelReason::Command, cx),
            AppCommand::RecordingControlsLayout(layout) => {
                self.show_panel_in(PanelReason::Command, layout, cx)
            }
            AppCommand::RecordingControlsFromStatus => self.show_panel(PanelReason::Explicit, cx),
            AppCommand::Setup => {
                if let Err(error) = ui::show_setup_window(&self.state, &self.deps, cx) {
                    tracing::error!(%error, "cannot open the setup assistant");
                }
            }
            AppCommand::UpdatesFromStatus if menu::update_waiting(cx) => self.show(None, cx),
            AppCommand::Updates | AppCommand::UpdatesFromStatus => {
                ui::show_main_window(&mut self.window, &self.state, &self.deps, cx);
                self.sync_taskbar(cx);
                if let Err(error) = ui::settings_window::show_updates(&self.state, &self.deps, cx) {
                    tracing::error!(%error, "cannot open Updates");
                }
            }
            AppCommand::Record(action) => self.recording_command(action, cx),
            AppCommand::MenuRefused(reason) => self.menu_refused(reason, cx),
            AppCommand::StartAgent => self.start_agent(cx),
            AppCommand::CopyAgentRecovery => self
                .agent
                .update(cx, |agent, cx| agent.copy_recovery_details(cx)),
        }
    }

    fn dock_command(&mut self, command: DockCommand, cold_launch: bool, cx: &mut App) {
        let action = match command {
            DockCommand::ReviewQueue => AppCommand::ReviewQueue,
            DockCommand::ShowRecordingControls => AppCommand::RecordingControlsFromStatus,
            DockCommand::RefreshRecordingMenu => {
                AppCommand::MenuRefused(crate::i18n::Key::NoticeMenuRefusalRecordingChanged)
            }
            DockCommand::StartRecording(_) | DockCommand::StopRecording(_) => {
                let daemon = self.daemon.read(cx);
                if daemon.is_connecting() && !daemon.connected {
                    self.pending_dock_recording = Some((command, cold_launch));
                    return;
                }
                menu::dock_recording_command(command, daemon, cold_launch).map_or(
                    AppCommand::MenuRefused(crate::i18n::Key::NoticeMenuRefusalRecordingChanged),
                    AppCommand::Record,
                )
            }
        };
        self.app_command(action, cx);
    }

    fn menu_refused(&mut self, reason: crate::i18n::Key, cx: &mut App) {
        if self.panel.as_ref().is_some_and(|panel| {
            panel.handle.is_active(cx) == Some(true) && panel.show_menu_refusal(reason, cx)
        }) {
            return;
        }
        if let Some(main) = self.window
            && menu::show_menu_refusal(main.into(), reason, cx)
        {
            let _ = main.update(cx, |_, window, cx| {
                if !window.is_window_active() {
                    cx.activate(true);
                    window.activate_window();
                }
            });
            return;
        }
        self.show_panel(PanelReason::Command, cx);
        if !self
            .panel
            .as_ref()
            .is_some_and(|panel| panel.show_menu_refusal(reason, cx))
        {
            self.notifications.update(cx, |host, cx| {
                host.post_menu_refusal(reason, cx);
            });
        }
    }

    fn request_quit(&mut self, finish: fn(&mut App) -> bool, cx: &mut App) {
        if self.quit_prompt.get()
            || !ui::settings_window::prepare_to_quit(
                |_, cx| cx.defer(|cx| cx.dispatch_action(&menu::QuitApp)),
                cx,
            )
            || !people::prepare_to_quit(|cx| cx.dispatch_action(&menu::QuitApp), cx)
            || !panel::prepare_to_quit(|cx| cx.dispatch_action(&menu::QuitApp), cx)
        {
            return;
        }
        if let Some(id) = crate::views::meeting::pending_notes(cx) {
            // Keep an open dialog on its original meeting. Prompt the user to
            // finish it before navigating to a draft in a different meeting.
            if let Some(main) = self.window
                && main
                    .update(cx, |_, window, cx| {
                        crate::views::meeting::notes_exit_blocked(window, cx)
                    })
                    .unwrap_or(false)
            {
                return;
            }
            self.state.update(cx, |state, _| state.review_notes(&id));
            self.show(Some(Route::meeting(id.clone())), cx);
            if let Some(main) = self.window {
                cx.defer(move |cx| {
                    let _ = main.update(cx, |_, window, cx| {
                        crate::views::meeting::confirm_pending_notes(id, window, cx)
                    });
                });
            }
            return;
        }
        let library_switch = ui::settings_window::hold_library_switch_for_quit(cx);
        if library_switch.is_none() && ui::settings_window::library_switch_blocks_quit(cx) {
            let _ = ui::settings_window::prepare_to_quit(
                |_, cx| cx.defer(|cx| cx.dispatch_action(&menu::QuitApp)),
                cx,
            );
            return;
        }
        if self.daemon.read(cx).panel.recording.is_none() && library_switch.is_none() {
            finish(cx);
            return;
        }
        self.show(None, cx);
        if let Some(window) = self.window {
            if let Some(panel) = self.panel.take() {
                self.panel_after_quit = panel.reopen_reason(cx);
                // Closing notifies the shell's window observer synchronously.
                cx.defer(move |cx| {
                    let _ =
                        gpui::AnyWindowHandle::from(panel.handle).update(cx, |_, window, cx| {
                            windows::close_window_checked(window, cx);
                        });
                    let _ = window.update(cx, |_, window, _| window.activate_window());
                });
            }
            let owner = self.owner.clone();
            windows::confirm_quit(
                window,
                library_switch,
                self.daemon.clone(),
                self.quit_prompt.clone(),
                move |accepted, cx| {
                    if accepted && finish(cx) {
                        return true;
                    }
                    if let Some(owner) = owner.upgrade()
                        && let Some(shell) = owner.borrow_mut().as_mut()
                        && let Some(reason) = shell.panel_after_quit.take()
                    {
                        shell.show_panel(reason, cx);
                    }
                    false
                },
                cx,
            );
        } else if let Some(switch) = library_switch {
            switch.resume(cx);
        }
    }

    fn try_finish_quit(cx: &mut App) -> bool {
        if crate::views::meeting::pending_notes(cx).is_some() {
            cx.defer(|cx| cx.dispatch_action(&menu::QuitApp));
            return false;
        }
        if ui::settings_window::prepare_to_quit(
            |_, cx| cx.defer(|cx| cx.dispatch_action(&menu::QuitApp)),
            cx,
        ) && people::prepare_to_quit(|cx| cx.dispatch_action(&menu::QuitApp), cx)
            && panel::prepare_to_quit(|cx| cx.dispatch_action(&menu::QuitApp), cx)
        {
            cx.quit();
            return true;
        }
        false
    }

    fn show(&mut self, route: Option<Route>, cx: &mut App) {
        ui::show_main_window(&mut self.window, &self.state, &self.deps, cx);
        ui::theme::wake_display_accessibility(cx);
        self.sync_taskbar(cx);
        if let Some(route) = route
            && !ui::settings_window::navigate_route(route.clone(), cx)
        {
            self.state.update(cx, |state, cx| state.navigate(route, cx));
        }
    }

    fn show_settings(&mut self, page: Option<crate::state::SettingsPage>, cx: &mut App) {
        ui::show_main_window(&mut self.window, &self.state, &self.deps, cx);
        ui::theme::wake_display_accessibility(cx);
        self.sync_taskbar(cx);
        if let Err(error) = ui::settings_window::show(&self.state, &self.deps, page, cx) {
            tracing::error!(%error, "cannot open Settings");
        }
    }

    fn recording_command(&mut self, command: menu::RecordingCommand, cx: &mut App) {
        use menu::RecordingCommand;
        if !command.is_current(self.daemon.read(cx), cx) {
            self.menu_refused(crate::i18n::Key::NoticeMenuRefusalRecordingChanged, cx);
            return;
        }
        if let RecordingCommand::Note(target) = &command {
            self.show_panel(PanelReason::Command, cx);
            if let Some(panel) = &self.panel {
                panel.focus_note(&target.session_id, cx);
            }
            return;
        }
        if let RecordingCommand::Bookmark(target) = &command
            && let Some(panel) = &self.panel
            && panel
                .handle
                .update(cx, |_, window, cx| {
                    panel
                        .panel
                        .update(cx, |panel, cx| {
                            panel.bookmark(&target.session_id, window, cx)
                        })
                        .is_ok()
                })
                .unwrap_or(false)
        {
            return;
        }
        if let Some(call) = command.call() {
            self.daemon.update(cx, |daemon, cx| daemon.send(call, cx));
            if matches!(
                command,
                RecordingCommand::Start(_) | RecordingCommand::Stop(_)
            ) {
                self.show_panel(PanelReason::Automatic, cx);
            }
        }
    }

    fn start_agent(&mut self, cx: &mut App) {
        self.agent.update(cx, |agent, cx| agent.recover(cx));
    }

    fn show_panel(&mut self, reason: PanelReason, cx: &mut App) {
        self.show_panel_in(reason, panel::PanelLayout::Keep, cx);
    }

    fn show_panel_in(&mut self, reason: PanelReason, layout: panel::PanelLayout, cx: &mut App) {
        if self.quit_prompt.get() {
            if reason != PanelReason::Automatic || self.panel_after_quit.is_none() {
                self.panel_after_quit = Some(reason);
            }
            return;
        }
        let main = self
            .window
            .and_then(|main| main.update(cx, |_, window, _| window.bounds()).ok());
        panel::show(
            &mut self.panel,
            &self.overlay,
            reason,
            layout,
            main,
            &self.daemon,
            &self.notifications,
            &self.state,
            &self.agent,
            cx,
        );
        self.sync_taskbar(cx);
    }

    fn sync_taskbar(&self, cx: &mut App) {
        let daemon = self.daemon.read(cx);
        let recording = daemon
            .connected
            .then(|| {
                daemon
                    .panel
                    .recording
                    .as_ref()
                    .map(|recording| recording.status)
            })
            .flatten();
        for window in self
            .window
            .into_iter()
            .chain(self.panel.as_ref().map(|panel| panel.handle))
        {
            menu::sync_taskbar(window, recording, cx);
        }
    }

    fn show_about(&mut self, cx: &mut App) {
        show_about(
            &mut self.about,
            Some(self.state.read(cx).cli().clone()),
            Some(self.daemon.clone()),
            cx,
        );
    }
}

/// Brings the About window forward, opening it if needed. A deliberate
/// open: an accessory launch gets its Dock icon first (SHL-15).
fn show_about(
    about: &mut Option<WindowHandle<Root>>,
    diagnostics: Option<crate::jobs::CliRunner>,
    agent: Option<Entity<DaemonClient>>,
    cx: &mut App,
) {
    windows::activate_for_regular_window(cx);
    let reused = about.as_ref().is_some_and(|w| {
        w.update(cx, |_, window, _| window.activate_window())
            .is_ok()
    });
    if !reused {
        match about::open_about_window(
            NativePlatform::about_reader(about::APP_VERSION),
            diagnostics,
            agent,
            cx,
        ) {
            Ok(handle) => *about = Some(handle),
            Err(e) => {
                tracing::error!("cannot open the About window: {e}");
                windows::settle_presence(cx);
            }
        }
    }
}

fn show_help(about: &mut Option<WindowHandle<Root>>, command: AppCommand, cx: &mut App) {
    show_about(about, None, None, cx);
    if command != AppCommand::About
        && let Some(window) = *about
    {
        about::help_destination(window, command == AppCommand::Diagnostics, cx);
    }
}

pub fn main() -> ExitCode {
    launch::init_logging();
    let args = Args::parse();
    let platform_paths = NativePlatform::paths();
    let system_info: Arc<dyn broscribe_platform::SystemInfo> =
        Arc::from(NativePlatform::system_info());
    let preferred_locales = system_info.preferred_locales();
    let (init, mut instance) = match launch::prepare(&args, platform_paths.as_ref()) {
        Ok(Prepared::Normal(normal)) => match normal.initialize(&args) {
            Ok(initialized) => initialized,
            Err(failure) => return startup_failed(failure, args.accessory, preferred_locales),
        },
        Ok(Prepared::Maintenance { paths, admission }) => {
            return maintenance_started(
                paths.data_dir,
                admission,
                args.accessory,
                preferred_locales,
            );
        }
        Ok(Prepared::Exit(code)) => return code,
        Ok(Prepared::AlreadyRunning(place)) => return already_running(place, preferred_locales),
        Err(failure) => return startup_failed(failure, args.accessory, preferred_locales),
    };
    let handoffs = instance.take_handoffs();
    // AppKit may exit from `terminate:` without returning from `run`.
    // This root is never tied to a window; asynchronous effects own clones too.
    let _admission = init.admission.clone();

    let restart_args = args.restart_arguments(&init.paths.data_dir);
    let shell: Rc<RefCell<Option<Shell>>> = Rc::new(RefCell::new(None));
    let app = gpui::application()
        .with_assets(ui::assets::Assets)
        .with_restart_arguments(restart_args);
    app.on_reopen({
        let shell = shell.clone();
        move |cx| {
            if let Some(shell) = shell.borrow_mut().as_mut() {
                shell.show(None, cx);
            }
        }
    });
    app.run(move |cx| {
        launched(
            init,
            args,
            handoffs,
            system_info,
            preferred_locales,
            &shell,
            cx,
        )
    });
    drop(instance);
    ExitCode::SUCCESS
}

fn run_notice(
    app: gpui::Application,
    accessory: bool,
    fail_exit: bool,
    preferred_locales: Vec<String>,
    kind: &'static str,
    open: impl FnOnce(&mut App) -> gpui::Result<WindowHandle<Root>> + 'static,
) -> ExitCode {
    let window: Rc<RefCell<Option<WindowHandle<Root>>>> = Rc::new(RefCell::new(None));
    app.on_reopen({
        let window = window.clone();
        move |cx| {
            if let Some(window) = window.borrow().as_ref() {
                window
                    .update(cx, |_, window, _| window.activate_window())
                    .ok();
            }
        }
    });
    app.run(move |cx| {
        crate::i18n::set_system_locales(preferred_locales, cx);
        let locale =
            broscribe_core::config::AppLanguage::System.resolve(crate::i18n::system_locales(cx));
        crate::i18n::apply_locale(locale, cx);
        ui::theme::init(cx);
        ui::install_announcer(NativePlatform::announcer(), cx);
        if accessory {
            cx.set_activation_policy(gpui::ActivationPolicy::Accessory);
        }
        let about = Rc::new(RefCell::new(None));
        menu::install_app_menu(
            None,
            move |command, cx| match command {
                AppCommand::Quit => cx.quit(),
                AppCommand::About | AppCommand::Diagnostics | AppCommand::Licences => {
                    show_help(&mut about.borrow_mut(), command, cx);
                }
                _ => {}
            },
            cx,
        );
        if fail_exit {
            // `terminate:` would otherwise exit with success.
            cx.on_app_quit(|_| -> futures::future::Ready<()> { std::process::exit(1) })
                .detach();
        }
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        match open(cx) {
            Ok(handle) => *window.borrow_mut() = Some(handle),
            Err(error) => {
                tracing::error!(notice = kind, %error, "cannot open startup notice");
                std::process::exit(1);
            }
        }
        // An accessory launch (the agent's) shows the window without
        // taking focus; a launch from the Finder brings it forward.
        if !accessory {
            cx.activate(true);
        }
    });
    if fail_exit {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// A second launch whose handoff failed: says the app is already running
/// and where its icon is (SHL-14), then exits with a failure status when
/// closed. Nothing else starts.
fn already_running(place: StatusIconPlace, preferred_locales: Vec<String>) -> ExitCode {
    run_notice(
        gpui::application().with_assets(ui::assets::Assets),
        false,
        true,
        preferred_locales,
        "already-running",
        move |cx| ui::open_already_running_window(place, |cx| cx.quit(), cx),
    )
}

/// Intentional control-only startup, using the startup-notice window path.
fn maintenance_started(
    data_dir: std::path::PathBuf,
    admission: Arc<broscribe_core::maintenance::ModeLease>,
    accessory: bool,
    preferred_locales: Vec<String>,
) -> ExitCode {
    let _admission = admission;
    run_notice(
        gpui::application().with_assets(ui::assets::Assets),
        accessory,
        false,
        preferred_locales,
        "maintenance",
        move |cx| ui::open_maintenance_window(data_dir, cx),
    )
}

/// Shows why the launch failed until the user quits or closes the window,
/// then exits with a failure status. Nothing else starts: no agent link,
/// library or status item.
fn startup_failed(
    failure: StartupFailure,
    accessory: bool,
    preferred_locales: Vec<String>,
) -> ExitCode {
    tracing::error!("cannot start: {failure}");
    let _admission = failure.admission();
    let app = gpui::application()
        .with_assets(ui::assets::Assets)
        .with_restart_arguments(std::env::args_os().skip(1).collect());
    run_notice(
        app,
        accessory,
        true,
        preferred_locales,
        "startup-error",
        move |cx| ui::open_startup_error_window(failure, |cx| cx.quit(), cx),
    )
}

/// Maps transient or session-only sections to Today at launch (D20) while
/// preserving durable destinations including Actions.
fn restorable_section(section: ui_state::Section) -> ui_state::Section {
    match section {
        ui_state::Section::Search
        | ui_state::Section::Activity
        | ui_state::Section::Live
        | ui_state::Section::Import
        | ui_state::Section::Dictation => ui_state::Section::Today,
        section => section,
    }
}

/// First runs and upgrades keep BroScribe's agent skill and the
/// `~/.local/bin/broscribe` link current (`agents refresh`, design §11) off
/// the UI loop. Only an installed build on the
/// native default profile does it, so a development build or an isolated
/// profile (`BROSCRIBE_DATA_DIR`, test and screenshot harnesses) never
/// writes the user's global skill folders. `[agents] skill_enabled = false`
/// turns it off; the CLI rechecks it under its lock, and checks this
/// build's location, before writing anything.
fn refresh_agent_skill(state: &Entity<AppState>, cx: &mut App) {
    let state = state.read(cx);
    if state.paths().data_dir_overridden || !state.config().agents.skill_enabled() {
        return;
    }
    let cli = state.cli().clone();
    let runner = cli.clone();
    cli.spawn(cx.background_executor(), async move {
        let installed = NativePlatform::about_reader(about::APP_VERSION)
            .read()
            .is_ok_and(|facts| facts.packaging != Packaging::Unbundled);
        if installed
            && let Err(error) = runner.run_blocking(
                &["agents".into(), "refresh".into()],
                crate::jobs::ChildKind::Command,
            )
        {
            tracing::warn!(code = %error.code, "refreshing the agent skill");
        }
    })
    .detach();
}

fn launched(
    init: AppStateInit,
    args: Args,
    handoffs: Option<HandoffReceiver>,
    system_info: Arc<dyn broscribe_platform::SystemInfo>,
    preferred_locales: Vec<String>,
    shell: &Rc<RefCell<Option<Shell>>>,
    cx: &mut App,
) {
    let accessory = args.accessory || args.dock_action.is_some();
    crate::i18n::set_system_locales(preferred_locales, cx);
    ui::theme::init(cx);
    // Increase Contrast, Reduce Transparency and contrast themes (ACC-32).
    ui::theme::follow_display_accessibility(NativePlatform::display_accessibility(), cx);
    ui::install_announcer(NativePlatform::announcer(), cx);
    let mac = NativePlatform::host_platform() == broscribe_platform::HostPlatform::MacOs;
    let state = cx.new(|cx| AppState::new(init, cx));
    state.update(cx, |state, cx| state.observe_main_window(cx));
    let initial_locale =
        crate::i18n::resolve_app_language(&state.read(cx).config().app.language, cx);
    crate::i18n::apply_locale(initial_locale, cx);
    state.update(cx, |state, cx| state.check_index_upgrade(cx));
    windows::install_presence(
        accessory,
        mac && !state.read(cx).config().show_status_item(),
        Rc::new(windows::GpuiActivation),
        cx,
    );
    ui::follow_reading_size(&state, cx);
    // Where the windows were left, and the section the main window showed
    // (SHL-39).
    ui_state::install(&state.read(cx).paths().data_dir.clone(), cx);
    if let Some(section) = ui_state::main_window_section(cx) {
        let section = restorable_section(section);
        state.update(cx, |state, cx| state.navigate(section.route(), cx));
    }
    let daemon = DaemonClient::attach(
        state.read(cx).paths().data_dir.clone(),
        state.read(cx).library().root().to_path_buf(),
        state.read(cx).cli().admission(),
        cx,
    );
    state.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));
    // Dictation shortcuts work in a normal and an accessory launch alike.
    crate::dictation::DictationController::install(&state, cx);
    let autostart: Option<Arc<dyn broscribe_platform::Autostart>> = std::env::current_exe()
        .ok()
        .map(|exe| Arc::from(NativePlatform::autostart(exe)));
    let agent =
        cx.new(|cx| AgentStarter::with_autostart(state.clone(), daemon.clone(), autostart, cx));
    state.update(cx, |state, _| state.attach_agent_starter(&agent));
    let paths = state.read(cx).paths();
    let profile = paths.data_dir_overridden.then(|| paths.data_dir.clone());
    let notifications = NotificationHost::attach(
        daemon.clone(),
        NativePlatform::notifier(profile.as_deref()),
        paths.data_dir.clone(),
        cx,
    );
    notifications.update(cx, |host, cx| host.follow_update_offers(&state, cx));
    // Finished generations the user started are announced locally.
    state.update(cx, |state, _| {
        state.attach_notifications(&notifications);
        state.set_generation_sink(NotificationHost::generation_sink(&notifications))
    });
    // Installation checks and socket IO never block GPUI.
    agent.update(cx, |agent, cx| agent.refresh_service(cx));
    // Capture folders of earlier processes only; an assistant of this one
    // may already be writing its own, so the sweep can run off the UI loop.
    let cache_dir = state.read(cx).paths().cache_dir.clone();
    let data_dir = state.read(cx).paths().data_dir.clone();
    let library = state.read(cx).library().clone();
    let cleanup_admission = state.read(cx).cli().admission();
    cx.background_executor()
        .spawn(async move {
            let _admission = cleanup_admission;
            setup::remove_orphan_capture_dirs(&cache_dir);
            broscribe_integrations::sweep_profile_caches(&library, &data_dir, &cache_dir);
        })
        .detach();
    refresh_agent_skill(&state, cx);
    state.read(cx).discard_abandoned_setup_imports(cx);
    state.update(cx, |state, _| {
        state.set_player(NativePlatform::audio_player());
        state.set_browser(Arc::from(NativePlatform::browser()));
    });
    let deps = SetupDeps {
        mic: Arc::from(NativePlatform::mic_capture()),
        system: system_info,
    };

    let watcher = NativePlatform::library_watcher();
    state.update(cx, |state, cx| {
        if let Err(e) = state.attach_watcher(watcher.as_ref(), cx) {
            tracing::warn!("library watcher unavailable; refreshing on activation only: {e}");
        }
    });

    let paths = state.read(cx).paths();
    let library_override = args
        .library
        .as_ref()
        .or(paths.library_from_env.as_ref())
        .and_then(|path| std::path::absolute(path).ok());
    let jump_list = NativePlatform::jump_list(profile.as_deref(), library_override.as_deref())
        .inspect_err(|error| {
            tracing::warn!(code = error.code(), "initializing the taskbar jump list")
        })
        .ok()
        .flatten();
    let (tx, clicks) = mpsc::unbounded::<String>();
    let item = (!mac || state.read(cx).config().show_status_item())
        .then(|| NativePlatform::status_item(tx.clone()))
        .and_then(|result| {
            result
                .inspect_err(|error| tracing::warn!(%error, "status item unavailable"))
                .ok()
        });
    let window = open_initial_window(&args, item.is_some(), &state, &deps, cx)
        .inspect_err(|error| tracing::error!(%error, "cannot open the main window"))
        .ok()
        .flatten();
    if !accessory {
        cx.activate(true);
    }
    *shell.borrow_mut() = Some(Shell {
        owner: Rc::downgrade(shell),
        state: state.clone(),
        deps,
        window,
        panel: None,
        about: None,
        overlay: NativePlatform::recording_overlay(),
        daemon: daemon.clone(),
        notifications: notifications.clone(),
        agent: agent.clone(),
        _update_checks: crate::views::update::start_automatic_checks(&state, cx),
        quit_prompt: Rc::new(std::cell::Cell::new(false)),
        panel_after_quit: None,
        pending_dock_recording: None,
    });
    observe_shell_window_close(shell, NativePlatform::host_platform(), cx);

    // A later launch brings the main window forward through the app's own
    // channel (SHL-14), whether or not the agent runs.
    if let Some(handoffs) = handoffs {
        let shell = shell.clone();
        let reload_pending = Rc::new(std::cell::Cell::new(false));
        launch::serve_app_control(
            handoffs,
            move |handoff, cx| {
                use broscribe_platform::system::NotificationAuthorization as Auth;
                match handoff.request {
                    HandoffRequest::NotificationStatus => {
                        let notifier = NativePlatform::notifier(profile.as_deref());
                        cx.background_executor()
                            .spawn(async move {
                                let status = match notifier.authorization() {
                                    Auth::Unsupported => "unsupported",
                                    Auth::Unknown => "unknown",
                                    Auth::NotDetermined => "not_determined",
                                    Auth::Granted => "granted",
                                    Auth::Denied => "denied",
                                };
                                handoff.reply(status);
                            })
                            .detach();
                    }
                    HandoffRequest::RequestNotifications => {
                        let notifier = NativePlatform::notifier(profile.as_deref());
                        cx.background_executor()
                            .spawn(async move {
                                notifier.request_authorization();
                            })
                            .detach();
                        handoff.done();
                    }
                    HandoffRequest::AccessibilityStatus | HandoffRequest::RequestAccessibility => {
                        accessibility_handoff(handoff, cx, NativePlatform::app_ui_reader);
                    }
                    HandoffRequest::Show | HandoffRequest::Dock(_) => {
                        if let Some(shell) = shell.borrow_mut().as_mut() {
                            if let HandoffRequest::Dock(command) = handoff.request {
                                shell.dock_command(command, false, cx);
                            } else {
                                shell.show(None, cx);
                            }
                        }
                        // As before: a launch handed over is answered either way.
                        handoff.done();
                    }
                    HandoffRequest::LibrarySwitchStatus
                    | HandoffRequest::LibraryApplied
                    | HandoffRequest::ReloadLibrary => {
                        let Some(state) = shell.borrow().as_ref().map(|s| s.state.clone()) else {
                            return;
                        };
                        let imports = crate::views::import_sheet::ImportRuns::global(cx);
                        let current = state.read(cx);
                        let busy = crate::views::settings::library_switch_busy(
                            current,
                            imports.read(cx),
                            cx,
                        );
                        let data_dir = current.paths().data_dir.clone();
                        let default_library = current.paths().default_library_dir.clone();
                        let open_library = current.library().root().to_owned();
                        if handoff.request == HandoffRequest::LibrarySwitchStatus {
                            handoff.reply(if busy { "busy" } else { "ready" });
                        } else if handoff.request == HandoffRequest::ReloadLibrary && busy {
                            handoff.reply("busy");
                        } else {
                            let checking = cx.background_executor().spawn(async move {
                                library_reload_same(&data_dir, &default_library, &open_library)
                            });
                            let reload_pending = reload_pending.clone();
                            cx.spawn(async move |cx| {
                                let same = checking.await;
                                cx.update(|cx| {
                                    let Some(same) = same else {
                                        return;
                                    };
                                    if handoff.request == HandoffRequest::LibraryApplied {
                                        handoff.reply(if same { "applied" } else { "pending" });
                                    } else if crate::views::settings::library_switch_busy(
                                        state.read(cx),
                                        imports.read(cx),
                                        cx,
                                    ) {
                                        handoff.reply("busy");
                                    } else {
                                        finish_reload_handoff(
                                            handoff,
                                            same,
                                            state.clone(),
                                            imports.clone(),
                                            reload_pending.clone(),
                                            App::restart,
                                            cx,
                                        );
                                    }
                                });
                            })
                            .detach();
                        }
                    }
                }
            },
            cx,
        )
        .detach();
    }

    menu::install_app_menu(
        Some(&state),
        {
            let shell = shell.clone();
            move |command, cx| {
                let mut shell = shell.borrow_mut();
                let Some(shell) = shell.as_mut() else {
                    return;
                };
                shell.app_command(command, cx);
            }
        },
        cx,
    );

    menu::install_dock_menu(mac, jump_list, &daemon, cx);
    if let Some(command) = args.dock_action
        && let Some(shell) = shell.borrow_mut().as_mut()
    {
        shell.dock_command(command, true, cx);
    }

    cx.subscribe(&state, {
        let shell = shell.clone();
        move |_, event: &crate::state::AppEvent, cx| {
            if let Some(shell) = shell.borrow_mut().as_mut() {
                match event {
                    crate::state::AppEvent::OpenMainWindow => shell.show(None, cx),
                    crate::state::AppEvent::SetupFinished => {
                        shell.show(None, cx);
                        if let Some(main) = shell.window {
                            ui::focus_main_content(main, cx);
                        }
                    }
                    crate::state::AppEvent::OpenSettings(page) => shell.show_settings(*page, cx),
                    crate::state::AppEvent::OpenSummarySettings(section) => {
                        shell.show(None, cx);
                        if let Err(error) = ui::settings_window::show_summary_section(
                            &shell.state,
                            &shell.deps,
                            *section,
                            cx,
                        ) {
                            tracing::error!(%error, "cannot open summary settings");
                        }
                    }
                    crate::state::AppEvent::OpenWordList => {
                        shell.show(None, cx);
                        if let Err(error) =
                            ui::settings_window::show_word_list(&shell.state, &shell.deps, cx)
                        {
                            tracing::error!(%error, "cannot open the word list");
                        }
                    }
                    crate::state::AppEvent::OpenRecordingControls => {
                        shell.show_panel(PanelReason::Automatic, cx);
                    }
                    crate::state::AppEvent::OpenRecordingSession(session) => {
                        if shell.daemon.read(cx).can_show_recording_session(session) {
                            shell.show_panel(PanelReason::Command, cx);
                            if let Some(panel) = &shell.panel {
                                panel.show_recording_session(session, cx);
                            }
                        }
                    }
                    crate::state::AppEvent::OpenRecordingSetup => {
                        if let Err(error) =
                            ui::show_agent_setup_window(&shell.state, &shell.deps, cx)
                        {
                            tracing::error!(%error, "cannot open the setup assistant");
                        }
                    }
                    crate::state::AppEvent::ShowSetup => {
                        shell.app_command(AppCommand::Setup, cx);
                    }
                    crate::state::AppEvent::OpenLoginItems
                    | crate::state::AppEvent::OpenMicrophonePrivacy
                    | crate::state::AppEvent::OpenSystemAudioPrivacy => {
                        use broscribe_platform::SystemSettingsOpener as _;
                        let pane = match event {
                            crate::state::AppEvent::OpenLoginItems => {
                                broscribe_platform::SettingsPane::LoginItems
                            }
                            crate::state::AppEvent::OpenSystemAudioPrivacy => {
                                broscribe_platform::SettingsPane::SystemAudio
                            }
                            _ => broscribe_platform::SettingsPane::Microphone,
                        };
                        cx.background_executor()
                            .spawn(async move {
                                if let Err(error) = NativePlatform::system_settings().open(pane) {
                                    tracing::warn!(
                                        code = error.code(),
                                        "cannot open system settings"
                                    );
                                }
                            })
                            .detach();
                    }
                    _ => {}
                }
            }
        }
    })
    .detach();

    // A paused recording may not produce a new state event when the
    // language changes. Refresh both windows' taskbar descriptions now.
    cx.observe_global::<crate::i18n::ActiveLocale>({
        let shell = shell.clone();
        move |cx| {
            if let Some(shell) = shell.borrow().as_ref() {
                shell.sync_taskbar(cx);
            }
        }
    })
    .detach();

    // State events drive opening once per session. Closing the panel leaves
    // capture and its daemon subscription alive; later meter ticks don't reopen it.
    let mut session: Option<String> = None;
    // The first snapshot after (re)connecting: the speaker recheck may have
    // finished or progressed while the app was not listening.
    let mut recheck_synced = false;
    let mut daemon_library: Option<String> = None;
    cx.subscribe(&daemon, {
        let shell = shell.clone();
        let state = state.clone();
        move |_, event: &DaemonEvent, cx| {
            if matches!(event, DaemonEvent::Disconnected) {
                recheck_synced = false;
                daemon_library = None;
                state.update(cx, |state, cx| state.daemon_disconnected(cx));
                if let Some(shell) = shell.borrow_mut().as_mut()
                    && shell.pending_dock_recording.take().is_some()
                {
                    shell.menu_refused(crate::i18n::Key::NoticeMenuRefusalRecordingChanged, cx);
                }
            }
            if matches!(
                event,
                DaemonEvent::Disconnected | DaemonEvent::Received(broscribe_ipc::Event::State(_))
            ) && let Some(shell) = shell.borrow().as_ref()
            {
                shell.sync_taskbar(cx);
            }
            if let DaemonEvent::Received(broscribe_ipc::Event::State(snapshot)) = event {
                if daemon_library.as_deref() != Some(snapshot.library.as_str()) {
                    if daemon_library.is_some() {
                        state.update(cx, |state, cx| state.daemon_disconnected(cx));
                    }
                    daemon_library = Some(snapshot.library.clone());
                }
                if let Some(shell) = shell.borrow_mut().as_mut()
                    && let Some((command, cold_launch)) = shell.pending_dock_recording.take()
                {
                    shell.dock_command(command, cold_launch, cx);
                }
                if !recheck_synced {
                    recheck_synced = true;
                    state.update(cx, |state, cx| state.refresh_recheck(cx));
                }
                let next = snapshot
                    .recording
                    .as_ref()
                    .map(|recording| recording.session_id.clone());
                if next.is_some()
                    && next != session
                    && let Some(shell) = shell.borrow_mut().as_mut()
                {
                    shell.show_panel(PanelReason::Automatic, cx);
                }
                session = next;
                if let Some(progress) = &snapshot.jobs.running {
                    state.update(cx, |state, cx| state.daemon_progress(progress, cx));
                } else {
                    state.update(cx, |state, cx| state.daemon_clear_active(cx));
                }
            } else if let DaemonEvent::Received(broscribe_ipc::Event::Lagged { .. }) = event {
                state.update(cx, |state, cx| state.daemon_clear_active(cx));
            } else if let DaemonEvent::Received(broscribe_ipc::Event::JobProgress(progress)) = event
            {
                state.update(cx, |state, cx| state.daemon_progress(progress, cx));
            } else if let DaemonEvent::Received(broscribe_ipc::Event::ShowMainWindow) = event {
                // `broscribe app show` through the agent (`app.show`); a
                // second launch uses the app's own channel instead.
                state.update(cx, |_, cx| cx.emit(crate::state::AppEvent::OpenMainWindow));
            }
        }
    })
    .detach();
    cx.subscribe(&notifications, {
        let shell = shell.clone();
        let notifications = notifications.clone();
        move |_, event: &NotificationEvent, cx| {
            if let Some(shell) = shell.borrow_mut().as_mut() {
                match event {
                    NotificationEvent::FallbackChanged
                        if notifications.read(cx).has_fallback_ask() =>
                    {
                        shell.show_panel(PanelReason::Automatic, cx)
                    }
                    NotificationEvent::OpenPanel => shell.show_panel(PanelReason::Explicit, cx),
                    NotificationEvent::OpenLibrary => shell.show(Some(Route::Meetings), cx),
                    NotificationEvent::OpenRecording(session) => {
                        if shell
                            .daemon
                            .read(cx)
                            .panel
                            .stopped_session(session)
                            .is_some_and(|entry| {
                                matches!(
                                    entry.state,
                                    broscribe_ipc::StoppedRecordingState::Failed { .. }
                                )
                            })
                        {
                            shell.show_panel(PanelReason::Explicit, cx);
                            if shell
                                .panel
                                .as_ref()
                                .is_some_and(|panel| panel.show_failed_recording(session, cx))
                            {
                                return;
                            }
                        }
                        shell.show(Some(Route::Meetings), cx);
                    }
                    NotificationEvent::OpenMainWindow => shell.show(None, cx),
                    NotificationEvent::OpenUpdates => shell.app_command(AppCommand::Updates, cx),
                    NotificationEvent::OpenIntegrations(provider) => {
                        shell.show(None, cx);
                        if let Err(error) = ui::settings_window::show_calendar(
                            &shell.state,
                            &shell.deps,
                            provider,
                            cx,
                        ) {
                            tracing::error!(%error, "cannot open calendar settings");
                        }
                    }
                    NotificationEvent::FinalMeetingUnavailable(reason) => {
                        shell.show(None, cx);
                        if let Some(window) = shell.window {
                            let _ = window.update(cx, |root, _, cx| {
                                let view = root.view().clone();
                                ui::MainWindow::show_command_notice_keys(
                                    view,
                                    crate::i18n::Key::NoticeFinalMeetingTitle,
                                    reason.key(),
                                    cx,
                                );
                            });
                        }
                    }
                    NotificationEvent::OpenMeeting(id) => {
                        match broscribe_core::MeetingId::parse(id) {
                            Ok(id) => shell.show(Some(Route::meeting(id)), cx),
                            Err(error) => tracing::warn!(%error, "invalid notification meeting"),
                        }
                    }
                    _ => {}
                }
            }
        }
    })
    .detach();

    menu::install(
        item,
        clicks,
        StatusSources {
            state: state.clone(),
            daemon: daemon.clone(),
            notifications: notifications.clone(),
            agent: agent.clone(),
        },
        mac.then(|| Box::new(move || NativePlatform::status_item(tx.clone())) as _),
        cx,
    );
    if let Some(shell) = shell.borrow().as_ref() {
        shell.sync_taskbar(cx);
    }

    // Quitting stops the app's own playback and setup work and waits,
    // bounded, for setup helper-capture cancellations to finish; meeting
    // recordings belong to the agent and continue.
    cx.on_app_quit({
        let state = state.clone();
        move |cx| {
            let stopping = state.update(cx, |state, _| state.on_quit());
            let captures = SetupRuns::quit(cx);
            let timeout = cx.background_executor().timer(setup::QUIT_CANCEL_TIMEOUT);
            async move {
                let cleanup = async move {
                    captures.await;
                    if let Some(stopping) = stopping {
                        stopping.finished().await;
                    }
                };
                futures::future::select(Box::pin(cleanup), Box::pin(timeout)).await;
            }
        }
    })
    .detach();

    // Where the windows are, for the next launch.
    cx.on_app_quit(ui_state::flush_on_quit).detach();

    state.update(cx, |state, cx| state.refresh_all(cx));
}

/// Whether the configured library equals the open one. Requires a valid
/// destination; a missing or unresolvable old library counts as different
/// so switching away from a moved/unmounted folder succeeds, while other I/O
/// errors fail closed.
fn library_reload_same(
    data_dir: &std::path::Path,
    default_library: &std::path::Path,
    open_library: &std::path::Path,
) -> Option<bool> {
    let config = broscribe_core::config::Config::load(data_dir).ok()?;
    let desired = config
        .library
        .unwrap_or_else(|| default_library.to_path_buf())
        .canonicalize()
        .ok()?;
    match open_library.canonicalize() {
        Ok(open) => Some(desired == open),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Some(false)
        }
        Err(error) => {
            tracing::warn!(kind = ?error.kind(), "checking the open library for reload");
            None
        }
    }
}

/// Poll interval while a `ReloadLibrary` restart waits for window-local drafts
/// (People, Meeting notes, Settings, Panel) to clear without requesting redraws.
const RELOAD_IDLE_POLL: std::time::Duration = std::time::Duration::from_millis(200);

/// Replies `done` to a `ReloadLibrary` handoff and, when switching libraries,
/// sequences `restart` after a confirmed wire flush (or bounded stall wait).
/// Never restarts on an expired (`refused`) or failed-write handoff, and
/// rechecks [`crate::views::settings::library_switch_busy`] right before
/// restarting so drafts or active work started during the wait hold the switch
/// pending until safe.
fn finish_reload_handoff(
    handoff: broscribe_platform::Handoff,
    same: bool,
    state: Entity<AppState>,
    imports: Entity<crate::views::import_sheet::ImportRuns>,
    reload_pending: Rc<std::cell::Cell<bool>>,
    restart: impl FnOnce(&mut App) + 'static,
    cx: &mut App,
) {
    use broscribe_platform::HandoffDelivery;

    let delivery = handoff.done_flushed();
    if same || matches!(delivery, HandoffDelivery::Expired) || reload_pending.replace(true) {
        return;
    }
    match delivery {
        HandoffDelivery::Delivered => {
            restart_reload_when_idle(state, imports, reload_pending, restart, cx);
        }
        HandoffDelivery::Pending(flushed) => {
            let timeout = cx
                .background_executor()
                .timer(broscribe_platform::shell::HANDOFF_FLUSH_WAIT);
            cx.spawn(async move |cx| {
                let proceed = match futures::future::select(flushed, timeout).await {
                    futures::future::Either::Left((Ok(true), _))
                    | futures::future::Either::Right(_) => true,
                    futures::future::Either::Left((Ok(false) | Err(_), _)) => false,
                };
                cx.update(|cx| {
                    if proceed {
                        restart_reload_when_idle(state, imports, reload_pending, restart, cx);
                    } else {
                        reload_pending.set(false);
                    }
                });
            })
            .detach();
        }
        HandoffDelivery::Expired => {}
    }
}

fn restart_reload_when_idle(
    state: Entity<AppState>,
    imports: Entity<crate::views::import_sheet::ImportRuns>,
    reload_pending: Rc<std::cell::Cell<bool>>,
    restart: impl FnOnce(&mut App) + 'static,
    cx: &mut App,
) {
    if !crate::views::settings::library_switch_busy(state.read(cx), imports.read(cx), cx) {
        reload_pending.set(false);
        restart(cx);
        return;
    }
    let restart = Rc::new(RefCell::new(Some(restart)));
    let subs: Rc<RefCell<Vec<gpui::Subscription>>> = Rc::new(RefCell::new(Vec::new()));
    let (cancel_tx, mut cancel_rx) = futures::channel::oneshot::channel::<()>();
    let cancel_tx = Rc::new(RefCell::new(Some(cancel_tx)));
    let try_restart = {
        let state = state.clone();
        let imports = imports.clone();
        let reload_pending = reload_pending.clone();
        let restart = restart.clone();
        let subs = subs.clone();
        let cancel_tx = cancel_tx.clone();
        Rc::new(move |cx: &mut App| -> bool {
            if restart.borrow().is_none() {
                return true;
            }
            if crate::views::settings::library_switch_busy(state.read(cx), imports.read(cx), cx) {
                return false;
            }
            subs.borrow_mut().clear();
            if let Some(tx) = cancel_tx.borrow_mut().take() {
                let _ = tx.send(());
            }
            reload_pending.set(false);
            if let Some(restart) = restart.borrow_mut().take() {
                restart(cx);
            }
            true
        })
    };
    let mut guards = Vec::with_capacity(6);
    {
        let check = try_restart.clone();
        guards.push(cx.observe(&state, move |_, cx| {
            check(cx);
        }));
    }
    {
        let check = try_restart.clone();
        guards.push(cx.observe(&imports, move |_, cx| {
            check(cx);
        }));
    }
    if let Some(daemon) = state.read(cx).daemon().cloned() {
        let check = try_restart.clone();
        guards.push(cx.observe(&daemon, move |_, cx| {
            check(cx);
        }));
    }
    if let Some(dictation) = state.read(cx).dictation().cloned() {
        let check = try_restart.clone();
        guards.push(cx.observe(&dictation, move |_, cx| {
            check(cx);
        }));
    }
    {
        let downloads = state.read(cx).model_downloads().clone();
        let check = try_restart.clone();
        guards.push(cx.observe(&downloads, move |_, cx| {
            check(cx);
        }));
    }
    {
        let catalog = state.read(cx).model_catalog().clone();
        let check = try_restart.clone();
        guards.push(cx.observe(&catalog, move |_, cx| {
            check(cx);
        }));
    }
    *subs.borrow_mut() = guards;
    // Drafts in People, Meeting notes, Settings or Panel live on window-local
    // view entities; recheck cleanly without requesting frame redraws.
    cx.spawn(async move |cx| {
        loop {
            let timer = cx.background_executor().timer(RELOAD_IDLE_POLL);
            match futures::future::select(timer, &mut cancel_rx).await {
                futures::future::Either::Right(_) => break,
                futures::future::Either::Left(_) => {
                    if cx.update(|cx| try_restart(cx)) {
                        break;
                    }
                }
            }
        }
    })
    .detach();
}

fn accessibility_handoff(
    handoff: broscribe_platform::Handoff,
    cx: &App,
    reader: impl FnOnce() -> Box<dyn broscribe_platform::ui::AppUiReader> + Send + 'static,
) {
    if handoff.request == HandoffRequest::AccessibilityStatus {
        cx.background_executor()
            .spawn(async move {
                handoff.reply(if reader().is_trusted() {
                    "granted"
                } else {
                    "denied"
                });
            })
            .detach();
    } else {
        cx.background_executor()
            .spawn(async move {
                reader().request_trust();
            })
            .detach();
        handoff.done();
    }
}

fn open_initial_window(
    args: &Args,
    has_item: bool,
    state: &Entity<AppState>,
    deps: &SetupDeps,
    cx: &mut App,
) -> gpui::Result<Option<WindowHandle<Root>>> {
    let mut place = NativePlatform::status_icon_place();
    // A watcher that disappears after successful registration can return.
    if has_item && place == StatusIconPlace::NoTrayHost {
        place = StatusIconPlace::SystemTray;
    }
    ui::remember_status_icon_place(place, cx);
    if !args.accessory && args.dock_action.is_none() {
        ui::open_main_window(state, deps, cx).map(Some)
    } else if args.at_login && place == StatusIconPlace::NoTrayHost {
        ui::open_main_window_at_login(state, deps, cx).map(Some)
    } else {
        Ok(None)
    }
}

fn observe_shell_window_close(
    shell: &Rc<RefCell<Option<Shell>>>,
    platform: broscribe_platform::HostPlatform,
    cx: &mut App,
) {
    let quitting = Rc::new(std::cell::Cell::new(false));
    cx.on_app_quit({
        let quitting = quitting.clone();
        move |_| {
            quitting.set(true);
            async {}
        }
    })
    .detach();
    let shell = shell.clone();
    cx.on_window_closed(move |cx, id| {
        let mut slot = shell.borrow_mut();
        let Some(shell) = slot.as_mut() else {
            return;
        };
        let matched_shell = shell.window.is_some_and(|window| window.window_id() == id);
        let matched_host = ui::settings_window::take_closed_main_window(id, cx);
        if matched_shell || matched_host {
            if matched_shell {
                shell.window = None;
            }
            if !quitting.get() {
                shell
                    .notifications
                    .update(cx, |host, cx| host.main_window_closed(platform, cx));
            }
        }
        if shell
            .panel
            .as_ref()
            .is_some_and(|panel| panel.handle.window_id() == id)
        {
            shell.panel = None;
            let daemon = shell.daemon.read(cx);
            if !quitting.get() && daemon.connected && daemon.panel.recording.is_some() {
                shell
                    .notifications
                    .update(cx, |host, cx| host.recording_controls_closed(platform, cx));
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_core::{Library, config::Config, maintenance::ModeLease};
    use broscribe_ipc::{Call, Event};
    use broscribe_platform::{
        HostPlatform,
        fakes::{FakeMicCapture, FakeNotifier, FakePaths, FakeStatusIconPlace, FakeSystemInfo},
        overlay::StandardOverlay,
    };
    use gpui::TestAppContext;
    use serde_json::{Value, json};
    use std::time::Duration;

    #[gpui::test]
    fn accessibility_handoffs_defer_the_platform_calls(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::FakeAppUiReader;
        use std::sync::mpsc::{TryRecvError, channel};

        for request in [
            HandoffRequest::AccessibilityStatus,
            HandoffRequest::RequestAccessibility,
        ] {
            let (handoff, reply) = broscribe_platform::Handoff::new(request);
            let (started, ran) = channel();
            cx.update(|cx| {
                accessibility_handoff(handoff, cx, move || {
                    started.send(()).unwrap();
                    Box::new(FakeAppUiReader::default())
                });
                assert_eq!(
                    ran.try_recv(),
                    Err(TryRecvError::Empty),
                    "work ran on the UI loop"
                );
                if request == HandoffRequest::AccessibilityStatus {
                    assert_eq!(reply.try_recv(), Err(TryRecvError::Empty));
                } else {
                    assert_eq!(
                        reply.try_recv(),
                        Ok(broscribe_platform::shell::HANDOFF_DONE)
                    );
                }
            });
            cx.run_until_parked();
            assert_eq!(ran.try_recv(), Ok(()));
            if request == HandoffRequest::AccessibilityStatus {
                assert_eq!(reply.try_recv(), Ok("granted"));
            }
        }
    }

    fn shell_agent() -> Arc<crate::test_support::FakeTransport> {
        crate::test_support::FakeTransport::ok(json!({ "accepted": true }))
    }

    fn shell_fixture(
        cx: &mut TestAppContext,
        dir: &std::path::Path,
        transport: Arc<crate::test_support::FakeTransport>,
        notifier: FakeNotifier,
    ) -> Rc<RefCell<Option<Shell>>> {
        cx.update(|cx| {
            ui::theme::init(cx);
            let mut paths = broscribe_platform::resolve_paths(&FakePaths::new(dir)).unwrap();
            paths.data_dir_overridden = true;
            let mut config = Config::default();
            config.setup.defer_assistant = true;
            let admission = Arc::new(ModeLease::acquire(&paths.data_dir, Duration::ZERO).unwrap());
            let init = AppStateInit::new(
                paths,
                config,
                Library::open(dir.join("lib")).unwrap(),
                dir.join("no-cli"),
                admission,
            )
            .unwrap();
            let state = cx.new(|cx| AppState::new(init, cx));
            let daemon = DaemonClient::detached(transport.clone(), cx);
            daemon.update(cx, |daemon, _| daemon.connected = true);
            let agent = cx.new(|cx| AgentStarter::new(state.clone(), daemon.clone(), cx));
            let notifications =
                NotificationHost::attach(daemon.clone(), Box::new(notifier), dir.into(), cx);
            let shell = Rc::new(RefCell::new(None));
            *shell.borrow_mut() = Some(Shell {
                owner: Rc::downgrade(&shell),
                state: state.clone(),
                deps: SetupDeps {
                    mic: Arc::new(FakeMicCapture::new(16_000)),
                    system: Arc::new(FakeSystemInfo::default()),
                },
                window: None,
                panel: None,
                about: None,
                overlay: Rc::new(StandardOverlay),
                daemon,
                notifications,
                agent,
                quit_prompt: Rc::default(),
                panel_after_quit: None,
                pending_dock_recording: None,
                _update_checks: gpui::Task::ready(()),
            });
            shell
        })
    }

    #[gpui::test]
    fn r75_people_draft_blocks_quit(cx: &mut TestAppContext) {
        use broscribe_core::{PersonId, schema::Person};

        let dir = tempfile::tempdir().unwrap();
        let shell = shell_fixture(cx, dir.path(), shell_agent(), FakeNotifier::default());
        let person = Person::new(PersonId::random(), "Aster Example");
        let main = cx.update(|cx| {
            let mut slot = shell.borrow_mut();
            let shell = slot.as_mut().unwrap();
            shell
                .state
                .read(cx)
                .library()
                .write(|tx| tx.save_person(&person))
                .unwrap();
            shell.show(
                Some(Route::People {
                    person: Some(person.id.clone()),
                }),
                cx,
            );
            shell.window.unwrap()
        });
        let mut visual = gpui::VisualTestContext::from_window(main.into(), cx);
        visual.simulate_resize(windows::px_size((1250., 900.)));
        visual.run_until_parked();
        let click = |visual: &mut gpui::VisualTestContext, label: &str| {
            let center = visual.update(|window, cx| {
                window.activate_a11y_for_tests();
                window.draw(cx).clear(cx);
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| {
                        node.path().last().is_some_and(|id| id.to_string() == label)
                            || (node.role() == Some(gpui::Role::TextInput)
                                && node.label() == Some(label))
                    })
                    .expect(label)
                    .bounds()
                    .center()
            });
            visual.simulate_click(center, gpui::Modifiers::none());
            visual.run_until_parked();
        };
        click(&mut visual, "person-edit");
        click(&mut visual, "Name");
        visual.simulate_input(" Draft");
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(
                gpui::base::test_support::snapshots(window)
                    .iter()
                    .any(|node| {
                        node.label() == Some("Name")
                            && node.value().is_some_and(|value| value.contains("Draft"))
                    }),
                "the People draft is open"
            );
        });
        assert!(!visual.update(|_, cx| Shell::try_finish_quit(cx)));
        click(&mut visual, "person-keep-editing");
        let finish = |_: &mut App| panic!("the People draft must be resolved first");
        visual.update(|_, cx| {
            let mut slot = shell.borrow_mut();
            let shell = slot.as_mut().unwrap();
            let imports = crate::views::import_sheet::ImportRuns::global(cx);
            assert!(crate::views::settings::library_switch_busy(
                shell.state.read(cx),
                imports.read(cx),
                cx
            ));
            shell.daemon.update(cx, |daemon, _| {
                daemon.panel.recording = Some(
                    serde_json::from_value(json!({
                        "session_id": "s-synthetic", "status": "recording",
                        "started_at": "2026-11-23T09:00:00Z", "elapsed_s": 4.,
                        "health": { "tracks": [] }
                    }))
                    .unwrap(),
                );
            });
            shell.request_quit(finish, cx);
            assert!(!shell.quit_prompt.get());
        });
        click(&mut visual, "person-discard-changes");
    }

    #[gpui::test]
    fn r65_app_summary_draft_blocks_library_switch_and_quit(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let shell = shell_fixture(cx, dir.path(), shell_agent(), FakeNotifier::default());
        cx.update(|cx| {
            let mut slot = shell.borrow_mut();
            let current = slot.as_mut().unwrap();
            let commands = shell.clone();
            menu::install_app_menu(
                Some(&current.state),
                move |command, cx| {
                    commands
                        .borrow_mut()
                        .as_mut()
                        .unwrap()
                        .app_command(command, cx);
                },
                cx,
            );
            current.show_settings(Some(crate::state::SettingsPage::SummariesAndAi), cx);
        });
        let settings = cx.windows()[0];
        let mut visual = gpui::VisualTestContext::from_window(settings, cx);
        visual.simulate_resize(gpui::size(gpui::px(900.), gpui::px(1200.)));
        let tree = |window: &mut gpui::Window, cx: &mut App| {
            window.activate_a11y_for_tests();
            window.draw(cx).clear(cx);
            serde_json::from_str::<Value>(&window.debug_a11y_tree_json().unwrap()).unwrap()
        };
        assert!(
            (0..32).any(|_| {
                let frame = visual.update(tree);
                if frame["gpui_focus"].as_str().is_some_and(|id| {
                    frame["nodes"][id]["aria"]["label"] == "What should summaries focus on?"
                }) {
                    return true;
                }
                visual.simulate_keystrokes("tab");
                false
            }),
            "the summary instructions are keyboard reachable"
        );
        visual.simulate_input("Synthetic summary instructions");
        assert!(visual.update(tree).to_string().contains("Unsaved changes"));
        cx.update(|cx| {
            let slot = shell.borrow();
            let imports = crate::views::import_sheet::ImportRuns::global(cx);
            let state = slot.as_ref().unwrap().state.read(cx);
            assert!(crate::views::settings::library_switch_busy(
                state,
                imports.read(cx),
                cx,
            ));
        });
        cx.update(|cx| cx.dispatch_action(&menu::QuitApp));
        let mut visual = gpui::VisualTestContext::from_window(settings, cx);
        assert!(
            visual
                .update(tree)
                .to_string()
                .contains("Save the summary instructions?")
        );
    }

    #[gpui::test]
    fn r65_app_quit_checks_recording_drafts_before_asking_to_stop(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let agent = shell_agent();
        let shell = shell_fixture(cx, dir.path(), agent.clone(), FakeNotifier::default());
        let panel = cx.update(|cx| {
            let mut slot = shell.borrow_mut();
            let current = slot.as_mut().unwrap();
            current.daemon.update(cx, |daemon, _| {
                daemon.panel.recording = Some(
                    serde_json::from_value(json!({
                        "session_id": "s-synthetic", "status": "recording",
                        "started_at": "2026-11-23T09:00:00Z", "elapsed_s": 4.,
                        "health": { "tracks": [] }
                    }))
                    .unwrap(),
                );
            });
            let commands = shell.clone();
            menu::install_app_menu(
                Some(&current.state),
                move |command, cx| {
                    commands
                        .borrow_mut()
                        .as_mut()
                        .unwrap()
                        .app_command(command, cx);
                },
                cx,
            );
            current.show_panel(PanelReason::Command, cx);
            let panel = current.panel.as_ref().unwrap();
            panel.focus_note("s-synthetic", cx);
            panel.handle
        });
        cx.run_until_parked();
        let mut visual = gpui::VisualTestContext::from_window(panel.into(), cx);
        visual.simulate_resize(windows::px_size((420., 900.)));
        let tree = |window: &mut gpui::Window, cx: &mut App| {
            window.activate_a11y_for_tests();
            window.draw(cx).clear(cx);
            window.debug_a11y_tree_json().unwrap()
        };
        visual.update(tree);
        visual.update(|window, cx| window.simulate_next_frame(cx));
        visual.update(tree);
        visual.simulate_input("Synthetic recording note");
        cx.update(|cx| cx.dispatch_action(&menu::QuitApp));
        visual.run_until_parked();
        assert!(
            visual
                .update(tree)
                .contains("Discard unsaved recording edits?")
        );
        assert!(shell.borrow().as_ref().unwrap().window.is_none());
        visual.simulate_keystrokes("escape");
        assert!(!cx.update(Shell::try_finish_quit));
        assert!(
            visual
                .update(tree)
                .contains("Discard unsaved recording edits?")
        );
        assert!(agent.calls().is_empty());
        cx.update(|cx| {
            let shell = shell.borrow();
            let shell = shell.as_ref().unwrap();
            shell
                .daemon
                .update(cx, |daemon, _| daemon.panel.recording = None);
            let imports = crate::views::import_sheet::ImportRuns::global(cx);
            assert!(crate::views::settings::library_switch_busy(
                shell.state.read(cx),
                imports.read(cx),
                cx,
            ));
        });
    }

    fn pending_library_switch_quit(cx: &mut TestAppContext, choice: &str, recording: bool) {
        #[derive(Default)]
        struct QuitRequests(usize);
        impl gpui::Global for QuitRequests {}

        let dir = tempfile::tempdir().unwrap();
        let agent = shell_agent();
        let shell = shell_fixture(cx, dir.path(), agent.clone(), FakeNotifier::default());
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let prior = dir.path().join("lib");
        let restarts = Rc::new(std::cell::Cell::new(0));
        let seen = restarts.clone();
        let _watch = cx.update(|cx| cx.on_app_restart(move |_| seen.set(seen.get() + 1)));
        let (data, settings, panel) = cx.update(|cx| {
            cx.set_global(QuitRequests::default());
            let mut slot = shell.borrow_mut();
            let current = slot.as_mut().unwrap();
            let data = current.state.read(cx).paths().data_dir.clone();
            Config::update(&data, |config| {
                config.library = Some(prior.clone());
                Ok(())
            })
            .unwrap();
            if recording {
                current.daemon.update(cx, |daemon, _| {
                    daemon.panel.recording = Some(
                        serde_json::from_value(json!({
                            "session_id": "s-synthetic", "status": "recording",
                            "started_at": "2026-11-23T09:00:00Z", "elapsed_s": 4.,
                            "health": { "tracks": [] }
                        }))
                        .unwrap(),
                    );
                });
            }
            current.state.update(cx, |state, cx| {
                state.attach_daemon(current.daemon.clone(), cx);
                if !recording {
                    state.daemon_progress(
                        &serde_json::from_value(json!({
                            "job_id": "synthetic", "kind": "import", "phase": "started"
                        }))
                        .unwrap(),
                        cx,
                    );
                }
            });
            let commands = shell.clone();
            menu::install_app_menu(
                Some(&current.state),
                move |command, cx| {
                    assert_eq!(command, AppCommand::Quit);
                    commands.borrow_mut().as_mut().unwrap().request_quit(
                        |cx| {
                            cx.global_mut::<QuitRequests>().0 += 1;
                            Shell::try_finish_quit(cx)
                        },
                        cx,
                    );
                },
                cx,
            );
            current.show_settings(Some(crate::state::SettingsPage::Storage), cx);
            let settings = cx.windows()[0];
            if recording {
                current.show_panel(PanelReason::Automatic, cx);
            }
            observe_shell_window_close(&shell, HostPlatform::MacOs, cx);
            (
                data,
                settings,
                current.panel.as_ref().map(|panel| panel.handle.into()),
            )
        });
        let mut visual = gpui::VisualTestContext::from_window(settings, cx);
        visual.simulate_resize(windows::px_size((1000., 1050.)));
        let click = |visual: &mut gpui::VisualTestContext, label| {
            let point = visual.update(|window, cx| {
                window.draw(cx).clear(cx);
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| node.label() == Some(label))
                    .unwrap_or_else(|| panic!("missing button {label}"))
                    .bounds()
                    .center()
            });
            visual.simulate_click(point, Default::default());
            visual.run_until_parked();
        };
        click(&mut visual, "Change…");
        visual.simulate_path_prompt_response(|_| Some(vec![target.clone()]));
        visual.run_until_parked();
        click(&mut visual, "Switch and restart");
        assert_eq!(Config::load(&data).unwrap().library, Some(prior.clone()));
        cx.update(|cx| cx.dispatch_action(&menu::QuitApp));
        cx.run_until_parked();
        let main = shell.borrow().as_ref().unwrap().window.unwrap();
        let mut visual = gpui::VisualTestContext::from_window(main.into(), cx);
        let tree = |window: &mut gpui::Window, cx: &mut App| {
            window.activate_a11y_for_tests();
            window.draw(cx).clear(cx);
            window.debug_a11y_tree_json().unwrap()
        };
        assert!(visual.update(tree).contains("A library switch is pending"));
        if let Some(panel) = panel {
            assert!(
                !cx.windows().contains(&panel),
                "Recording controls cover the prompt"
            );
            assert!(visual.update(tree).contains("recording continues"));
        }
        assert!(
            visual
                .update(tree)
                .contains("the library switch won't happen")
        );
        let cancel = choice == "Cancel switch and keep working";
        if cancel {
            cx.update(|cx| {
                let mut slot = shell.borrow_mut();
                let current = slot.as_mut().unwrap();
                current.show_panel(PanelReason::Automatic, cx);
                assert!(
                    current.panel.is_none(),
                    "a new event reopened Recording controls"
                );
            });
            visual.simulate_keystrokes("escape");
            visual.run_until_parked();
            let restored = shell
                .borrow()
                .as_ref()
                .unwrap()
                .panel
                .as_ref()
                .unwrap()
                .handle;
            assert!(
                cx.windows().contains(&restored.into()),
                "Recording controls should return"
            );
            assert!(!visual.update(tree).contains("A library switch is pending"));
            assert_eq!(Config::load(&data).unwrap().library, Some(prior.clone()));
            visual.update(|window, cx| window.dispatch_action(Box::new(menu::QuitApp), cx));
            visual.run_until_parked();

            // Work may finish while the choice is on screen.
            cx.update(|cx| {
                let slot = shell.borrow();
                let current = slot.as_ref().unwrap();
                current
                    .daemon
                    .update(cx, |daemon, _| daemon.panel.recording = None);
                let imports = crate::views::import_sheet::ImportRuns::global(cx);
                imports.update(cx, |_, cx| cx.notify());
            });
            Config::update(&data, |config| {
                config.app.open_at_login = Some(false);
                Ok(())
            })
            .unwrap();
            cx.run_until_parked();
            assert_eq!(restarts.get(), 0);
        }
        if cancel {
            assert!((0..8).any(|_| {
                let focused = visual.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    gpui::base::test_support::snapshots(window)
                        .iter()
                        .any(|node| node.label() == Some(choice) && node.focused() == Some(true))
                });
                if !focused {
                    visual.simulate_keystrokes("tab");
                }
                focused
            }));
            let keystroke = gpui::Keystroke::parse("space").unwrap();
            visual.simulate_event(gpui::KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            });
            visual.simulate_event(gpui::KeyUpEvent { keystroke });
        } else if choice == "Quit after recording starts" {
            cx.update(|cx| {
                let slot = shell.borrow();
                slot.as_ref().unwrap().daemon.update(cx, |daemon, cx| {
                    daemon.panel.recording = Some(
                        serde_json::from_value(json!({
                            "session_id": "s-late", "status": "recording",
                            "started_at": "2026-11-23T09:00:00Z", "elapsed_s": 4.,
                            "health": { "tracks": [] }
                        }))
                        .unwrap(),
                    );
                    cx.notify();
                });
            });
            click(&mut visual, "Quit now");
            assert_eq!(cx.update(|cx| cx.global::<QuitRequests>().0), 0);
            click(&mut visual, "Quit and keep recording");
        } else {
            click(&mut visual, choice);
        }
        assert!(!visual.update(tree).contains("A library switch is pending"));
        assert_eq!(
            cx.update(|cx| cx.global::<QuitRequests>().0),
            usize::from(!cancel)
        );
        assert_eq!(restarts.get(), 0);
        let saved = Config::load(&data).unwrap();
        assert_eq!(saved.library, Some(prior));
        if cancel {
            assert!(!saved.open_at_login());
        }
        let calls = agent.calls();
        let mut stops = calls.iter().filter_map(|call| match call {
            Call::RecordStop { session_id } => Some(session_id.as_str()),
            _ => None,
        });
        if choice == "Stop and save, then quit" {
            assert_eq!(stops.next(), Some("s-synthetic"));
        }
        assert_eq!(stops.next(), None);
    }

    #[gpui::test]
    fn r70_quit_can_cancel_the_pending_library_switch(cx: &mut TestAppContext) {
        pending_library_switch_quit(cx, "Cancel switch and keep working", true);
    }

    #[gpui::test]
    fn r70_quit_now_leaves_saved_library_unchanged(cx: &mut TestAppContext) {
        pending_library_switch_quit(cx, "Quit now", false);
    }

    #[gpui::test]
    fn r70_quit_and_keep_recording_leaves_saved_library_unchanged(cx: &mut TestAppContext) {
        pending_library_switch_quit(cx, "Quit and keep recording", true);
    }

    #[gpui::test]
    fn r70_quit_stop_and_save_leaves_saved_library_unchanged(cx: &mut TestAppContext) {
        pending_library_switch_quit(cx, "Stop and save, then quit", true);
    }

    #[gpui::test]
    fn r71_quit_now_asks_about_a_recording_that_started_after_the_prompt(cx: &mut TestAppContext) {
        pending_library_switch_quit(cx, "Quit after recording starts", false);
    }

    #[gpui::test]
    fn r70_quit_during_pre_commit_switching_withdraws_and_offers_cancel(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        use broscribe_ipc::Call;
        use broscribe_platform::fakes::FakeAgentInstanceProbe;
        use broscribe_platform::{AgentServiceStatus, Autostart};
        use broscribe_platform_native::ipc::Endpoint;
        use broscribe_platform_native::library_switch::test_support::{
            FakeSwitchAgentControls, spawn_fake_switch_agent_controlled,
        };
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        #[derive(Default)]
        struct QuitRequests(usize);
        impl gpui::Global for QuitRequests {}

        struct RunningAutostart;
        impl Autostart for RunningAutostart {
            fn is_enabled(&self) -> broscribe_core::Result<bool> {
                Ok(true)
            }
            fn set_enabled(&self, _: bool) -> broscribe_core::Result<()> {
                Ok(())
            }
            fn agent_status(&self) -> broscribe_core::Result<AgentServiceStatus> {
                Ok(AgentServiceStatus::Running)
            }
            fn start(&self) -> broscribe_core::Result<()> {
                Ok(())
            }
        }
        struct AliveFlag {
            pid: u32,
            alive: Arc<AtomicBool>,
        }
        impl broscribe_platform::ProcessProbe for AliveFlag {
            fn current_pid(&self) -> u32 {
                1
            }
            fn is_alive(&self, pid: u32) -> bool {
                pid == self.pid && self.alive.load(Ordering::Acquire)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let agent = shell_agent();
        let shell = shell_fixture(cx, dir.path(), agent, FakeNotifier::default());
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let restarts = Rc::new(std::cell::Cell::new(0));
        let seen = restarts.clone();
        let _watch = cx.update(|cx| cx.on_app_restart(move |_| seen.set(seen.get() + 1)));

        let (data, prior, settings) = cx.update(|cx| {
            cx.set_global(QuitRequests::default());
            let mut slot = shell.borrow_mut();
            let current = slot.as_mut().unwrap();
            let data = current.state.read(cx).paths().data_dir.clone();
            let prior = current.state.read(cx).library().root().to_path_buf();
            Config::update(&data, |config| {
                config.library = Some(prior.clone());
                Ok(())
            })
            .unwrap();
            let commands = shell.clone();
            menu::install_app_menu(
                Some(&current.state),
                move |command, cx| {
                    assert_eq!(command, AppCommand::Quit);
                    commands.borrow_mut().as_mut().unwrap().request_quit(
                        |cx| {
                            cx.global_mut::<QuitRequests>().0 += 1;
                            Shell::try_finish_quit(cx)
                        },
                        cx,
                    );
                },
                cx,
            );
            current.show_settings(Some(crate::state::SettingsPage::Storage), cx);
            let main = current.window.unwrap();
            let settings = main
                .update(cx, |root, _, cx| {
                    root.view()
                        .clone()
                        .downcast::<ui::MainWindow>()
                        .unwrap()
                        .read(cx)
                        .settings_entity()
                        .unwrap()
                })
                .unwrap();
            (data, prior, settings)
        });
        let main = shell.borrow().as_ref().unwrap().window.unwrap();
        let mut visual = gpui::VisualTestContext::from_window(main.into(), cx);
        visual.run_until_parked();

        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let acquired = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let fake_agent = spawn_fake_switch_agent_controlled(
            data.clone(),
            prior.clone(),
            58_001,
            FakeSwitchAgentControls {
                hold_after_acquire: Some((Arc::clone(&acquired), Arc::clone(&release))),
                ..Default::default()
            },
            Arc::clone(&calls),
            Arc::clone(&alive),
        );
        let deps_factory: crate::views::settings::LibrarySwitchDepsFactory = Arc::new({
            let alive = Arc::clone(&alive);
            move || crate::views::settings::OwnedSwitchDeps {
                autostart: Box::new(RunningAutostart),
                agent_instance: Box::new(FakeAgentInstanceProbe::default()),
                process: Box::new(AliveFlag {
                    pid: 58_001,
                    alive: Arc::clone(&alive),
                }),
                timeout: Duration::from_secs(15),
            }
        });
        settings.update(&mut visual, |view, cx| {
            view.set_library_switch_deps_for_test(deps_factory);
            view.select_library_for_test(target.clone(), cx);
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !acquired.load(Ordering::Acquire) {
            visual.run_until_parked();
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for pre-commit acquire"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        // Before commit, status copy does not misleadingly claim Quit is blocked.
        visual.update(|window, cx| {
            window.activate_a11y_for_tests();
            window.draw(cx).clear(cx);
            let a11y = window.debug_a11y_tree_json().unwrap();
            assert!(
                a11y.contains("Preparing to switch to"),
                "expected pre-commit preparing copy, got: {a11y}"
            );
            assert!(
                !a11y.contains("You can quit when it finishes."),
                "pre-commit copy must not claim Quit is blocked: {a11y}"
            );
        });

        // Trigger Quit during pre-commit Switching: prompt opens (not blocked),
        // and choosing "Cancel switch and keep working" cancels cleanly without committing.
        visual.update(|window, cx| window.dispatch_action(Box::new(menu::QuitApp), cx));
        visual.run_until_parked();
        let click = |visual: &mut gpui::VisualTestContext, label: &str| {
            let center = visual.update(|window, cx| {
                window.activate_a11y_for_tests();
                window.draw(cx).clear(cx);
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| node.label() == Some(label))
                    .expect(label)
                    .bounds()
                    .center()
            });
            visual.simulate_click(center, gpui::Modifiers::none());
            visual.run_until_parked();
        };
        click(&mut visual, "Cancel switch and keep working");
        release.store(true, Ordering::Release);

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            visual.run_until_parked();
            if settings.read_with(&visual, |view, _| view.library_switch_is_idle_for_test()) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for cancelled pre-commit switch"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(restarts.get(), 0);
        assert_eq!(visual.update(|_, cx| cx.global::<QuitRequests>().0), 0);
        assert_eq!(Config::load(&data).unwrap().library, Some(prior));
        assert!(!calls.lock().unwrap().iter().any(|m| m == "daemon.stop"));

        if let Some(mut client) = broscribe_platform_native::ipc::Client::connect_daemon(
            &Endpoint::new(&data),
            Duration::from_secs(1),
        )
        .unwrap()
        {
            let _ = client.call(Call::Shutdown);
        }
        fake_agent.join().unwrap();
    }

    #[gpui::test]
    fn stale_tray_menu_uses_recording_controls_when_the_main_window_is_closed(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::{AnnouncementPriority, fakes::FakeAnnouncer};
        use gpui::{VisualTestContext, px, size};

        let announcer = Arc::new(FakeAnnouncer::new());
        cx.update(|cx| ui::install_announcer(announcer.clone(), cx));
        let dir = tempfile::tempdir().unwrap();
        let agent = shell_agent();
        let shell = shell_fixture(cx, dir.path(), agent.clone(), FakeNotifier::default());
        let reason = crate::i18n::Key::NoticeMenuRefusalStatusChanged;
        let panel = cx.update(|cx| {
            let mut slot = shell.borrow_mut();
            let shell = slot.as_mut().unwrap();
            shell.app_command(AppCommand::MenuRefused(reason), cx);
            assert!(shell.window.is_none());
            ui::apply_reading_size(broscribe_core::config::ReadingSize::Largest, cx);
            shell.panel.as_ref().unwrap().handle
        });
        let mut visual = VisualTestContext::from_window(panel.into(), cx);
        visual.simulate_resize(size(px(420.), px(900.)));
        let expected = format!(
            "{} {}",
            crate::i18n::t_in(
                crate::i18n::Locale::EnUs,
                crate::i18n::Key::NoticeMenuRefusalTitle,
            ),
            crate::i18n::t_in(crate::i18n::Locale::EnUs, reason),
        );
        visual.update(|window, cx| {
            window.activate_a11y_for_tests();
            window.draw(cx).clear(cx);
            let tree: Value =
                serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
            let notice = tree["nodes"]
                .as_object()
                .unwrap()
                .values()
                .find(|node| node["element_id"] == r#"Name("command-notice")"#)
                .expect("recording controls show the refusal");
            assert_eq!(notice["aria"]["role"], "Alert");
            assert_eq!(notice["aria"]["label"], expected);
        });
        let banner = visual.debug_bounds("command-notice-banner").unwrap();
        assert!(
            banner.right() <= px(420.) && banner.bottom() <= px(900.),
            "{banner:?}"
        );
        assert!(!visual.has_pending_prompt());
        visual.run_until_parked();
        assert!(announcer.take().iter().any(|(words, priority)| {
            words == &expected && *priority == AnnouncementPriority::High
        }));
        assert!(agent.calls().is_empty());
    }

    #[gpui::test]
    fn r21_stale_tray_menu_uses_the_key_recording_controls_over_visible_main(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let shell = shell_fixture(cx, dir.path(), shell_agent(), FakeNotifier::default());
        let (main, panel) = cx.update(|cx| {
            let mut slot = shell.borrow_mut();
            let shell = slot.as_mut().unwrap();
            shell.show(None, cx);
            shell.show_panel(PanelReason::Command, cx);
            (shell.window.unwrap(), shell.panel.as_ref().unwrap().handle)
        });
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.active_window()), Some(panel.into()));
        main.update(cx, |_, window, _| assert!(window.is_visible()))
            .unwrap();
        cx.update(|cx| {
            shell
                .borrow_mut()
                .as_mut()
                .unwrap()
                .menu_refused(crate::i18n::Key::NoticeMenuRefusalViewChanged, cx)
        });
        assert_eq!(cx.update(|cx| cx.active_window()), Some(panel.into()));
        gpui::VisualTestContext::from_window(panel.into(), cx).update(|window, cx| {
            window.activate_a11y_for_tests();
            window.draw(cx).clear(cx);
            assert!(
                window
                    .debug_a11y_tree_json()
                    .unwrap()
                    .contains(crate::i18n::t_in(
                        crate::i18n::Locale::EnUs,
                        crate::i18n::Key::NoticeMenuRefusalViewChanged,
                    ))
            );
        });
    }

    #[gpui::test]
    fn r21_stale_tray_menu_raises_background_main(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let shell = shell_fixture(cx, dir.path(), shell_agent(), FakeNotifier::default());
        let (main, other) = cx.update(|cx| {
            let mut slot = shell.borrow_mut();
            let shell = slot.as_mut().unwrap();
            shell.show(None, cx);
            let other = cx
                .open_window_sync(gpui::WindowOptions::default(), |_, cx| {
                    cx.new(|_| gpui::Empty)
                })
                .unwrap();
            other
                .update(cx, |_, window, _| window.activate_window())
                .unwrap();
            (shell.window.unwrap(), other)
        });
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.active_window()), Some(other.into()));
        cx.update(|cx| {
            shell
                .borrow_mut()
                .as_mut()
                .unwrap()
                .menu_refused(crate::i18n::Key::NoticeMenuRefusalViewChanged, cx)
        });
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.active_window()), Some(main.into()));
        cx.update(|cx| {
            let mut slot = shell.borrow_mut();
            let shell = slot.as_mut().unwrap();
            shell.menu_refused(crate::i18n::Key::NoticeMenuRefusalRecordingChanged, cx);
            assert!(shell.panel.is_none());
        });
        gpui::VisualTestContext::from_window(main.into(), cx).update(|window, cx| {
            window.activate_a11y_for_tests();
            window.draw(cx).clear(cx);
            assert!(
                window
                    .debug_a11y_tree_json()
                    .unwrap()
                    .contains(crate::i18n::t_in(
                        crate::i18n::Locale::EnUs,
                        crate::i18n::Key::NoticeMenuRefusalRecordingChanged,
                    ))
            );
        });
    }

    #[gpui::test]
    fn only_a_login_launch_without_a_tray_shows_the_main_window_unfocused(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let shell = shell_fixture(cx, dir.path(), shell_agent(), FakeNotifier::default());
        let slot = shell.borrow();
        let Shell { state, deps, .. } = slot.as_ref().unwrap();
        state.update(cx, |state, cx| state.navigate(Route::people(), cx));
        let sentinel = cx.add_window(|_, _| gpui::Empty);
        sentinel
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        let mut args = Args::try_parse_from(["broscribe-app", "--accessory"]).unwrap();
        let _host = FakeStatusIconPlace::new(StatusIconPlace::NoTrayHost);
        assert!(
            cx.update(|cx| open_initial_window(&args, false, state, deps, cx))
                .unwrap()
                .is_none()
        );
        args.at_login = true;
        let main = cx
            .update(|cx| open_initial_window(&args, false, state, deps, cx))
            .unwrap()
            .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.active_window()), Some(sentinel.into()));
        main.update(cx, |_, window, cx| {
            assert!(window.visibility().is_visible());
            assert!(window.focused(cx).is_none());
            assert_eq!(state.read(cx).route(), &Route::people());
            assert_eq!(cx.windows().len(), 2, "a deferred assistant stays closed");
        })
        .unwrap();
        for place in [
            StatusIconPlace::SystemTray,
            StatusIconPlace::MenuBar,
            StatusIconPlace::NotificationArea,
        ] {
            let _host = FakeStatusIconPlace::new(place);
            assert!(
                cx.update(|cx| open_initial_window(&args, true, state, deps, cx))
                    .unwrap()
                    .is_none()
            );
        }
        state.update(cx, |state, cx| state.set_config(Config::default(), cx));
        cx.update(|cx| open_initial_window(&args, false, state, deps, cx))
            .unwrap()
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            4,
            "fresh setup opens alongside the main window"
        );
        assert_eq!(cx.update(|cx| cx.active_window()), Some(sentinel.into()));
    }

    #[gpui::test]
    fn main_window_close_posts_platform_notice_once_across_launches(cx: &mut TestAppContext) {
        use broscribe_platform::system::NotificationDelivery;

        for (host, destination) in [
            (
                HostPlatform::Windows,
                Some("the Start menu or from Show hidden icons (^) on the taskbar."),
            ),
            (HostPlatform::Linux, Some("your app launcher.")),
            (HostPlatform::MacOs, None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let notifier = FakeNotifier::default();
            *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
            for _ in 0..2 {
                let agent = shell_agent();
                let shell = shell_fixture(cx, dir.path(), agent.clone(), notifier.clone());
                cx.update(|cx| {
                    observe_shell_window_close(&shell, host, cx);
                    shell.borrow_mut().as_mut().unwrap().show(None, cx);
                });
                let other = cx.add_window(|_, _| gpui::Empty);
                let previous = notifier.actions.lock().unwrap().len();
                other
                    .update(cx, |_, window, _| window.remove_window())
                    .unwrap();
                cx.run_until_parked();
                assert_eq!(notifier.actions.lock().unwrap().len(), previous);
                let home = shell.borrow().as_ref().unwrap().window.unwrap();
                home.update(cx, |_, window, _| window.remove_window())
                    .unwrap();
                cx.run_until_parked();
                assert!(shell.borrow().as_ref().unwrap().window.is_none());
                assert!(agent.calls().is_empty());
                // The close observer owns a strong reference for the life of the app.
                shell.borrow_mut().take();
            }
            let notices = notifier.actions.lock().unwrap();
            if let Some(destination) = destination {
                let [notice] = notices.as_slice() else {
                    panic!("expected one notice, got {notices:?}");
                };
                assert_eq!(notice.id, "window-closed");
                assert_eq!(notice.title, "BroScribe is still running");
                assert_eq!(
                    notice.body,
                    format!("Recording and processing continue. Open BroScribe from {destination}")
                );
                assert!(notice.actions.is_empty());
                assert!(notice.opens_on_click);
                assert!(dir.path().join("state/window-closed-shown").is_file());
            } else {
                assert!(notices.is_empty());
            }
        }
    }

    #[gpui::test]
    fn cold_settings_window_close_without_shell_adoption_posts_platform_notice(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::system::NotificationDelivery;

        for (host, expected_body) in [
            (
                HostPlatform::Linux,
                "Recording and processing continue. Open BroScribe from your app launcher.",
            ),
            (
                HostPlatform::Windows,
                "Recording and processing continue. Open BroScribe from the Start menu or from Show hidden icons (^) on the taskbar.",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let notifier = FakeNotifier::default();
            *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
            let shell = shell_fixture(cx, dir.path(), shell_agent(), notifier.clone());
            cx.update(|cx| {
                observe_shell_window_close(&shell, host, cx);
                let slot = shell.borrow();
                let s = slot.as_ref().unwrap();
                assert!(s.window.is_none());
                ui::settings_window::show(
                    &s.state,
                    &s.deps,
                    Some(crate::state::SettingsPage::General),
                    cx,
                )
                .unwrap();
                assert!(s.window.is_none());
            });
            let handle = cx.update(|cx| ui::settings_window::live_main_window(cx).unwrap());
            handle
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
            cx.run_until_parked();
            cx.update(|cx| {
                assert!(ui::settings_window::live_main_window(cx).is_none());
            });
            let notices = notifier.actions.lock().unwrap();
            let [notice] = notices.as_slice() else {
                panic!("expected one notice, got {notices:?}");
            };
            assert_eq!(notice.id, "window-closed");
            assert_eq!(notice.title, "BroScribe is still running");
            assert_eq!(notice.body, expected_body);
            shell.borrow_mut().take();
        }
    }

    #[gpui::test]
    fn closing_controls_during_capture_posts_one_notice_and_leaves_capture_running(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::system::NotificationDelivery;
        for (host, place, title, reopen) in [
            (
                HostPlatform::MacOs,
                StatusIconPlace::MenuBar,
                "Still Recording",
                "menu bar",
            ),
            (
                HostPlatform::MacOs,
                StatusIconPlace::NoTrayHost,
                "Still Recording",
                "Window › Show Recording Controls",
            ),
            (
                HostPlatform::Windows,
                StatusIconPlace::NotificationArea,
                "Still recording",
                "Show hidden icons (^)",
            ),
            (
                HostPlatform::Linux,
                StatusIconPlace::SystemTray,
                "Still recording",
                "system tray",
            ),
            (
                HostPlatform::Linux,
                StatusIconPlace::NoTrayHost,
                "Still recording",
                "Recording button",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let notifier = FakeNotifier::default();
            *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
            for _ in 0..2 {
                let agent = shell_agent();
                let shell = shell_fixture(cx, dir.path(), agent.clone(), notifier.clone());
                cx.update(|cx| {
                    ui::remember_status_icon_place(place, cx);
                    observe_shell_window_close(&shell, host, cx);
                    let mut slot = shell.borrow_mut();
                    let shell = slot.as_mut().unwrap();
                    shell.daemon.update(cx, |daemon, _| daemon.panel.recording = Some(serde_json::from_value(json!({
                        "session_id": "synthetic", "status": "recording", "started_at": "2026-11-23T09:00:00Z", "elapsed_s": 4., "health": { "tracks": [] }
                    })).unwrap()));
                    shell.show_panel(PanelReason::Automatic, cx);
                });
                let panel = shell
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .panel
                    .as_ref()
                    .unwrap()
                    .handle;
                panel
                    .update(cx, |_, window, _| window.remove_window())
                    .unwrap();
                cx.run_until_parked();
                let mut slot = shell.borrow_mut();
                let shell = slot.take().unwrap();
                assert!(shell.panel.is_none());
                assert!(
                    shell
                        .daemon
                        .read_with(cx, |daemon, _| daemon.panel.recording.is_some())
                );
                assert!(agent.calls().iter().all(|call| !matches!(
                    call,
                    Call::RecordStop { .. } | Call::RecordDiscard { .. }
                )));
            }
            let notices = notifier.actions.lock().unwrap();
            let [notice] = notices.as_slice() else {
                panic!("expected one notice, got {notices:?}");
            };
            assert_eq!(
                (notice.id.as_str(), notice.title.as_str()),
                ("still-recording", title)
            );
            assert!(notice.body.contains(reopen));
            assert!(notice.opens_on_click);
            assert!(dir.path().join("state/still-recording-shown").is_file());
        }
    }

    #[gpui::test]
    fn shell_notifications_use_active_locale_and_localized_window_menu_item(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::system::NotificationDelivery;

        let dir = tempfile::tempdir().unwrap();
        let notifier = FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
        let agent = shell_agent();
        let shell = shell_fixture(cx, dir.path(), agent, notifier.clone());
        cx.update(|cx| {
            crate::i18n::apply_locale(crate::i18n::Locale::FrFr, cx);
            ui::remember_status_icon_place(StatusIconPlace::NoTrayHost, cx);
            let mut slot = shell.borrow_mut();
            let shell = slot.as_mut().unwrap();
            shell.notifications.update(cx, |notify, cx| {
                notify.main_window_closed(HostPlatform::Linux, cx);
                notify.recording_controls_closed(HostPlatform::MacOs, cx);
            });
        });
        let notices = notifier.actions.lock().unwrap();
        let [window_notice, panel_notice] = notices.as_slice() else {
            panic!("expected two notices, got {notices:?}");
        };
        assert_eq!(window_notice.title, "BroScribe continue de fonctionner");
        assert!(
            window_notice.body.contains("lanceur d’applications"),
            "{window_notice:?}"
        );
        assert_eq!(panel_notice.title, "Enregistrement en cours");
        assert!(
            panel_notice
                .body
                .contains("Window › Ouvrir les contrôles d’enregistrement"),
            "{panel_notice:?}"
        );
    }

    #[gpui::test]
    fn r20_a_cold_taskbar_start_uses_the_connected_idle_agent(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let transport = shell_agent();
        let shell = shell_fixture(cx, dir.path(), transport.clone(), FakeNotifier::default());
        cx.update(|cx| {
            let mut slot = shell.borrow_mut();
            let shell = slot.as_mut().unwrap();
            let generation = shell
                .daemon
                .read(cx)
                .recording_menu_generation()
                .wrapping_add(1);
            shell.dock_command(DockCommand::StartRecording(generation), true, cx);
        });
        cx.run_until_parked();
        assert!(
            transport
                .calls()
                .iter()
                .any(|call| matches!(call, Call::RecordStart(_))),
            "a Start recording task published by an earlier process must work at cold launch",
        );
    }

    #[gpui::test]
    fn r19_a_forwarded_taskbar_stop_cannot_target_a_replacement(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::FakeJumpList;
        let dir = tempfile::tempdir().unwrap();
        let transport = shell_agent();
        let shell = shell_fixture(cx, dir.path(), transport.clone(), FakeNotifier::default());
        let daemon = shell.borrow().as_ref().unwrap().daemon.clone();
        let jump_list = FakeJumpList::default();
        cx.update(|cx| {
            menu::install_dock_menu(false, Some(Box::new(jump_list.clone())), &daemon, cx)
        });
        let set_recording = |cx: &mut TestAppContext, session_id| {
            let snapshot = serde_json::from_value(json!({
                "pid": 42, "version": "test", "protocol": broscribe_ipc::PROTOCOL_VERSION,
                "library": "/synthetic/library",
                "recording": {
                    "session_id": session_id, "status": "recording",
                    "started_at": "2026-11-23T09:00:00Z",
                    "elapsed_s": 14., "health": { "tracks": [] }
                },
                "jobs": { "running": null, "waiting": 0, "deferred": 0 },
                "preview": { "state": "off" }
            }))
            .unwrap();
            daemon.update(cx, |daemon, cx| {
                daemon.received(Event::State(Box::new(snapshot)), cx);
            });
            cx.run_until_parked();
        };
        let latest = || {
            jump_list
                .0
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .iter()
                .find(|item| item.label == "Stop and save recording")
                .unwrap()
                .command
        };
        let forward = |command, cx: &mut TestAppContext| {
            let line = HandoffRequest::Dock(command).word();
            let Some(HandoffRequest::Dock(command)) = HandoffRequest::parse(&line) else {
                panic!("expected a forwarded jump-list action");
            };
            cx.update(|cx| {
                shell
                    .borrow_mut()
                    .as_mut()
                    .unwrap()
                    .dock_command(command, false, cx)
            });
            cx.run_until_parked();
        };
        set_recording(cx, "synthetic-a");
        let old = latest();
        set_recording(cx, "synthetic-b");
        forward(old, cx);
        assert!(
            transport
                .calls()
                .iter()
                .all(|call| !matches!(call, Call::RecordStop { .. }))
        );
        forward(latest(), cx);
        assert!(transport.calls().contains(&Call::RecordStop {
            session_id: "synthetic-b".into()
        }));
    }

    #[gpui::test]
    fn shell_open_preserves_route_and_menu_recording_keeps_focus(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let transport = shell_agent();
        let shell = shell_fixture(cx, dir.path(), transport.clone(), FakeNotifier::default());
        let shell = cx.update(|cx| {
            let (state, daemon) = {
                let current = shell.borrow();
                let current = current.as_ref().unwrap();
                (current.state.clone(), current.daemon.clone())
            };
            state.update(cx, |state, cx| state.attach_daemon(daemon, cx));
            let commands = shell.clone();
            menu::install_app_menu(
                Some(&state),
                move |command, cx| {
                    commands
                        .borrow_mut()
                        .as_mut()
                        .unwrap()
                        .app_command(command, cx)
                },
                cx,
            );
            state.update(cx, |state, cx| state.navigate(Route::people(), cx));
            cx.dispatch_action(&menu::OpenBroScribe);
            shell
        });
        cx.run_until_parked();
        let home = shell.borrow().as_ref().unwrap().window.unwrap();
        let state = shell.borrow().as_ref().unwrap().state.clone();
        assert_eq!(
            state.read_with(cx, |state, _| state.route().clone()),
            Route::people()
        );
        home.update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        cx.update(|cx| cx.dispatch_action(&menu::OpenBroScribe));
        cx.run_until_parked();
        let reopened = shell.borrow().as_ref().unwrap().window.unwrap();
        assert_ne!(reopened, home);
        assert_eq!(
            state.read_with(cx, |state, _| state.route().clone()),
            Route::people()
        );
        cx.run_until_parked();
        cx.update(|cx| cx.dispatch_action(&menu::OpenBroScribe));
        assert_eq!(shell.borrow().as_ref().unwrap().window, Some(reopened));
        cx.update(|cx| {
            shell.borrow_mut().as_mut().unwrap().show_settings(None, cx);
            cx.dispatch_action(&menu::KeyboardShortcuts);
        });
        cx.run_until_parked();
        cx.update_window(reopened.into(), |_, window, cx| {
            use gpui::component::WindowExt as _;
            assert!(
                window.has_active_dialog(cx),
                "Keyboard shortcuts opens in the main window"
            );
            window.close_dialog(cx);
        })
        .unwrap();
        let active = cx.update(|cx| cx.active_window());
        cx.update(|cx| cx.dispatch_action(&menu::BeginRecording));
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.active_window()), active);
        let recording: broscribe_ipc::RecordingState = serde_json::from_value(json!({
            "session_id": "s-synthetic", "status": "paused", "started_at": "2026-11-23T09:00:00Z",
            "elapsed_s": 4., "health": { "tracks": [] }
        }))
        .unwrap();
        shell
            .borrow()
            .as_ref()
            .unwrap()
            .daemon
            .update(cx, |daemon, _| daemon.panel.recording = Some(recording));
        cx.update(|cx| {
            let mut shell = shell.borrow_mut();
            let shell = shell.as_mut().unwrap();
            let command = menu::dock_recording_command(
                DockCommand::StopRecording(shell.daemon.read(cx).recording_menu_generation()),
                shell.daemon.read(cx),
                false,
            )
            .unwrap();
            shell.app_command(AppCommand::Record(command), cx);
        });
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.active_window()), active);
        let calls = transport.calls();
        let recording_calls: Vec<_> = calls
            .iter()
            .filter(|call| matches!(call, Call::RecordStart(_) | Call::RecordStop { .. }))
            .collect();
        assert!(matches!(recording_calls.as_slice(),
            [Call::RecordStart(_), Call::RecordStop { session_id }]
                if session_id == "s-synthetic"));
    }

    #[test]
    fn startup_section_restores_actions_and_resets_transient_routes_to_today() {
        assert_eq!(
            restorable_section(ui_state::Section::Actions),
            ui_state::Section::Actions
        );
        for persistent in [
            ui_state::Section::Today,
            ui_state::Section::Meetings,
            ui_state::Section::Review,
            ui_state::Section::People,
        ] {
            assert_eq!(restorable_section(persistent), persistent);
        }
        for transient in [
            ui_state::Section::Search,
            ui_state::Section::Activity,
            ui_state::Section::Live,
            ui_state::Section::Import,
            ui_state::Section::Dictation,
        ] {
            assert_eq!(restorable_section(transient), ui_state::Section::Today);
        }
    }

    #[gpui::test]
    fn notification_show_leaves_settings_when_underlying_route_already_matches(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let shell = shell_fixture(cx, dir.path(), shell_agent(), FakeNotifier::default());
        let seed = cx.update(|cx| {
            let mut slot = shell.borrow_mut();
            let shell = slot.as_mut().unwrap();
            crate::views::person_picker::fixtures::seed(shell.state.read(cx).library())
        });

        let main = cx.update(|cx| {
            let mut slot = shell.borrow_mut();
            let shell = slot.as_mut().unwrap();
            shell.show(Some(Route::Meetings), cx);
            shell.window.unwrap()
        });
        let visual = gpui::VisualTestContext::from_window(main.into(), cx);
        visual.run_until_parked();
        cx.update(|cx| {
            let mut slot = shell.borrow_mut();
            let shell = slot.as_mut().unwrap();
            ui::settings_window::show(
                &shell.state,
                &shell.deps,
                Some(crate::state::SettingsPage::General),
                cx,
            )
            .unwrap();
        });
        visual.run_until_parked();

        // Notification opening Meetings while already on Meetings behind Settings must leave Settings.
        cx.update(|cx| {
            assert!(ui::settings_window::host_settings_open_for_test(cx));
            let mut slot = shell.borrow_mut();
            let shell = slot.as_mut().unwrap();
            shell.show(Some(Route::Meetings), cx);
        });
        visual.run_until_parked();
        cx.update(|cx| {
            assert!(!ui::settings_window::host_settings_open_for_test(cx));
            assert_eq!(
                shell.borrow().as_ref().unwrap().state.read(cx).route(),
                &Route::Meetings
            );
        });

        // Same when opening a seeded meeting while Settings sits over that same meeting route.
        cx.update(|cx| {
            let mut slot = shell.borrow_mut();
            let shell = slot.as_mut().unwrap();
            shell.show(Some(Route::meeting(seed.meeting.clone())), cx);
        });
        visual.run_until_parked();
        cx.update(|cx| {
            let mut slot = shell.borrow_mut();
            let shell = slot.as_mut().unwrap();
            ui::settings_window::show(
                &shell.state,
                &shell.deps,
                Some(crate::state::SettingsPage::General),
                cx,
            )
            .unwrap();
        });
        visual.run_until_parked();
        cx.update(|cx| {
            assert!(ui::settings_window::host_settings_open_for_test(cx));
            shell
                .borrow_mut()
                .as_mut()
                .unwrap()
                .show(Some(Route::meeting(seed.meeting.clone())), cx);
        });
        visual.run_until_parked();
        cx.update(|cx| {
            assert!(!ui::settings_window::host_settings_open_for_test(cx));
            assert_eq!(
                shell.borrow().as_ref().unwrap().state.read(cx).route(),
                &Route::meeting(seed.meeting.clone())
            );
        });
    }

    #[test]
    fn library_reload_treats_missing_open_library_as_different_and_requires_valid_destination() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let default_lib = dir.path().join("default-lib");
        let new_lib = dir.path().join("new-lib");
        let gone_lib = dir.path().join("gone-lib");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&default_lib).unwrap();
        std::fs::create_dir_all(&new_lib).unwrap();

        let mut config = Config::default();
        config.library = Some(new_lib.clone());
        config.save(&data).unwrap();

        // Missing old library is treated as different from the valid destination.
        assert_eq!(
            library_reload_same(&data, &default_lib, &gone_lib),
            Some(false)
        );
        // Same library returns Some(true).
        assert_eq!(
            library_reload_same(&data, &default_lib, &new_lib),
            Some(true)
        );
        // Existing different library returns Some(false).
        assert_eq!(
            library_reload_same(&data, &default_lib, &default_lib),
            Some(false)
        );
        // Invalid/missing destination still fails closed (None -> refused).
        config.library = Some(dir.path().join("missing-destination"));
        config.save(&data).unwrap();
        assert_eq!(library_reload_same(&data, &default_lib, &new_lib), None);
    }

    #[gpui::test]
    fn reload_handoff_waits_for_writer_flush_or_bound_before_restart(cx: &mut TestAppContext) {
        use std::cell::Cell;

        let dir = tempfile::tempdir().unwrap();
        let shell = shell_fixture(cx, dir.path(), shell_agent(), FakeNotifier::default());
        let (state, imports) = cx.update(|cx| {
            (
                shell.borrow().as_ref().unwrap().state.clone(),
                crate::views::import_sheet::ImportRuns::global(cx),
            )
        });
        let reload_pending = Rc::new(Cell::new(false));
        let restarted = Rc::new(Cell::new(0usize));

        // 1. Confirmed flush ack triggers restart once.
        let (handoff, reply, ack) =
            broscribe_platform::Handoff::new_with_ack(HandoffRequest::ReloadLibrary);
        cx.update(|cx| {
            let restarted = restarted.clone();
            finish_reload_handoff(
                handoff,
                false,
                state.clone(),
                imports.clone(),
                reload_pending.clone(),
                move |_| restarted.set(restarted.get() + 1),
                cx,
            );
        });
        assert_eq!(
            reply.try_recv(),
            Ok(broscribe_platform::shell::HANDOFF_DONE)
        );
        cx.run_until_parked();
        assert_eq!(
            restarted.get(),
            0,
            "restart must wait for the listener to flush the reply"
        );
        ack.flushed();
        cx.run_until_parked();
        assert_eq!(restarted.get(), 1);
        assert!(!reload_pending.get());

        // 2. If the writer stalls without dropping, the bounded wait triggers restart.
        let (handoff, reply, _held_ack) =
            broscribe_platform::Handoff::new_with_ack(HandoffRequest::ReloadLibrary);
        cx.update(|cx| {
            let restarted = restarted.clone();
            finish_reload_handoff(
                handoff,
                false,
                state.clone(),
                imports.clone(),
                reload_pending.clone(),
                move |_| restarted.set(restarted.get() + 1),
                cx,
            );
        });
        assert_eq!(
            reply.try_recv(),
            Ok(broscribe_platform::shell::HANDOFF_DONE)
        );
        cx.executor()
            .advance_clock(broscribe_platform::shell::HANDOFF_FLUSH_WAIT);
        cx.run_until_parked();
        assert_eq!(restarted.get(), 2);

        // 3. Same library replies done without restarting.
        let (handoff, reply, ack) =
            broscribe_platform::Handoff::new_with_ack(HandoffRequest::ReloadLibrary);
        cx.update(|cx| {
            let restarted = restarted.clone();
            finish_reload_handoff(
                handoff,
                true,
                state.clone(),
                imports.clone(),
                reload_pending.clone(),
                move |_| restarted.set(restarted.get() + 1),
                cx,
            );
        });
        assert_eq!(
            reply.try_recv(),
            Ok(broscribe_platform::shell::HANDOFF_DONE)
        );
        ack.flushed();
        cx.run_until_parked();
        assert_eq!(restarted.get(), 2);

        // 4. Dropped ack (failed write) must NOT trigger a restart.
        let (handoff, reply, failed_ack) =
            broscribe_platform::Handoff::new_with_ack(HandoffRequest::ReloadLibrary);
        cx.update(|cx| {
            let restarted = restarted.clone();
            finish_reload_handoff(
                handoff,
                false,
                state.clone(),
                imports.clone(),
                reload_pending.clone(),
                move |_| restarted.set(restarted.get() + 1),
                cx,
            );
        });
        assert_eq!(
            reply.try_recv(),
            Ok(broscribe_platform::shell::HANDOFF_DONE)
        );
        drop(failed_ack);
        cx.run_until_parked();
        assert_eq!(
            restarted.get(),
            2,
            "failed reply write must not restart the app"
        );
        assert!(!reload_pending.get());

        // 5. Expired handoff (listener already timed out and replied refused) must NOT restart.
        let (handoff, reply, _ack) =
            broscribe_platform::Handoff::new_with_ack(HandoffRequest::ReloadLibrary);
        drop(reply);
        cx.update(|cx| {
            let restarted = restarted.clone();
            finish_reload_handoff(
                handoff,
                false,
                state.clone(),
                imports.clone(),
                reload_pending.clone(),
                move |_| restarted.set(restarted.get() + 1),
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            restarted.get(),
            2,
            "expired/refused handoff must never restart the app"
        );
        assert!(!reload_pending.get());

        // 6. Both FakeInstanceChannel::deliver and FakeInstanceChannel::request
        // deliver `done` consistently through `finish_reload_handoff` and trigger restart.
        use broscribe_platform::InstanceChannel as _;
        use broscribe_platform::fakes::FakeInstanceChannel;
        use broscribe_platform::shell::next_handoff_blocking;

        let channel = Arc::new(FakeInstanceChannel::new());
        let (sender, mut requests) = broscribe_platform::handoff_channel();
        let _listener = channel.listen(sender).unwrap();

        let delivered_reply = channel.deliver(HandoffRequest::ReloadLibrary).unwrap();
        let handoff = next_handoff_blocking(&mut requests).expect("delivered handoff");
        cx.update(|cx| {
            let restarted = restarted.clone();
            finish_reload_handoff(
                handoff,
                false,
                state.clone(),
                imports.clone(),
                reload_pending.clone(),
                move |_| restarted.set(restarted.get() + 1),
                cx,
            );
        });
        assert_eq!(
            delivered_reply.try_recv(),
            Ok(broscribe_platform::shell::HANDOFF_DONE)
        );
        cx.run_until_parked();
        assert_eq!(
            restarted.get(),
            3,
            "FakeInstanceChannel::deliver must trigger reload restart"
        );

        let req_channel = Arc::clone(&channel);
        let requester = std::thread::spawn(move || {
            req_channel.request(
                HandoffRequest::ReloadLibrary,
                std::time::Duration::from_secs(2),
            )
        });
        let handoff = next_handoff_blocking(&mut requests).expect("requested handoff");
        cx.update(|cx| {
            let restarted = restarted.clone();
            finish_reload_handoff(
                handoff,
                false,
                state.clone(),
                imports.clone(),
                reload_pending.clone(),
                move |_| restarted.set(restarted.get() + 1),
                cx,
            );
        });
        assert_eq!(
            requester.join().unwrap().unwrap(),
            broscribe_platform::shell::HANDOFF_DONE
        );
        cx.run_until_parked();
        assert_eq!(
            restarted.get(),
            4,
            "FakeInstanceChannel::request must match deliver and trigger reload restart"
        );
    }

    #[gpui::test]
    fn reload_handoff_defers_restart_when_busy_appears_during_flush_or_timeout(
        cx: &mut TestAppContext,
    ) {
        use std::cell::Cell;

        let dir = tempfile::tempdir().unwrap();
        let shell = shell_fixture(cx, dir.path(), shell_agent(), FakeNotifier::default());
        let (state, imports) = cx.update(|cx| {
            (
                shell.borrow().as_ref().unwrap().state.clone(),
                crate::views::import_sheet::ImportRuns::global(cx),
            )
        });
        let reload_pending = Rc::new(Cell::new(false));
        let restarted = Rc::new(Cell::new(0usize));

        // 1. Flush-ack branch: local worker becomes busy during the flush wait.
        let (handoff, _reply, ack) =
            broscribe_platform::Handoff::new_with_ack(HandoffRequest::ReloadLibrary);
        cx.update(|cx| {
            let restarted = restarted.clone();
            finish_reload_handoff(
                handoff,
                false,
                state.clone(),
                imports.clone(),
                reload_pending.clone(),
                move |_| restarted.set(restarted.get() + 1),
                cx,
            );
        });
        state.update(cx, |s, cx| {
            s.set_worker_state(crate::jobs::WorkerState::Running);
            cx.notify();
        });
        ack.flushed();
        cx.run_until_parked();
        assert_eq!(
            restarted.get(),
            0,
            "restart must defer while local worker is busy after flush ack"
        );
        state.update(cx, |s, cx| {
            s.set_worker_state(crate::jobs::WorkerState::Idle);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(
            restarted.get(),
            1,
            "resolving the busy worker must fire exactly one restart"
        );
        assert!(!reload_pending.get());

        // 2. Timeout branch: an unsaved Settings draft appears during the wait.
        let main = cx.update(|cx| {
            let mut slot = shell.borrow_mut();
            let shell = slot.as_mut().unwrap();
            shell.show_settings(Some(crate::state::SettingsPage::SummariesAndAi), cx);
            shell.window.unwrap()
        });
        cx.run_until_parked();
        let settings = cx
            .update(|cx| {
                main.read_with(cx, |root, _| {
                    root.view()
                        .clone()
                        .downcast::<ui::MainWindow>()
                        .ok()
                        .and_then(|main| main.read(cx).settings_entity())
                })
                .ok()
                .flatten()
            })
            .expect("settings entity mounted");

        let (handoff, _reply, _held_ack) =
            broscribe_platform::Handoff::new_with_ack(HandoffRequest::ReloadLibrary);
        cx.update(|cx| {
            let restarted = restarted.clone();
            finish_reload_handoff(
                handoff,
                false,
                state.clone(),
                imports.clone(),
                reload_pending.clone(),
                move |_| restarted.set(restarted.get() + 1),
                cx,
            );
        });
        main.update(cx, |_, window, cx| {
            settings.update(cx, |s, cx| {
                s.set_summary_instructions_for_test("Unsaved draft during reload", window, cx);
            });
        })
        .unwrap();
        cx.executor()
            .advance_clock(broscribe_platform::shell::HANDOFF_FLUSH_WAIT);
        cx.run_until_parked();
        assert_eq!(
            restarted.get(),
            1,
            "timeout branch must not discard an unsaved draft created during wait"
        );

        // Clearing the draft lets the deferred restart complete once.
        main.update(cx, |_, window, cx| {
            settings.update(cx, |s, cx| {
                s.set_summary_instructions_for_test("", window, cx);
            });
        })
        .unwrap();
        cx.executor().advance_clock(RELOAD_IDLE_POLL);
        cx.run_until_parked();
        assert_eq!(
            restarted.get(),
            2,
            "clearing the draft must fire exactly one deferred restart"
        );
        assert!(!reload_pending.get());
    }

    #[gpui::test]
    fn reopening_closed_main_window_into_settings_runs_zero_hidden_searches(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let search_calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_for_cli = Arc::clone(&search_calls);
        let paths = broscribe_platform::resolve_paths(&FakePaths::new(dir.path())).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let library = broscribe_core::Library::open(dir.path().join("lib")).unwrap();
        let meeting = broscribe_core::schema::Meeting::new(
            library.new_meeting_id().unwrap(),
            broscribe_core::schema::Source::Import,
            broscribe_core::schema::now(),
        );
        broscribe_core::ops::with_index(&library, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let mut config = Config::default();
        config.setup.defer_assistant = true;
        let mut init =
            crate::test_support::app_init(paths, config, library, dir.path().join("broscribe"));
        init.cli = crate::test_support::fake_runner(dir.path().join("lib"), move |req, _| {
            if req.full_joined().contains("search") {
                calls_for_cli.lock().unwrap().push(req.full_joined());
            }
            Ok(serde_json::json!({ "results": [], "next_cursor": null }))
        });
        cx.update(crate::ui::theme::init);
        let state = cx.new(|cx| AppState::new(init, cx));
        let deps = SetupDeps {
            mic: Arc::new(broscribe_platform::fakes::FakeMicCapture::new(16_000)),
            system: Arc::new(broscribe_platform::fakes::FakeSystemInfo::default()),
        };

        // Open and activate the main window (as the OS does for `focus: true`),
        // let initial index reconciliation settle on Today, then switch to
        // Meetings and run a text search.
        let mut window: Option<WindowHandle<Root>> = None;
        cx.update(|cx| {
            ui::show_main_window(&mut window, &state, &deps, cx);
        });
        window
            .unwrap()
            .update(cx, |_, win, _| win.activate_window())
            .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            state.update(cx, |s, cx| {
                s.navigate(Route::Meetings, cx);
                s.search_meetings(
                    broscribe_core::index::SearchQuery {
                        text: Some("synthetic".into()),
                        ..broscribe_core::index::SearchQuery::default()
                    },
                    cx,
                );
            });
        });
        cx.run_until_parked();
        assert!(
            !search_calls.lock().unwrap().is_empty(),
            "initial Meetings text search must run while the window is open"
        );
        search_calls.lock().unwrap().clear();

        let first = window.take().unwrap();
        first.update(cx, |_, win, _| win.remove_window()).unwrap();
        cx.run_until_parked();
        state.update(cx, |s, cx| {
            s.library_changed(
                &crate::watch::Changes {
                    index: true,
                    ..crate::watch::Changes::default()
                },
                cx,
            );
        });
        cx.run_until_parked();
        assert!(
            search_calls.lock().unwrap().is_empty(),
            "closed main window must run 0 searches on library changes"
        );

        // Reopen directly into Settings (same sequence as Shell::show_settings).
        cx.update(|cx| {
            ui::show_main_window(&mut window, &state, &deps, cx);
            ui::settings_window::show(&state, &deps, Some(crate::state::SettingsPage::General), cx)
                .unwrap();
        });
        cx.run_until_parked();
        let calls = search_calls.lock().unwrap().clone();
        assert_eq!(
            calls.len(),
            0,
            "reopening directly into Settings must run 0 hidden Meetings searches: {calls:?}"
        );

        // Returning from Settings to Meetings runs the deferred refresh once.
        let reopened = window.unwrap();
        reopened
            .update(cx, |_, win, cx| {
                ui::settings_window::finish_leave_settings(win, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let calls = search_calls.lock().unwrap().clone();
        assert_eq!(
            calls.len(),
            1,
            "leaving Settings to Meetings must run exactly 1 deferred search: {calls:?}"
        );
    }
}
