use std::sync::Arc;

use broscribe_core::names::folded_name;
use gpui::component::searchable_list::{SearchableListDelegate, SearchableListItem};
use gpui::component::select::{Select, SelectEvent, SelectState};
use gpui::component::{IndexPath, Sizable as _};
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, RenderOnce,
    SharedString, Styled as _, Subscription, Task, WeakEntity, Window, div, rems,
};

use super::ActionsView;
use crate::ui::kit;
use crate::ui::select::{self, OptionItem};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};

/// Search by index so the popup shares the catalog's option data and aliases.
struct Options {
    all: Arc<[OptionItem]>,
    matches: Option<Vec<usize>>,
    /// The filter's name, which names the open list.
    label: SharedString,
}

impl Options {
    fn new(all: Arc<[OptionItem]>, label: &'static str) -> Self {
        Self {
            all,
            matches: None,
            label: label.into(),
        }
    }
}

impl SearchableListDelegate for Options {
    type Item = OptionItem;

    fn items_count(&self, _: usize) -> usize {
        self.matches.as_ref().map_or(self.all.len(), Vec::len)
    }

    fn item(&self, index: IndexPath) -> Option<&OptionItem> {
        let row = match &self.matches {
            Some(matches) => *matches.get(index.row)?,
            None => index.row,
        };
        self.all.get(row)
    }

    fn position<V>(&self, value: &V) -> Option<IndexPath>
    where
        OptionItem: SearchableListItem<Value = V>,
        V: PartialEq,
    {
        (0..self.items_count(0))
            .map(|row| IndexPath::default().row(row))
            .find(|&index| self.item(index).is_some_and(|item| item.value() == value))
    }

    fn render_item(
        &self,
        ix: IndexPath,
        item: &OptionItem,
        checked: bool,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        Some(select::option_row(
            select::OptionRow {
                label: item.label.clone(),
                detail: None,
                checked,
                place: (ix.row, self.items_count(0)),
                list: self.label.clone(),
                starred: false,
                a11y_description: None,
            },
            cx,
        ))
    }

    fn perform_search(&mut self, query: &str, _: &mut Window, _: &mut App) -> Task<()> {
        let folded = folded_name(query.trim());
        self.matches = (!folded.is_empty()).then(|| {
            self.all
                .iter()
                .enumerate()
                .filter_map(|(row, item)| item.matches(&folded).then_some(row))
                .collect()
        });
        Task::ready(())
    }
}

struct MountedPicker {
    select: Entity<SelectState<Options>>,
    label: &'static str,
    options: Arc<[OptionItem]>,
    selected: String,
    _subscription: Subscription,
}

type Choose = fn(&mut ActionsView, &str, &mut Context<ActionsView>);

/// Holds a searchable Select across redraws. Its options change only when
/// the background catalog read supplies a different collection.
#[derive(IntoElement)]
pub(super) struct FilterPicker {
    pub id: &'static str,
    pub label: &'static str,
    pub placeholder: &'static str,
    pub options: Arc<[OptionItem]>,
    pub selected: String,
    pub clearable: bool,
    pub disabled: bool,
    pub view: WeakEntity<ActionsView>,
    pub choose: Choose,
}

impl RenderOnce for FilterPicker {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let title = self
            .options
            .iter()
            .find(|option| option.value() == &self.selected)
            .map_or_else(|| self.placeholder.into(), SearchableListItem::title);
        let state = window.use_keyed_state(self.id, cx, |window, cx| {
            let options = Options::new(self.options.clone(), self.label);
            let initial = options.position(&self.selected);
            let select =
                cx.new(|cx| SelectState::new(options, initial, window, cx).searchable(true));
            let choose = self.choose;
            let view = self.view;
            let subscription = cx.subscribe(&select, move |_, _, event, cx| {
                let SelectEvent::Confirm(value) = event;
                let _ = view.update(cx, |this, cx| {
                    choose(this, value.as_deref().unwrap_or(""), cx)
                });
            });
            MountedPicker {
                select,
                label: self.label,
                options: self.options.clone(),
                selected: self.selected.clone(),
                _subscription: subscription,
            }
        });
        let current = state.read(cx);
        // An unlinked owner adds a temporary choice to the people catalog.
        // Rebuilding that slice must not reset an in-progress search.
        let options_changed = current.label != self.label
            || (!Arc::ptr_eq(&current.options, &self.options) && current.options != self.options);
        if options_changed || current.selected != self.selected {
            state.update(cx, |state, cx| {
                state.select.update(cx, |select, cx| {
                    if options_changed {
                        select.set_items(
                            Options::new(self.options.clone(), self.label),
                            window,
                            cx,
                        );
                    }
                    select.set_selected_value(&self.selected, window, cx);
                });
                state.label = self.label;
                state.options = self.options;
                state.selected = self.selected;
            });
        }
        let select = Select::new(&state.read(cx).select)
            .id(self.id)
            .accessibility_label(self.label)
            .empty(move |_, cx| select::no_matches(self.label.into(), cx))
            .small()
            .menu_width(rems(16.))
            .disabled(self.disabled)
            .cleanable(self.clearable)
            .placeholder(self.placeholder);
        // Select fills its parent on both axes. Size the flex item from the
        // trigger's text and give it a definite height before laying out Select.
        // This keeps a wrapping filter row's measured height equal to its paint.
        div()
            .relative()
            .flex_none()
            .max_w_full()
            .h(kit::CONTROL_SM)
            .child(
                div()
                    .invisible()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .max_w(rems(18.))
                    .pl(kit::SPACE_3)
                    .pr(kit::SPACE_8)
                    .text_role(TextRole::Label)
                    .child(title),
            )
            .child(div().absolute().inset_0().child(kit::focus_target(select)))
    }
}
