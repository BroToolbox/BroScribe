//! Window sizes (SHL-11) and the app's presence in the Dock and the app
//! switcher (SHL-15).
//!
//! Every window opens at a default size and can't be made smaller than its
//! minimum. The main window's default is 1120×720, or 90 % of the primary
//! display's visible area when that is smaller.
//!
//! An accessory launch (the agent's, for notifications) runs without a Dock
//! icon, a ⌘-Tab entry or menu-bar menus. [`WindowPresence`] counts the
//! regular windows (main and About; Settings and setup join when they
//! become windows): a deliberate open of the first one switches the
//! activation policy to Regular before it activates the app
//! ([`activate_for_regular_window`]), and closing the last one returns an
//! accessory launch to Accessory. The recording controls never change the
//! policy, and nothing here runs for an automatic presentation. The policy
//! only has an effect on macOS (GPUI ignores it elsewhere).

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use crate::i18n::{self, Key, Locale, MenuKey};
use broscribe_ipc::{Call, IpcError};
use broscribe_platform::{ActivationPolicy, AppActivation, HostPlatform};
use futures::future::{Either, select};
use gpui::component::{Root, WindowExt as _, dialog::Cancel};
use gpui::{AnyWindowHandle, App, Global, Pixels, Size, Task, Window, WindowId, px, size};

/// GPUI's app-level active handle can be the main window on macOS, even
/// while a nonactivating recording panel receives the keyboard.
pub(crate) fn key_window(cx: &mut App) -> Option<AnyWindowHandle> {
    cx.windows().into_iter().find(|handle| {
        handle
            .update(cx, |_, window, _| window.is_window_active())
            .unwrap_or(false)
    })
}

type CloseGuard = Rc<dyn Fn(&mut Window, &mut App) -> bool>;

#[derive(Default)]
struct CloseGuards(HashMap<WindowId, CloseGuard>);

impl Global for CloseGuards {}

/// Registers the close decision used by both the OS and BroScribe's controls.
pub(crate) fn register_close_guard(
    window: &Window,
    cx: &mut App,
    guard: impl Fn(&mut Window, &mut App) -> bool + 'static,
) {
    if !cx.has_global::<CloseGuards>() {
        cx.on_window_closed(|cx, id| {
            cx.global_mut::<CloseGuards>().0.remove(&id);
        })
        .detach();
    }
    cx.default_global::<CloseGuards>()
        .0
        .insert(window.window_handle().window_id(), Rc::new(guard));
    install_close_handler(window, cx);
}

/// Route native Close through dialog cancellation and any window-specific guard.
pub(crate) fn install_close_handler(window: &Window, cx: &App) {
    window.on_window_should_close(cx, should_close_window);
}

fn should_close_window(window: &mut Window, cx: &mut App) -> bool {
    if window.root::<Root>().flatten().is_some() && window.has_active_dialog(cx) {
        // Dispatch the cancel action directly because a text field can own
        // the Escape key. The dialog still decides whether it can close.
        window.dispatch_action(Box::new(Cancel), cx);
        return false;
    }
    let guard = cx
        .try_global::<CloseGuards>()
        .and_then(|guards| guards.0.get(&window.window_handle().window_id()).cloned());
    guard.is_none_or(|guard| guard(window, cx))
}

pub fn close_window_checked(window: &mut Window, cx: &mut App) {
    if should_close_window(window, cx) {
        #[expect(clippy::disallowed_methods, reason = "the checked close path")]
        window.remove_window();
    }
}

/// The main window's default size, before the display caps it.
pub const MAIN_DEFAULT: (f32, f32) = (1280., 800.);
/// The share of the primary display's visible area the main window's
/// default never exceeds.
pub const MAIN_DISPLAY_SHARE: f32 = 0.9;
pub const MAIN_MIN: (f32, f32) = (600., 420.);
pub const ABOUT_SIZE: (f32, f32) = (520., 560.);
pub const ABOUT_MIN: (f32, f32) = (440., 480.);
/// The startup error and maintenance windows.
pub const STARTUP_SIZE: (f32, f32) = (560., 320.);
pub const STARTUP_MIN: (f32, f32) = (480., 280.);
/// The "BroScribe is already running" notice (SHL-14).
pub const NOTICE_SIZE: (f32, f32) = (480., 240.);

pub fn px_size((width, height): (f32, f32)) -> Size<Pixels> {
    size(px(width), px(height))
}

