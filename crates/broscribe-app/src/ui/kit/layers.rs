//! Design-system anchored layers and sheet fallback.

use std::{cell::Cell, rc::Rc, time::Duration};

use gpui::base::{
    Align, ElementExt as _, FocusTrapElement as _, Placement, PopoverState, Positioner, Scrollbar,
    ScrollbarMode, actions::Cancel,
};
use gpui::component::ActiveTheme as _;
use gpui::component::dialog::DialogContent;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    Anchor, AnyElement, App, AppContext as _, Bounds, Div, ElementId, Entity, FocusHandle,
    Focusable as _, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement, Pixels,
    Rems, Role, ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled, Window,
    deferred, div, point, px, rems,
};

use super::{LIST_SCROLLBAR_GUTTER, RADIUS_INSET, SPACE_2, SPACE_3, brand};

const WINDOW_MARGIN: Pixels = px(8.);

/// Scroll a vertical scroll container by one viewport height on plain PageUp / PageDown.
pub fn scroll_page_on_key(
    scroll: &ScrollHandle,
    event: &KeyDownEvent,
    window: &mut Window,
) -> bool {
    if event.keystroke.modifiers != gpui::Modifiers::default() {
        return false;
    }
    let page = scroll.bounds().size.height;
    let step = match event.keystroke.key.as_str() {
        "pageup" => page,
        "pagedown" => -page,
        _ => return false,
    };
    let offset = scroll.offset();
    scroll.set_offset(point(
        offset.x,
        (offset.y + step).clamp(-scroll.max_offset().y, Pixels::ZERO),
    ));
    window.refresh();
    true
}

/// A dialog's body scrolls in a kit scroll area between its fixed title and
/// footer, never in the toolkit's own body, so Tab reveals what it focuses.
/// Every dialog puts its content here instead of `child`/`children`.
pub trait DialogBody: Sized {
    fn scroll_body(self, id: impl Into<ElementId>, body: impl IntoElement) -> Self;

    /// A body that holds only text: while the text overflows, the body is
    /// one Tab stop named `name` that its keys scroll (see
    /// `ScrollArea::text_region`). `max_height` caps the body.
    fn scroll_text_body(
        self,
        id: impl Into<ElementId>,
        name: impl Into<SharedString>,
        max_height: Option<Rems>,
        body: impl IntoElement,
    ) -> Self;
}

fn body_content(
    id: ElementId,
    text: Option<(SharedString, Option<Rems>)>,
    body: AnyElement,
) -> impl Fn(DialogContent, &mut Window, &mut App) -> DialogContent + 'static {
    let body = Cell::new(Some(body));
    move |content, window, cx| {
        let area = super::scroll_y(id.clone())
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .children(body.take());
        let Some((name, max_height)) = text.clone() else {
            return content.min_h_0().child(area);
        };

        // The text region owns keyboard focus; the overlay shares its
        // scroll handle and stays visible while there is more to read.
        let scroll = window
            .use_keyed_state((id.clone(), "dialog-text-scroll"), cx, |_, _| {
                ScrollHandle::new()
            })
            .read(cx)
            .clone();
        let body = div()
            .relative()
            .debug_selector(|| "kit-dialog-text-scroll".into())
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .when_some(max_height, |body, cap| body.max_h(cap))
            .child(
                area.text_region(name)
                    .track_scroll(&scroll)
                    .pr(LIST_SCROLLBAR_GUTTER),
            )
            .child(Scrollbar::vertical(&scroll).mode(ScrollbarMode::Always))
            .m(super::RING_OUTSET);
        content.min_h_0().child(body)
    }
}

impl DialogBody for gpui::component::dialog::Dialog {
    fn scroll_body(self, id: impl Into<ElementId>, body: impl IntoElement) -> Self {
        self.content(body_content(id.into(), None, body.into_any_element()))
    }

