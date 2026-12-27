//! The kit's menus: every menu in the app (round 16, focus part 6).
//!
//! GPUI Kit 1.1's `PopupMenu` supports names and item positions. It omits
//! separators from the accessibility tree and lacks our Home, End and Tab
//! behavior. Keep the same navigation and focus return across all menus.
//!
//! What the design's menus are (prototype `.b-menu` and its keys):
//! - a popover surface 15 rem wide unless a menu asks for another width,
//!   holding commands at least a medium control tall, with lines between
//!   groups;
//! - named for what opened it (its trigger's name), its commands named and
//!   placed from 0 with the menu holding their count (`kit::InSet`), its
//!   lines separators;
//! - Up and Down move between commands and stop at the ends, Home and End
//!   go to them, Enter and Space choose, Escape closes the menu and goes
//!   back to what opened it, and Tab or Shift+Tab close it there too; Right
//!   opens a submenu and Left closes it;
//! - a command that cannot run now stays in the list, read and drawn as
//!   unavailable;
//! - a command reached by keyboard shows the hover fill with the focus
//!   colour's 2 px ring inside its edge; the pointer shows the fill alone.
//!
//! Hosts: [`OpensMenu`] for a button that opens a menu below it,
//! [`OpensContextMenu`] for a right click, and [`RowPopup`] for a menu a
//! view owns (a row's menu from Shift+F10, the Main menu from F10).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use gpui::base::{Align, ElementExt as _, Placement, Positioner, Scrollbar, ScrollbarMode};
use gpui::component::button::Button as NativeButton;
use gpui::component::kbd::Kbd;
use gpui::component::{ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _};
use gpui::prelude::FluentBuilder;
use gpui::{
    Action, AnyElement, App, AppContext as _, AsKeystroke as _, Bounds, ClickEvent, Context,
    DismissEvent, Div, ElementId, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyBinding, MouseButton, MouseDownEvent, ParentElement, Pixels, Point, Rems,
    Render, RenderOnce, Role, ScrollHandle, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled, Subscription, WeakEntity, Window, div, px, rems,
};

use super::{
    CONTROL_MD, InSet as _, LIST_SCROLLBAR_GUTTER, OpenRowMenu, RADIUS_CONTROL, SPACE_1, SPACE_2,
    SetSize as _, focus_target, layers,
};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};

gpui::actions!(
    kit_menu,
    [
        /// Up in a kit menu.
        PreviousCommand,
        /// Down in a kit menu.
        NextCommand,
        /// Home in a kit menu.
        FirstCommand,
        /// End in a kit menu.
        LastCommand,
        /// Enter or Space in a kit menu.
        ChooseCommand,
        /// Escape in a kit menu.
        CloseMenu,
        /// Tab or Shift+Tab in a kit menu.
        LeaveMenu,
        /// Right in a kit menu.
        OpenSubmenu,
        /// Left in a kit menu.
        CloseSubmenu
    ]
);

/// The key context of every open kit menu.
pub(crate) const CONTEXT: &str = "KitMenu";

/// The element ID of every kit menu's own node (the harness checks that
/// every open menu is the kit's).
pub(crate) const MENU_ID: &str = "kit-menu";

/// A menu's width unless it asks for another (the design's `.b-menu`).
const WIDTH: Rems = rems(15.);

/// The gap between a trigger and the menu it opens.
const GAP: Rems = SPACE_1;

/// Room a layer keeps from the window's edges (as `layers` does).
const WINDOW_MARGIN: Pixels = px(8.);
const SEPARATOR_HEIGHT: Pixels = px(1.);

/// Marks that [`bind_keys`] ran.
struct MenuKeys;
impl gpui::Global for MenuKeys {}

/// Bind the menu keys. A deeper context than any view's, so a menu's keys
/// win while it has focus. The app binds them at start; a menu binds them
/// when it opens if nothing has (a window set up without the theme).
pub(crate) fn bind_keys(cx: &mut App) {
    cx.set_global(MenuKeys);
    cx.bind_keys([
        KeyBinding::new("up", PreviousCommand, Some(CONTEXT)),
        KeyBinding::new("down", NextCommand, Some(CONTEXT)),
        KeyBinding::new("home", FirstCommand, Some(CONTEXT)),
        KeyBinding::new("end", LastCommand, Some(CONTEXT)),
        KeyBinding::new("enter", ChooseCommand, Some(CONTEXT)),
        KeyBinding::new("space", ChooseCommand, Some(CONTEXT)),
        KeyBinding::new("escape", CloseMenu, Some(CONTEXT)),
        KeyBinding::new("tab", LeaveMenu, Some(CONTEXT)),
        KeyBinding::new("shift-tab", LeaveMenu, Some(CONTEXT)),
        KeyBinding::new("right", OpenSubmenu, Some(CONTEXT)),
        KeyBinding::new("left", CloseSubmenu, Some(CONTEXT)),
    ]);
}

type Run = Rc<dyn Fn(&mut Window, &mut App)>;

/// One command of a kit menu.
#[derive(Clone)]
pub struct MenuItem {
    id: Option<ElementId>,
    label: SharedString,
    name: Option<SharedString>,
    detail: Option<SharedString>,
    icon: Option<Icon>,
    disabled: bool,
    checked: Option<bool>,
    action: Option<Rc<dyn Action>>,
    shortcut_action: Option<Rc<dyn Action>>,
    shortcut_hint: Option<SharedString>,
    run: Option<Run>,
    submenu: Option<MenuItems>,
    page: bool,
}

impl MenuItem {
    /// A command read and shown as `label`.
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            id: None,
            label: label.into(),
            name: None,
            detail: None,
            icon: None,
            disabled: false,
            checked: None,
            action: None,
            shortcut_action: None,
            shortcut_hint: None,
            run: None,
            submenu: None,
            page: false,
        }
    }

    /// What choosing the command does. The menu closes first, and focus
    /// goes back to what opened it unless `run` moves it.
    pub fn on_click(mut self, run: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.run = Some(Rc::new(run));
        self
    }

    /// Choosing the command dispatches `action` from what opened the menu,
    /// and the command shows the action's shortcut.
    pub fn action(mut self, action: Box<dyn Action>) -> Self {
        self.action = Some(Rc::from(action));
        self
    }

    /// Display the binding at the opener while the row-bound callback runs the command.
    pub fn shortcut_for(mut self, action: impl Action) -> Self {
        self.shortcut_action = Some(Rc::new(action));
        self
    }

    /// The command's configured binding, also shown when the command is unavailable.
    pub fn shortcut_hint(mut self, keys: impl Into<SharedString>) -> Self {
        self.shortcut_hint = Some(keys.into());
        self
    }

    /// The command's element ID (for tests that find it).
    pub fn id(mut self, id: impl Into<ElementId>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// The name a screen reader reads, when it says more than the label.
    pub fn accessible_name(mut self, name: impl Into<SharedString>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// A line under the label (and the command's description): what it
    /// does, or why it is unavailable now.
    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn icon(mut self, icon: impl Into<Icon>) -> Self {
        self.icon = Some(icon.into());
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// A choice that is on or off, read as checked or not.
    pub fn checked(mut self, checked: bool) -> Self {
        self.checked = Some(checked);
        self
    }

    fn spoken(&self) -> SharedString {
        self.name.clone().unwrap_or_else(|| self.label.clone())
    }
}

impl FluentBuilder for MenuItem {}

#[derive(Clone)]
enum Entry {
    Item(Box<MenuItem>),
    Separator,
}

/// A menu's commands, in order, with lines between groups.
#[derive(Clone)]
pub struct MenuItems {
    entries: Vec<Entry>,
    width: Rems,
}

impl Default for MenuItems {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            width: WIDTH,
        }
    }
}

impl FluentBuilder for MenuItems {}

impl MenuItems {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn item(mut self, item: MenuItem) -> Self {
        self.entries.push(Entry::Item(Box::new(item)));
        self
    }

    /// A line before the next group. None leads a menu, follows another or
    /// ends it.
    pub fn separator(mut self) -> Self {
        if matches!(self.entries.last(), Some(Entry::Item(_))) {
            self.entries.push(Entry::Separator);
        }
        self
    }