#[cfg(test)]
pub(crate) const STARTUP_TITLE: &str = "BroScribe can't start";

/// Add the app name to ordinary window titles outside macOS. A user-saved
/// meeting title can be identical to any of the built-in messages.
pub(crate) fn title_for(host: HostPlatform, location: &str) -> String {
    match host {
        HostPlatform::MacOs => location.into(),
        _ => format!("{location} - BroScribe"),
    }
}

pub(crate) fn title(location: &str) -> String {
    title_for(
        broscribe_platform_native::NativePlatform::host_platform(),
        location,
    )
}

pub(crate) fn maintenance_title_in(locale: Locale, host: HostPlatform) -> &'static str {
    i18n::t_menu_in(
        locale,
        MenuKey::WindowMaintenanceTitle,
        host == HostPlatform::MacOs,
    )
}

#[cfg(test)]
pub(crate) fn maintenance_title(host: HostPlatform) -> &'static str {
    maintenance_title_in(Locale::EnUs, host)
}

pub fn confirm_quit(
    main: gpui::WindowHandle<Root>,
    library_switch: Option<super::settings_window::LibrarySwitchQuit>,
    daemon: gpui::Entity<crate::daemon::DaemonClient>,
    pending: Rc<std::cell::Cell<bool>>,
    finish: impl FnOnce(bool, &mut App) -> bool + 'static,
    cx: &mut App,
) {
    confirm_quit_with(
        main,
        library_switch,
        daemon.clone(),
        pending,
        finish,
        move |session_id, cx| daemon.read(cx).request(Call::RecordStop { session_id }, cx),
        cx,
    );
}

const QUIT_STOP_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone)]
enum QuitPromptKind {
    LibrarySwitchOnly,
    Recording {
        title: Option<String>,
        paused: bool,
        library_switch: bool,
    },
}

impl QuitPromptKind {
    fn build_spec(&self, answer: &Rc<dyn Fn(usize) -> bool>, cx: &App) -> super::kit::ConfirmSpec {
        use super::kit::{ConfirmSpec, confirm_line};

        let switch_detail = i18n::t(Key::QuitLibrarySwitchDetail, cx);
        let switch_heading = i18n::t(Key::QuitLibrarySwitchTitle, cx);
        let cancel_switch = i18n::t(Key::QuitCancelSwitch, cx);
        let stop = i18n::t(Key::QuitStopAndSave, cx);

        let (heading, detail, primary, extra): (
            &'static str,
            String,
            &'static str,
            Vec<&'static str>,
        ) = match self {
            Self::LibrarySwitchOnly => (
                switch_heading,
                switch_detail.into(),
                i18n::t(Key::QuitNow, cx),
                vec![cancel_switch],
            ),
            Self::Recording {
                title,
                paused,
                library_switch,
            } => {
                let fallback_title = i18n::t(Key::CommonUntitledMeeting, cx);
                let title = title
                    .as_deref()
                    .filter(|title| !title.trim().is_empty())
                    .unwrap_or(fallback_title);
                let (heading, keep, detail) = if *paused {
                    (
                        i18n::t(Key::QuitLeavePausedTitle, cx),
                        i18n::t(Key::QuitLeavePaused, cx),
                        i18n::fmt(Key::QuitLeavePausedDetail, &[("title", title)], cx),
                    )
                } else {
                    (
                        i18n::t(Key::QuitKeepRecordingTitle, cx),
                        i18n::t(Key::QuitKeepRecording, cx),
                        i18n::fmt(Key::QuitKeepRecordingDetail, &[("title", title)], cx),
                    )
                };
                if *library_switch {
                    (
                        switch_heading,
                        format!("{switch_detail}\n\n{detail}"),
                        stop,
                        vec![keep, cancel_switch],
                    )
                } else {
                    (heading, detail, stop, vec![keep])
                }
            }
        };

        let mut spec = ConfirmSpec::new(
            confirm_line("quit-title", heading),
            "quit-body",
            "quit-actions",
            "quit-dismiss",
            confirm_line("quit-confirm", primary),
        );
        spec.irreversible = false;
        spec.primary_action = true;
        spec.caveat = Some(confirm_line("quit-detail", detail));
        for (index, label) in extra.into_iter().enumerate() {
            let answer = answer.clone();
            spec.recovery.push((
                confirm_line(("quit-option", index), label),
                Rc::new(move |window, cx| {
                    window.close_dialog(cx);
                    answer(index + 1);
                }),
            ));
        }
        spec
    }
}

