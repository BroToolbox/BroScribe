//! A date field the person can name: a button that says what it holds and
//! opens a kit popover with a calendar (and, for a date and time, a time
//! field), with presets for common ranges.
//!
//! The toolkit's own date picker is a combo box with no accessible name
//! and no way to give it one: a screen reader met an unnamed Tab stop
//! (Actions' When filter, the import's Date, the Meetings custom range).
//! This field's button carries the name and the value ("Meeting date range,
//! any date"); its popover is a named dialog. The value and its events stay
//! close to the toolkit's picker, so a view swaps one for the other.
//!
//! The calendar is the kit's, drawn from the toolkit's calendar state (its
//! value, month and views). The toolkit's calendar sat in a bordered box
//! sized in pixels around days sized in rems, so at Largest the box's edge
//! crossed the grid; and its month buttons and days were boxes with no
//! role, which a screen reader never found (round 15, K5). Here every
//! control is a named button, the days one Tab stop the arrow keys move
//! (each read with its full date and state), and the calendar has no box
//! of its own: the popover is its frame.

use crate::i18n::{self, Key, t};
use crate::ui::format::{calendar_day_in, full_month, month_day_year, short_month, short_weekday};
use std::rc::Rc;

use chrono::{Datelike as _, Days, Local, Months, NaiveDate, NaiveDateTime, NaiveTime};
use gpui::base::{CalendarView, TimeSegment};
use gpui::component::button::ButtonVariants as _;
use gpui::component::calendar::{CalendarEvent, CalendarState, Date as CalendarDate};
use gpui::component::time_field::{HourCycle, TimeFieldEvent, TimeFieldState, TimePrecision};
use gpui::component::{ActiveTheme as _, Disableable as _, IconName};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Rems, Render, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, rems,
};
use jiff::civil;

use super::{
    Button, CONTROL_MD, KitPopover, RADIUS_CONTROL, RADIUS_SMALL, SPACE_1, SPACE_2, SPACE_HALF,
};
use crate::ui::type_scale::{TextRole, TextRoleExt as _, tabular};

/// A day's square, and the gap between days.
const DAY: Rems = CONTROL_MD;
const DAY_GAP: Rems = SPACE_HALF;
/// The calendar's width: seven days and the six gaps between them, in
/// rems, so it grows with the text and its header spans the grid at every
/// size.
const CALENDAR_WIDTH: Rems = rems(7. * DAY.0 + 6. * DAY_GAP.0);

fn month_name(month: u32, cx: &App) -> &'static str {
    full_month(i18n::locale(cx), month.clamp(1, 12) as usize - 1)
}

/// Stable element IDs are shared across locales. The visible month and
/// year labels can change without losing the control's identity.
enum CalendarPart {
    Step(bool),
    Toggle(CalendarView),
    Month(u32),
    Year(i32),
    Time,
    Popover,
}

impl CalendarPart {
    fn id(self, field: &str) -> SharedString {
        match self {
            Self::Step(true) => format!("{field}-next"),
            Self::Step(false) => format!("{field}-previous"),
            Self::Toggle(CalendarView::Month) => format!("{field}-month"),
            Self::Toggle(_) => format!("{field}-year"),
            Self::Month(month) => format!("{field}-month-{month}"),
            Self::Year(year) => format!("{field}-year-{year}"),
            Self::Time => format!("{field}-time"),
            Self::Popover => format!("{field}-popover"),
        }
        .into()
    }
}

/// The field's value changed (a day or a complete range was chosen, a
/// preset, the time, or Clear).
pub(crate) enum DateFieldEvent {
    Change,
}

/// Presets for a range field, worked out from today.
pub(crate) type Presets = Rc<dyn Fn(NaiveDate) -> Vec<(SharedString, NaiveDate, NaiveDate)>>;

// Keep the app's calendar dates independent of GPUI's civil time types.
// Only the widget can hold a half-picked range.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DateSelection {
    Single(Option<NaiveDate>),
    Range(Option<(NaiveDate, NaiveDate)>),
}

impl DateSelection {
    pub(crate) fn start(self) -> Option<NaiveDate> {
        match self {
            Self::Single(day) => day,
            Self::Range(range) => range.map(|(start, _)| start),
        }
    }

    fn calendar_value(self) -> CalendarDate {
        match self {
            Self::Single(day) => CalendarDate::Single(day.and_then(civil_day)),
            Self::Range(range) => {
                match range.and_then(|(start, end)| civil_day(start).zip(civil_day(end))) {
                    Some((start, end)) => CalendarDate::Range(Some(start), Some(end)),
                    None => CalendarDate::Range(None, None),
                }
            }
        }
    }
}

// Chrono supports a wider range of years. Keep an out-of-range value in
// the applied selection without wrapping its year or preselecting another day.
fn civil_day(day: NaiveDate) -> Option<civil::Date> {
    civil::Date::new(
        day.year().try_into().ok()?,
        day.month() as i8,
        day.day() as i8,
    )
    .ok()
}

fn local_day(day: civil::Date) -> NaiveDate {
    NaiveDate::from_ymd_opt(day.year().into(), day.month() as u32, day.day() as u32)
        .expect("every Jiff date fits in Chrono")
}

fn local_time(time: civil::Time) -> NaiveTime {
    NaiveTime::from_hms_nano_opt(
        time.hour() as u32,
        time.minute() as u32,
        time.second() as u32,
        time.subsec_nanosecond() as u32,
    )
    .expect("every Jiff time fits in Chrono")
}

