use std::cell::{Cell, RefCell};
use std::rc::Rc;

use broscribe_core::names::folded_name;
use gpui::component::IndexPath;
use gpui::component::Sizable as _;
use gpui::component::searchable_list::{SearchableListDelegate, SearchableListItem};
use gpui::component::select::{Select, SelectEvent, SelectState};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, ElementId, Entity, Focusable as _, InteractiveElement as _,
    IntoElement, ParentElement as _, RenderOnce, SharedString, Styled as _, Subscription, Task,
    Window, div, rems,
};

use super::format::{LANGUAGE_NAMES, language_display_name_in, language_label_in};
use super::type_scale::{TextRole, TextRoleExt as _};

#[derive(Clone, PartialEq)]
pub(crate) struct OptionItem {
    pub value: String,
    pub label: SharedString,
    pub disabled: bool,
    search_terms: Vec<String>,
    detail: Option<SharedString>,
    starred: bool,
    a11y_description: Option<SharedString>,
    searchable: bool,
}

impl OptionItem {
    pub(crate) fn new(value: impl Into<String>, label: impl Into<SharedString>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            disabled: false,
            search_terms: Vec::new(),
            detail: None,
            starred: false,
            a11y_description: None,
            searchable: true,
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

    pub(crate) fn starred(mut self, starred: bool) -> Self {
        self.starred = starred;
        self
    }

    pub(crate) fn a11y_description(mut self, description: Option<SharedString>) -> Self {
        self.a11y_description = description;
        self
    }

    pub(crate) fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub(crate) fn searchable(mut self, searchable: bool) -> Self {
        self.searchable = searchable;
        self
    }
    fn matches_folded(&self, folded_label: &str, lower_value: &str, query: &str) -> bool {
        if !self.searchable {
            return query.is_empty();
        }
        (self.value.is_empty() && query == AUTO_LANGUAGE_TAG)
            || query.split_whitespace().all(|term| {
                folded_label.contains(term)
                    || lower_value.starts_with(term)
                    || self.search_terms.iter().any(|key| key.contains(term))
            })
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
        if !self.searchable {
            return query.is_empty();
        }
        let folded_label = folded_name(&self.label);
        let lower_value = self.value.to_ascii_lowercase();
        self.matches_folded(&folded_label, &lower_value, query)
    }

    // Rows are drawn by `option_row` (each list's `render_item`).
}

#[derive(Default)]
struct PickerSearch {
    query: RefCell<String>,
    /// Only during set_items, let the select look up a filtered-out
    /// selection at the index it will restore when the search closes.
    hidden_selection: Cell<Option<IndexPath>>,
}

struct Options {
    all: std::sync::Arc<[OptionItem]>,
    /// Lazily populated `(folded_name(&label), value.to_ascii_lowercase())` parallel to `all`.
    folded: Vec<(String, String)>,
    /// `None` before a search runs (shows `all` directly without cloning).
    filtered: Option<Vec<usize>>,
    /// Synthetic "Use language code …" row prepended at row 0 when unmatched.
    typed_language: Option<OptionItem>,
    search: Rc<PickerSearch>,
    language_codes: bool,
    excluded: Vec<String>,
    /// The field's name, which names the open list.
    label: SharedString,
    locale: crate::i18n::Locale,
}

impl Options {
    fn new(
        all: impl Into<std::sync::Arc<[OptionItem]>>,
        language_codes: bool,
        label: SharedString,
        locale: crate::i18n::Locale,
    ) -> Self {
        Self {
            all: all.into(),
            folded: Vec::new(),
            filtered: None,
            typed_language: None,
            search: Rc::default(),
            language_codes,
            excluded: Vec::new(),
            label,
            locale,
        }
    }

    fn excluded(mut self, excluded: Vec<String>) -> Self {
        self.excluded = excluded;
        self
    }

    fn ensure_folded(&mut self) {
        if self.folded.is_empty() && !self.all.is_empty() {
            self.folded = self
                .all
                .iter()
                .map(|item| (folded_name(&item.label), item.value.to_ascii_lowercase()))
                .collect();
        }
    }

    fn shown_len(&self) -> usize {
        usize::from(self.typed_language.is_some())
            + self.filtered.as_ref().map_or(self.all.len(), Vec::len)
    }

    fn shown_item(&self, row: usize) -> Option<&OptionItem> {
        let base_row = if let Some(typed) = &self.typed_language {
            if row == 0 {
                return Some(typed);
            }
            row - 1
        } else {
            row
        };
        match &self.filtered {
            None => self.all.get(base_row),
            Some(indices) => indices.get(base_row).and_then(|&ix| self.all.get(ix)),
        }
    }

    #[cfg(test)]
    fn shown(&self) -> Vec<&OptionItem> {
        (0..self.shown_len())
            .filter_map(|row| self.shown_item(row))
            .collect()
    }

