//! Independent visibility checks for dictation and shared presentations.

use super::{Phase, VisualSelection, VisualSession};
use futures::future::{Either, select};
use gpui::{AppContext as _, Context, Task, Window};
use std::time::Duration;

impl VisualSession {
    // Covering part of the window need not cause a GPUI draw or an
    // activation event. While consent or a preview are on screen, sample
    // the stack and original document without redrawing or reading text.
    pub(super) fn watch_visibility(
        selection: &VisualSelection,
        window: &Window,
        cx: &Context<Self>,
    ) -> Task<()> {
        let session = selection.scope.session.clone();
        let area = selection.scope.target.area();
        let probe = selection.probe.clone();
        let interrupt = selection.picker.interrupt.clone();
        let slots = selection.picker.probes.clone();
        let clock = cx.background_executor().clone();
        cx.spawn_in(window, async move |view, cx| {
            loop {
                clock.timer(Duration::from_millis(200)).await;
                if !session.active() {
                    return;
                }
                let shown = cx.update(|window, cx| {
                    let view = view.upgrade()?;
                    let view = view.read(cx);
                    let panel = view.panel.as_ref()?;
                    if panel.scope.session != session {
                        return None;
                    }
                    // The timer can run between Allow and the first paint.
                    // The reader can't start until that paint completes.
                    if panel.frame.is_none() {
                        return Some(false);
                    }
                    if !panel.shown(window) {
                        return None;
                    }
                    let live = view.preview.as_ref()?.host.live(window, cx)?;
                    if !panel.may_offer(live)
                        || (panel.phase == Phase::Allowed && live.indicator != Some(&panel.scope))
                    {
                        return None;
                    }
                    Some(view.spelling.as_ref().is_some_and(|s| s.copy_requested()))
                });
                let Ok(Some(copy_requested)) = shown else {
                    break;
                };
                // A stuck call keeps the profile's slot, never the consent
                // or the GPUI window. No second sample queues behind it.
                let (Some(slot), Some(area)) = (slots.acquire(), area) else {
                    break;
                };
                let probe = probe.clone();
                let current = session.clone();
                let cancel = interrupt.clone();
                let limit = Duration::from_millis(500);
                let deadline = clock.now() + limit;
                let timeout = clock.timer(limit);
                let worker_clock = clock.clone();
                let check = cx.background_spawn(async move {
                    let _slot = slot;
                    if current.active()
                        && !probe.document_visible(area, || {
                            current.active() && worker_clock.now() < deadline
                        })
                    {
                        // Invalidate in-flight reads before waiting on GPUI.
                        cancel();
                    }
                });
                match select(check, timeout).await {
                    Either::Left(_) if clock.now() < deadline => {}
                    _ => break,
                }
                // A check already in flight at click time cannot authorize
                // copying. Require this sample as well as a checked presentation.
                if copy_requested && session.active() {
                    let _ = view.update(cx, |view, cx| {
                        if view
                            .panel
                            .as_ref()
                            .is_some_and(|p| p.scope.session == session)
                            && let Some(controls) = &mut view.spelling
                        {
                            controls.confirm_copy();
                            cx.notify();
                        }
                    });
                }
            }
            interrupt();
        })
    }
}