    /// A command that opens `label`'s own menu beside it.
    pub fn submenu(
        self,
        label: impl Into<SharedString>,
        items: impl FnOnce(MenuItems) -> MenuItems,
    ) -> Self {
        let mut item = MenuItem::new(label);
        item.submenu = Some(items(MenuItems::default()));
        self.item(item)
    }

    /// A named group that replaces this menu at the same anchor.
    pub fn page(self, label: impl Into<SharedString>, items: MenuItems) -> Self {
        let mut item = MenuItem::new(label).icon(IconName::ChevronRight);
        item.submenu = Some(items);
        item.page = true;
        self.item(item)
    }

    /// The menu's width (the design gives some menus their own).
    pub fn width(mut self, width: Rems) -> Self {
        self.width = width;
        self
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn finish(mut self) -> Self {
        while matches!(self.entries.last(), Some(Entry::Separator)) {
            self.entries.pop();
        }
        self
    }
}

struct MenuPage {
    name: SharedString,
    entries: Vec<Entry>,
    highlight: usize,
    scroll: ScrollHandle,
}

/// An open kit menu. It closes itself (Escape, Tab, a choice, a press
/// outside it) and then emits [`DismissEvent`] for its host to drop it.
pub struct Menu {
    name: SharedString,
    entries: Vec<Entry>,
    width: Rems,
    focus: FocusHandle,
    /// Where focus goes back when the menu closes (its trigger).
    opener: Option<FocusHandle>,
    action_focus: Option<FocusHandle>,
    /// The command a key would choose (an index into `entries`).
    highlighted: Option<usize>,
    /// Whether the highlight came from the keyboard (drawn) or the pointer.
    keyboard: bool,
    scroll: ScrollHandle,
    bounds: Rc<Cell<Bounds<Pixels>>>,
    item_bounds: Rc<RefCell<HashMap<usize, Bounds<Pixels>>>>,
    /// A press here is not outside the menu: its trigger, which toggles it.
    exempt: Option<Rc<Cell<Bounds<Pixels>>>>,
    /// When positioned above or below a protected region, keep the menu out of it.
    vertical_anchor: Option<Rc<Cell<Bounds<Pixels>>>>,
    parent: Option<WeakEntity<Menu>>,
    submenu: Option<(usize, Entity<Menu>)>,
    pages: Vec<MenuPage>,
    deferred_context: Option<gpui::base::DeferredPopover>,
    closed: bool,
}

impl EventEmitter<DismissEvent> for Menu {}

impl Focusable for Menu {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Menu {
    /// Open a menu named `name` (its trigger's name) and give it focus,
    /// its first command highlighted. Focus goes back to `opener` when it
    /// closes.
    pub fn open(
        name: impl Into<SharedString>,
        items: MenuItems,
        opener: Option<FocusHandle>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        let menu = Self::create(name.into(), items, opener, None, window, cx);
        menu.read(cx).focus.clone().focus(window, cx);
        window.refresh();
        menu
    }

    fn create(
        name: SharedString,
        items: MenuItems,
        opener: Option<FocusHandle>,
        parent: Option<WeakEntity<Menu>>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        if !cx.has_global::<MenuKeys>() {
            bind_keys(cx);
        }
        let items = items.finish();
        let keyboard = window.last_input_was_keyboard();
        let deferred_context = parent
            .is_none()
            .then(|| gpui::base::GlobalState::register_deferred_popover(cx));
        cx.new(|cx| {
            let mut menu = Self {
                name,
                entries: items.entries,
                width: items.width,
                focus: cx.focus_handle(),
                opener,
                action_focus: None,
                highlighted: None,
                keyboard,
                scroll: ScrollHandle::new(),
                bounds: Rc::default(),
                item_bounds: Rc::default(),
                exempt: None,
                vertical_anchor: None,
                parent,
                submenu: None,
                pages: Vec::new(),
                deferred_context,
                closed: false,
            };
            let first = menu.commands().next();
            menu.highlighted = first;
            menu
        })
    }

    fn commands(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| matches!(entry, Entry::Item(_)))
            .map(|(ix, _)| ix)
    }

    fn item(&self, ix: usize) -> Option<&MenuItem> {
        match self.entries.get(ix) {
            Some(Entry::Item(item)) => Some(item),
            _ => None,
        }
    }

    fn highlight(&mut self, ix: usize, keyboard: bool, cx: &mut Context<Self>) {
        let changed = self.highlighted != Some(ix) || self.keyboard != keyboard;
        self.keyboard = keyboard;
        if self.highlighted != Some(ix) {
            self.submenu = None;
            self.highlighted = Some(ix);
        }
        if keyboard {
            self.scroll.scroll_to_item(ix);
        }
        if keyboard || changed {
            cx.notify();
        }
    }

    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        // The design's menus stop at their ends.
        let highlighted = self.highlighted.filter(|&ix| self.item(ix).is_some());
        let next = match (highlighted, forward) {
            (None, true) => self.commands().next(),
            (None, false) => self.commands().next_back(),
            (Some(ix), true) => self.commands().find(|&command| command > ix).or(Some(ix)),
            (Some(ix), false) => self
                .commands()
                .rev()
                .find(|&command| command < ix)
                .or(Some(ix)),
        };
        if let Some(ix) = next {
            self.highlight(ix, true, cx);
        }
    }

    fn previous(&mut self, _: &PreviousCommand, _: &mut Window, cx: &mut Context<Self>) {
        self.step(false, cx);
    }

    fn next(&mut self, _: &NextCommand, _: &mut Window, cx: &mut Context<Self>) {
        self.step(true, cx);
    }

    fn first(&mut self, _: &FirstCommand, _: &mut Window, cx: &mut Context<Self>) {
        let first = self.commands().next();
        if let Some(ix) = first {
            self.highlight(ix, true, cx);
        }
    }

    fn last(&mut self, _: &LastCommand, _: &mut Window, cx: &mut Context<Self>) {
        let last = self.commands().next_back();
        if let Some(ix) = last {
            self.highlight(ix, true, cx);
        }
    }

