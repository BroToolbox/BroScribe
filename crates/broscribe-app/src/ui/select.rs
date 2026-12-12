use std::cell::RefCell;
use std::rc::Rc;

use broscribe_core::names::folded_name;
use gpui::component::IndexPath;
use gpui::component::Sizable as _;
use gpui::component::searchable_list::{SearchableListDelegate, SearchableListItem};
use gpui::component::select::{Select, SelectEvent, SelectState};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, ElementId, Entity, Focusable as _, IntoElement,
    ParentElement as _, RenderOnce, SharedString, Styled as _, Subscription, Task, Window, div,
};

use super::format::{LANGUAGE_NAMES, language_name};
use super::type_scale::{TextRole, TextRoleExt as _};

#[derive(Clone, PartialEq)]
pub(crate) struct OptionItem {
    pub value: String,
    pub label: SharedString,
    pub disabled: bool,
    search_terms: Vec<String>,
    detail: Option<SharedString>,
}

impl OptionItem {
    pub(crate) fn new(value: impl Into<String>, label: impl Into<SharedString>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            disabled: false,
            search_terms: Vec::new(),
            detail: None,
        }
    }

    pub(crate) fn search_terms(mut self, terms: impl IntoIterator<Item = String>) -> Self {
        self.search_terms = terms.into_iter().map(|term| folded_name(&term)).collect();
        self
    }

    pub(crate) fn detail(mut self, detail: Option<String>) -> Self {
        self.detail = detail.map(Into::into);
        self
    }
}

impl SearchableListItem for OptionItem {
    type Value = String;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &String {
        &self.value
    }

    fn disabled(&self) -> bool {
        self.disabled
    }

    fn matches(&self, query: &str) -> bool {
        (self.value.is_empty() && query == "auto")
            || query.split_whitespace().all(|term| {
                folded_name(&self.label).contains(term)
                    || self.value.to_ascii_lowercase().starts_with(term)
                    || self.search_terms.iter().any(|key| key.contains(term))
            })
    }

    // Rows are drawn by `option_row` (each list's `render_item`).
}

struct Options {
    all: Vec<OptionItem>,
    shown: Vec<OptionItem>,
    language_codes: bool,
    /// The field's name, which names the open list.
    label: SharedString,
}

impl Options {
    fn new(all: Vec<OptionItem>, language_codes: bool, label: SharedString) -> Self {
        Self {
            shown: all.clone(),
            all,
            language_codes,
            label,
        }
    }

    fn search(&mut self, query: &str) {
        let code = query.trim();
        let folded = folded_name(code);
        self.shown = self
            .all
            .iter()
            .filter(|item| item.matches(&folded))
            .cloned()
            .collect();
        if self.language_codes
            && !code.eq_ignore_ascii_case("auto")
            && valid_code(code)
            && !self
                .shown
                .iter()
                .any(|item| item.value.eq_ignore_ascii_case(code))
        {
            self.shown
                .push(OptionItem::new(code, "Use this language code"));
        }
    }
}

fn valid_code(value: &str) -> bool {
    value.len() <= broscribe_ipc::live::MAX_LANGUAGE_BYTES
        && crate::views::settings::valid_language_tag(value)
}

impl SearchableListDelegate for Options {
    type Item = OptionItem;

    fn items_count(&self, _: usize) -> usize {
        self.shown.len()
    }

    fn item(&self, index: IndexPath) -> Option<&OptionItem> {
        self.shown.get(index.row)
    }

    fn position<V>(&self, value: &V) -> Option<IndexPath>
    where
        OptionItem: SearchableListItem<Value = V>,
        V: PartialEq,
    {
        self.shown
            .iter()
            .position(|item| SearchableListItem::value(item) == value)
            .map(|row| IndexPath::default().row(row))
    }

    fn perform_search(&mut self, query: &str, _: &mut Window, _: &mut App) -> Task<()> {
        self.search(query);
        Task::ready(())
    }