pub(crate) struct DateField {
    id: SharedString,
    /// The accessible name: what the field is for.
    name: SharedString,
    /// Shown, and spoken after the name, while the field is empty.
    placeholder: SharedString,
    range: bool,
    presets: Option<Presets>,
    calendar: Entity<CalendarState>,
    /// The value in effect: the last complete choice, preset, Clear or
    /// value the view set. The calendar holds the edit under way, which a
    /// range has between its two clicks; the button, `date` and the view
    /// read this, and reopening the calendar starts from it, so a range
    /// left half chosen never shows or applies (round 15, R15C-2: the
    /// button read "not set" while the previous range still filtered).
    applied: DateSelection,
    /// Speak the placeholder while empty, where it says what an empty
    /// field means ("Use recording or file date"), not just "not set".
    speak_placeholder: bool,
    time: Option<Entity<TimeFieldState>>,
    opener: FocusHandle,
    popover: KitPopover,
    /// The days' one Tab stop, which the arrow keys move from day to day.
    days: FocusHandle,
    /// The day that holds it, once the keys or a press moved it; until
    /// then, the chosen day, else today, else the month's first.
    stop: Option<NaiveDate>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DateFieldEvent> for DateField {}

impl DateField {
    fn new(
        id: impl Into<SharedString>,
        name: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        range: bool,
        time: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let empty = if range {
            DateSelection::Range(None)
        } else {
            DateSelection::Single(None)
        };
        let calendar = cx.new(|cx| {
            let mut calendar = CalendarState::new(window, cx);
            calendar.set_date(empty.calendar_value(), window, cx);
            calendar
        });
        let time = time.then(|| {
            cx.new(|cx| {
                TimeFieldState::new(window, cx)
                    .precision(TimePrecision::Minute)
                    .hour_cycle(HourCycle::H23)
            })
        });
        let mut subscriptions = vec![cx.subscribe_in(
            &calendar,
            window,
            |this, _, event: &CalendarEvent, window, cx| {
                let CalendarEvent::Selected(date) = event;
                // A day, or a range once both ends are chosen; a field with
                // a time stays open for it.
                let selection = match *date {
                    CalendarDate::Single(Some(day)) => {
                        Some(DateSelection::Single(Some(local_day(day))))
                    }
                    CalendarDate::Range(Some(start), Some(end)) => Some(DateSelection::Range(
                        Some((local_day(start), local_day(end))),
                    )),
                    _ => None,
                };
                if let Some(selection) = selection {
                    this.applied = selection;
                    cx.emit(DateFieldEvent::Change);
                    if this.time.is_none() {
                        this.popover.dismiss(window, cx);
                    }
                }
                cx.notify();
            },
        )];
        if let Some(time) = &time {
            subscriptions.push(cx.subscribe(time, |_, _, _: &TimeFieldEvent, cx| {
                cx.emit(DateFieldEvent::Change);
                cx.notify();
            }));
        }
        let opener = cx.focus_handle();
        Self {
            id: id.into(),
            name: name.into(),
            placeholder: placeholder.into(),
            range,
            presets: None,
            calendar,
            applied: empty,
            speak_placeholder: false,
            time,
            popover: KitPopover::new(opener.clone(), cx).width(rems(20.)),
            opener,
            days: cx.focus_handle(),
            stop: None,
            _subscriptions: subscriptions,
        }
    }

    /// A field for a range of days.
    pub(crate) fn range(
        id: impl Into<SharedString>,
        name: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(id, name, placeholder, true, false, window, cx)
    }

    /// A field for a single day.
    pub(crate) fn single(
        id: impl Into<SharedString>,
        name: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(id, name, placeholder, false, false, window, cx)
    }

    /// A field for one day and a local time of day (to the minute).
    pub(crate) fn date_time(
        id: impl Into<SharedString>,
        name: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(id, name, placeholder, false, true, window, cx)
    }

    /// Keep the selection and keyboard focus across a language change.
    pub(crate) fn relabel(
        &mut self,
        name: &'static str,
        placeholder: &'static str,
        cx: &mut Context<Self>,
    ) {
        self.name = name.into();
        self.placeholder = placeholder.into();
        cx.notify();
    }

    pub(crate) fn relabel_range(
        &mut self,
        name: &'static str,
        placeholder: &'static str,
        presets: impl Fn(NaiveDate) -> Vec<(SharedString, NaiveDate, NaiveDate)> + 'static,
        cx: &mut Context<Self>,
    ) {
        self.presets = Some(Rc::new(presets));
        self.relabel(name, placeholder, cx);
    }

    /// Ranges offered above the calendar (a range field only).
    pub(crate) fn presets(
        mut self,
        presets: impl Fn(NaiveDate) -> Vec<(SharedString, NaiveDate, NaiveDate)> + 'static,
    ) -> Self {
        self.presets = Some(Rc::new(presets));
        self
    }

    /// Say the placeholder, not "not set", while the field is empty: for a
    /// placeholder that tells what an empty field does.
    pub(crate) fn speak_placeholder(mut self) -> Self {
        self.speak_placeholder = true;
        self
    }

    /// The day or range in effect (see `applied`).
    pub(crate) fn date(&self, _: &App) -> DateSelection {
        self.applied
    }

    /// The chosen day and time, for a field with a time.
    pub(crate) fn date_time_value(&self, cx: &App) -> Option<NaiveDateTime> {
        let day = self.date(cx).start()?;
        let time = self
            .time
            .as_ref()
            .map_or(NaiveTime::MIN, |time| local_time(time.read(cx).time()));
        Some(day.and_time(time))
    }

    /// Set the day or range (no event, as the toolkit's picker).
    pub(crate) fn set_date(
        &mut self,
        date: DateSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.applied = date;
        self.calendar.update(cx, |calendar, cx| {
            calendar.set_date(date.calendar_value(), window, cx)
        });
        cx.notify();
    }