fn quit_dialog(
    kind: QuitPromptKind,
    window: &mut Window,
    cx: &mut App,
) -> futures::channel::oneshot::Receiver<usize> {
    use super::kit::confirm_dialog;

    let (send, reply) = futures::channel::oneshot::channel();
    let send = std::cell::Cell::new(Some(send));
    let answer: Rc<dyn Fn(usize) -> bool> = Rc::new(move |index| {
        if let Some(send) = send.take() {
            let _ = send.send(index);
        }
        true
    });
    let dismiss = answer.clone();
    let confirm = answer.clone();
    confirm_dialog(
        window.focused(cx).unwrap_or_else(|| cx.focus_handle()),
        window,
        cx,
        move |cx| Some(kind.build_spec(&answer, cx)),
        move |_, _| dismiss(usize::MAX),
        move |_, _| confirm(0),
    );
    reply
}

fn confirm_quit_with(
    main: gpui::WindowHandle<Root>,
    mut library_switch: Option<super::settings_window::LibrarySwitchQuit>,
    daemon: gpui::Entity<crate::daemon::DaemonClient>,
    pending: Rc<std::cell::Cell<bool>>,
    finish: impl FnOnce(bool, &mut App) -> bool + 'static,
    stop: impl FnOnce(String, &App) -> Task<Result<serde_json::Value, IpcError>> + 'static,
    cx: &mut App,
) {
    if pending.replace(true) {
        return;
    }
    let mut recording = daemon.read(cx).panel.recording.clone();
    cx.defer(move |cx| {
        cx.spawn(async move |cx| {
            let answer = loop {
                let reply = cx.update(|cx| {
                    AnyWindowHandle::from(main).update(cx, |_, window, cx| {
                        show_quit_prompt(recording.as_ref(), library_switch.is_some(), window, cx)
                    })
                });
                let answer = match reply {
                    Ok(reply) => reply.await.ok(),
                    Err(_) => None,
                };
                if matches!((answer, &recording), (Some(0), _) | (Some(1), Some(_))) {
                    let current = cx.update(|cx| daemon.read(cx).panel.recording.clone());
                    match current {
                        Some(current)
                            if recording.as_ref().is_none_or(|shown| {
                                shown.session_id != current.session_id
                                    || shown.status != current.status
                            }) =>
                        {
                            recording = Some(current);
                            continue;
                        }
                        None if answer == Some(0) => recording = None,
                        _ => {}
                    }
                }
                break answer;
            };
            let outcome = match (answer, recording) {
                (Some(0), Some(recording)) => {
                    let (stop, timeout) = cx.update(|cx| {
                        (
                            stop(recording.session_id, cx),
                            cx.background_executor().timer(QUIT_STOP_TIMEOUT),
                        )
                    });
                    match select(stop, Box::pin(timeout)).await {
                        Either::Left((Ok(_), _)) => Ok(true),
                        Either::Left((Err(error), _))
                            if error.code == broscribe_core::lifecycle::STALE_SESSION
                                && cx.update(|cx| daemon.read(cx).panel.recording.is_none()) =>
                        {
                            Ok(true)
                        }
                        Either::Left((Err(error), _)) => Err(Some(error)),
                        Either::Right(_) => {
                            tracing::warn!(
                                method = "record.stop",
                                code = "timeout",
                                "quit stop wait expired"
                            );
                            Err(None)
                        }
                    }
                }
                (Some(0), None) | (Some(1), Some(_)) => Ok(true),
                (Some(1), None) | (Some(2), Some(_)) if library_switch.is_some() => {
                    if let Some(switch) = library_switch.take() {
                        cx.update(|cx| switch.cancel(cx));
                    }
                    Ok(false)
                }
                _ => Ok(false),
            };
            pending.set(false);
            // Native quit may be asynchronous. Keep the restart paused until exit.
            if cx.update(|cx| finish(matches!(outcome, Ok(true)), cx)) {
                return;
            }
            match outcome {
                Ok(_) => {}
                Err(cause) => {
                    cx.update(|cx| {
                        let _ = main.update(cx, |root, _, cx| {
                            super::MainWindow::show_quit_stop_failed_notice(
                                root.view().clone(),
                                cause,
                                cx,
                            );
                        });
                    });
                }
            }
            if let Some(switch) = library_switch {
                cx.update(|cx| switch.resume(cx));
            }
        })
        .detach();
    });
}