    fn render_item(
        &self,
        ix: IndexPath,
        item: &OptionItem,
        checked: bool,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<gpui::AnyElement> {
        Some(option_row(
            OptionRow {
                label: item.label.clone(),
                detail: item.detail.clone(),
                checked,
                place: (ix.row, self.shown.len()),
                list: self.label.clone(),
            },
            cx,
        ))
    }
}

/// What a dropdown row shows and where it sits (see [`option_row`]).
pub(crate) struct OptionRow {
    pub label: SharedString,
    pub detail: Option<SharedString>,
    pub checked: bool,
    /// Its place from 0, and how many rows the list has.
    pub place: (usize, usize),
    /// The list's name: the field it chooses for.
    pub list: SharedString,
}

/// One row of a toolkit dropdown list (Select, Combobox), drawn by the
/// kit: its text on one line (the toolkit gives every row the height of
/// one it measured) with its detail below, and a check on the chosen one.
/// It also writes what the toolkit's row leaves out (round 15, K6): the
/// row is named for its option, with the detail as its description, and
/// placed from 0 (the toolkit counted from 1, so a screen reader heard the
/// first row as 2), and the list is named for its field and knows its
/// size. `ui::tests::every_dropdown_row_is_drawn_by_the_kit` holds every
/// dropdown list to this.
pub(crate) fn option_row(row: OptionRow, cx: &App) -> gpui::AnyElement {
    use gpui::component::ActiveTheme as _;
    use gpui::component::{Icon, IconName};
    let OptionRow {
        label,
        detail,
        checked,
        place: (index, count),
        list,
    } = row;
    let name = label.clone();
    let description = detail.clone();
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_x_1()
        .w_full()
        .min_w_0()
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .child(div().min_w_0().truncate().child(label))
                .children(detail.map(|detail| {
                    div()
                        .min_w_0()
                        .truncate()
                        .text_role(TextRole::Caption)
                        .text_color(cx.theme().muted_foreground)
                        .child(detail)
                })),
        )
        .child(
            Icon::new(IconName::Check)
                .xsmall()
                .flex_shrink_0()
                .when(!checked, |icon| icon.invisible()),
        )
        .child(super::kit::a11y_host(
            ("option-row", index),
            move |builder| {
                if let Some(row) = builder.ancestor_node(gpui::Role::ListItem) {
                    row.set_label(name.to_string());
                    if let Some(description) = description {
                        row.set_description(description.to_string());
                    }
                    // From 0, as AccessKit counts (see `kit::InSet`).
                    row.set_position_in_set(index);
                    row.set_size_of_set(count);
                }
                name_list(builder, &list, count);
            },
        ))
        .into_any_element()
}

/// Name an open dropdown's list for its field and give it its size: the
/// platform adapters read a set's size from its container.
fn name_list(builder: &mut gpui::A11ySubtreeBuilder, name: &str, count: usize) {
    if let Some(list) = builder.ancestor_node(gpui::Role::List) {
        if list.label().is_none() {
            list.set_label(name.to_owned());
        }
        list.set_size_of_set(count);
    }
}

/// What an open dropdown shows when its search matches nothing, naming
/// its list for that ("Date, no matches") and giving it no rows.
pub(crate) fn no_matches(list: SharedString, cx: &App) -> gpui::AnyElement {
    empty_list(
        crate::i18n::fmt(
            crate::i18n::Key::SelectListNoMatches,
            &[("list", list.as_ref())],
            cx,
        )
        .into(),
        crate::i18n::t(crate::i18n::Key::SelectNoMatches, cx),
        cx,
    )
}

/// An open dropdown with no rows: it shows `says`, and its list is named
/// `name` with no rows.
pub(crate) fn empty_list(name: SharedString, says: &'static str, cx: &App) -> gpui::AnyElement {
    use gpui::component::ActiveTheme as _;
    div()
        .p(super::kit::SPACE_3)
        .text_role(TextRole::Body)
        .text_color(cx.theme().muted_foreground)
        .child(says)
        .child(super::kit::a11y_host("option-list-empty", move |builder| {
            name_list(builder, &name, 0);
        }))
        .into_any_element()
}

type Choose = Rc<dyn Fn(&str, &mut Window, &mut App)>;

struct PickerState {
    select: Entity<SelectState<Options>>,
    options: Vec<OptionItem>,
    selected: String,
    label: SharedString,
    choose: Rc<RefCell<Choose>>,
    _subscription: Subscription,
}

/// A controlled Select. Its owner retains the accepted value when a write
/// fails, and changing the option list reconciles by stable value.
#[derive(IntoElement)]
pub(crate) struct Picker {
    id: ElementId,
    label: SharedString,
    options: Vec<OptionItem>,
    selected: String,
    disabled: bool,
    searchable: bool,
    language_codes: bool,
    clearable: bool,
    compact: bool,
    placeholder: Option<SharedString>,
    focus_on_mount: bool,
    focus_target: Option<Rc<RefCell<Option<gpui::FocusHandle>>>>,
    choose: Choose,
}