    fn choose_highlighted(
        &mut self,
        _: &ChooseCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ix) = self.highlighted {
            self.highlight(ix, true, cx);
            self.choose(ix, true, window, cx);
        }
    }

    /// Escape closes the menu, a submenu with the menu it came from (as
    /// macOS menus do; Left goes back one level), and focus goes back to
    /// what opened it.
    fn escape(&mut self, _: &CloseMenu, window: &mut Window, cx: &mut Context<Self>) {
        if self.pages.is_empty() {
            self.close_all(window, cx);
        } else {
            self.pop_page(true, cx);
        }
    }

    fn cancel(
        &mut self,
        _: &gpui::base::actions::Cancel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_all(window, cx);
    }

    /// Tab and Shift+Tab close the whole menu where it was opened: the
    /// design's menus are not Tab stops.
    fn leave(&mut self, _: &LeaveMenu, window: &mut Window, cx: &mut Context<Self>) {
        self.close_all(window, cx);
    }

    fn close_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.root(cx) {
            Some(root) => root.update(cx, |root, cx| root.close(window, cx)),
            None => self.close(window, cx),
        }
    }

    fn right(&mut self, _: &OpenSubmenu, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.highlighted
            && self.item(ix).is_some_and(|item| item.submenu.is_some())
        {
            self.open_submenu(ix, true, window, cx);
        }
    }

    fn left(&mut self, _: &CloseSubmenu, window: &mut Window, cx: &mut Context<Self>) {
        if self.parent.is_some() {
            self.back_to_parent(window, cx);
        } else {
            self.pop_page(true, cx);
        }
    }

    /// The top menu, when this is a submenu.
    fn root(&self, cx: &App) -> Option<Entity<Menu>> {
        let mut menu = self.parent.as_ref()?.upgrade()?;
        while let Some(up) = menu.read(cx).parent.as_ref().and_then(WeakEntity::upgrade) {
            menu = up;
        }
        Some(menu)
    }

    fn back_to_parent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(parent) = self.parent.as_ref().and_then(WeakEntity::upgrade) else {
            return;
        };
        self.closed = true;
        parent.update(cx, |parent, cx| {
            parent.submenu = None;
            parent.keyboard = true;
            parent.focus.focus(window, cx);
            cx.notify();
        });
    }

    fn open_submenu(
        &mut self,
        ix: usize,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.submenu.as_ref().is_some_and(|(open, _)| *open == ix) {
            if focus && let Some((_, menu)) = &self.submenu {
                let menu = menu.clone();
                menu.update(cx, |menu, cx| {
                    menu.keyboard = true;
                    menu.focus.focus(window, cx);
                    cx.notify();
                });
            }
            return;
        }
        let Some(item) = self.item(ix).filter(|item| !item.disabled) else {
            return;
        };
        let Some(items) = item.submenu.clone() else {
            return;
        };
        let name = item.spoken();
        if item.page {
            self.push_page(ix, name, items, focus, cx);
            return;
        }
        let parent = cx.entity().downgrade();
        let menu = Self::create(
            name,
            items,
            Some(self.focus.clone()),
            Some(parent),
            window,
            cx,
        );
        if focus {
            menu.update(cx, |menu, cx| {
                menu.keyboard = true;
                menu.focus.focus(window, cx);
                cx.notify();
            });
        }
        self.submenu = Some((ix, menu));
        cx.notify();
    }

    fn push_page(
        &mut self,
        ix: usize,
        name: SharedString,
        items: MenuItems,
        keyboard: bool,
        cx: &mut Context<Self>,
    ) {
        let root = self.pages.first().map_or(&self.name, |page| &page.name);
        let name = format!("{root} · {name}").into();
        let entries = MenuItems::new()
            .item(MenuItem::new(root.clone()).icon(IconName::ChevronLeft))
            .separator()
            .entries
            .into_iter()
            .chain(items.finish().entries)
            .collect();
        self.pages.push(MenuPage {
            name: std::mem::replace(&mut self.name, name),
            entries: std::mem::replace(&mut self.entries, entries),
            highlight: ix,
            scroll: std::mem::replace(&mut self.scroll, ScrollHandle::new()),
        });
        self.highlighted = Some(0);
        self.keyboard = keyboard;
        cx.notify();
    }

    fn pop_page(&mut self, keyboard: bool, cx: &mut Context<Self>) {
        if let Some(page) = self.pages.pop() {
            self.name = page.name;
            self.entries = page.entries;
            self.highlighted = Some(page.highlight);
            self.scroll = page.scroll;
            self.keyboard = keyboard;
            cx.notify();
        }
    }

    /// Choose command `ix`: a submenu opens; anything else closes the
    /// whole menu, then runs.
    fn choose(&mut self, ix: usize, keyboard: bool, window: &mut Window, cx: &mut Context<Self>) {
        if ix == 0 && !self.pages.is_empty() {
            self.pop_page(keyboard, cx);
            return;
        }
        let Some(item) = self.item(ix).cloned() else {
            return;
        };
        if item.disabled || self.closed {
            return;
        }
        if item.submenu.is_some() {
            self.open_submenu(ix, keyboard, window, cx);
            return;
        }
        let root = self.root(cx);
        let owner = root.as_ref().map_or(&*self, |root| root.read(cx));
        let action_focus = owner.action_focus.clone().or_else(|| owner.opener.clone());
        match &root {
            Some(root) => root.update(cx, |root, cx| root.close(window, cx)),
            None => self.close(window, cx),
        }
        if item.action.is_some()
            && let Some(target) = action_focus
        {
            target.focus(window, cx);
        }
        // Outside this menu's update: what a command does may read or drop
        // the menu and its host.
        window.defer(cx, move |window, cx| {
            if let Some(run) = item.run {
                run(window, cx);
            } else if let Some(action) = item.action {
                window.dispatch_action(action.boxed_clone(), cx);
            }
        });
    }

    /// Close the menu (and its submenu): focus goes back to its opener
    /// unless something else took it, and the host hears it.
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.deferred_context = None;
        self.submenu = None;
        let inside = self.focus.contains_focused(window, cx) || window.focused(cx).is_none();
        if inside && let Some(opener) = &self.opener {
            opener.focus(window, cx);
        }
        cx.emit(DismissEvent);
        cx.notify();
    }

    /// Whether `position` is on this menu, its open submenus or its
    /// trigger.
    fn covers(&self, position: Point<Pixels>, cx: &App) -> bool {
        self.bounds.get().contains(&position)
            || self
                .exempt
                .as_ref()
                .is_some_and(|exempt| exempt.get().contains(&position))
            || self
                .submenu
                .as_ref()
                .is_some_and(|(_, menu)| menu.read(cx).covers(position, cx))
    }

    fn press_outside(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.parent.is_some() || self.covers(event.position, cx) {
            return;
        }
        self.close(window, cx);
    }

    fn pointer_on(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.item(ix) else {
            return;
        };
        let opens = !item.disabled && item.submenu.is_some() && !item.page;
        // Hover chooses the same command that the next keystroke uses. A
        // parent keeps focus while the pointer is on its submenu trigger.
        self.focus.focus(window, cx);
        self.highlight(ix, false, cx);
        if opens {
            self.open_submenu(ix, false, window, cx);
        }
    }

    /// The shortcut of the command's action where the menu was opened, as
    /// the design writes it beside the command.
    fn shortcut(&self, action: &dyn Action, window: &Window) -> Option<SharedString> {
        let binding = self
            .opener
            .as_ref()
            .and_then(|opener| window.highest_precedence_binding_for_action_in(action, opener))
            .or_else(|| window.highest_precedence_binding_for_action_in(action, &self.focus))
            .or_else(|| window.highest_precedence_binding_for_action(action))?;
        let keystroke = binding.keystrokes().first()?.as_keystroke().clone();
        Some(Kbd::format(&keystroke).into())
    }

    fn render_item(
        &self,
        ix: usize,
        (place, count): (usize, usize),
        item: &MenuItem,
        lead: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let highlighted = self.highlighted == Some(ix);
        let ring = highlighted && self.keyboard && self.focus.is_focused(window);
        let ink = if item.disabled {
            theme.muted_foreground
        } else {
            theme.foreground
        };
        let muted = theme.muted;
        let role = match item.checked {
            Some(_) => Role::MenuItemRadio,
            None => Role::MenuItem,
        };
        let shortcut = item.shortcut_hint.clone().or_else(|| {
            item.shortcut_action
                .as_ref()
                .and_then(|action| {
                    let opener = self.opener.as_ref()?;
                    let binding =
                        window.highest_precedence_binding_for_action_in(action.as_ref(), opener)?;
                    let keystroke = binding.keystrokes().first()?.as_keystroke();
                    Some(Kbd::format(keystroke).into())
                })
                .or_else(|| {
                    item.action
                        .as_ref()
                        .and_then(|action| self.shortcut(action.as_ref(), window))
                })
        });
        let open_submenu = self
            .submenu
            .as_ref()
            .filter(|(open, _)| *open == ix)
            .map(|(_, menu)| menu.clone());
        let id = item
            .id
            .clone()
            .unwrap_or_else(|| ElementId::NamedInteger("kit-menu-item".into(), ix as u64));
        let disabled = item.disabled;
        let has_submenu = item.submenu.is_some();
        let lead_mark = item.icon.clone().or_else(|| {
            item.checked
                .map(|checked| Icon::new(IconName::Check).when(!checked, |icon| icon.invisible()))
        });
        let item_bounds = self.item_bounds.clone();
        let item = div()
            .id(id)
            .role(role)
            .aria_label(item.spoken())
            .when_some(item.detail.clone(), |el, detail| {
                el.aria_description(detail)
            })
            .in_set(place, count)
            .when_some(item.checked, |el, checked| {
                el.aria_toggled(if checked {
                    gpui::accesskit::Toggled::True
                } else {
                    gpui::accesskit::Toggled::False
                })
            })
            .when(has_submenu, |el| el.aria_expanded(open_submenu.is_some()))
            .when(highlighted, |el| el.aria_active_descendant())
            .a11y_synthetic_children(move |builder| {
                let node = builder.parent_node();
                if disabled {
                    node.set_disabled();
                }
                if has_submenu {
                    node.set_has_popup(gpui::accesskit::HasPopup::Menu);
                }
            })
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .gap(SPACE_2)
            .w_full()
            .min_h(CONTROL_MD)
            .px(SPACE_2)
            .py(SPACE_1)
            .rounded(RADIUS_CONTROL)
            .text_role(TextRole::Body)
            .text_color(ink)
            .when(
                highlighted && (self.keyboard || open_submenu.is_some()) && !disabled,
                |el| el.bg(muted),
            )
            .when(!disabled, |el| el.hover(move |style| style.bg(muted)))
            .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                if *hovered {
                    this.pointer_on(ix, window, cx);
                }
            }))
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                // The press is the menu's: no row or view under it.
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.choose(ix, false, window, cx);
            }))
            .on_prepaint(move |bounds, _, _| {
                item_bounds.borrow_mut().insert(ix, bounds);
            })
            .when(lead, |el| {
                el.child(
                    div()
                        .flex_none()
                        .size(rems(1.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme.muted_foreground)
                        .children(lead_mark.map(|icon| icon.small())),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(div().whitespace_normal().child(item.label.clone()))
                    .children(item.detail.clone().map(|detail| {
                        div()
                            .whitespace_normal()
                            .text_role(TextRole::Caption)
                            .text_color(theme.muted_foreground)
                            .child(detail)
                    })),
            )
            .children(shortcut.map(|keys| {
                use gpui::base::TestTextExt as _;
                div()
                    .flex_none()
                    .whitespace_nowrap()
                    .text_role(TextRole::Caption)
                    .text_color(theme.muted_foreground)
                    .test_text(keys.clone())
                    .child(keys)
            }))
            .when(has_submenu && !item.page, |el| {
                el.child(
                    Icon::new(IconName::ChevronRight)
                        .small()
                        .flex_none()
                        .text_color(theme.muted_foreground),
                )
            })
            .when(ring, |el| {
                // The design's inset ring: inside the edge, over the fill.
                el.child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(RADIUS_CONTROL)
                        .border_2()
                        .border_color(theme.ring),
                )
            });
        let Some(submenu) = open_submenu else {
            return gpui::base::TestSupportExt::test_support(item).into_any_element();
        };
        let anchor = self
            .item_bounds
            .borrow()
            .get(&ix)
            .copied()
            .unwrap_or_default();
        let item = item.child(
            gpui::deferred(
                Positioner::side(anchor)
                    .placement(Placement::Right)
                    .align(Align::Start)
                    .margin(WINDOW_MARGIN)
                    .occlude()
                    .child(submenu),
            )
            .with_priority(gpui::base::layer_priority(gpui::base::POPUP_PRIORITY + 1)),
        );
        gpui::base::TestSupportExt::test_support(item).into_any_element()
    }
}

