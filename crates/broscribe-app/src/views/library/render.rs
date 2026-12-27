//! Presentation for the Meetings list, search results and import runs.

use super::*;

use crate::ui::format::{
    length_in, local_date_time_in, local_time_in, spoken_date_time_in, spoken_length_in,
};
use crate::ui::kit::Button;
use crate::ui::kit::Checkbox;
use crate::ui::kit::Input;
use crate::ui::kit::{InSet as _, OpensMenu as _, SetSize as _};
use crate::ui::select::Picker;
use crate::ui::type_scale::{TextRole, TextRoleExt as _, tabular};
use crate::ui::{Spoken as _, text_line, title};
use crate::views::import_sheet::{ImportRunStatus, file_label};
use broscribe_core::index::MetadataMatch;
use broscribe_core::schema::ProcessingStatus;
use gpui::component::button::ButtonVariants as _;
use gpui::component::{ActiveTheme as _, Disableable as _, Sizable as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    Role, Stateful, StatefulInteractiveElement as _, Styled as _, div, rems, size,
};

const FIRST_DAY_HEIGHT: gpui::Rems = kit::CONTROL_MD;
const DAY_HEIGHT: gpui::Rems = kit::CONTROL_LG;
// Virtual rows reserve two lines each for the title and facts. Narrow rows
// also reserve room for the flag and avatar stack to wrap below the facts.
const ROW_HEIGHT: gpui::Rems = rems(5.25);
const COMPACT_ROW_HEIGHT: gpui::Rems = rems(8.);
const MATCH_EXTRA_HEIGHT: gpui::Rems = kit::CONTROL_SM;
const INLINE_FILTERS_MIN_WIDTH: gpui::Rems = rems(60.);
// The prototype stacks the side below 38 rem of content. Allow for the
// page's gutters as well when measuring the whole window.
const WIDE_ROW_MIN_WIDTH: gpui::Rems = rems(41.);

pub(crate) fn render(view: &Entity<LibraryView>, _: &App) -> AnyElement {
    view.clone().into_any_element()
}

#[derive(IntoElement)]
pub(crate) struct IndexBanner(pub Entity<LibraryView>);

impl gpui::RenderOnce for IndexBanner {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        self.0.update(cx, |library, cx| {
            let banner = library.index_banner_state(cx);
            div()
                .when(banner.missing || banner.needs_repair, |el| {
                    el.child(library.index_attention(banner.missing, cx))
                })
                .when_some(banner.status, |el, (kind, text)| {
                    el.child(kit::banner(
                        "library-index-status",
                        kind,
                        kind.role(),
                        text,
                        cx,
                    ))
                })
                .children(library.index_rebuilt_announcement(window, cx))
        })
    }
}

fn labelled_picker(id: impl Into<gpui::ElementId>, label: &'static str, picker: Picker) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(kit::SPACE_1)
        .child(text_line(id, Role::Label, label).text_role(TextRole::Caption))
        .child(picker)
}

impl LibraryView {
    pub(super) fn row_menu_items(
        menu: kit::MenuItems,
        view: gpui::WeakEntity<Self>,
        id: MeetingId,
        retry_available: Option<bool>,
        locale: crate::i18n::Locale,
    ) -> kit::MenuItems {
        use crate::i18n::{self, Key, MenuKey};
        let command = |label, action| {
            let view = view.clone();
            let id = id.clone();
            kit::MenuItem::new(label).on_click(move |window, cx| {
                let _ = view.update(cx, |view, cx| view.run_row_command(&id, action, window, cx));
            })
        };
        use gpui::assets::IconName;
        let reveal = i18n::reveal_label_in(
            locale,
            broscribe_platform_native::NativePlatform::host_platform(),
        );
        let delete = command(
            i18n::t_menu_in(locale, MenuKey::MenuMeetingDelete, false),
            Some(RowCommand::Delete),
        )
        .icon(IconName::Trash)
        .shortcut_for(crate::menu::DeleteMeeting);
        menu.item(
            command(i18n::t_in(locale, Key::LibraryRowOpen), None).icon(IconName::ExternalLink),
        )
        .when_some(retry_available, |menu, available| {
            menu.item(
                command(
                    i18n::t_in(locale, Key::LibraryRowRetry),
                    Some(RowCommand::TranscribeAgain),
                )
                .icon(IconName::RefreshCw)
                .disabled(!available)
                .when(!available, |item| {
                    item.detail(i18n::t_in(locale, Key::LibraryRowMissing))
                }),
            )
        })
        .item(
            command(
                i18n::t_in(locale, Key::MenuMeetingRename),
                Some(RowCommand::Rename),
            )
            .icon(IconName::Pencil)
            .shortcut_for(crate::menu::RenameMeeting),
        )
        .item(
            command(
                i18n::t_in(locale, Key::ImportExport),
                Some(RowCommand::Export),
            )
            .icon(IconName::Download),
        )
        .item(
            command(
                i18n::t_in(locale, Key::LibraryRowAddTag),
                Some(RowCommand::AddTag),
            )
            .icon(IconName::Tag),
        )
        .item(
            kit::MenuItem::new(reveal)
                .icon(IconName::Folder)
                .on_click(move |_, cx| {
                    if let Some(view) = view.upgrade() {
                        let library = view.read(cx).state.read(cx).library().clone();
                        let id = id.clone();
                        let task = cx
                            .background_executor()
                            .spawn(async move { library.meeting_dir(&id) });
                        cx.spawn(async move |cx| {
                            if let Ok(path) = task.await {
                                cx.update(|cx| cx.reveal_path(&path));
                            }
                        })
                        .detach();
                    }
                }),
        )
        .separator()
        .item(delete)
    }

    // ---- rendering ----

    fn import_split_button(&self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::i18n::{self, Key, MenuKey};
        let locale = i18n::locale(cx);
        let more_aria = i18n::t_in(locale, Key::LibraryImportMoreAria);
        let import_item = i18n::t_menu_in(locale, MenuKey::MenuFileImportRecordings, false);
        let folder_item = i18n::t_menu_in(locale, MenuKey::MenuFileImportFolder, false);
        // The split button's two halves share one reveal target.
        kit::focus_target(
            div()
                .debug_selector(|| "library-import".into())
                .flex()
                .flex_none()
                .items_center()
                .child(
                    Button::new("library-import-button")
                        .when(compact, |button| button.small())
                        .debug_selector(|| "library-import-button".into())
                        .icon(crate::ui::icons::IMPORT)
                        .label(i18n::t_in(locale, Key::LibraryImportButton))
                        .ghost()
                        .tooltip(i18n::t_in(locale, Key::LibraryImportTooltip))
                        .on_click(cx.listener(|this, _, _, cx| this.choose_import(cx)))
                        .into_native(),
                )
                .child(
                    gpui::component::button::Button::new("library-import-more")
                        .when(compact, |button| button.small())
                        .dropdown_caret(true)
                        .ghost()
                        .accessibility_label(more_aria)
                        // The commands' actions bubble from the
                        // button through the library root, which
                        // handles them.
                        .opens_menu(more_aria, move |menu, _, _| {
                            menu.item(
                                kit::MenuItem::new(import_item)
                                    .icon(gpui::assets::IconName::FileText)
                                    .action(Box::new(ImportRecordings)),
                            )
                            .item(
                                kit::MenuItem::new(folder_item)
                                    .icon(gpui::assets::IconName::Folder)
                                    .action(Box::new(ImportFolder)),
                            )
                        }),
                ),
        )
    }

    fn toolbar_controls(
        &self,
        show_search: bool,
        search_disabled: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .when(show_search, |el| {
                el.child(self.search_control(search_disabled, cx))
            })
            .child(self.import_split_button(false, cx))
    }

    fn search_control(&self, disabled: bool, cx: &Context<Self>) -> Stateful<Div> {
        // The text editor owns keyboard focus, even when its frame is disabled.
        self.search_input
            .read(cx)
            .focus_handle(cx)
            .tab_stop(!disabled);
        div()
            .id("library-search-control")
            .debug_selector(|| "library-search-control".into())
            .w_full()
            .max_w(rems(18.))
            .when(disabled, |el| {
                el.tooltip(kit::title_tooltip(i18n::t(
                    Key::LibraryListSearchDisabled,
                    cx,
                )))
            })
            .capture_key_down(cx.listener(Self::on_search_key))
            .child(
                Input::new(&self.search_input)
                    .disabled(disabled)
                    .prefix(crate::ui::icons::icon(crate::ui::icons::SEARCH))
                    .aria_label(i18n::t(Key::LibraryListSearch, cx))
                    .cleanable(true)
                    .when_some(
                        crate::views::search::keywords_only_toggle(
                            "library-keywords-only",
                            &self.search_input,
                            &self.state,
                            cx,
                        ),
                        Input::suffix,
                    ),
            )
    }