impl Picker {
    pub(crate) fn new<V: 'static>(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        options: Vec<OptionItem>,
        selected: impl Into<String>,
        cx: &Context<V>,
        choose: impl Fn(&mut V, &str, &mut Window, &mut Context<V>) + 'static,
    ) -> Self {
        let weak = cx.weak_entity();
        Self::with_handler(
            id,
            label,
            options,
            selected,
            Rc::new(move |value, window, cx| {
                let _ = weak.update(cx, |this, cx| choose(this, value, window, cx));
            }),
        )
    }

    pub(crate) fn with_handler(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        options: Vec<OptionItem>,
        selected: impl Into<String>,
        choose: Choose,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            options,
            selected: selected.into(),
            disabled: false,
            searchable: true,
            language_codes: false,
            clearable: false,
            compact: false,
            placeholder: None,
            focus_on_mount: false,
            focus_target: None,
            choose,
        }
    }

    pub(crate) fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub(crate) fn searchable(mut self, searchable: bool) -> Self {
        self.searchable = searchable;
        self
    }

    pub(crate) fn placeholder(mut self, placeholder: impl Into<SharedString>) -> Self {
        self.placeholder = Some(placeholder.into());
        self
    }

    pub(crate) fn clearable(mut self, placeholder: impl Into<SharedString>) -> Self {
        self.clearable = true;
        self.placeholder = Some(placeholder.into());
        self
    }

    /// Use the small trigger for a picker alongside compact toolbar actions.
    pub(crate) fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    pub(crate) fn focus_on_mount(mut self, focus: bool) -> Self {
        self.focus_on_mount = focus;
        self
    }

    pub(crate) fn track_control_focus(
        mut self,
        target: Rc<RefCell<Option<gpui::FocusHandle>>>,
    ) -> Self {
        self.focus_target = Some(target);
        self
    }

    pub(crate) fn languages<V: 'static>(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        preferred: &[String],
        selected: &str,
        cx: &Context<V>,
        choose: impl Fn(&mut V, &str, &mut Window, &mut Context<V>) + 'static,
    ) -> Self {
        let selected = if selected.eq_ignore_ascii_case("auto") {
            ""
        } else {
            selected
        };
        let options = language_options(preferred, selected);
        let selected = options
            .iter()
            .find(|option| option.value.eq_ignore_ascii_case(selected))
            .map(|option| option.value.clone())
            .unwrap_or_default();
        let mut picker = Self::new(id, label, options, selected, cx, choose);
        picker.language_codes = true;
        picker
    }
}

impl RenderOnce for Picker {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let initial = self
            .options
            .iter()
            .position(|item| item.value == self.selected)
            .map(|row| IndexPath::default().row(row));
        let state = window.use_keyed_state(self.id.clone(), cx, |window, cx| {
            let select = cx.new(|cx| {
                SelectState::new(
                    Options::new(
                        self.options.clone(),
                        self.language_codes,
                        self.label.clone(),
                    ),
                    initial,
                    window,
                    cx,
                )
                .searchable(self.searchable)
            });
            let choose = Rc::new(RefCell::new(self.choose.clone()));
            let on_confirm = choose.clone();
            let clearable = self.clearable;
            let subscription = cx.subscribe_in(&select, window, move |_, _, event, window, cx| {
                let SelectEvent::Confirm(value) = event;
                if value.is_some() || clearable {
                    let callback = on_confirm.borrow().clone();
                    callback(value.as_deref().unwrap_or_default(), window, cx);
                }
            });
            PickerState {
                select,
                options: self.options.clone(),
                selected: self.selected.clone(),
                label: self.label.clone(),
                choose,
                _subscription: subscription,
            }
        });
        let current = state.read(cx);
        *current.choose.borrow_mut() = self.choose;
        if current.options != self.options
            || current.label != self.label
            || current.selected != self.selected
            || current.select.read(cx).selected_value() != initial.map(|_| &self.selected)
        {
            state.update(cx, |state, cx| {
                state.select.update(cx, |select, cx| {
                    if state.options != self.options || state.label != self.label {
                        select.set_items(
                            Options::new(
                                self.options.clone(),
                                self.language_codes,
                                self.label.clone(),
                            ),
                            window,
                            cx,
                        );
                    }
                    select.set_selected_value(&self.selected, window, cx);
                });
                state.options = self.options;
                state.label = self.label.clone();
                state.selected = self.selected;
            });
        }
        let control = &state.read(cx).select;
        if let Some(target) = self.focus_target {
            use gpui::Focusable as _;
            *target.borrow_mut() = Some(control.focus_handle(cx));
        }
        let list = self.label.clone();
        let select = Select::new(control)
            .id(self.id)
            .accessibility_label(self.label)
            .empty(move |_, cx| no_matches(list.clone(), cx))
            .w_full()
            .min_w_0()
            .cleanable(self.clearable)
            .disabled(self.disabled);
        let select = if self.compact { select.small() } else { select };
        if self.focus_on_mount {
            let focus = state.read(cx).select.focus_handle(cx);
            window.on_next_frame(move |window, cx| focus.focus(window, cx));
        }
        let select = match self.placeholder {
            Some(placeholder) => select.placeholder(placeholder),
            None => select.placeholder(crate::i18n::t(crate::i18n::Key::SelectPlaceholder, cx)),
        };
        let select = if self.searchable {
            let search_placeholder = if self.language_codes {
                crate::i18n::Key::SelectSearchLanguagePlaceholder
            } else {
                crate::i18n::Key::SelectSearchPlaceholder
            };
            select.search_placeholder(crate::i18n::t(search_placeholder, cx))
        } else {
            select
        };
        super::kit::focus_target(select)
    }
}