    /// Set the day and time of a field with a time (no event), as the
    /// person would pick them.
    pub(crate) fn set_date_time(
        &mut self,
        value: Option<NaiveDateTime>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_date(
            DateSelection::Single(value.map(|value| value.date())),
            window,
            cx,
        );
        if let (Some(time), Some(value)) = (&self.time, value) {
            use chrono::Timelike as _;
            let clock = civil::Time::new(
                value.hour() as i8,
                value.minute() as i8,
                value.second() as i8,
                value.nanosecond() as i32,
            )
            .unwrap();
            time.update(cx, |time, cx| time.set_time(clock, window, cx));
        }
    }

    /// Open the calendar, as the button does.
    pub(crate) fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.popover.is_open(cx) {
            self.toggle(window, cx);
        }
        cx.notify();
    }

    /// Close the calendar, and say whether it was open.
    pub(crate) fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let open = self.popover.is_open(cx);
        self.popover.dismiss(window, cx);
        open
    }

    /// Open or close the calendar. It opens on the chosen day's month (or
    /// this month), its days, and the chosen day (or today) as their stop.
    fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.popover.is_open(cx) {
            self.stop = None;
            let applied = self.applied.calendar_value();
            self.calendar.update(cx, |calendar, cx| {
                // An edit left unfinished (one end of a range) is dropped.
                calendar.set_date(applied, window, cx);
                let shown = applied.start().unwrap_or_else(|| calendar.today());
                calendar.select_year(shown.year().into());
                calendar.select_month(shown.month() as u8);
                calendar.set_view(CalendarView::Day);
                cx.notify();
            });
        }
        self.popover.toggle(window, cx);
        if !self.range && self.time.is_none() && self.popover.is_open(cx) {
            self.days.focus(window, cx);
        }
        cx.notify();
    }

    /// The day that holds the days' Tab stop, in the month shown.
    fn stop_day(&self, cx: &App) -> NaiveDate {
        let calendar = self.calendar.read(cx);
        let first = NaiveDate::from_ymd_opt(
            calendar.current_year(),
            u32::from(calendar.current_month()),
            1,
        )
        .unwrap_or_else(|| local_day(calendar.today()));
        let shown = |day: &NaiveDate| day.year() == first.year() && day.month() == first.month();
        self.stop
            .into_iter()
            .chain(calendar.date().start().map(local_day))
            .chain(calendar.date().end().map(local_day))
            .chain([local_day(calendar.today())])
            .find(shown)
            .unwrap_or(first)
    }

    /// Move the days' stop (and focus) to `day`, showing its month.
    fn move_to(&mut self, day: NaiveDate, window: &mut Window, cx: &mut Context<Self>) {
        self.stop = Some(day);
        self.calendar.update(cx, |calendar, cx| {
            if (calendar.current_year(), u32::from(calendar.current_month()))
                != (day.year(), day.month())
            {
                calendar.select_year(day.year());
                calendar.select_month(day.month() as u8);
            }
            cx.notify();
        });
        self.days.focus(window, cx);
        cx.notify();
    }

    /// The arrow keys move a day or a week, Home and End to the week's
    /// ends, Page Up and Page Down a month (with Shift, a year).
    fn day_keys(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
            return;
        }
        let day = self.stop_day(cx);
        let back = day.weekday().num_days_from_sunday();
        let next = match (event.keystroke.key.as_str(), modifiers.shift) {
            ("left", false) => day.checked_sub_days(Days::new(1)),
            ("right", false) => day.checked_add_days(Days::new(1)),
            ("up", false) => day.checked_sub_days(Days::new(7)),
            ("down", false) => day.checked_add_days(Days::new(7)),
            ("home", false) => day.checked_sub_days(Days::new(u64::from(back))),
            ("end", false) => day.checked_add_days(Days::new(u64::from(6 - back))),
            ("pageup", false) => day.checked_sub_months(Months::new(1)),
            ("pagedown", false) => day.checked_add_months(Months::new(1)),
            ("pageup", true) => day.checked_sub_months(Months::new(12)),
            ("pagedown", true) => day.checked_add_months(Months::new(12)),
            _ => return,
        };
        if let Some(next) = next.filter(|day| civil_day(*day).is_some()) {
            self.move_to(next, window, cx);
        }
        cx.stop_propagation();
    }

    /// Choose `day`, as a press or Enter on it does.
    fn choose_day(&mut self, day: civil::Date, window: &mut Window, cx: &mut Context<Self>) {
        self.stop = Some(local_day(day));
        self.days.focus(window, cx);
        self.calendar
            .update(cx, |calendar, cx| calendar.activate_date(day, cx));
        cx.notify();
    }

    /// Show the days of the month (or year) the person picked, with the
    /// days' stop holding focus.
    fn show_days(
        &mut self,
        pick: impl FnOnce(&mut CalendarState),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.stop = None;
        self.calendar.update(cx, |calendar, cx| {
            pick(calendar);
            calendar.set_view(CalendarView::Day);
            cx.notify();
        });
        self.days.focus(window, cx);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn is_open(&self, cx: &App) -> bool {
        self.popover.is_open(cx)
    }

    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let empty = if self.range {
            DateSelection::Range(None)
        } else {
            DateSelection::Single(None)
        };
        self.set_date(empty, window, cx);
        cx.emit(DateFieldEvent::Change);
        self.popover.dismiss(window, cx);
    }

    fn choose_range(
        &mut self,
        start: NaiveDate,
        end: NaiveDate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_date(DateSelection::Range(Some((start, end))), window, cx);
        cx.emit(DateFieldEvent::Change);
        self.popover.dismiss(window, cx);
    }

    /// Keep a range compact on the button. The spoken value names both months.
    pub(crate) fn shown_label(&self, cx: &App) -> SharedString {
        let locale = i18n::locale(cx);
        match self.applied {
            DateSelection::Single(Some(_)) if self.time.is_some() => self
                .date_time_value(cx)
                .map(|value| crate::ui::format::calendar_date_time_in(locale, value).into()),
            DateSelection::Single(Some(day)) => Some(month_day_year(locale, day).into()),
            DateSelection::Range(Some((start, end))) => {
                let format_day = |day: NaiveDate| match locale {
                    i18n::Locale::EnUs => day.format("%m/%d/%Y"),
                    i18n::Locale::PtBr | i18n::Locale::FrFr => day.format("%d/%m/%Y"),
                };
                Some(format!("{} - {}", format_day(start), format_day(end)).into())
            }
            DateSelection::Single(None) | DateSelection::Range(None) => None,
        }
        .unwrap_or_else(|| self.placeholder.clone())
    }
}