    fn search(&mut self, query: &str) {
        query.clone_into(&mut self.search.query.borrow_mut());
        self.ensure_folded();
        let code = query.trim();
        let folded = folded_name(code);
        let mut indices: Vec<usize> = self
            .all
            .iter()
            .enumerate()
            .filter(|(ix, item)| {
                let (label, value) = &self.folded[*ix];
                item.matches_folded(label, value, &folded)
            })
            .map(|(ix, _)| ix)
            .collect();
        // Enter takes the first row: the title that was typed, then the code,
        // then the titles that contain it, before what only the other words of
        // a row match.
        indices.sort_by_key(|&ix| {
            let label = &self.folded[ix].0;
            let coded = !code.is_empty() && self.all[ix].value.eq_ignore_ascii_case(code);
            (
                label.as_str() != folded.as_str(),
                !coded,
                !label.contains(&folded),
            )
        });
        self.typed_language = None;
        if self.language_codes
            && let Some(canonical) = canonical_language_code(code)
            && !self
                .excluded
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&canonical))
        {
            if let Some(exact_ix) = indices
                .iter()
                .position(|&ix| self.all[ix].value.eq_ignore_ascii_case(&canonical))
            {
                if exact_ix > 0 {
                    let exact = indices.remove(exact_ix);
                    indices.insert(0, exact);
                }
            } else {
                self.typed_language = Some(OptionItem::new(
                    canonical.clone(),
                    crate::i18n::fmt_in(
                        self.locale,
                        crate::i18n::Key::SelectLanguageUseCode,
                        &[("code", &canonical)],
                    ),
                ));
            }
        }
        self.filtered = Some(indices);
    }
}

fn canonical_language_code(value: &str) -> Option<String> {
    let trimmed = value.trim();
    broscribe_core::config::valid_preferred_language_tag(trimmed)
        .then(|| broscribe_core::config::normalize_language_tag(trimmed))
        .flatten()
}

impl SearchableListDelegate for Options {
    type Item = OptionItem;

    fn items_count(&self, _: usize) -> usize {
        self.shown_len()
    }

    fn item(&self, index: IndexPath) -> Option<&OptionItem> {
        if self.search.hidden_selection.get() == Some(index) {
            return self.all.get(index.row);
        }
        self.shown_item(index.row)
    }

    fn position<V>(&self, value: &V) -> Option<IndexPath>
    where
        OptionItem: SearchableListItem<Value = V>,
        V: PartialEq,
    {
        if let Some(ix) = self.search.hidden_selection.get()
            && SearchableListItem::value(&self.all[ix.row]) == value
        {
            return Some(ix);
        }
        let offset = if let Some(typed) = &self.typed_language {
            if SearchableListItem::value(typed) == value {
                return Some(IndexPath::default().row(0));
            }
            1
        } else {
            0
        };
        let found = match &self.filtered {
            None => self
                .all
                .iter()
                .position(|item| SearchableListItem::value(item) == value),
            Some(indices) => indices
                .iter()
                .position(|&ix| SearchableListItem::value(&self.all[ix]) == value),
        };
        found.map(|row| IndexPath::default().row(row + offset))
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
                place: (ix.row, self.shown_len()),
                list: self.label.clone(),
                starred: item.starred,
                a11y_description: item.a11y_description.clone(),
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
    pub starred: bool,
    pub a11y_description: Option<SharedString>,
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
        starred,
        a11y_description,
    } = row;
    let name = label.clone();
    let description = match (detail.as_ref(), a11y_description.as_ref()) {
        (Some(d), Some(a)) => Some(SharedString::from(format!("{d}, {a}"))),
        (Some(d), None) => Some(d.clone()),
        (None, Some(a)) => Some(a.clone()),
        (None, None) => None,
    };
    div()
        .debug_selector(move || format!("option-row-box-{index}"))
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
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .min_w_0()
                        .when(starred, |el| {
                            el.child(div().flex_none().text_color(cx.theme().primary).child("★"))
                        })
                        .child(div().flex_1().min_w_0().truncate().child(label)),
                )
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
                    if let Some(description) = &description {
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
    search: Rc<PickerSearch>,
    options: std::sync::Arc<[OptionItem]>,
    excluded: Vec<String>,
    selected: String,
    label: SharedString,
    locale: crate::i18n::Locale,
    choose: Rc<RefCell<Choose>>,
    _subscriptions: [Subscription; 2],
}