    fn filters_button(&mut self, cx: &Context<Self>) -> impl IntoElement {
        let library = cx.weak_entity();
        let active = self.filter_values(cx).into_iter().flatten().count();
        let locale = i18n::locale(cx);
        let active_count = integer_in(locale, active);
        let args = &[("count", active_count.as_str())];
        let focus_first = std::mem::take(&mut self.focus_first_filter);
        gpui::component::popover::Popover::new("library-filters-popover")
            .trigger(
                Button::new("library-open-filters")
                    .debug_selector(|| "library-open-filters".into())
                    .label(if active == 0 {
                        i18n::t_in(locale, Key::LibraryListFilters).into()
                    } else {
                        i18n::fmt_in(locale, Key::LibraryListFiltersActive, args)
                    })
                    .when(active > 0, |button| {
                        button
                            .accessibility_label(i18n::fmt_in(
                                locale,
                                Key::LibraryListFiltersAria,
                                args,
                            ))
                            .tooltip(i18n::plural_in(
                                locale,
                                PluralKey::LibraryListActiveFilterCount,
                                active as u64,
                            ))
                    })
                    .icon(gpui::assets::IconName::ListFilter)
                    .dropdown_caret(true)
                    .outline()
                    .small(),
            )
            .open(self.filters_open)
            .on_open_change(cx.listener(|this, open, _, cx| {
                this.filters_open = *open;
                this.focus_first_filter = *open;
                cx.notify();
            }))
            .content(kit::layered(
                "library-filters-layer",
                i18n::t_in(locale, Key::LibraryListFilters),
                move |_, window, cx| {
                    let max_height = window.viewport_size().height * 0.65;
                    let fields = library
                        .update(cx, |this, cx| this.filter_fields(focus_first, cx))
                        .unwrap_or_else(|_| div());
                    kit::ScrollArea::from_div(fields.id("library-filter-fields")).max_h(max_height)
                },
            ))
    }

    fn filter_fields(&self, focus_first: bool, cx: &Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .gap(kit::SPACE_3)
            .w(rems(16.))
            .max_w_full()
            .p(kit::SPACE_2)
            .children(self.filter_pickers(focus_first, false, cx))
            .children(self.custom_date_field(cx))
            .child(self.filter_checks(cx))
            .child(self.clear_filters_button("popover-clear-filters", cx))
    }

    fn filter_pickers(
        &self,
        focus_first: bool,
        inline: bool,
        cx: &Context<Self>,
    ) -> impl Iterator<Item = Div> {
        let locale = i18n::locale(cx);
        let t = |key| i18n::t_in(locale, key);
        let date_options =
            DateFilter::PRESETS.map(|(_, value, key)| OptionItem::new(value, t(key)));
        let selected_date = match self.filters.date {
            _ if self.custom_date_open => "custom",
            Some(DateFilter::Custom(..)) => "custom",
            Some(date) => {
                DateFilter::PRESETS
                    .iter()
                    .find(|(value, _, _)| *value == date)
                    .unwrap()
                    .1
            }
            None => "",
        };
        [
            (
                "person",
                t(Key::LibraryFilterPerson),
                Picker::shared(
                    "filter-person",
                    t(Key::LibraryFilterPerson),
                    std::sync::Arc::clone(&self.choices.people),
                    &self.filters.person,
                    cx,
                    |this, value, _, cx| {
                        this.filters.person = value.to_owned();
                        this.search_now(cx);
                    },
                )
                .clearable(t(Key::LibraryFilterAnyone))
                .focus_on_mount(focus_first),
            ),
            (
                "tag",
                t(Key::MeetingHeaderTag),
                Picker::shared(
                    "filter-tag",
                    t(Key::MeetingHeaderTag),
                    self.choices.tag_options(locale),
                    &self.filters.tag,
                    cx,
                    |this, value, _, cx| {
                        this.filters.tag = value.to_owned();
                        this.search_now(cx);
                    },
                )
                .clearable(t(Key::LibraryFilterAnyTag)),
            ),
            (
                "app",
                t(Key::LibraryFilterApp),
                Picker::new(
                    "filter-app",
                    t(Key::LibraryFilterApp),
                    self.apps()
                        .iter()
                        .map(|app| OptionItem::new(app.clone(), self.choices.app_name(app)))
                        .collect(),
                    self.filters.app.as_deref().unwrap_or_default(),
                    cx,
                    |this, value, _, cx| this.set_app_filter(non_blank(value), cx),
                )
                .clearable(t(Key::LibraryFilterAnyApp)),
            ),
            (
                "source",
                t(Key::MeetingSource),
                Picker::new(
                    "filter-source",
                    t(Key::MeetingSource),
                    vec![
                        OptionItem::new("recorded", t(Key::MeetingRecorded)),
                        OptionItem::new("imported", t(Key::MeetingImported)),
                    ],
                    match self.filters.source {
                        Some(Source::Recording) => "recorded",
                        Some(Source::Import) => "imported",
                        None => "",
                    },
                    cx,
                    |this, value, _, cx| {
                        this.set_source_filter(
                            match value {
                                "recorded" => Some(Source::Recording),
                                "imported" => Some(Source::Import),
                                _ => None,
                            },
                            cx,
                        )
                    },
                )
                .clearable(t(Key::LibraryFilterAllSources)),
            ),
            (
                "date",
                t(Key::ImportDate),
                Picker::new(
                    "filter-date",
                    t(Key::ImportDate),
                    date_options
                        .into_iter()
                        .chain([OptionItem::new("custom", t(Key::LibraryFilterCustom))])
                        .collect(),
                    selected_date,
                    cx,
                    |this, value, window, cx| {
                        if value == "custom" {
                            this.custom_date_open = true;
                            cx.notify();
                        } else {
                            this.clear_custom_date(window, cx);
                            this.filters.date = DateFilter::PRESETS
                                .iter()
                                .find(|(_, key, _)| *key == value)
                                .map(|(date, _, _)| *date);
                            this.search_now(cx);
                        }
                    },
                )
                .clearable(t(Key::LibraryFilterAnyTime)),
            ),
        ]
        .into_iter()
        .map(move |(id, label, picker)| {
            if inline {
                div()
                    .w(rems(7.))
                    .max_w_full()
                    .child(picker.placeholder(label))
            } else {
                labelled_picker(format!("filter-{id}-label"), label, picker)
            }
        })
    }

    fn custom_date_field(&self, cx: &App) -> Option<Div> {
        (self.custom_date_open || matches!(self.filters.date, Some(DateFilter::Custom(..)))).then(
            || {
                div()
                    .flex()
                    .flex_col()
                    .gap(kit::SPACE_1)
                    .child(text_line(
                        "filter-range-label",
                        Role::Label,
                        i18n::t(Key::LibraryFilterRange, cx),
                    ))
                    // A named button that opens the calendar (the toolkit's
                    // picker could not be named).
                    .child(self.date_picker.clone())
            },
        )
    }

    fn sort_picker(&self, compact: bool, cx: &Context<Self>) -> Div {
        div()
            .debug_selector(|| "library-sort-control".into())
            .w(rems(9.))
            .max_w_full()
            .child(
                Picker::new(
                    "filter-sort",
                    i18n::t(Key::LibraryListSort, cx),
                    vec![
                        OptionItem::new("newest", i18n::t(Key::LibraryListNewestFirst, cx)),
                        OptionItem::new("oldest", i18n::t(Key::LibraryListOldestFirst, cx)),
                    ],
                    match self.filters.order {
                        MeetingOrder::Newest => "newest",
                        MeetingOrder::Oldest => "oldest",
                    },
                    cx,
                    |this, value, _, cx| {
                        this.filters.order = if value == "oldest" {
                            MeetingOrder::Oldest
                        } else {
                            MeetingOrder::Newest
                        };
                        this.search_now(cx);
                    },
                )
                .when(compact, |picker| picker.compact())
                .disabled(!self.filters(cx).text.trim().is_empty()),
            )
    }