impl DateField {
    /// The calendar: previous, month, year and next over the days, the
    /// months or the years. It is as wide as seven days, so the header
    /// spans the grid; the popover around it is its only frame.
    fn render_calendar(&self, cx: &mut Context<Self>) -> AnyElement {
        let id = self.id.clone();
        let state = self.calendar.read(cx);
        let view = state.view();
        let year = state.current_year();
        let month = u32::from(state.current_month());
        let (previous, next) = match view {
            CalendarView::Day => (
                (
                    t(Key::CalendarPreviousMonth, cx),
                    (year, month) != (i32::from(civil::Date::MIN.year()), 1),
                ),
                (
                    t(Key::CalendarNextMonth, cx),
                    (year, month) != (i32::from(civil::Date::MAX.year()), 12),
                ),
            ),
            CalendarView::Month => (
                (t(Key::CalendarPreviousMonth, cx), false),
                (t(Key::CalendarNextMonth, cx), false),
            ),
            CalendarView::Year => (
                (t(Key::CalendarEarlierYears, cx), state.has_prev_year_page()),
                (t(Key::CalendarLaterYears, cx), state.has_next_year_page()),
            ),
        };
        let step = |(label, enabled): (&'static str, bool), forward: bool| {
            Button::new(CalendarPart::Step(forward).id(&id))
                .icon(if forward {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronLeft
                })
                .accessibility_label(label)
                .ghost()
                .disabled(!enabled)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.calendar.update(cx, |calendar, cx| {
                        match (calendar.view(), forward) {
                            (CalendarView::Year, false) => {
                                calendar.prev_year_page();
                            }
                            (CalendarView::Year, true) => {
                                calendar.next_year_page();
                            }
                            (_, false) => calendar.prev_month(),
                            (_, true) => calendar.next_month(),
                        }
                        cx.notify();
                    });
                    this.stop = None;
                    cx.notify();
                }))
        };
        let toggle = |kind: CalendarView, label: SharedString, spoken: String| {
            Button::new(CalendarPart::Toggle(kind).id(&id))
                .label(label)
                .accessibility_label(spoken)
                .ghost()
                .px(SPACE_1)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.calendar.update(cx, |calendar, cx| {
                        let shown = if calendar.view() == kind {
                            CalendarView::Day
                        } else {
                            kind
                        };
                        if shown == CalendarView::Year {
                            let year = calendar.current_year();
                            while calendar
                                .years_on_page()
                                .first()
                                .is_some_and(|first| year < *first)
                                && calendar.prev_year_page()
                            {}
                            while calendar
                                .years_on_page()
                                .last()
                                .is_some_and(|last| year > *last)
                                && calendar.next_year_page()
                            {}
                        }
                        calendar.set_view(shown);
                        cx.notify();
                    });
                    this.stop = None;
                    cx.notify();
                }))
        };
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(SPACE_1)
            .child(step(previous, false))
            .child(
                div()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .child(toggle(
                        CalendarView::Month,
                        month_name(month, cx).into(),
                        i18n::fmt(
                            Key::CalendarChooseMonth,
                            &[("month", month_name(month, cx))],
                            cx,
                        ),
                    ))
                    .child(toggle(
                        CalendarView::Year,
                        year.to_string().into(),
                        i18n::fmt(Key::CalendarChooseYear, &[("year", &year.to_string())], cx),
                    )),
            )
            .child(step(next, true));
        let body = match view {
            CalendarView::Day => self.render_days(cx),
            CalendarView::Month => {
                let months = (1..=12u32).map(|choice| {
                    let shown = choice == month;
                    let name = month_name(choice, cx);
                    self.pick(
                        CalendarPart::Month(choice).id(&id),
                        short_month(i18n::locale(cx), choice as usize - 1),
                        if shown {
                            i18n::fmt(Key::CalendarShown, &[("choice", name)], cx)
                        } else {
                            name.to_owned()
                        },
                        shown,
                        cx,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.show_days(|calendar| calendar.select_month(choice as u8), window, cx);
                    }))
                });
                div()
                    .grid()
                    .grid_cols(3)
                    .gap(DAY_GAP)
                    .children(months)
                    .into_any_element()
            }
            CalendarView::Year => {
                let years = state.years_on_page().to_vec().into_iter().map(|choice| {
                    let shown = choice == year;
                    self.pick(
                        CalendarPart::Year(choice).id(&id),
                        &choice.to_string(),
                        if shown {
                            i18n::fmt(Key::CalendarShown, &[("choice", &choice.to_string())], cx)
                        } else {
                            choice.to_string()
                        },
                        shown,
                        cx,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.show_days(|calendar| calendar.select_year(choice), window, cx);
                    }))
                });
                div()
                    .grid()
                    .grid_cols(4)
                    .gap(DAY_GAP)
                    .children(years)
                    .into_any_element()
            }
        };
        div()
            .flex()
            .flex_col()
            .gap(SPACE_2)
            .self_start()
            .w(CALENDAR_WIDTH)
            .child(header)
            .child(body)
            .into_any_element()
    }

    /// A month or a year to show, the one shown marked as chosen.
    fn pick(&self, id: SharedString, label: &str, spoken: String, shown: bool, cx: &App) -> Button {
        let theme = cx.theme();
        Button::new(id)
            .label(SharedString::from(label.to_owned()))
            .accessibility_label(spoken)
            .ghost()
            .text_role(TextRole::Body)
            .when(shown, |button| {
                button
                    .bg(theme.primary)
                    .text_color(theme.primary_foreground)
            })
    }

    /// The month's days, one Tab stop (see [`Self::day_keys`]), each read
    /// with its full date and what it is: today, chosen, the start or end
    /// of the range, or in it.
    fn render_days(&self, cx: &mut Context<Self>) -> AnyElement {
        let id = self.id.clone();
        let state = self.calendar.read(cx);
        let theme = cx.theme();
        let colours = super::brand(cx);
        let date = state.date();
        let today = state.today();
        let month = u32::from(state.current_month());
        let stop = civil_day(self.stop_day(cx));
        let range = matches!(date, CalendarDate::Range(..));
        let locale = i18n::locale(cx);
        let weekdays = div().flex().gap(DAY_GAP).children((0..7).map(|offset| {
            let weekday = short_weekday(
                locale,
                chrono::Weekday::try_from((offset + 6u8) % 7).unwrap(),
            )
            .chars()
            // Portuguese needs the third letter in seg/sex and qua/qui.
            .take(if locale == i18n::Locale::PtBr { 3 } else { 2 })
            .collect::<String>();
            div()
                .w(DAY)
                .flex()
                .justify_center()
                .text_role(TextRole::Caption)
                .text_color(theme.muted_foreground)
                .child(weekday)
        }));
        let weeks = state.days().into_iter().map(|week| {
            div()
                .flex()
                .gap(DAY_GAP)
                .children(week.into_iter().map(|day| {
                    let chosen = date.is_active(&day);
                    let between = date.is_in_range(&day) && !chosen;
                    let disabled = state
                        .disabled_matcher_ref()
                        .is_some_and(|matcher| matcher.matched(&day));
                    let mut words = vec![calendar_day_in(locale, local_day(day))];
                    if day == today {
                        words.push(t(Key::FormatTodayLower, cx).into());
                    }
                    let place = match (range, date.start() == Some(day), date.end() == Some(day)) {
                        (true, true, true) => Some(t(Key::CalendarStartEnd, cx)),
                        (true, true, false) => Some(t(Key::CalendarStart, cx)),
                        (true, false, true) => Some(t(Key::CalendarEnd, cx)),
                        (true, false, false) if between => Some(t(Key::CalendarBetween, cx)),
                        (false, _, _) if chosen => Some(t(Key::CalendarChosen, cx)),
                        _ => None,
                    };
                    words.extend(place.map(str::to_owned));
                    let button = Button::new(SharedString::from(format!("{id}-day-{day}")))
                        .label(SharedString::from(day.day().to_string()))
                        .accessibility_label(words.join(", "))
                        .ghost()
                        .size(DAY)
                        .p_0()
                        .rounded(RADIUS_CONTROL)
                        .text_role(TextRole::Body)
                        .tab_stop(Some(day) == stop)
                        .disabled(disabled)
                        .when(day.month() as u32 != month, |button| {
                            button.text_color(theme.muted_foreground)
                        })
                        .when(day == today && !chosen, |button| {
                            button.bg(theme.accent).text_color(theme.accent_foreground)
                        })
                        .when(between, |button| {
                            button
                                .bg(colours.selected)
                                .text_color(colours.selected_foreground)
                        })
                        .when(chosen, |button| {
                            button
                                .bg(theme.primary)
                                .text_color(theme.primary_foreground)
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.choose_day(day, window, cx);
                        }));
                    if Some(day) == stop {
                        button.track_focus(&self.days)
                    } else {
                        button
                    }
                }))
        });
        div()
            .id(SharedString::from(format!("{id}-days")))
            .role(Role::Group)
            .aria_label(format!(
                "{} {}",
                month_name(month, cx),
                state.current_year()
            ))
            .flex()
            .flex_col()
            .gap(DAY_GAP)
            .on_key_down(cx.listener(Self::day_keys))
            .child(weekdays)
            .children(weeks)
            .into_any_element()
    }

    /// Give the headless time field its own localized accessible name.
    fn render_time(&self, time: &Entity<TimeFieldState>, window: &Window, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let focus = time.read(cx).focus_handle(cx);
        let selection = theme.selection;
        let time_label = t(Key::CalendarTime, cx);
        let field = gpui::base::TimeField::new(CalendarPart::Time.id(&self.id), time)
            .flex()
            .items_center()
            .flex_none()
            .min_h(CONTROL_MD)
            .px(SPACE_1)
            .bg(theme.background)
            .text_color(theme.foreground)
            .border_1()
            .border_color(if focus.is_focused(window) {
                theme.ring
            } else {
                theme.input
            })
            .rounded(RADIUS_CONTROL)
            .text_role(TextRole::Body)
            .render_segment(move |segment, state, _, _| {
                segment
                    .px(SPACE_HALF)
                    .rounded(RADIUS_SMALL)
                    .when(state.is_selected(), |segment| segment.bg(selection))
                    .when(state.segment() == TimeSegment::Hour, |segment| {
                        segment.child(super::name_enclosing(Role::TimeInput, time_label))
                    })
                    .into_any_element()
            });
        // A reveal target in the popover's scroll area, as kit controls are.
        super::focus_target(super::focus_ring(&focus, tabular(field)).rounded(RADIUS_CONTROL))
            .into_any_element()
    }
}