    fn scroll_text_body(
        self,
        id: impl Into<ElementId>,
        name: impl Into<SharedString>,
        max_height: Option<Rems>,
        body: impl IntoElement,
    ) -> Self {
        let text = Some((name.into(), max_height));
        self.content(body_content(id.into(), text, body.into_any_element()))
    }
}

impl DialogBody for gpui::component::dialog::AlertDialog {
    fn scroll_body(self, id: impl Into<ElementId>, body: impl IntoElement) -> Self {
        self.content(body_content(id.into(), None, body.into_any_element()))
    }

    fn scroll_text_body(
        self,
        id: impl Into<ElementId>,
        name: impl Into<SharedString>,
        max_height: Option<Rems>,
        body: impl IntoElement,
    ) -> Self {
        let text = Some((name.into(), max_height));
        self.content(body_content(id.into(), text, body.into_any_element()))
    }
}

/// The design-system layer surface. Use the shared palette for the shadow
/// and rim, with no entrance or exit animation.
pub fn popover_surface(cx: &App) -> Div {
    popover_style(div(), cx)
}

pub(super) fn popover_style<S: Styled>(surface: S, cx: &App) -> S {
    let theme = cx.theme();
    surface
        .bg(theme.popover)
        .text_color(theme.popover_foreground)
        .border_1()
        .border_color(theme.border)
        .rounded(RADIUS_INSET)
        .shadow(brand(cx).popover_shadow())
}

pub(super) fn defer_layer(position: Positioner, content: impl IntoElement) -> impl IntoElement {
    deferred(position.margin(WINDOW_MARGIN).occlude().child(content))
        .with_priority(gpui::base::layer_priority(gpui::base::POPUP_PRIORITY))
}

pub(super) fn row_layer(
    origin: gpui::Point<Pixels>,
    content: impl IntoElement,
) -> impl IntoElement {
    defer_layer(Positioner::corner(Anchor::TopLeft, origin), content)
}

/// A design-system popover for a stable opener such as a voice chip. GPUI
/// Base owns the focus lifecycle; the kit supplies the panel and sheet.
pub struct KitPopover {
    state: Entity<PopoverState>,
    opener: FocusHandle,
    trigger: Rc<Cell<Bounds<Pixels>>>,
    content_height: Rc<Cell<Pixels>>,
    width: Option<Rems>,
    align: Align,
    scroll: ScrollHandle,
    page_keys: bool,
    contain_focus: bool,
}

impl KitPopover {
    pub fn new(opener: FocusHandle, cx: &mut App) -> Self {
        Self {
            state: cx.new(|cx| PopoverState::new(false, cx)),
            opener,
            trigger: Rc::default(),
            content_height: Rc::default(),
            width: None,
            align: Align::Start,
            scroll: ScrollHandle::new(),
            page_keys: false,
            contain_focus: false,
        }
    }

    /// Set the anchored panel width. Compact windows still use the sheet.
    pub fn width(mut self, width: Rems) -> Self {
        self.width = Some(width);
        self
    }

    /// Align a panel's trailing edge with its opener.
    pub fn align_end(mut self) -> Self {
        self.align = Align::End;
        self
    }

    /// Enable Page Up and Page Down for panels with long, scrollable contents.
    pub fn keyboard_scroll(mut self) -> Self {
        self.page_keys = true;
        self
    }

    /// Keep Tab in an action popover while it covers the underlying controls.
    pub fn contain_focus(mut self) -> Self {
        self.contain_focus = true;
        self
    }

    /// Open a session with its primary input already focused. Notify the host
    /// after the shell finishes dismissing, outside the popover state update.
    pub(crate) fn open_focused(
        &self,
        input: FocusHandle,
        on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.open_focused_from(&self.opener, input, on_dismiss, window, cx);
    }