    fn filter_checks(&self, cx: &Context<Self>) -> Div {
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_3)
            .child(
                Checkbox::new("filter-needs-names")
                    .debug_selector(|| "filter-needs-names".into())
                    .label(i18n::t(Key::LibraryFilterNeedsNames, cx))
                    .checked(self.filters.needs_names == Some(true))
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        this.filters.needs_names = checked.then_some(true);
                        this.search_now(cx);
                    })),
            )
            .child(
                Checkbox::new("filter-has-summary")
                    .debug_selector(|| "filter-has-summary".into())
                    .label(i18n::t(Key::LibraryHasSummary, cx))
                    .checked(self.filters.has_summary == Some(true))
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        this.filters.has_summary = checked.then_some(true);
                        this.search_now(cx);
                    })),
            )
            .child(
                Checkbox::new("filter-no-summary")
                    .debug_selector(|| "filter-no-summary".into())
                    .label(i18n::t(Key::LibraryNoSummary, cx))
                    .checked(self.filters.has_summary == Some(false))
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        this.filters.has_summary = checked.then_some(false);
                        this.search_now(cx);
                    })),
            )
    }

    fn filter_bar(&mut self, narrow: bool, compact: bool, cx: &Context<Self>) -> Div {
        div()
            .debug_selector(|| "library-filter-bar".into())
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_2)
            .when(narrow, |bar| bar.child(self.filters_button(cx)))
            .when(!narrow, |bar| {
                bar.children(self.filter_pickers(false, true, cx))
                    .children(self.custom_date_field(cx))
                    .child(self.filter_checks(cx))
            })
            .when(narrow && self.embedded, |bar| {
                // Let the field share a row with Filters at 880 px and Largest.
                // Sort can wrap without pushing the first control above the viewport.
                bar.child(
                    self.search_control(false, cx)
                        .flex_1()
                        .flex_basis(rems(11.5))
                        .min_w_0(),
                )
            })
            .child(
                div().w(rems(9.)).max_w_full().child(
                    Picker::new(
                        "meeting-view-filter",
                        i18n::t(Key::LibraryView, cx),
                        vec![
                            OptionItem::new("all", i18n::t(Key::ActionsAll, cx)),
                            OptionItem::new("needs", i18n::t(Key::ActivityGroupNeedsYou, cx)),
                            OptionItem::new("recorded", i18n::t(Key::MeetingRecorded, cx)),
                            OptionItem::new("imported", i18n::t(Key::MeetingImported, cx)),
                        ],
                        match (self.filters.needs_names, self.filters.source) {
                            (Some(true), _) => "needs",
                            (_, Some(Source::Recording)) => "recorded",
                            (_, Some(Source::Import)) => "imported",
                            _ => "all",
                        },
                        cx,
                        |this, value, _, cx| {
                            this.filters.source = None;
                            this.filters.needs_names = None;
                            match value {
                                "needs" => this.filters.needs_names = Some(true),
                                "recorded" => this.filters.source = Some(Source::Recording),
                                "imported" => this.filters.source = Some(Source::Import),
                                _ => {}
                            }
                            this.search_now(cx);
                        },
                    )
                    .when(compact, |picker| picker.compact()),
                ),
            )
            .child(self.sort_picker(compact, cx).ml_auto())
    }

    fn clear_filters_button(&self, id: &'static str, cx: &Context<Self>) -> Button {
        Button::new(id)
            .debug_selector(move || id.into())
            .label(i18n::t(Key::ActionsClear, cx))
            .small()
            .ghost()
            .disabled(self.filter_values(cx).iter().all(Option::is_none))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.reset_filters(window, cx);
                if id == "clear-library-filters" {
                    this.focus.focus(window, cx);
                }
                this.search_now(cx);
            }))
    }

    fn filter_tokens(&self, cx: &Context<Self>) -> Option<Stateful<Div>> {
        let values = self.filter_values(cx);
        if values.iter().all(Option::is_none) {
            return None;
        }
        let selected = crate::ui::brand::brand(cx);
        let row = div()
            .id("library-filter-tokens")
            .role(Role::Group)
            .aria_label(i18n::t(Key::LibraryFilterActive, cx))
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1();
        Some(
            row.children(values.into_iter().enumerate().filter_map(|(index, value)| {
                let value = value?;
                Some(
                    kit::tag_chip(
                        text_line(("library-filter-value", index), Role::Label, value.clone())
                            .min_w_0()
                            .whitespace_normal(),
                        cx,
                    )
                    .bg(cx.theme().list_active)
                    .text_color(selected.selected_foreground)
                    .max_w_full()
                    .child(
                        Button::new(("library-filter-token", index))
                            .debug_selector(move || format!("library-filter-token-{index}"))
                            .icon(crate::ui::icons::DISMISS)
                            .accessibility_label(crate::i18n::fmt(
                                crate::i18n::Key::LibraryRemoveFilter,
                                &[("value", &value)],
                                cx,
                            ))
                            .xsmall()
                            .ghost()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                match index {
                                    0 => this.filters.person.clear(),
                                    1 => this.filters.tag.clear(),
                                    2 => this.filters.app = None,
                                    3 => this.filters.source = None,
                                    4 => {
                                        this.filters.date = None;
                                        this.clear_custom_date(window, cx);
                                    }
                                    5 => this.filters.needs_names = None,
                                    6 => this.filters.has_summary = None,
                                    7 => this.filters.topic.clear(),
                                    _ => return,
                                }
                                this.focus.focus(window, cx);
                                this.search_now(cx);
                            })),
                    ),
                )
            }))
            .child(self.clear_filters_button("clear-library-filters", cx)),
        )
    }

    pub(crate) fn import_rows(&mut self, cx: &Context<Self>) -> Option<Stateful<Div>> {
        let runs = self.runs.read(cx);
        let mut total = 0usize;
        let mut waiting = 0usize;
        let mut unfinished = false;
        let mut failed = 0usize;
        let mut finished = 0usize;
        let mut run_ids = Vec::new();
        for run in runs.summary_runs() {
            total += 1;
            if run.status == ImportRunStatus::Waiting {
                waiting += 1;
            }
            if run.unfinished() {
                unfinished = true;
            }
            if run.failed() {
                failed += 1;
            }
            if run.status.is_finished() {
                finished += 1;
            }
            run_ids.push(run.id);
        }
        if total == 0 {
            if !self.import_list_ids.is_empty() || self.import_list_stamp.is_some() {
                self.import_list_ids.clear();
                self.import_list_stamp = None;
                self.import_list_state.reset(0);
            }
            return None;
        }
        let locale = i18n::locale(cx);
        let stamp = (runs.revision(), locale);
        if self.import_details && self.import_list_stamp != Some(stamp) {
            if self.import_list_ids != run_ids {
                self.import_list_ids = run_ids;
                self.import_list_state.reset(self.import_list_ids.len());
            } else {
                self.import_list_state.remeasure();
            }
            self.import_list_stamp = Some(stamp);
        }
        let active = runs.progress();
        let mut estimated_rems = 0.0f32;
        for run in runs.summary_runs().take(4) {
            let lines = (run.words(locale).chars().count() as f32 / 48.0)
                .ceil()
                .max(1.0);
            estimated_rems += 1.75 + lines * 1.35;
        }
        let list_height = rems(estimated_rems.min(10.));
        let number = |n| crate::ui::format::integer_in(locale, n);
        let (kind, words) = if let Some((position, total, run)) = active {
            (
                kit::StatusKind::Pending,
                i18n::fmt_in(
                    locale,
                    Key::ActivityImportProgress,
                    &[
                        ("position", &number(position)),
                        ("total", &number(total)),
                        ("file", &file_label(&run.path)),
                    ],
                ),
            )
        } else if waiting > 0 {
            (
                kit::StatusKind::Pending,
                i18n::plural_in(locale, PluralKey::FeedbackImportWaiting, waiting as u64),
            )
        } else if unfinished {
            (
                kit::StatusKind::Attention,
                i18n::t_in(locale, Key::FeedbackImportUnfinished).to_owned(),
            )
        } else if failed > 0 {
            (
                kit::StatusKind::Failed,
                i18n::fmt_in(
                    locale,
                    Key::FeedbackImportPartial,
                    &[
                        ("done", &number(total - failed)),
                        ("total", &number(total)),
                        ("failed", &number(failed)),
                    ],
                ),
            )
        } else {
            (
                kit::StatusKind::Done,
                i18n::fmt_in(
                    locale,
                    Key::FeedbackImportComplete,
                    &[("total", &number(total))],
                ),
            )
        };
        let row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(kit::status_line("library-import-summary", kind, words, cx))
            .when(runs.is_busy(), |row| {
                row.child(
                    kit::progress(
                        "library-import-progress",
                        i18n::fmt_in(
                            locale,
                            Key::FeedbackImportProgress,
                            &[("finished", &number(finished)), ("total", &number(total))],
                        ),
                        finished as f32 / total as f32,
                    )
                    .small(),
                )
            })
            .child(
                kit::disclosure(
                    "library-import-details",
                    i18n::t(Key::FeedbackImportDetails, cx),
                    self.import_details,
                    cx,
                    |this, _, cx| {
                        this.import_details = !this.import_details;
                        cx.notify();
                    },
                )
                .debug_selector(|| "library-import-details".into()),
            )
            .when(waiting >= 2, |row| {
                row.child(
                    Button::new("library-import-cancel-remaining")
                        .label(i18n::t(Key::FeedbackImportRemaining, cx))
                        .ghost()
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.runs
                                .update(cx, |runs, cx| runs.cancel_waiting(None, cx));
                        })),
                )
            })
            .when(!runs.is_busy(), |row| {
                row.child(
                    Button::new("library-import-dismiss")
                        .label(i18n::t(Key::CommonDismiss, cx))
                        .ghost()
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.runs.update(cx, |runs, cx| runs.dismiss_summary(cx));
                            this.import_details = true;
                            cx.notify();
                        })),
                )
            });
        Some(
            kit::as_inset(div().id("library-imports"), cx)
                .debug_selector(|| "library-imports".into())
                .role(Role::Group)
                .aria_label(i18n::t(Key::FeedbackImportGroup, cx))
                .track_focus(&self.import_focus)
                .flex()
                .flex_col()
                .gap(kit::SPACE_2)
                .p(kit::SPACE_3)
                .child(row)
                .when(active.is_some(), |list| {
                    list.child(
                        text_line(
                            "library-import-wait",
                            Role::Label,
                            i18n::t(Key::FeedbackImportWait, cx),
                        )
                        .text_role(TextRole::Caption),
                    )
                })
                .when(self.import_details, |list| {
                    let view = cx.weak_entity();
                    list.child(
                        // Long batches scroll inside Details via virtual_list,
                        // keeping render work bounded to visible rows.
                        div()
                            .relative()
                            .w_full()
                            .min_h(kit::CONTROL_LG)
                            .h(list_height)
                            .child(
                                kit::virtual_list(
                                    "library-import-run-list",
                                    &self.import_list_state,
                                    move |index, _, cx| {
                                        view.update(cx, |this, cx| {
                                            let run_id = this.import_list_ids.get(index).copied();
                                            let runs = this.runs.read(cx);
                                            run_id
                                                .and_then(|id| runs.summary_run_by_id(id))
                                                .map(|run| {
                                                    div()
                                                        .py(kit::RING_OUTSET)
                                                        .px(kit::RING_OUTSET)
                                                        .child(this.import_run_row(run, cx))
                                                        .into_any_element()
                                                })
                                                .unwrap_or_else(|| div().into_any_element())
                                        })
                                        .unwrap_or_else(|_| div().into_any_element())
                                    },
                                )
                                .tab_items(|_| true)
                                .size_full()
                                .pr(kit::LIST_SCROLLBAR_GUTTER),
                            )
                            .child(kit::vertical_scrollbar(&self.import_list_state)),
                    )
                }),
        )
    }

    fn import_run_row(
        &self,
        run: &crate::views::import_sheet::ImportRun,
        cx: &Context<Self>,
    ) -> Div {
        let id = run.id;
        let name = file_label(&run.path);
        let named = |key| i18n::fmt(key, &[("name", &name)], cx);
        let open = match &run.status {
            ImportRunStatus::Done(outcome) => {
                let name_fallback = (!run.is_manifest()).then_some(name.as_str());
                let meetings = outcome
                    .meetings_in(i18n::locale(cx), name_fallback)
                    .collect::<Vec<_>>();
                match meetings.as_slice() {
                    [] => None,
                    [(meeting, title)] => {
                        let meeting = meeting.clone();
                        let target = if run.is_manifest() {
                            i18n::fmt(
                                Key::FeedbackImportTarget,
                                &[("title", title), ("name", &name)],
                                cx,
                            )
                        } else {
                            title.clone()
                        };
                        Some(
                            Button::new(("import-open", id))
                                .debug_selector(|| "import-open-meeting".into())
                                .label(i18n::t(Key::LibraryWaitingOpenMeeting, cx))
                                .accessibility_label(i18n::fmt(
                                    Key::FeedbackImportOpen,
                                    &[("target", &target)],
                                    cx,
                                ))
                                .ghost()
                                .small()
                                .tooltip(named(Key::FeedbackImportOrigin))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(LibraryEvent::SelectMeeting {
                                        id: meeting.clone(),
                                        segment: None,
                                        action: None,
                                    });
                                }))
                                .into_any_element(),
                        )
                    }
                    _ => {
                        let view = cx.weak_entity();
                        Some(
                            Button::new(("import-open-many", id))
                                .label(i18n::t(Key::FeedbackImportChoose, cx))
                                .accessibility_label(named(Key::FeedbackImportChooseTarget))
                                .ghost()
                                .small()
                                .tooltip(named(Key::FeedbackImportSelect))
                                .opens_menu(
                                    named(Key::FeedbackImportChooseTarget),
                                    move |menu, _, _| {
                                        meetings.iter().fold(menu, |menu, (id, title)| {
                                            let view = view.clone();
                                            let id = id.clone();
                                            menu.item(kit::MenuItem::new(title.clone()).on_click(
                                                move |_, cx| {
                                                    let _ = view.update(cx, |_, cx| {
                                                        cx.emit(LibraryEvent::SelectMeeting {
                                                            id: id.clone(),
                                                            segment: None,
                                                            action: None,
                                                        })
                                                    });
                                                },
                                            ))
                                        })
                                    },
                                )
                                .into_any_element(),
                        )
                    }
                }
            }
            _ => None,
        };
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_2)
            .child(
                kit::status_line(
                    ("library-import", id),
                    run.status_kind(),
                    run.words(crate::i18n::locale(cx)),
                    cx,
                )
                .debug_selector(|| "library-import-run-status".into())
                .flex_grow(1.)
                .min_w_0(),
            )
            .when(run.status == ImportRunStatus::Waiting, |row| {
                row.child(
                    Button::new(("import-cancel-waiting", id))
                        .label(i18n::t(Key::CommonCancel, cx))
                        .accessibility_label(named(Key::FeedbackImportCancel))
                        .ghost()
                        .small()
                        .tooltip(named(Key::FeedbackImportCancel))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.runs
                                .update(cx, |runs, cx| runs.cancel_waiting(Some(id), cx));
                        })),
                )
            })
            .when(run.can_retry(), |row| {
                row.child(
                    Button::new(("import-retry", id))
                        .debug_selector(|| "import-retry-run".into())
                        .label(i18n::t(Key::CommonTryAgain, cx))
                        .accessibility_label(named(Key::FeedbackImportRetry))
                        .ghost()
                        .small()
                        .tooltip(named(Key::FeedbackImportRetryHint))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state.update(cx, |state, cx| {
                                state.retry_import(id, &this.runs, cx);
                            });
                        })),
                )
            })
            .children(open)
    }

    /// `transcripts_unknown`: the transcript search failed, so only the
    /// title, people and tag matches are known.
    fn empty_state(
        &self,
        filtering: bool,
        transcripts_unknown: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        if filtering || transcripts_unknown {
            let query = self.state.read(cx).search().query().text.clone();
            let filters: Vec<_> = self.filter_values(cx).into_iter().flatten().collect();
            let heading = query.as_ref().map_or_else(
                || i18n::t(Key::LibraryEmptyNoMatches, cx).to_owned(),
                |query| i18n::fmt(Key::LibraryEmptyNoResults, &[("query", query)], cx),
            );
            let description = div()
                .id("library-no-match-description")
                .flex()
                .flex_col()
                .gap_1()
                .when(transcripts_unknown, |el| {
                    el.child(text_line(
                        "library-no-match",
                        Role::Status,
                        i18n::t(Key::LibraryEmptyNoMetadata, cx),
                    ))
                })
                .when_some(filters.split_last(), |el, (last, before)| {
                    let joined = if before.is_empty() {
                        last.clone()
                    } else {
                        i18n::fmt(
                            Key::PeopleEditAnd,
                            &[("before", &before.join(", ")), ("last", last)],
                            cx,
                        )
                    };
                    el.child(text_line(
                        "library-no-match-filters",
                        Role::Label,
                        i18n::fmt(Key::LibraryEmptyFilteredBy, &[("filters", &joined)], cx),
                    ))
                });
            let clear_search = query.is_some().then(|| {
                Button::new("library-clear-search")
                    .label(i18n::t(Key::LibraryEmptyClearSearch, cx))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.search_input
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        this.search_now(cx);
                        this.focus_search(window, cx);
                    }))
            });
            let clear_filters = (!filters.is_empty())
                .then(|| self.clear_filters_button("library-clear-no-match-filters", cx));
            let (primary, secondary) = if clear_search.is_some() {
                (clear_search, clear_filters)
            } else {
                (clear_filters, None)
            };
            return kit::empty_state(
                "library-no-match-title",
                heading,
                description,
                false,
                primary,
                secondary,
                cx,
            )
            .into_any_element();
        }
        let ready = self.daemon_connected;
        // Always the primary action here (it is only offered when the agent
        // is connected), so its record dot is in the label colour.
        let words = i18n::t(Key::RecordButtonStart, cx);
        let start = Button::new("library-start-recording")
            .accessibility_label(words)
            .child(kit::record_dot(true, false, cx))
            .child(words)
            .on_click(|_, window, cx| {
                window.dispatch_action(Box::new(crate::menu::BeginRecording), cx);
            });
        let choose = Button::new("library-choose")
            .debug_selector(|| "library-choose".into())
            .label(i18n::t_menu(
                i18n::MenuKey::MenuFileImportRecordings,
                false,
                cx,
            ))
            .on_click(cx.listener(|this, _, _, cx| this.choose_recordings(cx)));
        let (primary, secondary) = if ready {
            (start, Some(choose))
        } else {
            (choose, None)
        };
        div()
            .id("library-drop-zone")
            .role(Role::Group)
            .aria_label(i18n::t(Key::LibraryEmptyTitle, cx))
            .flex()
            .flex_col()
            .flex_grow_1()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap_3()
            .m_4()
            .p_8()
            .rounded(theme.radius_lg)
            .border_2()
            .border_dashed()
            .border_color(theme.input)
            .text_color(theme.muted_foreground)
            .child(kit::empty_state(
                "library-empty-title",
                i18n::t(Key::LibraryEmptyTitle, cx),
                text_line(
                    "library-empty-drop-hint",
                    Role::Label,
                    i18n::t(Key::LibraryEmptyDrop, cx),
                ),
                true,
                Some(primary),
                secondary,
                cx,
            ))
            .when_some(self.missing_models, |el, (count, bytes)| {
                let size = crate::ui::format::bytes_in(i18n::locale(cx), bytes);
                let words = i18n::fmt_plural(
                    PluralKey::LibraryEmptyModels,
                    count as u64,
                    &[("size", &size)],
                    cx,
                );
                el.child(kit::status_line(
                    "library-transcription-blocked",
                    kit::StatusKind::Attention,
                    words,
                    cx,
                ))
                .child(
                    Button::new("library-download-settings")
                        .label(i18n::t(Key::LibraryEmptySettings, cx))
                        .ghost()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |_, cx| {
                                cx.emit(crate::state::AppEvent::OpenSettings(Some(
                                    crate::state::SettingsPage::SpeechModels,
                                )));
                            })
                        })),
                )
            })
            .into_any_element()
    }

    pub(super) fn index_rebuilt_announcement(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let seq = self.index_rebuilt_announcement?;
        let view = cx.weak_entity();
        window.defer(cx, move |_, cx| {
            let _ = view.update(cx, |library, _| {
                if library.index_rebuilt_announcement == Some(seq) {
                    library.index_rebuilt_announcement = None;
                }
            });
        });
        Some(
            div()
                .id(("library-index-rebuilt-announcement", seq))
                .absolute()
                .size_0()
                .spoken(Role::Status, i18n::t(Key::MaintenanceDoneRebuild, cx)),
        )
    }

    pub(super) fn index_attention(&self, missing: bool, cx: &Context<Self>) -> Div {
        let (label, words) = if missing {
            (
                i18n::t(Key::LibraryIndexRebuild, cx),
                i18n::t(Key::LibraryIndexMissing, cx),
            )
        } else {
            (
                i18n::t(Key::LibraryIndexRepair, cx),
                i18n::t(Key::LibraryIndexDamaged, cx),
            )
        };
        kit::banner(
            "library-index-attention",
            kit::StatusKind::Attention,
            Role::Status,
            words,
            cx,
        )
        .child(
            kit::button(
                "library-index-repair",
                label,
                !matches!(self.index_repair, Some(IndexRepair::Pending)),
                cx,
                |this, _, cx| this.repair_index(cx),
            )
            .debug_selector(|| "library-index-repair".into())
            .ghost(),
        )
    }

    fn render_row(
        &self,
        row: usize,
        hits: &[MeetingHit],
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        match self.rows.get(row) {
            Some(LibraryRow::Day(label)) => {
                let heading = crate::ui::heading(("library-day", row), label.clone())
                    .text_role(TextRole::Label)
                    .font_weight(FontWeight::SEMIBOLD);
                let group_size = self.rows[row + 1..]
                    .iter()
                    .take_while(|item| matches!(item, LibraryRow::Meeting(_)))
                    .count();
                div()
                    .h(day_height(row))
                    .w_full()
                    .flex()
                    .items_end()
                    .gap(kit::SPACE_2)
                    .pb(kit::SPACE_1)
                    .child(heading)
                    .when(group_size > 0, |group| {
                        group.child(
                            div()
                                .text_role(TextRole::Caption)
                                .text_color(cx.theme().muted_foreground)
                                .child(i18n::plural(
                                    PluralKey::LibraryListMeetingCount,
                                    group_size as u64,
                                    cx,
                                )),
                        )
                    })
                    .into_any_element()
            }
            Some(LibraryRow::Meeting(i)) if *i < hits.len() => self
                .render_meeting(row, &hits[*i], window, cx)
                .into_any_element(),
            Some(LibraryRow::Now) => self.render_now(row, window, cx).into_any_element(),
            _ => div().h(ROW_HEIGHT).into_any_element(),
        }
    }

    fn render_meeting(
        &self,
        row: usize,
        hit: &MeetingHit,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let search = self.state.read(cx).search();
        let searching = search.query().text.is_some();
        let compact = compact_rows(window);
        let selected = self.selected == Some(row);
        let focused = self.focus.contains_focused(window, cx);
        let locale = i18n::locale(cx);
        let title = meeting_title(hit.title.as_deref(), locale);
        let age = (Local::now().date_naive() - hit.started_at.with_timezone(&Local).date_naive())
            .num_days();
        let time_only = !searching && (0..=1).contains(&age);
        let time = if time_only {
            local_time_in(locale, &hit.started_at)
        } else {
            local_date_time_in(locale, &hit.started_at)
        };
        let people_count = hit.row.people_count.max(hit.participant_count);
        let people = (people_count > 0).then(|| {
            i18n::plural_in(
                locale,
                PluralKey::LibraryListPeopleCount,
                people_count.into(),
            )
        });
        let person = search
            .query()
            .person
            .as_deref()
            .map(|id| self.choices.person_name(id))
            .or_else(|| hit.matched_person.clone())
            .map(|name| i18n::fmt_in(locale, Key::LibraryListWithPerson, &[("name", &name)]));
        let source = match hit.source {
            Source::Import => i18n::t_in(locale, Key::LibraryListSourceImport).to_owned(),
            Source::Recording => hit.app.as_deref().map_or_else(
                || i18n::t_in(locale, Key::MeetingRecorded).to_owned(),
                |app| self.choices.app_name(app),
            ),
        };
        let duration = length_in(locale, hit.duration_s);
        let facts: Vec<_> = [
            Some(time.as_str()),
            Some(duration.as_str()),
            Some(source.as_str()),
            person.as_deref(),
            people.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect();
        let flag = row_flag(hit, locale);
        let avatars: Vec<_> = hit
            .row
            .participants
            .iter()
            .map(|person| {
                if person.is_self {
                    kit::AvatarIdentity::Me
                } else {
                    kit::AvatarIdentity::Person {
                        name: &person.display_name,
                        hue: person.hue,
                    }
                }
            })
            .collect();
        let transcript = search
            .transcript_match(&hit.meeting_id)
            .map(|hit| (hit, hit.speaker_in(locale)));
        let metadata = hit
            .snippet
            .as_deref()
            .filter(|_| transcript.is_none())
            .map(plain_snippet);
        let metadata_label = match (hit.metadata_match, metadata) {
            (Some(MetadataMatch::Title), _) => {
                Some(i18n::t_in(locale, Key::LibraryRowTitleMatch).to_owned())
            }
            (Some(MetadataMatch::Tags), Some(text)) => Some(i18n::fmt_in(
                locale,
                Key::LibraryRowTagsMatch,
                &[("text", &text)],
            )),
            (Some(MetadataMatch::People), text) => {
                hit.matched_person.clone().or(text).map(|name| {
                    i18n::fmt_in(locale, Key::LibraryRowPeopleMatch, &[("name", &name)])
                })
            }
            _ => None,
        };
        let match_label = transcript
            .as_ref()
            .map(|(hit, speaker)| {
                let text = spoken_snippet(locale, speaker, hit.start, &hit.snippet);
                i18n::fmt_in(locale, Key::LibraryRowTranscriptMatch, &[("text", &text)])
            })
            .or_else(|| metadata_label.clone());
        let spoken_time = spoken_date_time_in(locale, &hit.started_at);
        let spoken_duration = spoken_length_in(locale, hit.duration_s);
        let mut label = format!("{title}, {spoken_time}, {spoken_duration}");
        for fact in [
            person.as_deref(),
            people.as_deref(),
            Some(source.as_str()),
            flag.as_ref().map(|(_, words)| words.as_str()),
            match_label.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            label.push_str(", ");
            label.push_str(fact);
        }
        if !avatars.is_empty() {
            let names = avatars
                .iter()
                .map(|avatar| avatar.accessible_name(cx).to_string())
                .collect::<Vec<_>>()
                .join(", ");
            label.push_str(", ");
            label.push_str(&i18n::fmt_in(
                locale,
                Key::LibraryListParticipants,
                &[("names", &names)],
            ));
        }

        let context_id = hit.meeting_id.clone();
        let menu_id = hit.meeting_id.clone();
        let open_id = hit.meeting_id.clone();
        let first = row == 0 || matches!(self.rows.get(row - 1), Some(LibraryRow::Day(_)));
        let last = !matches!(self.rows.get(row + 1), Some(LibraryRow::Meeting(_)));
        let theme = cx.theme();
        let row_body = kit::meeting_row_content(
            &kit::MeetingRow {
                title,
                facts: &facts,
                flag: flag.as_ref().map(|(kind, words)| (*kind, words.as_str())),
                people: &avatars,
                selected,
                list_focused: focused,
            },
            if compact {
                kit::MeetingRowLayout::VirtualCompact
            } else {
                kit::MeetingRowLayout::Virtual
            },
            cx,
        )
        .py(kit::SPACE_1);
        kit::selected_row(
            div()
                .id(("library-meeting", row))
                .debug_selector(move || format!("library-meeting-{row}"))
                .w_full()
                .h(meeting_height(compact, searching))
                .min_w_0()
                .flex()
                .items_center()
                .bg(theme.background)
                .border_color(theme.border)
                .border_l_1()
                .border_r_1()
                .border_b_1()
                .when(first, |row| row.border_t_1().rounded_t(kit::RADIUS_INSET))
                .when(last, |row| row.rounded_b(kit::RADIUS_INSET)),
            selected,
            focused,
            cx,
        )
        .role(Role::ListBoxOption)
        .aria_label(label)
        .aria_selected(selected)
        .in_set(self.positions[row], self.set_size)
        .when(selected && focused, |row| row.aria_active_descendant())
        .tooltip(kit::title_tooltip(title.to_owned()))
        .on_click(cx.listener(move |this, _, window, cx| {
            if this.row_meeting(row, cx).as_ref() == Some(&open_id) {
                this.focus.focus(window, cx);
                this.open_row(row, window, cx);
            }
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(row_body)
                .when(searching, |column| {
                    let line = tabular(div())
                        .px(kit::SPACE_4)
                        .pb(kit::SPACE_2)
                        .truncate()
                        .text_role(TextRole::Caption)
                        .text_color(kit::row_metadata_colour(selected, cx));
                    column.child(if let Some((hit, speaker)) = transcript {
                        line.child(highlighted_snippet(
                            &format!("{} · ", snippet_position(&speaker, hit.start)),
                            &i18n::fmt_in(locale, Key::LibraryRowQuote, &[("text", &hit.snippet)]),
                            cx,
                        ))
                    } else {
                        line.children(metadata_label)
                    })
                }),
        )
        .child(
            div().flex_none().pr(kit::SPACE_2).child(
                Button::new(("library-row-more", row))
                    .debug_selector(move || format!("library-row-more-{row}"))
                    .icon(gpui::assets::IconName::Ellipsis)
                    .accessibility_label(crate::i18n::fmt(
                        crate::i18n::Key::LibraryRowActions,
                        &[("title", title)],
                        cx,
                    ))
                    .tooltip(crate::i18n::t(crate::i18n::Key::LibraryRowTooltip, cx))
                    .small()
                    .ghost()
                    .tab_stop(false)
                    .on_click(
                        cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                            if this.row_meeting(row, cx).as_ref() == Some(&menu_id) {
                                this.select(Some(row), cx);
                                this.open_row_menu_at(
                                    menu_id.clone(),
                                    event.position(),
                                    window,
                                    cx,
                                );
                            }
                            cx.stop_propagation();
                        }),
                    ),
            ),
        )
        .on_mouse_down(
            gpui::MouseButton::Right,
            cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                // A right click opens the same menu as Shift+F10 and the
                // row's More button.
                if this.row_meeting(row, cx).as_ref() == Some(&context_id) {
                    this.select(Some(row), cx);
                    this.open_row_menu_at(context_id.clone(), event.position, window, cx);
                }
                cx.stop_propagation();
            }),
        )
        .into_any_element()
    }

    fn render_now(&self, row: usize, window: &Window, cx: &Context<Self>) -> Stateful<Div> {
        let now = self
            .now
            .as_ref()
            .expect("Now is projected from this recording");
        let session = now.session.clone();
        let selected = self.selected == Some(row);
        let focused = self.focus.contains_focused(window, cx);
        let app = now.app.as_deref().map(|app| self.choices.app_name(app));
        let locale = i18n::locale(cx);
        let title = meeting_title(now.title.as_deref(), locale);
        let (phase, glyph) = match now.status {
            broscribe_ipc::RecordingStatus::Paused => (
                i18n::t_in(locale, Key::RecordStatusPaused),
                crate::ui::icons::icon(crate::ui::icons::PAUSE).into_any_element(),
            ),
            broscribe_ipc::RecordingStatus::Recording => (
                i18n::t_in(locale, Key::RecordStatusRecording),
                kit::record_dot(false, false, cx).into_any_element(),
            ),
        };
        let label = [Some(title), Some(phase), app.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(", ");
        let color = kit::row_metadata_colour(selected, cx);
        kit::list_row("library-now", selected, focused, cx)
            .role(Role::ListBoxOption)
            .aria_label(label)
            .aria_selected(selected)
            .in_set(0, self.set_size)
            .when(selected && focused, |row| row.aria_active_descendant())
            .h(ROW_HEIGHT)
            .flex_col()
            .justify_center()
            .gap_0p5()
            .px(kit::SPACE_4)
            .child(div().min_w_0().child(kit::row_body(
                title.to_owned(),
                None::<String>,
                selected,
                cx,
            )))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_role(TextRole::Caption)
                    .text_color(color)
                    .child(glyph)
                    .child(phase)
                    .children(app.map(|name| div().truncate().child(format!("· {name}")))),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.now.as_ref().is_some_and(|now| now.session == session) {
                    this.focus.focus(window, cx);
                    this.open_row(row, window, cx);
                }
            }))
    }

    pub(super) fn measure_rows(&mut self, window: &Window, cx: &App) {
        let search = self.state.read(cx).search();
        let rem = window.rem_size();
        let compact = compact_rows(window);
        let key = (rem, search.query().text.is_some(), compact);
        if self.measured == Some(key) {
            return;
        }
        self.measured = Some(key);
        self.sizes = Rc::new(
            self.rows
                .iter()
                .enumerate()
                .map(|(index, row)| {
                    let height = match row {
                        LibraryRow::Day(_) => day_height(index),
                        LibraryRow::Meeting(_) => meeting_height(compact, key.1),
                        LibraryRow::Now => ROW_HEIGHT,
                    };
                    size(px(0.), rem * height.0)
                })
                .collect(),
        );
    }

    fn meeting_list(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let list = kit::virtual_rows(
            cx.entity(),
            "library-meetings-list",
            self.sizes.clone(),
            &self.scroll,
            |this, range, window, cx| {
                if range.end >= this.rows.len().saturating_sub(PAGE_THRESHOLD) {
                    this.defer_load_more(cx);
                }
                let hits = this.state.read(cx).search().results();
                range
                    .map(|row| this.render_row(row, hits, window, cx))
                    .collect()
            },
        )
        .size_full();
        div()
            .id("library-meetings")
            .debug_selector(|| "library-meetings-viewport".into())
            .role(Role::ListBox)
            .aria_label(i18n::t(Key::NavMeetings, cx))
            .set_size(self.set_size)
            .track_focus(&self.focus.clone().tab_index(0).tab_stop(true))
            .key_context("LibraryList")
            .flex_1()
            .min_h(rems(10.))
            .on_key_down(cx.listener(Self::on_list_key))
            .on_action(cx.listener(|this, _: &kit::OpenRowMenu, window, cx| {
                this.open_row_menu(window, cx);
                cx.stop_propagation();
            }))
            .on_action(
                cx.listener(|this, _: &crate::menu::RenameMeeting, window, cx| {
                    if let Some(id) = this.selected_id.clone() {
                        this.run_row_command(&id, Some(RowCommand::Rename), window, cx);
                    }
                    cx.stop_propagation();
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::menu::DeleteMeeting, window, cx| {
                    if let Some(id) = this.selected_id.clone() {
                        this.run_row_command(&id, Some(RowCommand::Delete), window, cx);
                    }
                    cx.stop_propagation();
                }),
            )
            .child(list)
    }

    fn initial_placeholders(&self, cx: &App) -> impl IntoElement {
        let muted = cx.theme().muted;
        div()
            .id("library-loading-placeholders")
            .debug_selector(|| "library-loading-placeholders".into())
            .flex()
            .flex_col()
            .min_h_0()
            .overflow_hidden()
            .children((0..6).map(|_| {
                div()
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap_2()
                    .w_full()
                    .h(ROW_HEIGHT)
                    .px_3()
                    .child(
                        div()
                            .w(gpui::relative(0.4))
                            .h(rems(0.625))
                            .rounded_full()
                            .bg(muted),
                    )
                    .child(
                        div()
                            .w(gpui::relative(0.65))
                            .h(rems(0.5))
                            .rounded_full()
                            .bg(muted),
                    )
            }))
    }
}