impl Focusable for DateField {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.opener.clone()
    }
}

impl Render for DateField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let empty = if self.speak_placeholder {
            self.placeholder.as_ref()
        } else {
            t(Key::CalendarEmpty, cx)
        };
        let value = match self.applied {
            DateSelection::Single(Some(day)) => {
                let date = calendar_day_in(locale, day);
                if let Some(time) = &self.time {
                    let clock =
                        crate::ui::format::time_in(locale, &local_time(time.read(cx).time()));
                    i18n::fmt_in(
                        locale,
                        Key::FormatDateAtTime,
                        &[("date", &date), ("time", &clock)],
                    )
                } else {
                    date
                }
            }
            DateSelection::Range(Some((start, end))) => i18n::fmt(
                Key::CalendarRange,
                &[
                    ("start", &calendar_day_in(locale, start)),
                    ("end", &calendar_day_in(locale, end)),
                ],
                cx,
            ),
            _ => empty.to_owned(),
        };
        let spoken = format!("{}, {value}", self.name);
        let trigger = Button::new(SharedString::from(format!("{}-button", self.id)))
            .label(self.shown_label(cx))
            .accessibility_label(spoken)
            .icon(gpui::component::IconName::Calendar)
            .outline()
            .track_focus(&self.opener)
            .on_click(cx.listener(|this, _, window, cx| this.toggle(window, cx)));
        // A value in effect, or one end of a range chosen.
        let can_clear = self.applied.start().is_some() || self.calendar.read(cx).date().is_some();
        let open = self.popover.is_open(cx);
        let presets = open
            .then(|| {
                self.presets
                    .as_ref()
                    .map(|presets| presets(Local::now().date_naive()))
            })
            .flatten();
        let calendar = open.then(|| self.render_calendar(cx));
        let time = self
            .time
            .as_ref()
            .filter(|_| open)
            .map(|time| self.render_time(time, window, cx));
        let id = self.id.clone();
        let view = cx.entity().downgrade();
        let time_label = t(Key::CalendarTime, cx);
        let clear_label = t(Key::CalendarClear, cx);
        let content = move || {
            let mut content = super::stack().gap(SPACE_2);
            if let Some(presets) = presets {
                content = content.child(
                    div().flex().flex_wrap().gap(SPACE_2).children(
                        presets
                            .into_iter()
                            .enumerate()
                            .map(|(ix, (label, start, end))| {
                                let view = view.clone();
                                Button::new(SharedString::from(format!("{id}-preset-{ix}")))
                                    .label(label)
                                    .outline()
                                    .on_click(move |_, window, cx| {
                                        let _ = view.update(cx, |this, cx| {
                                            this.choose_range(start, end, window, cx)
                                        });
                                    })
                            }),
                    ),
                );
            }
            content = content.children(calendar);
            if let Some(time) = time {
                content = content.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(SPACE_2)
                        .child(crate::ui::text_line(
                            SharedString::from(format!("{id}-time-label")),
                            Role::Label,
                            time_label,
                        ))
                        .child(time),
                );
            }
            if can_clear {
                let view = view.clone();
                content = content.child(
                    Button::new(SharedString::from(format!("{id}-clear")))
                        .label(clear_label)
                        .outline()
                        .on_click(move |_, window, cx| {
                            let _ = view.update(cx, |this, cx| this.clear(window, cx));
                        }),
                );
            }
            content.into_any_element()
        };
        div().child(self.popover.render(
            CalendarPart::Popover.id(&self.id),
            trigger,
            self.name.clone(),
            content,
            window,
            cx,
        ))
    }
}