/// A controlled Select. Its owner retains the accepted value when a write
/// fails, and changing the option list reconciles by stable value.
#[derive(IntoElement)]
pub(crate) struct Picker {
    id: ElementId,
    label: SharedString,
    options: std::sync::Arc<[OptionItem]>,
    selected: String,
    disabled: bool,
    searchable: bool,
    language_codes: bool,
    excluded: Vec<String>,
    clearable: bool,
    compact: bool,
    fit_content: bool,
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
        Self::shared(
            id,
            label,
            std::sync::Arc::from(options),
            selected,
            cx,
            choose,
        )
    }

    pub(crate) fn shared<V: 'static>(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        options: std::sync::Arc<[OptionItem]>,
        selected: impl Into<String>,
        cx: &Context<V>,
        choose: impl Fn(&mut V, &str, &mut Window, &mut Context<V>) + 'static,
    ) -> Self {
        let weak = cx.weak_entity();
        Self::with_shared_handler(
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
        Self::with_shared_handler(id, label, std::sync::Arc::from(options), selected, choose)
    }

    pub(crate) fn with_shared_handler(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        options: std::sync::Arc<[OptionItem]>,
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
            excluded: Vec::new(),
            clearable: false,
            compact: false,
            fit_content: false,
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

    /// A compact trigger as wide as its chosen text, for a row that wraps.
    pub(crate) fn fit_content(mut self) -> Self {
        self.fit_content = true;
        self.compact()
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
        let trimmed = selected.trim();
        let selected = if trimmed.eq_ignore_ascii_case(AUTO_LANGUAGE_TAG) {
            ""
        } else {
            trimmed
        };
        let options = language_options(preferred, selected, crate::i18n::locale(cx));
        let selected = options
            .iter()
            .find(|option| option.value.eq_ignore_ascii_case(selected))
            .map(|option| option.value.clone())
            .unwrap_or_default();
        let mut picker = Self::new(id, label, options, selected, cx, choose);
        picker.language_codes = true;
        picker
    }

    pub(crate) fn add_language<V: 'static>(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        excluded: &[String],
        cx: &Context<V>,
        choose: impl Fn(&mut V, &str, &mut Window, &mut Context<V>) + 'static,
    ) -> Self {
        let label = label.into();
        let excluded: Vec<String> = excluded
            .iter()
            .filter_map(|tag| canonical_language_code(tag))
            .collect();
        let options = add_language_options(&excluded, crate::i18n::locale(cx));
        let mut picker = Self::new(id, label.clone(), options, String::new(), cx, choose)
            .placeholder(label)
            .compact();
        picker.language_codes = true;
        picker.excluded = excluded;
        picker
    }
}