fn compact_rows(window: &Window) -> bool {
    window.viewport_size().width < window.rem_size() * WIDE_ROW_MIN_WIDTH.0
}

fn day_height(row: usize) -> gpui::Rems {
    if row == 0 {
        FIRST_DAY_HEIGHT
    } else {
        DAY_HEIGHT
    }
}

fn meeting_height(compact: bool, searching: bool) -> gpui::Rems {
    let height = if compact {
        COMPACT_ROW_HEIGHT
    } else {
        ROW_HEIGHT
    };
    if searching {
        height + MATCH_EXTRA_HEIGHT
    } else {
        height
    }
}

fn row_flag(hit: &MeetingHit, locale: Locale) -> Option<(kit::FlagKind, String)> {
    use kit::FlagKind::{Attention, Failed, Pending};
    let words = |key| i18n::t_in(locale, key).to_owned();
    match hit.processing_status {
        ProcessingStatus::Queued => Some((Pending, words(Key::RecordSavingQueued))),
        ProcessingStatus::Analyzed => Some((Pending, words(Key::MeetingIdentifying))),
        ProcessingStatus::Provisional => Some((Pending, words(Key::MeetingDraftTranscript))),
        ProcessingStatus::Failed => Some((Failed, words(Key::RecordSavingCouldntTranscribe))),
        ProcessingStatus::Done => hit.row.unnamed_voice_count.filter(|n| *n > 0).map(|n| {
            (
                Attention,
                i18n::plural_in(locale, PluralKey::LibraryListSpeakersToCheck, n.into()),
            )
        }),
    }
}