impl Render for Menu {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.commands().count();
        let lead = self.entries.iter().enumerate().any(|(index, entry)| {
            matches!(entry, Entry::Item(item) if !item.page
                && (self.pages.is_empty() || index != 0)
                && (item.icon.is_some() || item.checked.is_some()))
        });
        let viewport = window.viewport_size();
        let max_height =
            self.vertical_anchor
                .as_ref()
                .map_or(viewport.height - WINDOW_MARGIN * 2., |anchor| {
                    let anchor = anchor.get();
                    anchor.top().max(viewport.height - anchor.bottom())
                        - WINDOW_MARGIN
                        - GAP.to_pixels(window.rem_size())
                });
        let border = cx.theme().border;
        let mut place = 0;
        let entries: Vec<AnyElement> = self
            .entries
            .iter()
            .enumerate()
            .map(|(ix, entry)| match entry {
                Entry::Separator => div()
                    .id(ElementId::NamedInteger(
                        "kit-menu-separator".into(),
                        ix as u64,
                    ))
                    // AccessKit's separator (ARIA `separator`): AT-SPI and
                    // UI Automation read it as a separator.
                    .role(Role::Splitter)
                    .flex_none()
                    .w_full()
                    .my(SPACE_1)
                    .h(SEPARATOR_HEIGHT)
                    .bg(border)
                    .into_any_element(),
                Entry::Item(item) => {
                    let has_lead = lead || item.icon.is_some();
                    let element = self.render_item(ix, (place, count), item, has_lead, window, cx);
                    place += 1;
                    element
                }
            })
            .collect();
        let bounds = self.bounds.clone();
        layers::popover_style(div(), cx)
            .id(MENU_ID)
            .debug_selector(|| MENU_ID.into())
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .role(Role::Menu)
            .aria_label(self.name.clone())
            .set_size(count)
            .on_action(cx.listener(Self::previous))
            .on_action(cx.listener(Self::next))
            .on_action(cx.listener(Self::first))
            .on_action(cx.listener(Self::last))
            .on_action(cx.listener(Self::choose_highlighted))
            .on_action(cx.listener(Self::escape))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::leave))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::left))
            .on_mouse_down_out(cx.listener(Self::press_outside))
            .on_prepaint(move |rect, _, _| bounds.set(rect))
            .w(self.width)
            .max_w((viewport.width - WINDOW_MARGIN * 2.).max(px(0.)))
            .relative()
            .flex()
            .flex_col()
            .child(
                super::scroll_y("kit-menu-commands")
                    .track_scroll(&self.scroll)
                    .max_h(max_height.max(px(0.)))
                    .p(SPACE_1)
                    .pr(SPACE_1.to_pixels(window.rem_size()) + LIST_SCROLLBAR_GUTTER)
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .children(entries),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .child(Scrollbar::vertical(&self.scroll).mode(ScrollbarMode::Always)),
            )
    }
}

/// Draw `menu` in a layer: below `trigger` (or above it when there is no
/// room), aligned with its `align` edge.
fn below(
    trigger: Bounds<Pixels>,
    align: Align,
    menu: Entity<Menu>,
    gap: Pixels,
) -> impl IntoElement {
    layers::defer_layer(
        Positioner::side(trigger)
            .placement(Placement::Bottom)
            .align(align)
            .margin(WINDOW_MARGIN)
            .offset(gap),
        menu,
    )
}

/// What a kit trigger keeps across frames: its focus and its open menu.
struct MenuSlot {
    focus: FocusHandle,
    open: Option<(Entity<Menu>, Point<Pixels>, [Subscription; 2])>,
    bounds: Rc<Cell<Bounds<Pixels>>>,
}

impl MenuSlot {
    fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            open: None,
            bounds: Rc::default(),
        }
    }

    fn show(
        &mut self,
        menu: Entity<Menu>,
        at: Point<Pixels>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let closed = cx.subscribe(&menu, |slot, _, _: &DismissEvent, cx| {
            slot.open = None;
            cx.notify();
        });
        // The labels and commands are a snapshot. Close through the normal
        // path to return focus and rebuild from the next press.
        let language = menu.update(cx, |_, cx| {
            cx.observe_global_in::<crate::i18n::ActiveLocale>(window, Menu::close)
        });
        self.open = Some((menu, at, [closed, language]));
        cx.notify();
    }
}

type BuildMenu = Rc<dyn Fn(MenuItems, &mut Window, &mut App) -> MenuItems>;

/// A button that opens a kit menu below it ([`OpensMenu::opens_menu`]).
#[derive(IntoElement)]
pub struct MenuButton {
    trigger: NativeButton,
    reveal: bool,
    name: SharedString,
    build: BuildMenu,
    align: Align,
    opener: Option<FocusHandle>,
    full_width: bool,
    row_context_keys: bool,
}

impl MenuButton {
    /// Line the menu's trailing edge up with the trigger's.
    pub fn align_end(mut self) -> Self {
        self.align = Align::End;
        self
    }