    /// Keep positioning at the rendered trigger and restore focus to the
    /// control that actually launched it.
    pub(crate) fn open_focused_from(
        &self,
        opener: &FocusHandle,
        input: FocusHandle,
        on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut App,
    ) {
        let on_dismiss = Rc::new(on_dismiss);
        self.scroll.set_offset(Default::default());
        opener.focus(window, cx);
        self.state.update(cx, |state, cx| {
            state.track_focus(Some(input));
            state.set_on_open_change(Some(Rc::new(move |open, window, cx| {
                if !open {
                    let on_dismiss = on_dismiss.clone();
                    window.defer(cx, move |window, cx| on_dismiss(window, cx));
                }
            })));
            state.show(window, cx);
        });
        window.refresh();
    }

    pub fn is_open(&self, cx: &App) -> bool {
        self.state.read(cx).is_open()
    }

    pub fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.state.focus_handle(cx).contains_focused(window, cx)
    }

    /// Toggle from the opener's click callback. Explicitly focus it for
    /// pointer and assistive-technology activation as well as keyboard use.
    pub fn toggle(&self, window: &mut Window, cx: &mut App) {
        if !self.is_open(cx) {
            self.content_height.set(Pixels::ZERO);
            self.scroll.set_offset(Default::default());
            self.opener.focus(window, cx);
        }
        self.state
            .update(cx, |state, cx| state.toggle_open(window, cx));
        window.refresh();
    }

    /// Dismiss while leaving the opener in the view.
    pub fn dismiss(&self, window: &mut Window, cx: &mut App) {
        self.state.update(cx, |state, cx| state.dismiss(window, cx));
        window.refresh();
    }

    /// Dismiss when the action removes the triggering control. The caller
    /// names the surviving target, such as the next voice or the section header.
    pub fn dismiss_to(&self, fallback: &FocusHandle, window: &mut Window, cx: &mut App) {
        self.dismiss(window, cx);
        let fallback = fallback.clone();
        let opener = self.opener.clone();
        window.on_next_frame(move |window, cx| {
            Self::schedule_focus_restore(
                move |window, cx| {
                    if opener.is_focused(window) || window.focused(cx).is_none() {
                        fallback.focus(window, cx);
                    }
                },
                window,
                cx,
            );
        });
    }

    /// Dismiss a popover that has already left the view tree (for example after
    /// an async reload removed its anchor) and move focus to `fallback` unless
    /// focus moved elsewhere before the restore runs.
    pub fn dismiss_detached(&self, fallback: &FocusHandle, window: &mut Window, cx: &mut App) {
        let prior_focus = window.focused(cx);
        self.dismiss(window, cx);
        let fallback = fallback.clone();
        let opener = self.opener.clone();
        Self::schedule_focus_restore(
            move |window, cx| {
                let current = window.focused(cx);
                if current.is_none() || current == prior_focus || opener.is_focused(window) {
                    fallback.focus(window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn schedule_focus_restore(
        restore: impl FnOnce(&mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut App,
    ) {
        if broscribe_platform_native::NativePlatform::host_platform()
            == broscribe_platform::HostPlatform::Linux
        {
            // Give AT-SPI a turn to publish the new tree before focusing
            // the replacement control.
            window
                .spawn(cx, async move |cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(1))
                        .await;
                    let _ = cx.update(restore);
                })
                .detach();
        } else {
            restore(window, cx);
        }
    }

    /// Render the trigger alongside the labelled non-modal dialog. The
    /// surface flips above the trigger when appropriate and becomes a
    /// bottom sheet if the window or its remaining vertical space is small.
    pub fn render(
        &self,
        id: impl Into<ElementId>,
        trigger: impl IntoElement,
        label: impl Into<SharedString>,
        content: impl FnOnce() -> AnyElement,
        window: &Window,
        cx: &App,
    ) -> impl IntoElement {
        let id = id.into();
        let layer_id = id.clone();
        let track = self.trigger.clone();
        let open = self.is_open(cx);
        let root = div()
            .id(id.clone())
            .self_start()
            .min_w_0()
            .max_w_full()
            .child(trigger)
            .on_prepaint(move |bounds, window, cx| {
                if track.replace(bounds) != bounds && open {
                    // A scroll or resize can move the opener while the layer
                    // is open. Re-anchor once the new bounds are known.
                    window.defer(cx, |window, _| window.refresh());
                }
            });

        if !open {
            return root;
        }

        let viewport = window.viewport_size();
        let rem = window.rem_size();
        let gap = SPACE_2.to_pixels(rem);
        let anchor = self.trigger.get();
        let compact = viewport.width < rems(45.).to_pixels(rem);
        let sheet =
            compact || !fits_around(anchor, viewport.height, self.content_height.get(), gap);
        let bottom = viewport.height - WINDOW_MARGIN;
        let width = viewport.width;
        let max_height = bottom - WINDOW_MARGIN;
        let position = if sheet {
            Positioner::corner(Anchor::BottomCenter, point(viewport.width / 2., bottom))
        } else {
            Positioner::side(anchor)
                .placement(Placement::Bottom)
                .align(self.align)
                .offset(gap)
        };

        let focus = self.state.focus_handle(cx);
        let escape = self.state.downgrade();
        let outside = self.state.downgrade();
        let keyboard = self.state.downgrade();
        let trigger_bounds = self.trigger.clone();
        let measured = self.content_height.clone();
        let keyboard_scroll = self.page_keys.then(|| self.scroll.clone());
        let panel = popover_style(super::scroll_y((id.clone(), "panel")), cx)
            .track_scroll(&self.scroll)
            .debug_selector(|| "kit-popover-panel".into())
            .role(Role::Dialog)
            .aria_label(label)
            .key_context("PopoverContent")
            .track_focus(&focus)
            .tab_group()
            .w(if compact {
                rems(26.)
            } else {
                self.width.unwrap_or(rems(20.))
            })
            .max_w((width - WINDOW_MARGIN * 2.).max(Pixels::ZERO))
            .max_h(max_height.max(Pixels::ZERO))
            .p(SPACE_3)
            // Leave room for single-line inputs in a minimum-width panel at Largest.
            .when(width < rems(12.).to_pixels(rem), |sheet| {
                sheet.px(super::SPACE_1)
            })
            .on_action(move |_: &Cancel, window, cx| {
                let _ = escape.update(cx, |state, cx| state.dismiss(window, cx));
                window.refresh();
                cx.stop_propagation();
            })
            .on_key_down(move |event, window, cx| {
                // Keep Enter inside the popover. A surrounding dialog otherwise
                // treats an unclaimed key-down as a request to confirm.
                if event.keystroke.key == "enter" && !event.keystroke.modifiers.modified() {
                    window.prevent_default();
                } else if event.keystroke.key == "escape" {
                    let _ = keyboard.update(cx, |state, cx| state.dismiss(window, cx));
                    window.refresh();
                    cx.stop_propagation();
                } else if let Some(scroll) = &keyboard_scroll
                    && scroll_page_on_key(scroll, event, window)
                {
                    cx.stop_propagation();
                }
            })
            .on_mouse_down_out(move |event, window, cx| {
                if !trigger_bounds.get().contains(&event.position) {
                    let _ = outside.update(cx, |state, cx| state.dismiss(window, cx));
                    window.refresh();
                }
            })
            .on_prepaint(move |bounds, window, cx| {
                measured.set(bounds.size.height);
                // The size is first known in prepaint. Refresh once only
                // when it changes the chosen presentation.
                if !compact
                    && sheet == fits_around(anchor, viewport.height, bounds.size.height, gap)
                {
                    window.defer(cx, |window, _| window.refresh());
                }
            })
            // A popover drawn by a kit list item is part of that list's Tab
            // order, right after the item.
            .child(super::list_tab::layer((layer_id, "layer"), content()));
        let panel = if self.contain_focus {
            panel.focus_trap((id, "focus"), &focus).into_any_element()
        } else {
            panel.into_any_element()
        };
        root.child(defer_layer(position, panel))
    }
}

fn fits_around(anchor: Bounds<Pixels>, viewport: Pixels, height: Pixels, gap: Pixels) -> bool {
    height + gap + WINDOW_MARGIN <= anchor.top().max(viewport - anchor.bottom())
}