impl RenderOnce for Picker {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let locale = crate::i18n::locale(cx);
        let initial = self
            .options
            .iter()
            .position(|item| item.value == self.selected)
            .map(|row| IndexPath::default().row(row));
        let fitted = self.fit_content.then(|| match initial {
            Some(chosen) => self.options[chosen.row].label.clone(),
            None => self.placeholder.clone().unwrap_or_default(),
        });
        let state = window.use_keyed_state(self.id.clone(), cx, |window, cx| {
            let items = Options::new(
                self.options.clone(),
                self.language_codes,
                self.label.clone(),
                locale,
            )
            .excluded(self.excluded.clone());
            let search = items.search.clone();
            let select = cx
                .new(|cx| SelectState::new(items, initial, window, cx).searchable(self.searchable));
            let choose = Rc::new(RefCell::new(self.choose.clone()));
            let on_confirm = choose.clone();
            let clearable = self.clearable;
            let confirm = cx.subscribe_in(&select, window, move |_, _, event, window, cx| {
                let SelectEvent::Confirm(value) = event;
                if value.is_some() || clearable {
                    let callback = on_confirm.borrow().clone();
                    callback(value.as_deref().unwrap_or_default(), window, cx);
                }
            });
            // A refresh while filtering can commit an index in the search
            // results. Restore it by value only after the menu closes, so
            // the cursor can still follow the visible results while open.
            let dismiss = cx.subscribe_in(
                &select,
                window,
                |state: &mut PickerState, select, _: &gpui::DismissEvent, window, cx| {
                    if select.read(cx).selected_value() == Some(&state.selected) {
                        select.update(cx, |control, cx| {
                            control.set_selected_value(&state.selected, window, cx);
                        });
                    }
                },
            );
            PickerState {
                select,
                search,
                options: self.options.clone(),
                excluded: self.excluded.clone(),
                selected: self.selected.clone(),
                label: self.label.clone(),
                locale,
                choose,
                _subscriptions: [confirm, dismiss],
            }
        });
        let current = state.read(cx);
        *current.choose.borrow_mut() = self.choose;
        let items_changed = (!std::sync::Arc::ptr_eq(&current.options, &self.options)
            && current.options != self.options)
            || current.excluded != self.excluded
            || current.label != self.label
            || current.locale != locale;
        // set_selected_value clears the search. Only reset a pending choice
        // when the owner changes the value or the search ends.
        let sync_selection = current.selected != self.selected
            || (current.search.query.borrow().is_empty()
                && current.select.read(cx).selected_value() != initial.map(|_| &self.selected));
        if items_changed || sync_selection {
            state.update(cx, |state, cx| {
                state.select.update(cx, |select, cx| {
                    if items_changed {
                        let mut items = Options::new(
                            self.options.clone(),
                            self.language_codes,
                            self.label.clone(),
                            locale,
                        )
                        .excluded(self.excluded.clone());
                        if !state.search.query.borrow().is_empty() && !sync_selection {
                            items.search(&state.search.query.borrow());
                            if items.position(&self.selected).is_none() {
                                items.search.hidden_selection.set(initial);
                            }
                        }
                        state.search = items.search.clone();
                        select.set_items(items, window, cx);
                        state.search.hidden_selection.set(None);
                    }
                    if sync_selection {
                        select.set_selected_value(&self.selected, window, cx);
                    }
                });
                state.options = self.options;
                state.excluded = self.excluded;
                state.label = self.label.clone();
                state.locale = locale;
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
        let Some(title) = fitted else {
            return super::kit::focus_target(select).into_any_element();
        };
        // Select fills its parent on both axes. Size the flex item from the
        // trigger's text and give it a definite height before laying out Select.
        // This keeps a wrapping row's measured height equal to its paint.
        div()
            .relative()
            .flex_none()
            .max_w_full()
            .h(super::kit::CONTROL_SM)
            .child(
                div()
                    .invisible()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .max_w(rems(18.))
                    .pl(super::kit::SPACE_3)
                    .pr(super::kit::SPACE_8)
                    .text_role(TextRole::Label)
                    .child(title),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .child(super::kit::focus_target(select.menu_width(rems(16.)))),
            )
            .into_any_element()
    }
}

pub(crate) const AUTO_LANGUAGE_TAG: &str = "auto";
const AUTOMATIC_SEARCH_TERMS: [&str; 3] = [AUTO_LANGUAGE_TAG, "automatic", "detect automatically"];

fn add_language_options(excluded: &[String], locale: crate::i18n::Locale) -> Vec<OptionItem> {
    LANGUAGE_NAMES
        .iter()
        .filter(|(code, _)| {
            !excluded
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(code))
        })
        .map(|(code, names)| OptionItem::new(*code, language_label_in(locale, *names)))
        .collect()
}

fn language_options(
    preferred: &[String],
    selected: &str,
    locale: crate::i18n::Locale,
) -> Vec<OptionItem> {
    let in_your_languages: SharedString =
        crate::i18n::t_in(locale, crate::i18n::Key::SelectLanguageInYourLanguages).into();
    let mut options = vec![
        OptionItem::new(
            "",
            crate::i18n::t_in(locale, crate::i18n::Key::SelectLanguageAutomatic),
        )
        .search_terms(AUTOMATIC_SEARCH_TERMS.iter().map(|&term| term.into())),
    ];
    let push_unique = |options: &mut Vec<OptionItem>, item: OptionItem| {
        if !options
            .iter()
            .any(|existing| existing.value.eq_ignore_ascii_case(&item.value))
        {
            options.push(item);
        }
    };
    for raw in preferred {
        let Some(canonical) = canonical_language_code(raw) else {
            continue;
        };
        push_unique(
            &mut options,
            OptionItem::new(
                canonical.clone(),
                language_display_name_in(locale, &canonical),
            )
            .starred(true)
            .a11y_description(Some(in_your_languages.clone())),
        );
    }
    for (code, names) in LANGUAGE_NAMES {
        push_unique(
            &mut options,
            OptionItem::new(*code, language_label_in(locale, *names)),
        );
    }
    let selected = selected.trim();
    if !selected.is_empty() && !selected.eq_ignore_ascii_case(AUTO_LANGUAGE_TAG) {
        if let Some(canonical) = canonical_language_code(selected) {
            push_unique(
                &mut options,
                OptionItem::new(
                    canonical.clone(),
                    language_display_name_in(locale, &canonical),
                ),
            );
        } else {
            // Keep legacy invalid tags (such as `"und"`) displayable in closed triggers
            // without letting them appear in search results or be re-selected.
            push_unique(
                &mut options,
                OptionItem::new(
                    selected.to_owned(),
                    language_display_name_in(locale, selected),
                )
                .disabled(true)
                .searchable(false),
            );
        }
    }
    options
}

#[cfg(test)]
mod tests {
    use super::super::format::language_name_in;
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
        assert_eq!(value.as_deref(), Some("Automatic"));
        // The combo box fills its width. Click the first line, where its
        // trigger lives, then type a code that wasn't in the original list.
        visual.simulate_click(gpui::point(point.x, gpui::px(12.)), Default::default());
        visual.simulate_input("yue-Hant");
        visual.simulate_keystrokes("enter");
        assert_eq!(view.read_with(visual, |view, _| view.0.clone()), "yue-Hant");
        assert_eq!(inspect(visual).1.as_deref(), Some("yue-Hant"));
    }