pub(crate) fn waiting_phase_badge_and_status(
    row: &PendingRecordingRow,
    locale: crate::i18n::Locale,
) -> (kit::BadgeTone, String, Option<String>, bool) {
    use crate::i18n::{self, Key, PluralKey};

    match &row.phase {
        PendingPhase::Queued { tasks_ahead } => {
            let detail = match tasks_ahead {
                Some(0) => Some(i18n::t_in(locale, Key::ActivityQueuedNext).to_owned()),
                Some(n) => Some(i18n::plural_in(
                    locale,
                    PluralKey::ActivityQueuedAhead,
                    *n as u64,
                )),
                None => Some(i18n::t_in(locale, Key::ActivityDaemonWaitingToSave).to_owned()),
            };
            (
                kit::BadgeTone::Neutral,
                i18n::t_in(locale, Key::ActivityBadgeQueued).to_owned(),
                detail,
                false,
            )
        }
        PendingPhase::Transcribing => (
            kit::BadgeTone::Neutral,
            i18n::t_in(locale, Key::RecordSavingTranscribingEllipsis).to_owned(),
            None,
            false,
        ),
        PendingPhase::Retrying { cause, .. } => (
            kit::BadgeTone::Attention,
            i18n::t_in(locale, Key::RecordSavingRetryingEllipsis).to_owned(),
            cause.clone(),
            false,
        ),
        PendingPhase::LibraryBlocked { unknown } => (
            kit::BadgeTone::Attention,
            i18n::t_in(locale, Key::ActivityBadgeAttention).to_owned(),
            Some(crate::views::panel::library_blocked_text_in(*unknown, locale).to_owned()),
            true,
        ),
        PendingPhase::Failed { cause, .. } => (
            kit::BadgeTone::Failed,
            i18n::t_in(locale, Key::ActivityBadgeFailed).to_owned(),
            cause.clone(),
            true,
        ),
        PendingPhase::Discarding { blocked: true } => (
            kit::BadgeTone::Attention,
            i18n::t_in(locale, Key::ActivityBadgeAttention).to_owned(),
            None,
            true,
        ),
        PendingPhase::Discarding { blocked: false } => (
            kit::BadgeTone::Neutral,
            i18n::t_in(locale, Key::RecordSavingDiscardingEllipsis).to_owned(),
            None,
            false,
        ),
    }
}