fn language_options(preferred: &[String], selected: &str) -> Vec<OptionItem> {
    let mut options = vec![OptionItem::new("", "Detect automatically")];
    for code in preferred
        .iter()
        .map(String::as_str)
        .filter(|code| valid_code(code))
        .chain(LANGUAGE_NAMES.iter().map(|(code, _)| *code))
        .chain(std::iter::once(selected))
    {
        if !options
            .iter()
            .any(|item| item.value.eq_ignore_ascii_case(code))
        {
            options.push(OptionItem::new(code, language_name(code)));
        }
    }
    options
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn searchable_select_commits_a_typed_code_and_exposes_its_name(cx: &mut gpui::TestAppContext) {
        use gpui::{Render, Role};
        struct Probe(String);
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                Picker::languages(
                    "test-language",
                    "Meeting language",
                    &[],
                    &self.0,
                    cx,
                    |this, value, _, cx| {
                        this.0 = value.to_owned();
                        cx.notify();
                    },
                )
            }
        }
        cx.update(crate::ui::theme::init);
        let (view, visual) = cx.add_window_view(|_, _| Probe(String::new()));
        let inspect = |visual: &mut gpui::VisualTestContext| {
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("test-language")),
                    ("ComboBox", "Meeting language")
                );
                let nodes = gpui::base::test_support::snapshots(window);
                let select = nodes
                    .iter()
                    .find(|node| node.role() == Some(Role::ComboBox))
                    .unwrap();
                (select.bounds().center(), select.value().map(str::to_owned))
            })
        };
        let (point, value) = inspect(visual);
        assert_eq!(value.as_deref(), Some("Detect automatically"));
        // The combo box fills its width. Click the first line, where its
        // trigger lives, then type a code that wasn't in the original list.
        visual.simulate_click(gpui::point(point.x, gpui::px(12.)), Default::default());
        visual.simulate_input("yue-Hant");
        visual.simulate_keystrokes("enter");
        assert_eq!(view.read_with(visual, |view, _| view.0.clone()), "yue-Hant");
        assert_eq!(inspect(visual).1.as_deref(), Some("Other language"));
    }

    /// Round 15 (K6): the toolkit's dropdown list gave its rows no names
    /// (a screen reader heard "list item" five times), placed them from 1
    /// on an API that counts from 0 (the first read as 2), and left the
    /// list without a name or size. Every row is named for its option, at
    /// its place from 0, in a list named for the field that knows its
    /// size, and the list stays named when a search matches nothing.
    #[gpui::test]
    fn r15_dropdown_options_are_named_and_counted_from_zero(cx: &mut gpui::TestAppContext) {
        use gpui::Render;
        struct Probe(String);
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div().w(gpui::px(320.)).child(Picker::new(
                    "test-date",
                    "Date",
                    vec![
                        OptionItem::new("", "Any time"),
                        OptionItem::new("today", "Today"),
                        OptionItem::new("week", "Last 7 days")
                            .detail(Some("Including today".into())),
                    ],
                    &self.0,
                    cx,
                    |this, value, _, cx| {
                        this.0 = value.to_owned();
                        cx.notify();
                    },
                ))
            }
        }
        let (_, visual) =
            crate::ui::kit::root_window(cx, 800., 600., |_, cx| cx.new(|_| Probe(String::new())));
        let trigger = visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| node.role() == Some(gpui::Role::ComboBox))
                .unwrap()
                .bounds()
        });
        visual.simulate_click(
            gpui::point(trigger.center().x, trigger.top() + gpui::px(12.)),
            Default::default(),
        );
        visual.run_until_parked();
        crate::ui::kit::assert_named_choices(visual, "The Date dropdown");
        let read = |visual: &mut gpui::VisualTestContext| {
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let list = (0..tree.nodes.len())
                    .find(|&ix| {
                        tree.nodes[ix].role == "List"
                            && tree.nodes[ix].children.iter().any(|&child| {
                                tree.subtree(child)
                                    .iter()
                                    .any(|&n| tree.nodes[n].role == "TextInput")
                            })
                    })
                    .expect("the open dropdown's list");
                let items: Vec<_> = tree
                    .subtree(list)
                    .into_iter()
                    .filter(|&ix| tree.nodes[ix].role == "ListItem")
                    .map(|ix| {
                        let node = &tree.nodes[ix];
                        (node.name.clone(), node.position_in_set)
                    })
                    .collect();
                (
                    tree.nodes[list].name.clone(),
                    tree.nodes[list].size_of_set,
                    items,
                )
            })
        };
        let (name, size, items) = read(visual);
        assert_eq!(name, "Date", "the list is named for its field");
        assert_eq!(size, Some(3), "the list knows its size");
        assert_eq!(
            items,
            [
                ("Any time".to_owned(), Some(0)),
                ("Today".to_owned(), Some(1)),
                ("Last 7 days".to_owned(), Some(2)),
            ]
        );
        visual.simulate_input("zzz");
        visual.run_until_parked();
        let (name, size, items) = read(visual);
        assert_eq!(
            (name.as_str(), size, items.len()),
            ("Date, no matches", Some(0), 0),
            "a search with no match says so"
        );
    }

    #[test]
    fn language_search_prefers_model_languages_and_accepts_typed_codes() {
        let mut options = Options::new(
            language_options(&["ja".into(), "pt-BR".into()], ""),
            true,
            "Language".into(),
        );
        assert_eq!(options.shown[0].title(), "Detect automatically");
        assert_eq!(options.shown[1].title(), "日本語 · Japanese");
        assert_eq!(
            options.shown[2].title(),
            "Português (Brasil) · Portuguese (Brazil)"
        );
        options.search("pt-BR");
        assert_eq!(options.shown.len(), 1);
        assert_eq!(options.shown[0].value, "pt-BR");
        options.search("Portuguese");
        assert_eq!(options.shown.len(), 3);
        options.search("zh-Hant-TW");
        assert_eq!(options.shown[0].value, "zh-Hant-TW");
        assert_eq!(options.shown[0].title(), "Use this language code");
        options.search("wrong code");
        assert!(options.shown.is_empty());
        assert_eq!(language_name("und"), "Other language");
    }

    #[gpui::test]
    fn picker_updates_accessible_list_label_when_locale_changes(cx: &mut gpui::TestAppContext) {
        use crate::i18n::{Locale, apply_locale, locale};
        use gpui::Render;
        struct Probe;
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let field_label = match locale(cx) {
                    Locale::FrFr => "Langue de l’application",
                    _ => "App language",
                };
                div().w(gpui::px(320.)).child(
                    Picker::new(
                        "test-app-lang",
                        field_label,
                        vec![OptionItem::new("en-US", "English (United States)")],
                        "en-US",
                        cx,
                        |_, _, _, _| {},
                    )
                    .searchable(false),
                )
            }
        }
        let (_, visual) = crate::ui::kit::root_window(cx, 800., 600., |_, cx| cx.new(|_| Probe));
        let trigger = visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| node.role() == Some(gpui::Role::ComboBox))
                .unwrap()
                .bounds()
        });
        visual.simulate_click(
            gpui::point(trigger.center().x, trigger.top() + gpui::px(12.)),
            Default::default(),
        );
        visual.run_until_parked();
        let read_list_name = |visual: &mut gpui::VisualTestContext| {
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                tree.nodes
                    .iter()
                    .find(|node| node.role == "List")
                    .map(|node| node.name.clone())
                    .expect("open dropdown list")
            })
        };
        assert_eq!(read_list_name(visual), "App language");

        visual.update(|_, cx| {
            assert!(apply_locale(Locale::FrFr, cx));
        });
        visual.run_until_parked();
        assert_eq!(read_list_name(visual), "Langue de l’application");
    }
}