fn show_quit_prompt(
    recording: Option<&broscribe_ipc::RecordingState>,
    library_switch: bool,
    window: &mut Window,
    cx: &mut App,
) -> futures::channel::oneshot::Receiver<usize> {
    let kind = match recording {
        None => QuitPromptKind::LibrarySwitchOnly,
        Some(recording) => QuitPromptKind::Recording {
            title: recording.shown_title().map(str::to_owned),
            paused: recording.status == broscribe_ipc::RecordingStatus::Paused,
            library_switch,
        },
    };
    quit_dialog(kind, window, cx)
}

/// `MAIN_DEFAULT`, capped at 90 % of `visible` (the primary display's
/// visible area) each way.
pub fn main_default_size(visible: Option<Size<Pixels>>) -> Size<Pixels> {
    let (width, height) = MAIN_DEFAULT;
    match visible {
        Some(visible) => size(
            px(width.min(f32::from(visible.width) * MAIN_DISPLAY_SHARE)),
            px(height.min(f32::from(visible.height) * MAIN_DISPLAY_SHARE)),
        ),
        None => px_size(MAIN_DEFAULT),
    }
}

/// The main window's default size on this system's primary display.
pub fn main_default_size_here(cx: &App) -> Size<Pixels> {
    main_default_size(
        cx.primary_display()
            .map(|display| display.visible_bounds().size),
    )
}

/// GPUI's own activation: `App::set_activation_policy` and
/// `App::activate(true)`.
pub struct GpuiActivation;

impl AppActivation<App> for GpuiActivation {
    fn set_activation_policy(&self, policy: ActivationPolicy, cx: &mut App) {
        cx.set_activation_policy(match policy {
            ActivationPolicy::Regular => gpui::ActivationPolicy::Regular,
            ActivationPolicy::Accessory => gpui::ActivationPolicy::Accessory,
        });
    }

    fn activate(&self, cx: &mut App) {
        cx.activate(true);
    }
}

/// The open regular windows and the policy they call for.
pub struct WindowPresence {
    accessory_launch: bool,
    keep_dock_icon: bool,
    policy: ActivationPolicy,
    regular: HashSet<WindowId>,
    activation: Rc<dyn AppActivation<App>>,
}

impl Global for WindowPresence {}

/// Starts counting regular windows and applies the initial Dock policy.
pub fn install_presence(
    accessory: bool,
    keep_dock_icon: bool,
    activation: Rc<dyn AppActivation<App>>,
    cx: &mut App,
) {
    let policy = if accessory && !keep_dock_icon {
        ActivationPolicy::Accessory
    } else {
        ActivationPolicy::Regular
    };
    if accessory {
        activation.set_activation_policy(policy, cx);
    }
    cx.set_global(WindowPresence {
        accessory_launch: accessory,
        keep_dock_icon,
        policy,
        regular: HashSet::new(),
        activation,
    });
    cx.on_window_closed(|cx, id| {
        if cx.has_global::<WindowPresence>() {
            cx.global_mut::<WindowPresence>().regular.remove(&id);
            settle_presence(cx);
        }
    })
    .detach();
}

/// The user deliberately opens or shows a regular window: Regular first
/// when the app runs as an accessory, then the app comes forward.
pub fn activate_for_regular_window(cx: &mut App) {
    let Some(presence) = cx.try_global::<WindowPresence>() else {
        cx.activate(true);
        return;
    };
    let activation = presence.activation.clone();
    if presence.policy == ActivationPolicy::Accessory {
        cx.global_mut::<WindowPresence>().policy = ActivationPolicy::Regular;
        activation.set_activation_policy(ActivationPolicy::Regular, cx);
    }
    activation.activate(cx);
}

/// A regular window opened.
pub fn track_regular_window(id: WindowId, cx: &mut App) {
    if cx.has_global::<WindowPresence>() {
        cx.global_mut::<WindowPresence>().regular.insert(id);
    }
    crate::menu::window_activation_changed(cx);
}

pub(crate) fn bring_all_to_front(cx: &mut App) {
    cx.defer(|cx| {
        cx.activate(true);
        for handle in cx
            .window_stack()
            .unwrap_or_else(|| cx.windows())
            .into_iter()
            .rev()
        {
            if cx
                .try_global::<WindowPresence>()
                .is_some_and(|presence| !presence.regular.contains(&handle.window_id()))
            {
                continue;
            }
            let _ = handle.update(cx, |_, window, _| window.activate_window());
        }
    });
}