    /// "lt" is also in "Malti · Maltese", which comes later in the list.
    #[gpui::test]
    fn a_typed_code_comes_before_a_title_that_contains_it(cx: &mut gpui::TestAppContext) {
        use crate::i18n::Locale;
        use gpui::Render;
        struct Probe(String);
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                Picker::new(
                    "test-translate",
                    "Translate dictation",
                    language_options(&[], "", Locale::EnUs),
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
        visual.simulate_click(
            gpui::point(gpui::px(40.), gpui::px(12.)),
            Default::default(),
        );
        visual.simulate_input("lt");
        visual.simulate_keystrokes("enter");
        assert_eq!(view.read_with(visual, |view, _| view.0.clone()), "lt");

        for locale in Locale::ALL {
            let all = language_options(&[], "", locale);
            let mut options = Options::new(all, false, "Language".into(), locale);
            for (code, _) in LANGUAGE_NAMES {
                options.search(&code.to_uppercase());
                assert_eq!(options.shown()[0].value, *code, "{locale:?}");
            }
        }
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
            language_options(
                &[
                    "ja".into(),
                    "pt-br".into(),
                    "fr-CA".into(),
                    "und".into(),
                    "und-Latn".into(),
                    "auto".into(),
                    "EN".into(),
                    "en".into(),
                ],
                "yue-hant",
                crate::i18n::Locale::EnUs,
            ),
            true,
            "Language".into(),
            crate::i18n::Locale::EnUs,
        );
        assert_eq!(options.shown()[0].title(), "Automatic");
        assert!(!options.shown()[0].starred);
        assert_eq!(options.shown()[1].title(), "日本語 · Japanese");
        assert!(options.shown()[1].starred);
        assert_eq!(
            options.shown()[1].a11y_description.as_deref(),
            Some("In Your languages")
        );
        assert_eq!(
            options.shown()[2].title(),
            "Português (Brasil) · Portuguese (Brazil)"
        );
        assert!(options.shown()[2].starred);
        assert_eq!(options.shown()[3].title(), "Français · French (fr-CA)");
        assert_eq!(options.shown()[3].value, "fr-CA");
        assert!(options.shown()[3].starred);
        assert_eq!(options.shown()[4].title(), "English");
        assert!(options.shown()[4].starred);
        assert!(!options.shown()[5].starred);
        assert!(
            !options
                .all
                .iter()
                .any(|item| item.value.eq_ignore_ascii_case("und")
                    || item.value.eq_ignore_ascii_case("und-Latn")
                    || item.value.eq_ignore_ascii_case("auto"))
        );
        assert_eq!(
            options
                .all
                .iter()
                .filter(|item| item.value.eq_ignore_ascii_case("en"))
                .count(),
            1
        );
        assert_eq!(
            options
                .all
                .last()
                .map(|item| (item.value.as_str(), item.label.as_ref(), item.starred)),
            Some(("yue-Hant", "yue-Hant", false))
        );

        options.search("pt-BR");
        assert_eq!(options.shown().len(), 1);
        assert_eq!(options.shown()[0].value, "pt-BR");
        options.search("Portuguese");
        assert_eq!(options.shown().len(), 3);
        options.search("zh-hant-tw");
        assert_eq!(options.shown()[0].value, "zh-Hant-TW");
        assert_eq!(options.shown()[0].title(), "Use language code “zh-Hant-TW”");
        options.search("auto");
        assert_eq!(options.shown().len(), 1);
        assert_eq!(options.shown()[0].value, "");
        let over_64_bytes = format!("en-{}", ["abcdefgh"; 8].join("-"));
        for rejected in [
            "und",
            "und-Latn",
            "en-x",
            "wrong code",
            over_64_bytes.as_str(),
        ] {
            options.search(rejected);
            assert!(
                options.shown().is_empty(),
                "rejected tag/query {rejected:?} should not offer custom code: {:?}",
                options.shown().iter().map(|i| &i.value).collect::<Vec<_>>()
            );
        }
        let legacy = language_options(&["pt".into()], "und", crate::i18n::Locale::EnUs);
        assert!(
            legacy
                .iter()
                .any(|item| item.value == "und" && item.disabled),
            "legacy invalid selection should remain displayable but disabled"
        );
        let mut legacy_options =
            Options::new(legacy, true, "Language".into(), crate::i18n::Locale::EnUs);
        legacy_options.search("und");
        assert!(
            legacy_options.shown().is_empty(),
            "legacy invalid selection should not match search: {:?}",
            legacy_options
                .shown()
                .iter()
                .map(|i| &i.value)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            language_name_in(crate::i18n::Locale::EnUs, "und"),
            "Other language"
        );
    }