impl LibraryView {
    fn waiting_section(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        use crate::i18n::{self, Key};

        let visible = self.visible_waiting(cx);
        if visible.is_empty() {
            return None;
        }
        let locale = i18n::locale(cx);
        let theme = cx.theme();
        let count_text = integer_in(locale, visible.len());
        let heading = i18n::t_in(locale, Key::LibraryWaitingHeading);
        let see_activity = i18n::t_in(locale, Key::LibraryWaitingSeeActivity);
        let controls_label = i18n::t_in(locale, Key::LibraryWaitingControls);
        let open_meeting_label = i18n::t_in(locale, Key::LibraryWaitingOpenMeeting);
        let stopped_early_label = i18n::t_in(locale, Key::LibraryWaitingStoppedEarly);
        let aria = i18n::t_in(locale, Key::LibraryWaitingAria);

        let mut list = kit::scroll_y("library-waiting-list")
            .flex()
            .flex_col()
            .max_h(rems(14.))
            .border_1()
            .border_color(theme.border)
            .rounded(kit::RADIUS_INSET)
            .bg(theme.background);

        for (index, row) in visible.iter().enumerate() {
            let warning = waiting_stop_warning(row).map(|key| i18n::t_in(locale, key));
            let (tone, phase_label, detail, needs_controls) =
                waiting_phase_badge_and_status(row, locale);
            let mut label_parts: Vec<&str> = vec![row.title.as_str()];
            if let Some(reason) = warning {
                label_parts.push(stopped_early_label);
                label_parts.push(reason);
            }
            label_parts.push(phase_label.as_str());
            if let Some(detail) = detail.as_deref() {
                label_parts.push(detail);
            }
            let row_label = label_parts.join(", ");
            let session_id = row.session_id.clone();
            let selector_session = session_id.clone();
            let time_text = row
                .display_time
                .map(|t| crate::ui::format::local_time_in(locale, &t));
            let meeting_id = row.meeting_id.clone();
            let show_controls = warning.is_some() || (needs_controls && row.actions_authorized);

            let item = div()
                .id(SharedString::from(format!("library-waiting-{session_id}")))
                .debug_selector(move || format!("library-waiting-{selector_session}"))
                .role(Role::Group)
                .aria_label(row_label)
                .when(index > 0, |el| el.border_t_1().border_color(theme.border))
                .px(kit::SPACE_4)
                .py(kit::SPACE_2)
                .flex()
                .items_center()
                .justify_between()
                .gap(kit::SPACE_3)
                .when_some(warning, |el, reason| el.tooltip(kit::title_tooltip(reason)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(kit::SPACE_2)
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_role(TextRole::Body)
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(row.title.clone()),
                                )
                                .child(kit::badge(tone, phase_label, cx))
                                .when_some(time_text, |el, text| {
                                    el.child(
                                        tabular(div())
                                            .text_role(TextRole::Caption)
                                            .text_color(theme.muted_foreground)
                                            .child(text),
                                    )
                                }),
                        )
                        .when_some(warning, |col, reason| {
                            col.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(kit::SPACE_2)
                                    .text_role(TextRole::Caption)
                                    .text_color(theme.muted_foreground)
                                    .child(kit::glyph(
                                        kit::StatusKind::Attention.glyph_path(),
                                        theme.warning,
                                    ))
                                    .child(stopped_early_label)
                                    .child(reason),
                            )
                        })
                        .when_some(detail, |col, text| {
                            col.child(
                                div()
                                    .text_role(TextRole::Caption)
                                    .text_color(theme.muted_foreground)
                                    .child(text),
                            )
                        }),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(kit::SPACE_2)
                        .when_some(meeting_id, |actions, id| {
                            actions.child(
                                kit::button(
                                    SharedString::from(format!(
                                        "library-waiting-open-{session_id}"
                                    )),
                                    open_meeting_label,
                                    true,
                                    cx,
                                    move |this: &mut Self, _, cx| {
                                        this.state
                                            .update(cx, |s, cx| s.open_meeting(id.clone(), cx));
                                    },
                                )
                                .small()
                                .outline(),
                            )
                        })
                        .when(show_controls, |actions| {
                            actions.child(
                                kit::button(
                                    SharedString::from(format!(
                                        "library-waiting-controls-{session_id}"
                                    )),
                                    controls_label,
                                    true,
                                    cx,
                                    |_, window, cx| {
                                        window.dispatch_action(
                                            Box::new(crate::menu::ShowRecordingControls),
                                            cx,
                                        );
                                    },
                                )
                                .small()
                                .outline(),
                            )
                        }),
                );
            list = list.child(item);
        }

        Some(
            div()
                .id("library-waiting")
                .debug_selector(|| "library-waiting".into())
                .role(Role::Group)
                .aria_label(aria)
                .flex()
                .flex_col()
                .gap(kit::SPACE_1)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(kit::SPACE_2)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(kit::SPACE_2)
                                .child(
                                    text_line("library-waiting-heading", Role::Heading, heading)
                                        .aria_level(2)
                                        .text_role(TextRole::Label)
                                        .font_weight(FontWeight::SEMIBOLD),
                                )
                                .child(
                                    tabular(div())
                                        .text_role(TextRole::Caption)
                                        .text_color(theme.muted_foreground)
                                        .child(count_text),
                                ),
                        )
                        .child(
                            kit::button(
                                "library-waiting-see-activity",
                                see_activity,
                                true,
                                cx,
                                |this: &mut Self, _, cx| {
                                    this.state.update(cx, |s, cx| {
                                        s.navigate(crate::state::Route::Activity, cx)
                                    });
                                },
                            )
                            .track_focus(&self.waiting_focus)
                            .debug_selector(|| "library-waiting-see-activity".into())
                            .small()
                            .ghost(),
                        ),
                )
                .child(list),
        )
    }
}