#[cfg(test)]
mod tests {
    use broscribe_core::config::ReadingSize;
    use chrono::{Datelike as _, Days, Local, Months, NaiveDate};
    use gpui::{
        AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _,
        VisualTestContext, Window, div,
    };

    use super::{DateField, DateSelection};
    use crate::ui::kit;

    #[test]
    fn calendar_preserves_leap_days_and_never_partially_applies_an_unrepresentable_range() {
        let leap = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        let day = DateSelection::Single(Some(leap)).calendar_value();
        assert_eq!(day.start().map(super::local_day), Some(leap));
        let range = DateSelection::Range(Some((leap, NaiveDate::MAX)));
        assert_eq!(
            range.calendar_value(),
            super::CalendarDate::Range(None, None)
        );
        assert_eq!(range.start(), Some(leap));
    }

    struct Probe {
        field: Entity<DateField>,
    }

    impl Render for Probe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().p(kit::SPACE_4).child(self.field.clone())
        }
    }

    /// The Actions When filter's field: a range with presets.
    fn range(cx: &mut gpui::TestAppContext) -> (Entity<Probe>, &mut VisualTestContext) {
        kit::root_window(cx, 1440., 900., |window, cx| {
            let field = cx.new(|cx| {
                DateField::range("probe-dates", "Meeting date range", "When", window, cx).presets(
                    |today| {
                        vec![
                            ("Today".into(), today, today),
                            ("Last 7 days".into(), today - Days::new(6), today),
                        ]
                    },
                )
            });
            cx.new(|_| Probe { field })
        })
    }

    /// The import's Date field: one day and a time.
    fn date_time(cx: &mut gpui::TestAppContext) -> (Entity<Probe>, &mut VisualTestContext) {
        kit::root_window(cx, 1440., 900., |window, cx| {
            let field =
                cx.new(|cx| DateField::date_time("probe-date", "Date", "Not set", window, cx));
            cx.new(|_| Probe { field })
        })
    }

    fn open(probe: &Entity<Probe>, visual: &mut VisualTestContext) {
        probe.update_in(visual, |probe, window, cx| {
            probe.field.update(cx, |field, cx| field.open(window, cx));
        });
        visual.run_until_parked();
        visual.update(|window, cx| window.draw(cx).clear(cx));
    }

    /// How a day is read: its weekday, day, month and year.
    fn day_name(date: NaiveDate) -> String {
        date.format("%A, %B %-d, %Y").to_string()
    }

    fn month_days(today: NaiveDate) -> Vec<NaiveDate> {
        let first = today.with_day(1).unwrap();
        let next = first + Months::new(1);
        first.iter_days().take_while(|day| *day < next).collect()
    }

    /// The focused element's accessible name.
    fn focused(visual: &mut VisualTestContext) -> String {
        visual.update(|window, _| {
            let tree: serde_json::Value =
                serde_json::from_str(&window.debug_a11y_tree_json().unwrap_or_default())
                    .unwrap_or_default();
            tree["gpui_focus"]
                .as_str()
                .and_then(|node| tree["nodes"][node]["aria"]["label"].as_str())
                .unwrap_or_default()
                .to_owned()
        })
    }

    fn press(visual: &mut VisualTestContext, key: &'static str) {
        let keystroke = gpui::Keystroke::parse(key).unwrap();
        visual.simulate_event(gpui::KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        visual.simulate_event(gpui::KeyUpEvent { keystroke });
        visual.run_until_parked();
        visual.update(|window, cx| window.draw(cx).clear(cx));
    }

    /// Round 15 (K5): the toolkit calendar sat in a bordered box whose
    /// width was in pixels (248) while its days were in rems, so at
    /// Largest the box's edge crossed the date grid. The calendar has no
    /// box of its own: its month header spans the grid exactly, edge to
    /// edge, and both lie inside the popover, at both sizes.
    #[gpui::test]
    fn r15_calendar_header_spans_its_grid_inside_the_popover(cx: &mut gpui::TestAppContext) {
        let (probe, visual) = range(cx);
        let today = Local::now().date_naive();
        for reading in [ReadingSize::Standard, ReadingSize::Largest] {
            kit::use_text_size(visual, reading);
            open(&probe, visual);
            let panel = visual
                .debug_bounds("kit-popover-panel")
                .expect("the calendar's popover is open");
            visual.update(|window, _| {
                let nodes = gpui::base::test_support::snapshots(window);
                let named = |name: &str| {
                    nodes
                        .iter()
                        .find(|node| node.label().is_some_and(|label| label.starts_with(name)))
                        .unwrap_or_else(|| panic!("{reading:?}: no control named {name:?}"))
                        .bounds()
                };
                let previous = named("Previous month");
                let next = named("Next month");
                let days: Vec<_> = month_days(today)
                    .into_iter()
                    .map(|day| named(&day_name(day)))
                    .collect();
                let left = days.iter().map(|day| day.left()).min().unwrap();
                let right = days.iter().map(|day| day.right()).max().unwrap();
                let near = |a: gpui::Pixels, b: gpui::Pixels| (a - b).abs() <= gpui::px(1.);
                assert!(
                    near(previous.left(), left),
                    "the previous month button must align with the left edge of the grid"
                );
                assert!(
                    near(next.right(), right),
                    "the next month button must align with the right edge of the grid"
                );
                for bounds in days.iter().chain([&previous, &next]) {
                    assert!(
                        panel.contains(&bounds.origin) && panel.contains(&bounds.bottom_right()),
                        "{reading:?}: {bounds:?} lies inside the popover {panel:?}"
                    );
                }
            });
            press(visual, "escape");
        }
    }

    /// Round 15 (K5): the calendar's month buttons and days were plain
    /// boxes with no role, so a screen reader found nothing in the
    /// popover but its presets. Every control is a named Tab stop (the
    /// days one stop, moved by the arrow keys and Page keys, each read
    /// with its full date), and the keyboard alone chooses a range.
    #[gpui::test]
    fn r15_calendar_controls_are_named_and_the_keyboard_chooses_a_range(
        cx: &mut gpui::TestAppContext,
    ) {
        let (probe, visual) = range(cx);
        let today = Local::now().date_naive();
        let month = today.format("%B").to_string();
        let year = today.format("%Y").to_string();
        for reading in [ReadingSize::Standard, ReadingSize::Largest] {
            kit::use_text_size(visual, reading);
            open(&probe, visual);
            kit::assert_tab_region(
                visual,
                &format!("Calendar at {reading:?}"),
                "probe-dates-popover-panel",
                &[
                    "Today",
                    "Previous month",
                    &format!("Choose month, {month}"),
                    &format!("Choose year, {year}"),
                    "Next month",
                    &day_name(today),
                ],
            );
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let days = tree
                    .nodes
                    .iter()
                    .filter(|node| node.role == "Button")
                    .filter(|node| {
                        month_days(today)
                            .iter()
                            .any(|day| node.name.starts_with(&day_name(*day)))
                    })
                    .count();
                assert_eq!(
                    days,
                    month_days(today).len(),
                    "{reading:?}: every day is a named button"
                );
                let grid = tree
                    .nodes
                    .iter()
                    .find(|node| {
                        node.role == "Group" && node.name == today.format("%B %Y").to_string()
                    })
                    .unwrap_or_else(|| {
                        panic!("{reading:?}: the days are a group named for their month")
                    });
                assert!(!grid.children.is_empty());
            });
            press(visual, "escape");
        }
        // The keyboard alone: the days are one stop that starts on today.
        open(&probe, visual);
        assert!(kit::tab_to(visual, &day_name(today)), "Tab reaches today");
        assert!(
            focused(visual).contains("today"),
            "today says so: {}",
            focused(visual)
        );
        press(visual, "down");
        let week_later = today + Days::new(7);
        assert!(
            focused(visual).starts_with(&day_name(week_later)),
            "Down moves a week: {}",
            focused(visual)
        );
        press(visual, "pageup");
        let month_earlier = week_later - Months::new(1);
        assert!(
            focused(visual).starts_with(&day_name(month_earlier)),
            "Page Up shows the same day a month earlier: {}",
            focused(visual)
        );
        press(visual, "enter");
        assert!(
            focused(visual).contains("start of range"),
            "{}",
            focused(visual)
        );
        press(visual, "right");
        press(visual, "enter");
        let chosen = probe.read_with(visual, |probe, cx| probe.field.read(cx).date(cx));
        assert_eq!(
            chosen,
            DateSelection::Range(Some((month_earlier, month_earlier + Days::new(1))))
        );
        assert!(
            !probe.read_with(visual, |probe, cx| probe.field.read(cx).is_open(cx)),
            "a complete range closes the calendar"
        );
    }

    #[gpui::test]
    fn range_button_relabels_both_dates_without_changing_the_filter(cx: &mut gpui::TestAppContext) {
        use crate::i18n::{self, Locale};

        let (probe, visual) = range(cx);
        let field = probe.read_with(visual, |probe, _| probe.field.clone());
        let dates = DateSelection::Range(Some((
            NaiveDate::from_ymd_opt(2025, 9, 23).unwrap(),
            NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
        )));
        visual.update(|window, cx| field.update(cx, |field, cx| field.set_date(dates, window, cx)));
        for (locale, shown, spoken) in [
            (
                Locale::EnUs,
                "09/23/2025 - 12/31/2026",
                "from Tuesday, September 23, 2025 to Thursday, December 31, 2026",
            ),
            (
                Locale::PtBr,
                "23/09/2025 - 31/12/2026",
                "de terça-feira, 23 de setembro de 2025 a quinta-feira, 31 de dezembro de 2026",
            ),
            (
                Locale::FrFr,
                "23/09/2025 - 31/12/2026",
                "du mardi 23 septembre 2025 au jeudi 31 décembre 2026",
            ),
        ] {
            visual.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(field.read(cx).date(cx), dates);
                assert_eq!(field.read(cx).shown_label(cx).as_ref(), shown);
                assert_eq!(
                    tree.nodes[tree.find("probe-dates-button")].name,
                    format!("Meeting date range, {spoken}")
                );
            });
        }
    }

    /// Round 15, council (R15C-2): with a range in effect, choosing one end
    /// of another and leaving made the button read "not set" while the
    /// first range still filtered. The button, the field's value and the
    /// calendar when it opens again all keep the range in effect; the half
    /// chosen one is dropped.
    #[gpui::test]
    fn r15_a_half_chosen_range_never_replaces_the_one_in_effect(cx: &mut gpui::TestAppContext) {
        let (probe, visual) = range(cx);
        let today = Local::now().date_naive();
        let week = DateSelection::Range(Some((today - Days::new(6), today)));
        let value = |visual: &mut VisualTestContext| {
            probe.read_with(visual, |probe, cx| probe.field.read(cx).date(cx))
        };
        let button = |visual: &mut VisualTestContext| {
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                tree.nodes[tree.find("probe-dates-button")].name.clone()
            })
        };
        open(&probe, visual);
        assert!(kit::tab_to(visual, "Last 7 days"));
        press(visual, "enter");
        assert_eq!(value(visual), week);
        let applied = button(visual);
        assert!(
            applied.contains(&day_name(today - Days::new(6))),
            "{applied}"
        );
        // Another range's first end, then away.
        open(&probe, visual);
        assert!(kit::tab_to(visual, &day_name(today - Days::new(6))));
        press(visual, "left");
        press(visual, "enter");
        assert!(
            focused(visual).contains("start of range"),
            "{}",
            focused(visual)
        );
        press(visual, "escape");
        assert!(!probe.read_with(visual, |probe, cx| probe.field.read(cx).is_open(cx)));
        assert_eq!(value(visual), week, "the range in effect stays");
        assert_eq!(button(visual), applied, "the button still names it");
        // Open again: the calendar shows the range in effect, not the half.
        open(&probe, visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let day = |date: NaiveDate| {
                tree.nodes
                    .iter()
                    .find(|node| node.role == "Button" && node.name.starts_with(&day_name(date)))
                    .map(|node| node.name.clone())
                    .unwrap_or_default()
            };
            assert!(day(today - Days::new(6)).contains("start of range"));
            assert!(!day(today - Days::new(7)).contains("range"));
        });
    }

    /// Round 15 (K5): the import's time editor had no accessible name; it
    /// is named for its label, and Tab reaches it with every other control
    /// of the popover at both sizes.
    #[gpui::test]
    fn r15_import_time_editor_is_named(cx: &mut gpui::TestAppContext) {
        let (probe, visual) = date_time(cx);
        for reading in [ReadingSize::Standard, ReadingSize::Largest] {
            kit::use_text_size(visual, reading);
            open(&probe, visual);
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let time = tree
                    .nodes
                    .iter()
                    .find(|node| node.role == "TimeInput")
                    .expect("the time editor");
                assert_eq!(time.name, "Time", "{reading:?}");
            });
            kit::assert_tab_region(
                visual,
                &format!("Date and time at {reading:?}"),
                "probe-date-popover-panel",
                &["Previous month", "Next month", "Time"],
            );
            press(visual, "escape");
        }
    }
    #[gpui::test]
    fn reopening_the_year_grid_shows_the_header_year(cx: &mut gpui::TestAppContext) {
        let (p, v) = range(cx);
        let y = Local::now().year();
        let year_button = format!("Choose year, {y}");
        open(&p, v);
        assert!(kit::tab_to(v, &year_button));
        press(v, "enter");
        assert!(kit::tab_to(v, "Later years"));
        press(v, "enter");
        press(v, "escape");
        open(&p, v);
        assert!(kit::tab_to(v, &year_button));
        press(v, "enter");
        let tree = v.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.nodes.iter().any(|n| n.name == format!("{y}, shown")));
    }
}