    #[gpui::test]
    fn language_picker_renders_stars_visually_without_polluting_a11y_or_row_height(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::i18n::{Locale, apply_locale};
        use broscribe_core::config::{ReadingSize, ThemeChoice};
        use gpui::{Render, Role};

        struct Probe(String);
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div().w(gpui::px(320.)).child(Picker::languages(
                    "test-lang-visual",
                    "Language",
                    &["pt-BR".into(), "fr".into(), "en".into()],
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
            crate::ui::kit::root_window(cx, 880., 700., |_, cx| cx.new(|_| Probe("pt-BR".into())));
        for (locale, expected_auto, expected_desc, choice, size, width) in [
            (
                Locale::EnUs,
                "Automatic",
                "In Your languages",
                ThemeChoice::Light,
                ReadingSize::Standard,
                880.,
            ),
            (
                Locale::FrFr,
                "Automatique",
                "Dans vos langues",
                ThemeChoice::Dark,
                ReadingSize::Largest,
                880.,
            ),
            (
                Locale::FrFr,
                "Automatique",
                "Dans vos langues",
                ThemeChoice::Light,
                ReadingSize::Standard,
                1280.,
            ),
        ] {
            visual.simulate_resize(gpui::size(gpui::px(width), gpui::px(700.)));
            crate::ui::kit::use_text_size(visual, size);
            visual.update(|_, cx| {
                assert!(apply_locale(locale, cx) || crate::i18n::locale(cx) == locale);
                crate::ui::theme::apply_theme_choice(choice, cx);
            });
            visual.run_until_parked();
            let trigger = visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let combo = gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| node.role() == Some(Role::ComboBox))
                    .unwrap();
                let value = combo.value().unwrap_or_default().to_owned();
                assert!(
                    !value.contains('★'),
                    "closed combo value leaked star: {value:?}"
                );
                assert!(
                    combo.bounds().right() <= gpui::px(width),
                    "combo overflows {width}px: {:?}",
                    combo.bounds()
                );
                let _ = tree.find("test-lang-visual");
                combo.bounds()
            });
            visual.simulate_click(
                gpui::point(trigger.center().x, trigger.top() + gpui::px(12.)),
                Default::default(),
            );
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let list_ix = tree
                    .nodes
                    .iter()
                    .position(|node| node.role == "List")
                    .expect("open language dropdown list");
                let list_items: Vec<_> = tree
                    .subtree(list_ix)
                    .into_iter()
                    .filter(|&ix| tree.nodes[ix].role == "ListItem")
                    .map(|ix| &tree.nodes[ix])
                    .collect();
                assert!(
                    list_items.len() >= 4,
                    "expected at least Automatic + 3 preferred items"
                );
                assert_eq!(list_items[0].name, expected_auto);
                assert_eq!(list_items[0].position_in_set, Some(0));
                assert_eq!(list_items[0].description, "");
                let expected_names = if locale == Locale::FrFr {
                    [
                        "Português (Brasil) · Portugais (Brésil)",
                        "Français",
                        "English · Anglais",
                    ]
                } else {
                    [
                        "Português (Brasil) · Portuguese (Brazil)",
                        "Français · French",
                        "English",
                    ]
                };
                for (pos, expected_name) in (1usize..).zip(expected_names) {
                    assert_eq!(list_items[pos].name, expected_name);
                    assert_eq!(list_items[pos].position_in_set, Some(pos as u64));
                    assert!(
                        !list_items[pos].name.contains('★'),
                        "spoken label leaked star: {:?}",
                        list_items[pos].name
                    );
                    assert_eq!(list_items[pos].description, expected_desc);
                }
            });
            let row_bounds: Vec<_> = [
                "option-row-box-0",
                "option-row-box-1",
                "option-row-box-2",
                "option-row-box-3",
            ]
            .into_iter()
            .map(|sel| {
                visual
                    .debug_bounds(sel)
                    .unwrap_or_else(|| panic!("missing bounds for {sel}"))
            })
            .collect();
            let row0_height = f32::from(row_bounds[0].size.height);
            assert!(row0_height > 0.0);
            for bounds in &row_bounds {
                assert!(
                    (f32::from(bounds.size.height) - row0_height).abs() <= 0.5,
                    "language row height mismatch vs row 0 ({row0_height}): {bounds:?}"
                );
                assert!(
                    bounds.right() <= gpui::px(width),
                    "dropdown row overflows {width}px viewport: {bounds:?}"
                );
            }
            visual.simulate_keystrokes("escape");
            visual.run_until_parked();
        }
    }

    #[gpui::test]
    fn language_picker_updates_live_on_preferred_and_locale_changes(cx: &mut gpui::TestAppContext) {
        use crate::i18n::{Locale, apply_locale, locale};
        use gpui::{Render, Role};

        struct Probe {
            preferred: Vec<String>,
            selected: String,
        }
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let label = match locale(cx) {
                    Locale::FrFr => "Langue",
                    Locale::PtBr => "Idioma",
                    Locale::EnUs => "Language",
                };
                div().w(gpui::px(320.)).child(Picker::languages(
                    "test-lang-live",
                    label,
                    &self.preferred,
                    &self.selected,
                    cx,
                    |this, value, _, cx| {
                        this.selected = value.to_owned();
                        cx.notify();
                    },
                ))
            }
        }

        let combo = |window: &Window| {
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| node.role() == Some(Role::ComboBox))
                .unwrap()
        };
        let (view, visual) = crate::ui::kit::root_window(cx, 800., 600., |_, cx| {
            cx.new(|_| Probe {
                preferred: vec!["pt-BR".into(), "en".into()],
                selected: "pt-BR".into(),
            })
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                combo(window).value(),
                Some("Português (Brasil) · Portuguese (Brazil)")
            );
            apply_locale(Locale::FrFr, cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                combo(window).value(),
                Some("Português (Brasil) · Portugais (Brésil)")
            );
        });
        assert_eq!(
            view.read_with(visual, |probe, _| probe.selected.clone()),
            "pt-BR"
        );
        view.update(visual, |probe, cx| {
            probe.preferred = vec!["ja".into(), "fr".into()];
            probe.selected = "yue-Hant".into();
            cx.notify();
        });
        visual.run_until_parked();
        let trigger = visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            let trigger = combo(window);
            assert_eq!(trigger.value(), Some("yue-Hant"));
            trigger.bounds()
        });
        let open = |visual: &mut gpui::VisualTestContext| {
            visual.run_until_parked();
            visual.simulate_click(
                gpui::point(trigger.center().x, trigger.top() + gpui::px(12.)),
                Default::default(),
            );
            visual.run_until_parked();
        };
        open(visual);
        visual.simulate_input("gsw");
        visual.run_until_parked();
        // A preferences edit in another window must preserve this open search.
        view.update(visual, |probe, cx| {
            probe.preferred.push("pt-BR".into());
            cx.notify();
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(combo(window).value(), Some("yue-Hant"), "while filtering");
            assert!(
                tree.nodes.iter().any(|n| n.role == "ListItem"
                    && n.name == "Utiliser le code de langue «\u{00a0}gsw\u{00a0}»"),
                "expected localized French custom code option"
            );
            assert_eq!(
                tree.nodes.iter().filter(|n| n.role == "ListItem").count(),
                1
            );
        });
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(combo(window).value(), Some("yue-Hant"));
        });

        // Reset selection to Automatic so rows 0..=2 sit at the top of the virtualized list.
        view.update(visual, |probe, cx| {
            probe.selected.clear();
            cx.notify();
        });
        open(visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let list_ix = tree
                .nodes
                .iter()
                .position(|node| node.role == "List" && node.name == "Langue")
                .expect("open dropdown list");
            let items: Vec<_> = tree
                .subtree(list_ix)
                .into_iter()
                .filter(|&ix| tree.nodes[ix].role == "ListItem")
                .map(|ix| {
                    (
                        tree.nodes[ix].name.clone(),
                        tree.nodes[ix].description.clone(),
                    )
                })
                .collect();
            assert_eq!(items[0], ("Automatique".into(), String::new()));
            assert_eq!(
                items[1],
                ("日本語 · Japonais".into(), "Dans vos langues".into())
            );
            assert_eq!(items[2], ("Français".into(), "Dans vos langues".into()));
        });

        // Automatic and the search result both occupy row zero. Enter must
        // confirm the visible result, even after a refresh.
        visual.simulate_input("gsw");
        visual.run_until_parked();
        view.update(visual, |probe, cx| {
            probe.preferred.reverse();
            cx.notify();
        });
        visual.run_until_parked();
        visual.simulate_keystrokes("enter");
        assert_eq!(
            view.read_with(visual, |probe, _| probe.selected.clone()),
            "gsw"
        );

        // A matching selection is row zero only while filtering. After
        // Escape, reopening and confirming must keep English, not Automatic.
        view.update(visual, |probe, cx| {
            probe.preferred = vec!["en".into()];
            probe.selected = "en".into();
            cx.notify();
        });
        open(visual);
        visual.simulate_input("en");
        visual.run_until_parked();
        view.update(visual, |probe, cx| {
            probe.preferred.push("fr".into());
            cx.notify();
        });
        visual.run_until_parked();
        visual.simulate_keystrokes("escape");
        open(visual);
        visual.simulate_keystrokes("enter");
        assert_eq!(
            view.read_with(visual, |probe, _| probe.selected.clone()),
            "en"
        );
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

    #[gpui::test]
    fn add_language_picker_excludes_existing_and_resets_after_selection(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::Render;
        struct Probe(Vec<String>);
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div().w(gpui::px(240.)).child(Picker::add_language(
                    "test-add-lang",
                    "Add a language…",
                    &self.0,
                    cx,
                    |this, value, _, cx| {
                        this.0.push(value.to_owned());
                        cx.notify();
                    },
                ))
            }
        }

        let excluded = vec!["pt".to_owned(), "en".to_owned()];
        let initial_options = add_language_options(&excluded, crate::i18n::Locale::EnUs);
        assert!(!initial_options.iter().any(|item| item.value.is_empty()));
        assert!(!initial_options.iter().any(|item| item.value == "pt"));
        assert!(!initial_options.iter().any(|item| item.value == "en"));
        let mut search_options = Options::new(
            initial_options,
            true,
            "Add a language…".into(),
            crate::i18n::Locale::EnUs,
        )
        .excluded(excluded.clone());
        search_options.search("pt");
        assert_eq!(
            search_options
                .shown()
                .iter()
                .map(|i| i.value.as_str())
                .collect::<Vec<_>>(),
            vec!["pt-BR", "pt-PT"],
            "excluded exact code \"pt\" must not offer \"pt\" or custom code fallback"
        );
        search_options.search("EN");
        assert!(
            !search_options
                .shown()
                .iter()
                .any(|item| item.value.eq_ignore_ascii_case("en")),
            "excluded exact code \"EN\" must not offer \"en\" or custom code fallback: {:?}",
            search_options
                .shown()
                .iter()
                .map(|i| &i.value)
                .collect::<Vec<_>>()
        );
        for blocked in ["auto", "und"] {
            search_options.search(blocked);
            assert!(
                search_options.shown().is_empty(),
                "excluded/invalid query {blocked:?} must stay empty: {:?}",
                search_options
                    .shown()
                    .iter()
                    .map(|i| &i.value)
                    .collect::<Vec<_>>()
            );
        }
        let mut custom_excluded = Options::new(
            add_language_options(&["yue-Hant".to_owned()], crate::i18n::Locale::EnUs),
            true,
            "Add a language…".into(),
            crate::i18n::Locale::EnUs,
        )
        .excluded(vec!["yue-Hant".to_owned()]);
        custom_excluded.search("yue-hant");
        assert!(custom_excluded.shown().is_empty());
        search_options.search("pt-br");
        assert_eq!(
            search_options
                .shown()
                .iter()
                .map(|i| i.value.as_str())
                .collect::<Vec<_>>(),
            vec!["pt-BR"]
        );
        // Exact code queries prioritize the exact code ahead of incidental display-name matches.
        search_options.search("es");
        assert_eq!(search_options.shown()[0].value, "es");
        search_options.search("ga");
        assert_eq!(search_options.shown()[0].value, "ga");
        assert_eq!(search_options.shown()[0].title(), "Use language code “ga”");
        search_options.search("yue-hant");
        assert_eq!(search_options.shown()[0].value, "yue-Hant");
        assert_eq!(
            search_options.shown()[0].title(),
            "Use language code “yue-Hant”"
        );

        let (probe, visual) =
            crate::ui::kit::root_window(cx, 800., 600., |_, cx| cx.new(|_| Probe(excluded)));
        let click_add = |visual: &mut gpui::VisualTestContext| {
            let bounds = visual.update(|window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx);
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| node.role() == Some(gpui::Role::ComboBox))
                    .expect("add-language ComboBox")
                    .bounds()
            });
            visual.simulate_click(
                gpui::point(bounds.center().x, bounds.top() + gpui::px(12.)),
                Default::default(),
            );
            visual.run_until_parked();
        };

        // Exact code "es" ranks Spanish first; Enter commits it.
        click_add(visual);
        visual.simulate_input("es");
        visual.run_until_parked();
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        assert_eq!(
            probe.read_with(visual, |p, _| p.0.clone()),
            vec!["pt", "en", "es"]
        );

        // Typing custom code "ga" prioritizes "Use language code “ga”" over "Português (Portugal)".
        click_add(visual);
        visual.simulate_input("ga");
        visual.run_until_parked();
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        assert_eq!(
            probe.read_with(visual, |p, _| p.0.clone()),
            vec!["pt", "en", "es", "ga"]
        );

        // Once "ga" is added, live excluded updates ensure searching "ga" no longer offers "ga".
        click_add(visual);
        visual.simulate_input("ga");
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let list_ix = tree
                .nodes
                .iter()
                .position(|node| node.role == "List" && node.name == "Add a language…")
                .expect("Add a language… open list");
            let items: Vec<&str> = tree
                .subtree(list_ix)
                .into_iter()
                .filter(|&ix| tree.nodes[ix].role == "ListItem")
                .map(|ix| tree.nodes[ix].name.as_str())
                .collect();
            assert!(!items.contains(&"Use language code “ga”"), "{items:?}");
        });
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();

        visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            let value = gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| node.role() == Some(gpui::Role::ComboBox))
                .and_then(|node| node.value().map(str::to_owned));
            assert_eq!(value.as_deref(), Some("Add a language…"));
        });
    }
}