/// Keep a way back to the app while the menu-bar preference is off.
pub fn keep_dock_icon(keep: bool, cx: &mut App) {
    let Some(presence) = cx.try_global::<WindowPresence>() else {
        return;
    };
    if presence.keep_dock_icon == keep {
        return;
    }
    let presence = cx.global_mut::<WindowPresence>();
    presence.keep_dock_icon = keep;
    if keep && presence.policy == ActivationPolicy::Accessory {
        presence.policy = ActivationPolicy::Regular;
        let activation = presence.activation.clone();
        activation.set_activation_policy(ActivationPolicy::Regular, cx);
    } else if !keep {
        settle_presence(cx);
    }
}

/// Back to Accessory when an accessory launch has no regular window open
/// (the last one closed, or one failed to open).
pub fn settle_presence(cx: &mut App) {
    let Some(presence) = cx.try_global::<WindowPresence>() else {
        return;
    };
    if presence.accessory_launch
        && !presence.keep_dock_icon
        && presence.regular.is_empty()
        && presence.policy == ActivationPolicy::Regular
    {
        let activation = presence.activation.clone();
        cx.global_mut::<WindowPresence>().policy = ActivationPolicy::Accessory;
        activation.set_activation_policy(ActivationPolicy::Accessory, cx);
    }
}