impl Render for LibraryView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.measure_rows(window, cx);
        self.restore_pending_scroll(cx);
        // While a new search loads, the rows are still the last one's.
        let search = self.state.read(cx).search();
        if search.lists_current_query() {
            self.drawn = Some((search.query().clone(), self.list_position(cx)));
        }
        let locale = i18n::locale(cx);
        let (
            error,
            transcript_error,
            empty,
            loading,
            more,
            page_failed,
            index_missing,
            searching_transcripts,
        ) = {
            let search = self.state.read(cx).search();
            let count = search.results().len();
            (
                search.error().cloned(),
                search.transcript_error().cloned(),
                count == 0
                    && !search.has_more()
                    && matches!(search.loading(), None | Some(Load::Refresh)),
                search.loading(),
                search.has_more(),
                search.page_failed(),
                search.index_missing(),
                search.searching_transcripts(),
            )
        };
        // The input entity changes on each key. The list only depends on the
        // query submitted by the debounce and on immediate filter choices.
        let filtering =
            self.state.read(cx).search().query().text.is_some() || self.filters.is_filtering();
        let empty_library = self.empty_library(cx);
        let toolbar = (!self.embedded).then(|| self.toolbar_controls(true, empty_library, cx));
        let imports = self.import_rows(cx);
        let waiting_section = self.waiting_section(cx);
        let has_waiting = waiting_section.is_some();
        let has_list_rows = !self.rows.is_empty();
        let needs_repair = error
            .as_ref()
            .is_some_and(|error| error.code == "index_repair");
        let body: Option<AnyElement> =
            if error.is_none() && empty && self.now.is_none() && !has_waiting && !index_missing {
                Some(
                    kit::scroll_y("library-empty-scroll")
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .child(self.empty_state(filtering, transcript_error.is_some(), cx))
                        .into_any_element(),
                )
            } else if self.show_loading && self.now.is_none() && !has_waiting {
                Some(self.initial_placeholders(cx).into_any_element())
            } else if !has_list_rows && (has_waiting || more) {
                // Filtered transcript pages can leave a cursor without a
                // single visible row to trigger virtual-list paging.
                (more && error.is_none() && transcript_error.is_none()).then(|| {
                    div()
                        .flex()
                        .justify_center()
                        .py(kit::SPACE_2)
                        .child(
                            kit::button(
                                "library-waiting-load-more",
                                i18n::t_in(locale, Key::LibraryWaitingLoadMore),
                                loading.is_none(),
                                cx,
                                |this: &mut Self, _, cx| this.load_more(cx),
                            )
                            .small()
                            .outline(),
                        )
                        .into_any_element()
                })
            } else {
                // The list box is one Tab stop; arrow keys move its selection.
                Some(kit::focus_target(self.meeting_list(cx)).into_any_element())
            };
        let displayed_count = self
            .set_size
            .saturating_sub(usize::from(self.now.is_some()));
        let summary_words = if filtering && (self.show_loading || displayed_count > 0) {
            let mut words = summary_in(displayed_count, loading, more, locale);
            if searching_transcripts && loading != Some(Load::Search) {
                words = i18n::fmt_in(
                    locale,
                    Key::LibraryListSearchingTranscripts,
                    &[("summary", &words)],
                );
            }
            Some(words)
        } else if self.show_loading {
            Some(i18n::t_in(locale, Key::LibraryListLoading).into())
        } else if displayed_count > 0 {
            Some(if more {
                i18n::fmt_in(
                    locale,
                    Key::LibraryListMoreMeetings,
                    &[("count", &integer_in(locale, displayed_count))],
                )
            } else {
                i18n::plural_in(
                    locale,
                    PluralKey::LibraryListMeetingCount,
                    displayed_count as u64,
                )
            })
        } else {
            None
        };
        let narrow = window.viewport_size().width < window.rem_size() * INLINE_FILTERS_MIN_WIDTH.0;
        // At large text, keep the filters above the focused list even when
        // the shell has a tray notice or a row of filter chips is present.
        let tokens = self.filter_tokens(cx);
        let compact = self.embedded && compact_rows(window);
        let row_gap = if compact { kit::SPACE_1 } else { kit::SPACE_2 };
        let empty_header = (self.embedded && empty_library).then(|| {
            div()
                .flex()
                .justify_end()
                .child(self.import_split_button(false, cx))
        });
        let summarize_missing =
            (self.filters.has_summary == Some(false) && displayed_count > 0 && !self.show_loading)
                .then(|| {
                    kit::focus_target(
                        kit::design_button(
                            "library-summarize-missing",
                            i18n::t_in(locale, Key::LibrarySummarizeMissing),
                            kit::ActionStyle {
                                size: kit::ActionSize::Small,
                                ..Default::default()
                            },
                            cx,
                            |this: &mut Self, _, cx| {
                                this.state.update(cx, |_, cx| {
                                    cx.emit(crate::state::AppEvent::OpenSummarySettings(
                                        crate::state::SummarySettingsSection::BulkSummaries,
                                    ))
                                });
                            },
                        )
                        .debug_selector(|| "library-summarize-missing".into())
                        .tooltip(i18n::t_in(locale, Key::LibrarySummarizeMissingTooltip)),
                    )
                });
        let header = (!empty_library).then(|| {
            let embedded_controls = self.embedded.then(|| {
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .ml_auto()
                    .when(!narrow, |row| row.child(self.search_control(false, cx)))
                    .child(self.import_split_button(compact, cx))
            });
            div()
                .id("library-list-header")
                .role(Role::Group)
                .aria_label(i18n::t_in(locale, Key::LibraryListControlsAria))
                .flex()
                .flex_col()
                .gap(row_gap)
                .child(self.filter_bar(narrow, compact, cx).gap_y(row_gap))
                .children(tokens.map(|tokens| {
                    kit::ScrollArea::from_div(tokens).max_h(window.viewport_size().height * 0.18)
                }))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(row_gap)
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(kit::SPACE_2)
                                .min_w_0()
                                .children(summary_words.map(|words| {
                                    text_line("library-summary", Role::Status, words)
                                        .text_role(TextRole::Label)
                                        .font_weight(FontWeight::SEMIBOLD)
                                }))
                                .children(summarize_missing),
                        )
                        .children(embedded_controls),
                )
        });
        let row_menu = self.row_menu.as_ref().map(|open| open.render());
        // The list takes the room the page leaves. At large text in a short
        // window the page scrolls instead of pushing its controls off it.
        kit::scroll_y("library")
            .role(Role::Main)
            .aria_label(i18n::t_in(
                locale,
                if self.embedded {
                    Key::NavMeetings
                } else {
                    Key::LibraryListTitle
                },
            ))
            .track_focus(&self.view_focus)
            // A click on blank space keeps focus where it is (the list or
            // a field) instead of moving it to the root; children that take
            // focus on a click have done so before this runs.
            .on_any_mouse_down(|_, window, _| window.prevent_default())
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && this.row_menu_lookup.take().is_some() {
                    cx.stop_propagation();
                }
            }))
            .on_action(cx.listener(|this, _: &ImportRecordings, _, cx| this.choose_recordings(cx)))
            .on_action(cx.listener(|this, _: &ImportFolder, _, cx| this.choose_folder(cx)))
            .flex()
            .flex_col()
            .flex_1()
            .size_full()
            .gap(row_gap)
            .p(if self.embedded && !narrow {
                kit::DESK_PADDING
            } else {
                kit::SPACE_4
            })
            .when(!self.embedded, |el| {
                el.child(title(
                    "library-title",
                    i18n::t_in(locale, Key::LibraryListTitle),
                ))
            })
            .children(toolbar)
            .children(empty_header)
            .children(header)
            .children(self.state.read(cx).meeting_deletion(locale).map(
                |(text, attention, details, folder)| {
                    kit::status_line(
                        "library-deleted-meeting",
                        if attention {
                            kit::StatusKind::Attention
                        } else {
                            kit::StatusKind::Done
                        },
                        text,
                        cx,
                    )
                    .when_some(folder, |status, folder| {
                        status.child(crate::views::removal_result::show_folder(
                            "library-deletion-show-folder",
                            folder.to_path_buf(),
                            cx,
                        ))
                    })
                    .when_some(details, |status, details| {
                        status.child(crate::views::removal_result::copy_details(
                            "library-deletion-copy",
                            details.to_owned(),
                            cx,
                        ))
                    })
                },
            ))
            .children(imports.map(|imports| imports.flex_none()))
            .when(!self.embedded && (index_missing || needs_repair), |el| {
                el.child(self.index_attention(index_missing, cx))
            })
            .when_some(
                self.index_repair.as_ref().filter(|_| !self.embedded),
                |el, repair| {
                    let (kind, text) = repair.status(locale);
                    el.child(kit::status_line("library-index-status", kind, text, cx))
                },
            )
            .children(
                (!self.embedded)
                    .then(|| self.index_rebuilt_announcement(window, cx))
                    .flatten(),
            )
            .when_some(
                error.as_ref().filter(|_| !page_failed && !needs_repair),
                |el, error| {
                    el.child(kit::retry_line_with_id(
                        "library-search-error",
                        "library-search-retry",
                        search_failure_in(locale, &sentence(&error.user_text_in(locale))),
                        cx,
                        |this, window, cx| {
                            this.retry_search(cx);
                            this.focus_search(window, cx);
                        },
                    ))
                },
            )
            .when_some(transcript_error, |el, transcript_error| {
                // Metadata results are usable even if the transcript page failed.
                el.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(kit::CONTROL_GAP)
                        .child(kit::status_line(
                            "library-transcript-error",
                            kit::StatusKind::Attention,
                            transcript_error_message(
                                locale,
                                &transcript_error.user_text_in(locale),
                                transcript_error.retry_more,
                            ),
                            cx,
                        ))
                        .child(
                            kit::button(
                                "library-transcript-retry",
                                i18n::t(Key::CommonTryAgain, cx),
                                true,
                                cx,
                                |this: &mut Self, _, cx| this.retry_transcripts(cx),
                            )
                            .debug_selector(|| "library-transcript-retry".into())
                            .small()
                            .ghost()
                            .accessibility_label(i18n::t(Key::CommonTryAgain, cx)),
                        ),
                )
            })
            .children(waiting_section.map(|section| section.flex_none()))
            .children(body)
            .when_some(
                error.filter(|_| page_failed && !needs_repair && loading != Some(Load::More)),
                |el, error| {
                    el.child(kit::retry_line_with_id(
                        "library-page-error",
                        "library-page-retry",
                        failure_text(
                            i18n::t_in(locale, Key::LibrarySearchMore),
                            &error.user_text_in(locale),
                            "",
                        ),
                        cx,
                        |this, window, cx| {
                            this.load_more(cx);
                            this.focus_list(window, cx);
                        },
                    ))
                },
            )
            .when(loading == Some(Load::More), |el| {
                el.child(
                    text_line(
                        "library-page-loading",
                        Role::Status,
                        i18n::t_in(locale, Key::LibraryListLoadingMore),
                    )
                    .text_role(TextRole::Caption),
                )
            })
            .children(row_menu)
    }
}