    /// The trigger's own focus handle, when its view keeps one (focus goes
    /// back to it from the menu and from what the menu opened).
    pub fn opener(mut self, focus: &FocusHandle) -> Self {
        self.opener = Some(focus.clone());
        self
    }

    /// The trigger fills its slot's width.
    pub fn full_width(mut self) -> Self {
        self.full_width = true;
        self
    }

    /// Open with the row context-menu keys as well as by activating the button.
    pub fn row_context_keys(mut self) -> Self {
        self.row_context_keys = true;
        self
    }
}

impl RenderOnce for MenuButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut trigger = self.trigger;
        let key = trigger
            .interactivity()
            .element_id
            .clone()
            .map(|id| ElementId::Name(format!("kit-menu-button:{id}").into()))
            .unwrap_or_else(|| "kit-menu-button".into());
        let slot = window.use_keyed_state(key.clone(), cx, |_, cx| MenuSlot::new(cx));
        let (focus, open, bounds) = {
            let slot = slot.read(cx);
            (
                self.opener.clone().unwrap_or_else(|| slot.focus.clone()),
                slot.open.as_ref().map(|(menu, _, _)| menu.clone()),
                slot.bounds.clone(),
            )
        };
        let toggle = {
            let slot = slot.clone();
            let focus = focus.clone();
            let bounds = bounds.clone();
            let name = self.name.clone();
            let build = self.build.clone();
            move |window: &mut Window, cx: &mut App| {
                let open = slot.read(cx).open.is_some();
                if open {
                    slot.update(cx, |slot, cx| {
                        slot.open = None;
                        cx.notify();
                    });
                    focus.focus(window, cx);
                } else {
                    let items = build(MenuItems::default(), window, cx);
                    let menu = Menu::open(name.clone(), items, Some(focus.clone()), window, cx);
                    menu.update(cx, |menu, _| menu.exempt = Some(bounds.clone()));
                    slot.update(cx, |slot, cx| slot.show(menu, Point::default(), window, cx));
                }
                window.refresh();
            }
        };
        let click = toggle.clone();
        trigger = trigger
            .track_focus(&focus)
            .on_click(move |_, window, cx| click(window, cx))
            .selected(open.is_some())
            .aria_expanded(open.is_some());
        let track = bounds.clone();
        let anchor = bounds.get();
        let is_open = open.is_some();
        let host = div()
            .id(key)
            .flex()
            .when(self.full_width, |host| host.w_full().min_w_0())
            .when(self.row_context_keys, |host| {
                host.key_context("KitRowMenuButton")
                    .on_action(move |_: &OpenRowMenu, window, cx| toggle(window, cx))
            })
            .child(trigger)
            .on_prepaint(move |rect, window, cx| {
                // A scroll or a resize moved the trigger under its open
                // menu: draw the menu again where the trigger now is.
                if track.replace(rect) != rect && is_open {
                    window.defer(cx, |window, _| window.refresh());
                }
            })
            .when_some(open, |host, menu| {
                let gap = GAP.to_pixels(window.rem_size());
                host.child(below(anchor, self.align, menu, gap))
            });
        if self.reveal {
            focus_target(host).into_any_element()
        } else {
            host.into_any_element()
        }
    }
}

/// A button that opens a kit menu below it.
pub trait OpensMenu: Sized {
    /// Open a menu named `name` (the trigger's name: "More meeting
    /// actions", "Actions for Weekly sync") with the commands `build`
    /// gives, each time the button is pressed.
    fn opens_menu(
        self,
        name: impl Into<SharedString>,
        build: impl Fn(MenuItems, &mut Window, &mut App) -> MenuItems + 'static,
    ) -> MenuButton;
}

impl OpensMenu for NativeButton {
    fn opens_menu(
        self,
        name: impl Into<SharedString>,
        build: impl Fn(MenuItems, &mut Window, &mut App) -> MenuItems + 'static,
    ) -> MenuButton {
        MenuButton {
            trigger: self,
            reveal: false,
            name: name.into(),
            build: Rc::new(build),
            align: Align::Start,
            opener: None,
            full_width: false,
            row_context_keys: false,
        }
    }
}

impl OpensMenu for super::Button {
    fn opens_menu(
        self,
        name: impl Into<SharedString>,
        build: impl Fn(MenuItems, &mut Window, &mut App) -> MenuItems + 'static,
    ) -> MenuButton {
        MenuButton {
            reveal: true,
            ..self.0.opens_menu(name, build)
        }
    }
}

/// An element whose right click opens a kit menu at the pointer
/// ([`OpensContextMenu::opens_context_menu`]).
#[derive(IntoElement)]
pub struct ContextMenuArea {
    element: Stateful<Div>,
    name: SharedString,
    build: BuildMenu,
}

impl RenderOnce for ContextMenuArea {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut element = self.element;
        let key = element
            .interactivity()
            .element_id
            .clone()
            .map(|id| ElementId::Name(format!("kit-context-menu:{id}").into()))
            .unwrap_or_else(|| "kit-context-menu".into());
        let slot = window.use_keyed_state(key, cx, |_, cx| MenuSlot::new(cx));
        let open = slot
            .read(cx)
            .open
            .as_ref()
            .map(|(menu, at, _)| (menu.clone(), *at));
        let name = self.name;
        let build = self.build;
        element
            .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                let opener = window.focused(cx);
                let items = build(MenuItems::default(), window, cx);
                if items.is_empty() {
                    return;
                }
                let menu = Menu::open(name.clone(), items, opener, window, cx);
                let at = event.position;
                slot.update(cx, |slot, cx| slot.show(menu, at, window, cx));
                cx.stop_propagation();
            })
            .when_some(open, |element, (menu, at)| {
                element.child(layers::row_layer(at, menu))
            })
    }
}

/// An element whose right click opens a kit menu at the pointer.
pub trait OpensContextMenu: Sized {
    /// Open a menu named `name` with the commands `build` gives on a right
    /// click. Focus goes back where it was when the menu closes.
    fn opens_context_menu(
        self,
        name: impl Into<SharedString>,
        build: impl Fn(MenuItems, &mut Window, &mut App) -> MenuItems + 'static,
    ) -> ContextMenuArea;
}

impl OpensContextMenu for Stateful<Div> {
    fn opens_context_menu(
        self,
        name: impl Into<SharedString>,
        build: impl Fn(MenuItems, &mut Window, &mut App) -> MenuItems + 'static,
    ) -> ContextMenuArea {
        ContextMenuArea {
            element: self,
            name: name.into(),
            build: Rc::new(build),
        }
    }
}

enum Place {
    At(Point<Pixels>),
    Below(Rc<Cell<Bounds<Pixels>>>, Align, Pixels),
}

/// A menu its view owns and draws: a row's menu (Shift+F10, the row's More
/// button, a right click) at a point, or the Main menu below its button.
pub struct RowPopup {
    menu: Entity<Menu>,
    place: Place,
    menu_focus: FocusHandle,
    opener: FocusHandle,
    _dismiss: Subscription,
}

