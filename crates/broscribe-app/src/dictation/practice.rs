//! Route the existing global shortcuts into a single disposable Settings field.
//! Only the owning view keeps the result. No second keyboard listener is needed.
use super::*;

#[derive(Clone, Copy)]
pub(super) struct Practice {
    pub owner: gpui::EntityId,
    key: Option<HotkeyKind>,
    pub stopped: Option<Instant>,
    too_short: bool,
}

#[derive(Clone)]
pub(crate) struct PracticeResult {
    pub owner: gpui::EntityId,
    pub serial: u64,
    pub text: String,
    pub model: Option<String>,
    pub language: Option<String>,
    pub first_signal_ms: Option<u64>,
    pub final_wait_ms: Option<u64>,
    pub mic_fallback: bool,
    pub channel_fallback: bool,
}

impl EventEmitter<PracticeResult> for DictationController {}

impl DictationController {
    pub(crate) fn begin_practice(&mut self, owner: gpui::EntityId, cx: &mut Context<Self>) -> bool {
        if self.is_active() || self.recording_shortcut || self.practice.is_some() {
            return false;
        }
        self.end(cx);
        self.practice_boundary = Some(Instant::now());
        self.practice = Some(Practice {
            owner,
            key: None,
            stopped: None,
            too_short: false,
        });
        self.refresh_permissions(cx);
        true
    }

    pub(crate) fn leave_practice(&mut self, owner: gpui::EntityId, cx: &mut Context<Self>) {
        if self.practice.is_some_and(|p| p.owner == owner) {
            self.cancel(cx);
            self.practice = None;
            // Events queued while practising must never start a normal paste.
            self.practice_boundary = Some(Instant::now());
            cx.notify();
        }
    }

    pub(crate) fn practice_key(&self) -> Option<HotkeyKind> {
        self.practice?.key
    }

    pub(crate) fn practice_too_short(&self) -> bool {
        self.practice.is_some_and(|p| p.too_short)
    }

    pub(super) fn practice_hotkey(
        &mut self,
        action: HotkeyAction,
        at: Instant,
        cx: &mut Context<Self>,
    ) {
        let active = self.is_active();
        let Some(p) = self.practice.as_mut() else {
            return;
        };
        let key = match action {
            HotkeyAction::HoldDown | HotkeyAction::HoldUp => HotkeyKind::Hold,
            HotkeyAction::Toggle => HotkeyKind::Toggle,
            HotkeyAction::AiToggle => HotkeyKind::AiToggle,
            HotkeyAction::Interrupted(kind) => {
                if active && (kind.is_none() || kind == p.key) {
                    self.shortcut_interrupted = true;
                    self.cancel(cx);
                }
                return;
            }
            HotkeyAction::Cancel => {
                // In practice Escape belongs to the view. The Fn monitor can
                // still send Cancel for a chord unrelated to a toggle session.
                if p.key == Some(HotkeyKind::Hold)
                    && p.stopped.is_none()
                    && self
                        .session
                        .as_ref()
                        .is_some_and(|s| matches!(s.phase, Phase::Arming | Phase::Listening))
                {
                    self.cancel(cx);
                }
                return;
            }
            HotkeyAction::RegistrationChanged => return,
        };
        if !active {
            if action != HotkeyAction::HoldUp {
                p.key = Some(key);
                p.stopped = None;
                p.too_short = false;
                let origin = Origin::Temporary(p.owner);
                self.start_capture(origin, at, true, cx);
            }
        } else if p.key == Some(key)
            && action != HotkeyAction::HoldDown
            && p.stopped.is_none()
            && self
                .session
                .as_ref()
                .is_some_and(|s| matches!(s.phase, Phase::Arming | Phase::Listening))
        {
            p.stopped = Some(at);
            p.too_short = self.session.as_ref().is_some_and(|s| s.started.is_none());
            self.finish(cx);
        }
    }
}