#[cfg(test)]
pub(crate) fn assert_native_close_cancels_dialog(
    handle: gpui::AnyWindowHandle,
    cx: &mut gpui::TestAppContext,
) {
    let allow_cancel = Rc::new(std::cell::Cell::new(false));
    let cancel_calls = Rc::new(std::cell::Cell::new(0));
    let mut visual = gpui::VisualTestContext::from_window(handle, cx);
    visual.update(|window, cx| {
        window.activate_window();
        let allow_cancel = allow_cancel.clone();
        let cancel_calls = cancel_calls.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let allow_cancel = allow_cancel.clone();
            let cancel_calls = cancel_calls.clone();
            dialog
                .title("Synthetic confirmation")
                .on_cancel(move |_, _, _| {
                    cancel_calls.set(cancel_calls.get() + 1);
                    allow_cancel.get()
                })
        });
    });
    visual.run_until_parked();
    super::kit::dialog_gate::draw(&mut visual);
    assert!(!visual.simulate_close());
    assert_eq!(cancel_calls.get(), 1, "native Close must dispatch Cancel");
    assert!(visual.update(|window, cx| window.has_active_dialog(cx)));

    cx.update(crate::menu::select_file_close);
    assert_eq!(
        cancel_calls.get(),
        2,
        "File Close must dispatch the same Cancel"
    );
    assert!(visual.update(|window, cx| window.has_active_dialog(cx)));

    allow_cancel.set(true);
    assert!(!visual.simulate_close());
    assert_eq!(cancel_calls.get(), 3);
    assert!(!visual.update(|window, cx| window.has_active_dialog(cx)));
    assert!(
        visual.simulate_close(),
        "Close can proceed after the dialog is gone"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::VisualTestContext;

    fn assert_recording_quit_dialog(
        visual: &mut VisualTestContext,
        heading: &str,
        detail: &str,
        keep: &str,
    ) {
        let tree = visual.update(super::super::a11y_tree::draw_and_read);
        assert!(
            tree.nodes.iter().any(|node| {
                node.role == "AlertDialog" && node.name == heading && node.description == detail
            }),
            "expected an in-window alert dialog named {heading:?} with the full explanation"
        );
        assert!(tree.nodes.iter().any(|node| node.name == detail));
        let locale = visual.update(|_, cx| i18n::locale(cx));
        for label in [
            i18n::t_in(locale, Key::CommonCancel),
            i18n::t_in(locale, Key::QuitStopAndSave),
            keep,
        ] {
            assert!(
                tree.nodes
                    .iter()
                    .any(|node| node.role == "Button" && node.name == label),
                "missing Quit dialog button {label:?}"
            );
        }
        let detail = visual
            .debug_bounds("quit-detail")
            .expect("Quit explanation has layout bounds");
        visual.update(|window, _| {
            assert!(
                detail.size.height > window.rem_size(),
                "Quit explanation should wrap: {detail:?}"
            );
            assert!(detail.right() <= window.viewport_size().width);
        });
    }

    fn click_quit_choice(visual: &mut VisualTestContext, label: &str) {
        let point = visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| node.label() == Some(label))
                .unwrap_or_else(|| panic!("missing Quit dialog button {label:?}"))
                .bounds()
                .center()
        });
        visual.simulate_click(point, Default::default());
        visual.run_until_parked();
    }

    #[gpui::test]
    fn r24_native_close_cancels_main_dialog(cx: &mut gpui::TestAppContext) {
        use broscribe_platform::fakes::{FakeMicCapture, FakeSystemInfo};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let state = super::super::tests::shell_state(cx, dir.path());
        let deps = crate::views::setup::SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        let main = cx.update(|cx| {
            gpui::init(cx);
            super::super::open_main_window(&state, &deps, cx).unwrap()
        });
        assert_native_close_cancels_dialog(main.into(), cx);
    }

    #[gpui::test]
    fn quit_confirmation_keeps_capture_unless_the_shown_session_is_explicitly_stopped(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::daemon::{DaemonClient, EventStream, Transport};
        use broscribe_ipc::{Call, IpcError, RecordingStatus};
        use std::cell::Cell;
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Agent {
            calls: Mutex<Vec<Call>>,
            accept: std::sync::atomic::AtomicBool,
        }
        impl Transport for Agent {
            fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
                unreachable!()
            }
            fn call(&self, call: Call) -> Result<serde_json::Value, IpcError> {
                self.calls.lock().unwrap().push(call);
                if self.accept.load(std::sync::atomic::Ordering::Relaxed) {
                    return Ok(serde_json::json!({"stopped": true}));
                }
                Err(broscribe_core::lifecycle::stale_session("s-synthetic-two").into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let state = super::super::tests::shell_state(cx, dir.path());
        let deps = crate::views::setup::SetupDeps {
            mic: Arc::new(broscribe_platform::fakes::FakeMicCapture::new(16_000)),
            system: Arc::new(broscribe_platform::fakes::FakeSystemInfo::default()),
        };
        let agent = Arc::new(Agent::default());
        let (main, daemon) = cx.update(|cx| {
            gpui::init(cx);
            super::super::apply_reading_size(broscribe_core::config::ReadingSize::Largest, cx);
            (
                super::super::open_main_window(&state, &deps, cx).unwrap(),
                DaemonClient::detached(agent.clone(), cx),
            )
        });
        let pending = Rc::new(Cell::new(false));
        let exits = Rc::new(Cell::new(0));
        let recording = fake_recording();
        cx.update(|cx| {
            let (pending, exits) = (pending.clone(), exits.clone());
            let daemon = daemon.clone();
            crate::menu::install_app_menu(
                Some(&state),
                move |command, cx| {
                    if command != crate::menu::AppCommand::Quit {
                        return;
                    }
                    if daemon.read(cx).panel.recording.is_none() {
                        exits.set(exits.get() + 1);
                        return;
                    }
                    let exits = exits.clone();
                    confirm_quit(
                        main,
                        None,
                        daemon.clone(),
                        pending.clone(),
                        move |accepted, _| {
                            if accepted {
                                exits.set(exits.get() + 1);
                            }
                            accepted
                        },
                        cx,
                    );
                },
                cx,
            );
        });
        let mut visual = VisualTestContext::from_window(main.into(), cx);
        visual.simulate_resize(px_size((600., 650.)));
        let shortcut =
            if broscribe_platform_native::NativePlatform::host_platform() == HostPlatform::MacOs {
                "cmd-q"
            } else {
                "ctrl-q"
            };
        visual.simulate_keystrokes(shortcut);
        assert_eq!(exits.get(), 1);
        // The fake agent publishes capture without mounting its real loop.
        let set_recording = |cx: &mut App, recording| {
            daemon.update(cx, |daemon, cx| {
                daemon.panel.recording = Some(recording);
                cx.notify();
            });
        };
        visual.update(|_, cx| set_recording(cx, recording.clone()));
        visual.simulate_keystrokes(&format!("{shortcut} {shortcut}"));
        assert!(pending.get());
        assert_recording_quit_dialog(
            &mut visual,
            "Keep recording after BroScribe quits?",
            "“Synthetic orbit review” is still recording. If you quit, recording continues, but BroScribe won't show it until you open BroScribe again.",
            "Quit and keep recording",
        );
        visual.update(|_, cx| i18n::apply_locale(Locale::PtBr, cx));
        visual.run_until_parked();
        assert_recording_quit_dialog(
            &mut visual,
            "Manter gravando após sair do BroScribe?",
            "“Synthetic orbit review” ainda está gravando. Se você sair, a gravação continuará, mas o BroScribe não a mostrará até você abrir o BroScribe novamente.",
            "Sair e manter gravando",
        );
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        assert!(!visual.update(|window, cx| window.has_active_dialog(cx)));
        assert!(!pending.get());
        assert_eq!(exits.get(), 1);
        assert!(agent.calls.lock().unwrap().is_empty());
        visual.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));

        let mut paused = recording.clone();
        paused.status = RecordingStatus::Paused;
        visual.update(|_, cx| cx.dispatch_action(&crate::menu::QuitApp));
        visual.run_until_parked();
        visual.update(|_, cx| set_recording(cx, paused));
        click_quit_choice(&mut visual, "Quit and keep recording");
        assert_eq!(exits.get(), 1);
        assert_recording_quit_dialog(
            &mut visual,
            "Leave recording paused after BroScribe quits?",
            "“Synthetic orbit review” will stay paused. No audio will be captured until you resume.",
            "Quit and leave paused",
        );
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        assert!(!visual.update(|window, cx| window.has_active_dialog(cx)));
        assert!(!pending.get());
        assert_eq!(exits.get(), 1);
        assert!(agent.calls.lock().unwrap().is_empty());

        visual.update(|_, cx| cx.dispatch_action(&crate::menu::QuitApp));
        visual.run_until_parked();
        click_quit_choice(&mut visual, "Quit and leave paused");
        assert_eq!(exits.get(), 2);
        assert!(agent.calls.lock().unwrap().is_empty());

        visual.update(|_, cx| cx.dispatch_action(&crate::menu::QuitApp));
        visual.run_until_parked();
        let mut replacement = recording;
        replacement.session_id = "s-synthetic-two".into();
        replacement.title = Some("Synthetic follow-up".into());
        visual.update(|_, cx| set_recording(cx, replacement));
        click_quit_choice(&mut visual, "Stop and save, then quit");
        assert_eq!(exits.get(), 2);
        assert!(agent.calls.lock().unwrap().is_empty());
        assert_recording_quit_dialog(
            &mut visual,
            "Keep recording after BroScribe quits?",
            "“Synthetic follow-up” is still recording. If you quit, recording continues, but BroScribe won't show it until you open BroScribe again.",
            "Quit and keep recording",
        );
        click_quit_choice(&mut visual, "Stop and save, then quit");
        assert_eq!(exits.get(), 2);
        assert!(
            matches!(agent.calls.lock().unwrap().as_slice(), [Call::RecordStop { session_id }] if session_id == "s-synthetic-two")
        );
        let tree = visual.update(super::super::a11y_tree::draw_and_read);
        assert_eq!(
            tree.nodes[tree.find("command-notice")].name,
            "Couldn't stop and save the recording. That recording has ended or was replaced, so nothing was changed. Check Recording controls before trying again."
        );
        visual.update(|_, cx| i18n::apply_locale(Locale::FrFr, cx));
        visual.run_until_parked();
        let tree = visual.update(super::super::a11y_tree::draw_and_read);
        assert_eq!(
            tree.nodes[tree.find("command-notice")].name,
            "Impossible d’arrêter et d’enregistrer la capture. Cet enregistrement est terminé ou a été remplacé. Rien n’a été modifié. Vérifiez les contrôles d’enregistrement avant de réessayer."
        );
        visual.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));
        assert!(!visual.update(|window, cx| window.has_active_dialog(cx)));
        assert!(!pending.get());

        agent
            .accept
            .store(true, std::sync::atomic::Ordering::Relaxed);
        visual.update(|_, cx| cx.dispatch_action(&crate::menu::QuitApp));
        visual.run_until_parked();
        click_quit_choice(&mut visual, "Stop and save, then quit");
        assert_eq!(exits.get(), 3);
        assert!(!visual.update(|window, cx| window.has_active_dialog(cx)));
        assert!(!pending.get());

        visual.update(|_, cx| cx.dispatch_action(&crate::menu::QuitApp));
        visual.run_until_parked();
        visual.update(|_, cx| daemon.update(cx, |daemon, _| daemon.panel.recording = None));
        click_quit_choice(&mut visual, "Stop and save, then quit");
        assert_eq!(exits.get(), 4);
        assert_eq!(agent.calls.lock().unwrap().len(), 2);
    }

    fn fake_recording() -> broscribe_ipc::RecordingState {
        serde_json::from_value(serde_json::json!({
            "session_id": "s-synthetic-one", "status": "recording",
            "started_at": "2026-11-23T09:00:00Z", "elapsed_s": 30.,
            "title": "Synthetic orbit review", "health": { "tracks": [] }
        }))
        .unwrap()
    }

    #[gpui::test]
    fn silence_from_the_agent_keeps_the_app_open(cx: &mut gpui::TestAppContext) {
        use std::cell::Cell;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let state = super::super::tests::shell_state(cx, dir.path());
        let deps = crate::views::setup::SetupDeps {
            mic: Arc::new(broscribe_platform::fakes::FakeMicCapture::new(16_000)),
            system: Arc::new(broscribe_platform::fakes::FakeSystemInfo::default()),
        };
        let main = cx.update(|cx| {
            gpui::init(cx);
            super::super::open_main_window(&state, &deps, cx).unwrap()
        });
        let pending = Rc::new(Cell::new(false));
        let mut visual = VisualTestContext::from_window(main.into(), cx);
        visual.update(|_, cx| {
            let daemon = crate::daemon::DaemonClient::detached(
                Arc::new(crate::daemon::SocketTransport::new(dir.path().into())),
                cx,
            );
            daemon.update(cx, |daemon, _| {
                daemon.panel.recording = Some(fake_recording())
            });
            confirm_quit_with(
                main,
                None,
                daemon,
                pending.clone(),
                |accepted, _| {
                    assert!(!accepted, "the app quit without a stop acknowledgement");
                    false
                },
                |session, cx| {
                    assert_eq!(session, "s-synthetic-one");
                    cx.foreground_executor().spawn(std::future::pending())
                },
                cx,
            );
        });
        visual.run_until_parked();
        click_quit_choice(&mut visual, "Stop and save, then quit");
        assert!(pending.get());
        assert!(!visual.update(|window, cx| window.has_active_dialog(cx)));
        visual.executor().advance_clock(QUIT_STOP_TIMEOUT);
        visual.run_until_parked();
        let tree = visual.update(super::super::a11y_tree::draw_and_read);
        assert_eq!(
            tree.nodes[tree.find("command-notice")].name,
            "Couldn't stop and save the recording. BroScribe Agent didn't confirm whether the recording stopped. Check Recording controls before trying again."
        );
        assert!(!visual.update(|window, cx| window.has_active_dialog(cx)));
        assert!(!pending.get());
    }

    #[test]
    fn the_main_window_default_fits_the_display() {
        assert_eq!(main_default_size(None), size(px(1280.), px(800.)));
        assert_eq!(
            main_default_size(Some(size(px(2560.), px(1415.)))),
            size(px(1280.), px(800.))
        );
        // A 1280×800 display with a 25 px menu bar and a 75 px Dock.
        assert_eq!(
            main_default_size(Some(size(px(1280.), px(700.)))),
            size(px(1152.), px(630.))
        );
        assert_eq!(
            main_default_size(Some(size(px(1000.), px(600.)))),
            size(px(900.), px(540.))
        );
    }

    #[test]
    fn every_default_is_at_least_its_minimum() {
        for (default, min) in [
            (MAIN_DEFAULT, MAIN_MIN),
            (ABOUT_SIZE, ABOUT_MIN),
            (STARTUP_SIZE, STARTUP_MIN),
            (NOTICE_SIZE, NOTICE_SIZE),
        ] {
            assert!(
                default.0 >= min.0 && default.1 >= min.1,
                "{default:?} {min:?}"
            );
        }
    }

    #[test]
    fn localized_window_titles_match_locale_and_host() {
        for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
            // This exact text could also be the title of a saved meeting.
            let name = i18n::t_in(locale, Key::WindowStartupTitle);
            for host in [HostPlatform::Linux, HostPlatform::Windows] {
                assert_eq!(title_for(host, name), format!("{name} - BroScribe"));
            }
            assert_eq!(title_for(HostPlatform::MacOs, name), name);
        }
        assert_eq!(
            maintenance_title_in(Locale::EnUs, HostPlatform::MacOs),
            "Maintenance Mode"
        );
        assert_eq!(
            maintenance_title_in(Locale::EnUs, HostPlatform::Windows),
            "Maintenance mode"
        );
        assert_eq!(
            maintenance_title_in(Locale::PtBr, HostPlatform::Linux),
            "Modo de manutenção"
        );
        assert_eq!(
            maintenance_title_in(Locale::FrFr, HostPlatform::MacOs),
            "Mode maintenance"
        );
    }
}