impl RowPopup {
    /// Open the menu named `name` with its top-left corner at `origin`.
    /// `dismiss` runs when it closes; focus goes back to `opener`.
    pub fn open<V: 'static>(
        origin: Point<Pixels>,
        opener: &FocusHandle,
        name: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<V>,
        items: impl FnOnce(MenuItems) -> MenuItems,
        dismiss: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    ) -> Self {
        Self::show(Place::At(origin), opener, name, window, cx, items, dismiss)
    }

    /// Open the menu below its trigger, whose bounds `trigger` holds,
    /// lined up with the trigger's `align` edge.
    pub fn open_below<V: 'static>(
        (trigger, align): (Rc<Cell<Bounds<Pixels>>>, Align),
        opener: &FocusHandle,
        name: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<V>,
        items: impl FnOnce(MenuItems) -> MenuItems,
        dismiss: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    ) -> Self {
        let exempt = trigger.clone();
        let gap = GAP.to_pixels(window.rem_size());
        let popup = Self::show(
            Place::Below(trigger, align, gap),
            opener,
            name,
            window,
            cx,
            items,
            dismiss,
        );
        popup.menu.update(cx, |menu, _| menu.exempt = Some(exempt));
        popup
    }

    fn show<V: 'static>(
        place: Place,
        opener: &FocusHandle,
        name: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<V>,
        items: impl FnOnce(MenuItems) -> MenuItems,
        dismiss: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    ) -> Self {
        let menu = Menu::open(
            name,
            items(MenuItems::default()),
            Some(opener.clone()),
            window,
            cx,
        );
        let dismiss = cx.subscribe_in(
            &menu,
            window,
            move |view, _, _: &DismissEvent, window, cx| {
                dismiss(view, window, cx);
            },
        );
        let menu_focus = menu.read(cx).focus.clone();
        Self {
            menu,
            place,
            menu_focus,
            opener: opener.clone(),
            _dismiss: dismiss,
        }
    }

    /// Keep a vertically anchored menu from covering its anchor region.
    pub fn protect_anchor(self, cx: &mut App) -> Self {
        if let Place::Below(anchor, _, _) = &self.place {
            self.menu
                .update(cx, |menu, _| menu.vertical_anchor = Some(anchor.clone()));
        }
        self
    }

    /// Send actions to the control that was active before the menu opened.
    /// Dismissal still returns to the opener.
    pub fn dispatch_from(self, focus: Option<FocusHandle>, cx: &mut App) -> Self {
        self.menu.update(cx, |menu, _| menu.action_focus = focus);
        self
    }

    pub fn dispatches_from(&self, focus: &FocusHandle, cx: &App) -> bool {
        self.menu.read(cx).action_focus.as_ref() == Some(focus)
    }

    /// Close the menu from its view: focus goes back to its opener if it
    /// was in the menu.
    pub fn restore_focus(self, window: &mut Window, cx: &mut App) {
        if self.menu_focus.contains_focused(window, cx) {
            self.opener.focus(window, cx);
        }
    }

    /// The layer that draws the menu with its top-left corner at `origin`,
    /// for a menu that follows a row the list moves.
    pub fn render_at(&self, origin: Point<Pixels>) -> AnyElement {
        layers::row_layer(origin, self.menu.clone()).into_any_element()
    }

    /// The layer that draws the menu.
    pub fn render(&self) -> AnyElement {
        match &self.place {
            Place::At(origin) => layers::row_layer(*origin, self.menu.clone()).into_any_element(),
            Place::Below(trigger, align, gap) => {
                below(trigger.get(), *align, self.menu.clone(), *gap).into_any_element()
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn assert_menu_scrollbar_is_painted(visual: &mut gpui::VisualTestContext) {
    let menu = visual.debug_bounds(MENU_ID).unwrap();
    visual.update(|window, _| {
        let scale = window.scale_factor();
        let menu = menu.scale(scale);
        let gutter = LIST_SCROLLBAR_GUTTER.scale(scale);
        assert!(
            window.painted_quads().iter().any(|quad| {
                quad.background
                    .as_solid()
                    .is_some_and(|colour| colour.a > 0.)
                    && quad.bounds.left() >= menu.right() - gutter
                    && quad.bounds.size.width <= gutter
                    && quad.bounds.size.height > gutter
                    && menu.contains(&quad.bounds.center())
            }),
            "an overflowing Largest menu paints a scrollbar before scrolling"
        );
    });
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use broscribe_core::config::ReadingSize;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    use super::*;
    use crate::ui::a11y_tree::draw_and_read;
    use crate::ui::kit::{dialog_gate::click, root_window, use_text_size};

    /// A button that opens "Probe actions": `count` commands, the second
    /// unavailable, a line before the third, and a "More" submenu last.
    struct Probe {
        count: usize,
        chosen: Rc<RefCell<Vec<String>>>,
    }

    impl Render for Probe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let count = self.count;
            let chosen = self.chosen.clone();
            div().p(px(8.)).child(
                NativeButton::new("probe-trigger")
                    .label("Probe")
                    .accessibility_label("Probe actions")
                    .opens_menu("Probe actions", move |mut menu, _, _| {
                        let choose = |label: String| {
                            let chosen = chosen.clone();
                            MenuItem::new(label.clone())
                                .on_click(move |_, _| chosen.borrow_mut().push(label.clone()))
                        };
                        for ix in 0..count {
                            if ix == 2 {
                                menu = menu.separator();
                            }
                            menu = menu.item(choose(format!("Command {ix}")).disabled(ix == 1));
                        }
                        menu.submenu("More", |menu| {
                            menu.item(choose("Inner 0".into()))
                                .item(choose("Inner 1".into()))
                        })
                    }),
            )
        }
    }

    fn probe(
        cx: &mut TestAppContext,
        count: usize,
    ) -> (Rc<RefCell<Vec<String>>>, &mut VisualTestContext) {
        let chosen: Rc<RefCell<Vec<String>>> = Rc::default();
        let shared = chosen.clone();
        let (_, visual) = root_window(cx, 480., 400., move |_, cx| {
            cx.new(|_| Probe {
                count,
                chosen: shared,
            })
        });
        (chosen, visual)
    }

    /// The command a screen reader is on (the menu's active descendant).
    fn current(visual: &mut VisualTestContext) -> String {
        visual.update(|window, cx| {
            draw_and_read(window, cx);
            let tree: serde_json::Value =
                serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
            tree["active_descendant_focus"]
                .as_str()
                .and_then(|node| tree["nodes"][node]["aria"]["label"].as_str())
                .unwrap_or_default()
                .to_owned()
        })
    }

    fn open_menus(visual: &mut VisualTestContext) -> Vec<String> {
        let tree = visual.update(draw_and_read);
        tree.nodes
            .iter()
            .filter(|node| node.role == "Menu")
            .map(|node| node.name.clone())
            .collect()
    }

    fn command_bounds(visual: &mut VisualTestContext, label: &str) -> Bounds<Pixels> {
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| node.role() == Some(Role::MenuItem) && node.label() == Some(label))
                .unwrap_or_else(|| panic!("no command {label:?}"))
                .bounds()
        })
    }

    #[gpui::test]
    fn kit_menu_is_named_counted_and_its_line_is_a_separator(cx: &mut TestAppContext) {
        let (chosen, visual) = probe(cx, 4);
        click(visual, "probe-trigger", Role::Button);
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.assert_menu("Probe actions"),
            ["Command 0", "Command 1", "Command 2", "Command 3", "More"]
        );
        assert_eq!(
            tree.nodes
                .iter()
                .filter(|node| node.role == "Splitter")
                .count(),
            1
        );
        assert_eq!(
            current(visual),
            "Command 0",
            "it opens on its first command"
        );
        // An unavailable command is reached and read, but does nothing.
        visual.simulate_keystrokes("down");
        assert_eq!(current(visual), "Command 1");
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        assert!(chosen.borrow().is_empty());
        assert_eq!(open_menus(visual), ["Probe actions"]);
        visual.simulate_keystrokes("down space");
        visual.run_until_parked();
        assert_eq!(*chosen.borrow(), ["Command 2"]);
        assert!(open_menus(visual).is_empty());
    }

    #[test]
    fn r18_atspi_reports_unavailable_menu_commands_as_disabled() {
        use accesskit_atspi_common::{
            Adapter, AdapterCallback, AppContext, FullNodeId, InterfaceSet, State,
        };
        use gpui::accesskit::{
            ActionHandler, ActionRequest, Node, NodeId, TreeId, TreeInfo, TreeUpdate,
        };

        struct Noop;
        impl ActionHandler for Noop {
            fn do_action(&mut self, _: ActionRequest) {}
        }
        impl AdapterCallback for Noop {
            fn register_interfaces(&self, _: &Adapter, _: FullNodeId, _: InterfaceSet) {}
            fn unregister_interfaces(&self, _: &Adapter, _: FullNodeId, _: InterfaceSet) {}
            fn emit_event(&self, _: &Adapter, _: accesskit_atspi_common::Event) {}
        }

        let [root, undo, redo] = [NodeId(1), NodeId(2), NodeId(3)];
        let mut menu = Node::new(Role::Menu);
        menu.set_children(vec![undo, redo]);
        let mut unavailable = Node::new(Role::MenuItem);
        unavailable.set_label("Undo");
        unavailable.set_description("Nothing to undo");
        unavailable.set_disabled();
        let mut available = Node::new(Role::MenuItem);
        available.set_label("Redo");
        let adapter = Adapter::new(
            &AppContext::new(None),
            Noop,
            TreeUpdate {
                nodes: vec![(root, menu), (undo, unavailable), (redo, available)],
                tree: Some(TreeInfo::new(root)),
                tree_id: TreeId::ROOT,
                focus: undo,
            },
            true,
            Default::default(),
            Noop,
        );
        let menu = adapter.platform_node(adapter.root_id());
        let undo = adapter.platform_node(menu.child_at_index(0).unwrap().unwrap());
        let redo = adapter.platform_node(menu.child_at_index(1).unwrap().unwrap());
        assert_eq!(undo.role().unwrap(), accesskit_atspi_common::Role::MenuItem);
        assert_eq!(undo.name().unwrap(), "Undo");
        assert_eq!(undo.description().unwrap(), "Nothing to undo");
        for state in [State::Enabled, State::Sensitive] {
            assert!(
                !undo.state().contains(state),
                "unavailable Undo exposed {state:?}"
            );
            assert!(redo.state().contains(state));
        }
    }

    #[gpui::test]
    fn kit_menu_keys_stop_at_its_ends_and_home_and_end_reach_them(cx: &mut TestAppContext) {
        let (_, visual) = probe(cx, 4);
        click(visual, "probe-trigger", Role::Button);
        visual.simulate_keystrokes("up");
        assert_eq!(current(visual), "Command 0");
        visual.simulate_keystrokes("end");
        assert_eq!(current(visual), "More");
        visual.simulate_keystrokes("down");
        assert_eq!(current(visual), "More");
        visual.simulate_keystrokes("home");
        assert_eq!(current(visual), "Command 0");
    }

    #[gpui::test]
    fn menus_and_submenus_paint_above_their_dialog(cx: &mut TestAppContext) {
        use crate::ui::kit::DialogBody as _;
        use gpui::component::WindowExt as _;

        let (_, visual) = root_window(cx, 1024., 720., |_, cx| cx.new(|_| gpui::Empty));
        let chosen = visual.update(|window, cx| {
            let probe = cx.new(|_| Probe {
                count: 2,
                chosen: Rc::default(),
            });
            let chosen = probe.read(cx).chosen.clone();
            window.open_dialog(cx, move |dialog, _, _| {
                dialog
                    .width(px(800.))
                    .bg(gpui::red())
                    .scroll_body("menu-body", div().h(px(400.)).child(probe.clone()))
            });
            chosen
        });
        click(visual, "probe-trigger", Role::Button);
        visual.simulate_keystrokes("end right");
        for label in ["Command 0", "Inner 1"] {
            let at = command_bounds(visual, label).center();
            visual.update(|window, cx| {
                let at = at.scale(window.scale_factor());
                let quads = window.painted_quads();
                let order = |color| {
                    quads
                        .iter()
                        .filter(|quad| {
                            quad.bounds.contains(&at)
                                && quad.content_mask.bounds.contains(&at)
                                && quad.background.as_solid() == Some(color)
                        })
                        .map(|quad| quad.order)
                        .max()
                        .unwrap()
                };
                assert!(order(cx.theme().popover) > order(gpui::red()), "{label}");
            });
        }
        let at = command_bounds(visual, "Inner 1").center();
        visual.simulate_click(at, Modifiers::none());
        visual.run_until_parked();
        assert_eq!(*chosen.borrow(), ["Inner 1"]);
    }

    #[gpui::test]
    fn kit_submenu_opens_on_right_and_left_goes_back(cx: &mut TestAppContext) {
        let (chosen, visual) = probe(cx, 2);
        click(visual, "probe-trigger", Role::Button);
        visual.simulate_keystrokes("end right");
        let tree = visual.update(draw_and_read);
        assert_eq!(tree.assert_menu("More"), ["Inner 0", "Inner 1"]);
        assert_eq!(current(visual), "Inner 0");
        let parent = command_bounds(visual, "More");
        let child = command_bounds(visual, "Inner 0");
        assert_eq!(rings_in(visual, parent), 0);
        assert!(rings_in(visual, child) > 0);
        visual.simulate_keystrokes("left");
        assert_eq!(open_menus(visual), ["Probe actions"]);
        assert_eq!(current(visual), "More");
        assert!(rings_in(visual, parent) > 0);
        visual.simulate_keystrokes("enter down enter");
        visual.run_until_parked();
        assert_eq!(*chosen.borrow(), ["Inner 1"]);
        assert!(open_menus(visual).is_empty(), "a choice closes every level");
    }

    /// The menu's commands scroll inside it when they do not fit the
    /// window; the keys bring the command they reach into view.
    #[gpui::test]
    fn kit_menu_keys_reveal_the_commands_a_long_menu_scrolls_to(cx: &mut TestAppContext) {
        let (_, visual) = probe(cx, 40);
        let notifies = Rc::new(std::cell::Cell::new(0usize));
        let counted = notifies.clone();
        visual.update(|_, cx| {
            cx.observe_new::<Menu>(move |_, _, cx| {
                let counted = counted.clone();
                let entity = cx.entity();
                cx.observe(&entity, move |_, _, _| {
                    counted.set(counted.get() + 1);
                })
                .detach();
            })
            .detach();
        });
        crate::ui::kit::resize(visual, 1440., 900.);
        use_text_size(visual, ReadingSize::Largest);
        click(visual, "probe-trigger", Role::Button);
        let window = visual.update(|window, _| window.viewport_size());
        let shown =
            |bounds: Bounds<Pixels>| bounds.top() >= px(0.) && bounds.bottom() <= window.height;
        assert!(shown(command_bounds(visual, "Command 0")));
        assert!(
            !shown(command_bounds(visual, "Command 39")),
            "the menu scrolls"
        );
        assert_menu_scrollbar_is_painted(visual);
        visual.simulate_keystrokes("end up");
        assert_eq!(current(visual), "Command 39");
        let last = command_bounds(visual, "Command 39");
        assert!(shown(last));
        visual.update(|window, cx| {
            let scale = window.scale_factor();
            let last = last.scale(scale);
            let bands: Vec<_> = window
                .painted_quads()
                .into_iter()
                .filter(|quad| {
                    quad.border_color == cx.theme().ring && last.contains(&quad.bounds.center())
                })
                .collect();
            let ring = bands
                .first()
                .expect("highlighted command paints its ring")
                .bounds;
            // GPUI paints a border-only rectangle in bands. Each edge needs
            // a painted pixel even when the row ends at the scroll clip.
            let pixel_center = gpui::ScaledPixels(0.5);
            let center = ring.center();
            for edge in [
                gpui::point(center.x, ring.top() + pixel_center),
                gpui::point(center.x, ring.bottom() - pixel_center),
                gpui::point(ring.left() + pixel_center, center.y),
                gpui::point(ring.right() - pixel_center, center.y),
            ] {
                assert!(
                    bands
                        .iter()
                        .any(|quad| quad.content_mask.bounds.contains(&edge)),
                    "missing ring edge at {edge:?}"
                );
            }
        });
        visual.simulate_keystrokes("home");
        assert!(shown(command_bounds(visual, "Command 0")));

        // Stationary wheel away after End, then repeat End: the window must be marked
        // dirty before any draw helper runs so GPUI executes scroll_to_item.
        visual.simulate_keystrokes("end");
        assert_eq!(current(visual), "More");
        assert!(shown(command_bounds(visual, "More")));
        let position = visual.debug_bounds("kit-menu").unwrap().center();
        for _ in 0..8 {
            visual.simulate_event(gpui::ScrollEvent {
                position,
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(480.))),
                ..Default::default()
            });
            crate::ui::kit::dialog_gate::draw(visual);
        }
        assert!(
            !shown(command_bounds(visual, "More")),
            "the stationary wheel moved the selected end item offscreen"
        );
        let before = notifies.get();
        visual.simulate_keystrokes("end");
        assert!(
            notifies.get() > before,
            "repeating End with unchanged index must still notify to scroll back into view"
        );
        assert!(shown(command_bounds(visual, "More")));
    }

    /// The focus colour's quads painted inside `bounds`.
    fn rings_in(visual: &mut VisualTestContext, bounds: Bounds<Pixels>) -> usize {
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            let ring = cx.theme().ring;
            let scale = window.scale_factor();
            let bounds = bounds.scale(scale);
            window
                .painted_quads()
                .iter()
                .filter(|quad| quad.border_color == ring && bounds.contains(&quad.bounds.center()))
                .count()
        })
    }

    /// Round 16, self-attack (keyboard and pointer): opened from the
    /// keyboard, the menu shows where the keys are (the fill and the inset
    /// ring); opened with the pointer, it shows nothing until the pointer
    /// or a key moves, while a screen reader is on the first command
    /// either way.
    #[gpui::test]
    fn kit_menu_shows_the_keyboard_highlight_only_from_the_keyboard(cx: &mut TestAppContext) {
        let (_, visual) = probe(cx, 3);
        click(visual, "probe-trigger", Role::Button);
        assert_eq!(current(visual), "Command 0");
        let first = command_bounds(visual, "Command 0");
        assert_eq!(rings_in(visual, first), 0, "the pointer opened it");
        visual.simulate_keystrokes("escape");
        // Escape returned focus to the trigger: Enter opens it again.
        crate::ui::kit::dialog_gate::draw(visual);
        let keystroke = gpui::Keystroke::parse("enter").unwrap();
        visual.simulate_event(gpui::KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        visual.simulate_event(gpui::KeyUpEvent { keystroke });
        visual.run_until_parked();
        assert_eq!(current(visual), "Command 0");
        let first = command_bounds(visual, "Command 0");
        assert!(rings_in(visual, first) > 0, "the keyboard opened it");
        visual.simulate_keystrokes("down");
        assert_eq!(current(visual), "Command 1");
        let unavailable = command_bounds(visual, "Command 1");
        assert!(rings_in(visual, unavailable) > 0);
    }

    /// Round 16, self-attack (Largest in a narrow window): the menu stays
    /// inside the window and its commands wrap rather than run past it.
    #[gpui::test]
    fn kit_menu_fits_a_narrow_window_at_largest(cx: &mut TestAppContext) {
        let (_, visual) = probe(cx, 3);
        crate::ui::kit::resize(visual, 360., 600.);
        use_text_size(visual, ReadingSize::Largest);
        click(visual, "probe-trigger", Role::Button);
        let window = visual.update(|window, _| window.viewport_size());
        for label in ["Command 0", "Command 2", "More"] {
            let bounds = command_bounds(visual, label);
            assert!(
                bounds.left() >= px(0.) && bounds.right() <= window.width,
                "{label} at {bounds:?} in a {window:?} window"
            );
        }
    }

    #[gpui::test]
    fn kit_menu_closes_on_a_press_outside_and_its_trigger_toggles_it(cx: &mut TestAppContext) {
        let (_, visual) = probe(cx, 2);
        click(visual, "probe-trigger", Role::Button);
        assert_eq!(open_menus(visual), ["Probe actions"]);
        click(visual, "probe-trigger", Role::Button);
        assert!(open_menus(visual).is_empty(), "the trigger closes its menu");
        click(visual, "probe-trigger", Role::Button);
        visual.simulate_click(gpui::point(px(470.), px(390.)), Modifiers::none());
        visual.run_until_parked();
        assert!(open_menus(visual).is_empty(), "a press outside closes it");
    }

    #[gpui::test]
    fn hovering_the_submenu_shares_the_command_with_enter_and_navigation(cx: &mut TestAppContext) {
        let (chosen, visual) = probe(cx, 3);
        click(visual, "probe-trigger", Role::Button);
        for label in ["More", "Inner 1"] {
            let at = command_bounds(visual, label).center();
            visual.simulate_mouse_move(at, None, Modifiers::none());
            visual.run_until_parked();
            visual.update(draw_and_read);
        }
        assert_eq!(current(visual), "Inner 1");
        visual.simulate_keystrokes("home");
        assert_eq!(current(visual), "Inner 0");
        visual.simulate_keystrokes("end");
        assert_eq!(current(visual), "Inner 1");
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        assert_eq!(*chosen.borrow(), ["Inner 1"]);
    }

    #[gpui::test]
    fn home_on_the_parent_closes_a_pointer_opened_submenu(cx: &mut TestAppContext) {
        let (_, visual) = probe(cx, 3);
        click(visual, "probe-trigger", Role::Button);
        let at = command_bounds(visual, "More").center();
        visual.simulate_mouse_move(at, None, Modifiers::none());
        visual.run_until_parked();
        assert_eq!(open_menus(visual).len(), 2);
        visual.simulate_keystrokes("home");
        assert_eq!(current(visual), "Command 0");
        assert_eq!(open_menus(visual), ["Probe actions"]);
    }

    #[gpui::test]
    fn menu_separator_paints_a_solid_line_between_commands(cx: &mut TestAppContext) {
        let (_, visual) = probe(cx, 3);
        use_text_size(visual, ReadingSize::Largest);
        click(visual, "probe-trigger", Role::Button);
        let above = command_bounds(visual, "Command 1");
        let below = command_bounds(visual, "Command 2");
        visual.update(|window, cx| {
            let scale = window.scale_factor();
            let gap = Bounds::from_corners(
                gpui::point(above.left(), above.bottom()),
                gpui::point(below.right(), below.top()),
            )
            .scale(scale);
            assert!(
                window.painted_quads().iter().any(|quad| {
                    quad.background.as_solid() == Some(cx.theme().border)
                        && gap.contains(&quad.bounds.center())
                        && quad.content_mask.bounds.contains(&quad.bounds.center())
                        && quad.bounds.size.width.0 >= gap.size.width.0 - 1.
                        && (quad.bounds.size.height.0 - scale).abs() < 0.1
                }),
                "the separator paints a one-pixel fill across the gap"
            );
        });
    }

    #[test]
    #[ignore = "requires GPUI's native offscreen renderer"]
    fn native_renderer_paints_the_menu_separator() {
        let mut cx = gpui::HeadlessAppContext::with_platform(
            std::sync::Arc::new(gpui::NoopTextSystem::new()),
            std::sync::Arc::new(crate::ui::assets::Assets),
            gpui::platform::current_headless_renderer,
        );
        cx.update(crate::ui::theme::init);
        let menu = cx
            .open_window(gpui::size(px(320.), px(240.)), |window, cx| {
                Menu::open(
                    "Probe actions",
                    MenuItems::new()
                        .item(MenuItem::new("Previous group"))
                        .separator()
                        .item(MenuItem::new("Next group")),
                    None,
                    window,
                    cx,
                )
            })
            .unwrap();
        let gap = cx
            .update_window(menu.into(), |_, window, cx| {
                window.draw(cx).clear(cx);
                let menu = window.root::<Menu>().unwrap().unwrap();
                let items = menu.read(cx).item_bounds.borrow();
                gpui::Bounds::from_corners(
                    gpui::point(items[&0].left(), items[&0].bottom()),
                    gpui::point(items[&2].right(), items[&2].top()),
                )
                .scale(window.scale_factor())
            })
            .unwrap();
        let pixels = cx.capture_screenshot(menu.into()).unwrap();
        let (top, bottom) = (gap.top().0.ceil() as u32, gap.bottom().0.floor() as u32);
        let center = gap.center().x.0 as u32;
        let background = pixels.get_pixel(center, top);
        assert!(
            (top + 1..bottom).any(|y| {
                let line = pixels.get_pixel(center, y);
                line != background
                    && (center - 10..=center + 10).all(|x| pixels.get_pixel(x, y) == line)
            }),
            "the native renderer paints a horizontal line in the gap between groups"
        );
    }
}
