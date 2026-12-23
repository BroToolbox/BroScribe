//! Settings › Storage pane: library location, multi-root disk usage breakdown,
//! imported recording handling, and retention policy.

use broscribe_core::config::MeetingDeleteActions;
use broscribe_platform::HostPlatform;
use gpui::{FontWeight, Hsla, rems};

use crate::i18n::{self, Key, Locale, PluralKey};
use crate::state::Route;
use crate::ui::brand::brand;
use crate::ui::format::{bytes_in, local_date_in};

use super::render::{settings_card, settings_card_row, settings_group, settings_section};
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DiskUseSnapshot {
    pub library_total: Option<u64>,
    pub audio: Option<u64>,
    pub transcripts: Option<u64>,
    pub other: Option<u64>,
    pub library_free: Option<u64>,
    pub models: Option<u64>,
    pub models_free: Option<u64>,
    pub models_same_volume: Option<bool>,
    pub largest_meetings: Vec<broscribe_core::library::MeetingAudioUse>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiskSegment {
    Audio,
    Transcripts,
    Models,
    Other,
}

pub(super) fn disk_usage_summary_in(
    locale: Locale,
    library: Option<u64>,
    free: Option<u64>,
) -> String {
    let library = library.map_or_else(
        || i18n::t_in(locale, Key::SettingsStorageDiskUnknown).to_owned(),
        |value| bytes_in(locale, value),
    );
    let free = free.map_or_else(
        || i18n::t_in(locale, Key::SettingsStorageDiskUnknownFree).to_owned(),
        |value| {
            let formatted = bytes_in(locale, value);
            i18n::fmt_in(
                locale,
                Key::SettingsStorageDiskFreeOnDisk,
                &[("free", &formatted)],
            )
        },
    );
    i18n::fmt_in(
        locale,
        Key::SettingsStorageDiskSummary,
        &[("library", &library), ("free", &free)],
    )
}

pub(super) fn ssd_caveat_for_in(locale: Locale, host: HostPlatform) -> &'static str {
    let key = match host {
        HostPlatform::MacOs => Key::SettingsStorageSsdCaveatMacos,
        HostPlatform::Windows => Key::SettingsStorageSsdCaveatWindows,
        HostPlatform::Linux => Key::SettingsStorageSsdCaveatLinux,
    };
    i18n::t_in(locale, key)
}

fn reveal_label_in(locale: Locale, host: HostPlatform) -> &'static str {
    let key = match host {
        HostPlatform::MacOs => Key::SettingsStorageRevealMacos,
        HostPlatform::Windows => Key::SettingsStorageRevealWindows,
        HostPlatform::Linux => Key::SettingsStorageRevealLinux,
    };
    i18n::t_in(locale, key)
}

pub(crate) fn recording_file_consequence_in(locale: Locale, handling: Handling) -> &'static str {
    let key = match handling {
        Handling::Copy => Key::SettingsStorageHandlingCopyConsequence,
        Handling::Move => Key::SettingsStorageHandlingMoveConsequence,
        Handling::Reference => Key::SettingsStorageHandlingReferenceConsequence,
    };
    i18n::t_in(locale, key)
}

fn retention_consequence_in(locale: Locale, retention: Retention) -> String {
    match retention {
        Retention::KeepForever => {
            i18n::t_in(locale, Key::SettingsStorageRetentionForeverConsequence).to_owned()
        }
        Retention::DeleteImmediately { wait_until_named } => {
            let when_named = if wait_until_named {
                i18n::t_in(locale, Key::SettingsStorageRetentionWhenNamed)
            } else {
                ""
            };
            i18n::fmt_in(
                locale,
                Key::SettingsStorageRetentionImmediateConsequence,
                &[("when_named", when_named)],
            )
        }
        Retention::DeleteAfterDays { days } => {
            let count = i18n::fmt_plural_in(
                locale,
                PluralKey::SettingsStorageRetentionDayCount,
                u64::from(days),
                &[],
            );
            i18n::fmt_in(
                locale,
                Key::SettingsStorageRetentionDaysConsequence,
                &[("count", &count)],
            )
        }
    }
}

fn disk_bar_segments(
    locale: Locale,
    snapshot: &DiskUseSnapshot,
    cx: &App,
) -> Vec<(DiskSegment, Hsla, String, u64)> {
    if snapshot.library_total.is_none() {
        return Vec::new();
    }
    let mut segments = Vec::new();
    // Always include Audio and Transcripts once library measurement succeeds so
    // an empty library keeps explicit "0 B" baselines; omit Other unless
    // non-zero so clean libraries don't add noise.
    let audio = snapshot.audio.unwrap_or(0);
    let audio_size = bytes_in(locale, audio);
    segments.push((
        DiskSegment::Audio,
        brand(cx).primary,
        i18n::fmt_in(
            locale,
            Key::SettingsStorageDiskLegendAudio,
            &[("size", &audio_size)],
        ),
        audio,
    ));
    let transcripts = snapshot.transcripts.unwrap_or(0);
    let transcripts_size = bytes_in(locale, transcripts);
    segments.push((
        DiskSegment::Transcripts,
        brand(cx).info,
        i18n::fmt_in(
            locale,
            Key::SettingsStorageDiskLegendTranscripts,
            &[("size", &transcripts_size)],
        ),
        transcripts,
    ));
    if snapshot.models_same_volume == Some(true)
        && let Some(models) = snapshot.models
    {
        let models_size = bytes_in(locale, models);
        segments.push((
            DiskSegment::Models,
            cx.theme().muted_foreground,
            i18n::fmt_in(
                locale,
                Key::SettingsStorageDiskLegendModels,
                &[("size", &models_size)],
            ),
            models,
        ));
    }
    if let Some(other) = snapshot.other.filter(|&other| other > 0) {
        let other_size = bytes_in(locale, other);
        segments.push((
            DiskSegment::Other,
            brand(cx).me,
            i18n::fmt_in(
                locale,
                Key::SettingsStorageDiskLegendOther,
                &[("size", &other_size)],
            ),
            other,
        ));
    }
    segments
}

impl SettingsView {
    pub(super) fn append_storage_pane(
        &self,
        content: kit::ScrollArea,
        cx: &mut Context<Self>,
    ) -> kit::ScrollArea {
        let config = self.state.read(cx).config().clone();
        let handling_status = self.setting_notice("import-handling", cx);
        let library_card = settings_card(cx)
            .child(settings_card_row(false, cx).child(self.render_library_setting(cx)))
            .child(settings_card_row(true, cx).child(self.render_disk_use(cx)))
            .children(self.render_largest_meetings(cx));
        let retention_section = kit::stack()
            .flex_none()
            .items_stretch()
            .gap(kit::SPACE_2)
            .debug_selector(|| "settings-retention-card".into())
            .child(storage_retention(
                config.retention,
                &self.retention_days,
                &self.retention,
                cx,
                |this: &mut Self, rule, trigger, window, cx| {
                    this.set_retention(rule, trigger, window, cx)
                },
            ))
            .children(self.setting_notice("retention-days", cx))
            .children(self.setting_notice("retention", cx))
            .child(settings_group(cx).child(self.render_apply_retention(cx)));
        content
            .child(library_card)
            .child(storage_imports(
                config.import_handling,
                cx,
                |this: &mut Self, handling, cx| this.set_handling(handling, cx),
                handling_status,
            ))
            .child(self.manual_actions_setting(config.actions.on_meeting_delete, cx))
            .child(retention_section)
    }

    fn manual_actions_setting(&self, selected: MeetingDeleteActions, cx: &Context<Self>) -> Div {
        let title = i18n::t(Key::SettingsStorageManualActions, cx);
        let mut choices = ChoiceGroup::new(
            div().flex().flex_col().items_stretch(),
            "manual-actions-on-delete",
            title,
        )
        .divided_rows()
        .fit_options();
        let options = [
            (MeetingDeleteActions::Ask, Key::SettingsStorageManualAsk),
            (MeetingDeleteActions::Keep, Key::SettingsStorageManualKeep),
            (
                MeetingDeleteActions::Delete,
                Key::SettingsStorageManualDelete,
            ),
        ];
        for (index, (value, key)) in options.into_iter().enumerate() {
            choices = choices.option(kit::radio_option(
                ("manual-action-option", index),
                i18n::t(key, cx),
                selected == value,
                !self.saving.contains("manual-actions-on-delete"),
                cx,
                move |view, _, cx| {
                    view.apply_setting(
                        "manual-actions-on-delete",
                        move |config| config.actions.on_meeting_delete = value,
                        cx,
                    );
                },
            ));
        }
        settings_section(
            "manual-actions-heading",
            title,
            Some((
                "manual-actions-explanation",
                i18n::t(Key::SettingsStorageManualNote, cx).into(),
            )),
            settings_card(cx).child(choices),
            cx,
        )
        .children(self.setting_notice("manual-actions-on-delete", cx))
    }

    pub(super) fn render_library_setting(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let state = self.state.read(cx);
        let root = state.library().root().display().to_string();
        let env_locked = state.paths().library_from_env.is_some();
        let capacity = if self.use_vertical_fields(cx) { 32 } else { 48 };
        let shown = if root.chars().count() > capacity {
            let left: String = root.chars().take(capacity / 3).collect();
            let right: String = root
                .chars()
                .skip(root.chars().count() - (capacity * 2 / 3))
                .collect();
            format!("{left}…{right}")
        } else {
            root.clone()
        };
        let label = i18n::t_in(locale, Key::SettingsStorageLibraryFolderLabel);
        let folder = div()
            .id("settings-library-folder")
            .spoken(
                Role::Label,
                i18n::fmt_in(
                    locale,
                    Key::SettingsStorageLibrarySpoken,
                    &[("label", label), ("path", &root)],
                ),
            )
            .tooltip(kit::title_tooltip(root))
            .flex()
            .flex_col()
            .gap(kit::SPACE_HALF)
            .when_else(
                self.use_vertical_fields(cx),
                |folder| folder.w_full(),
                |folder| folder.flex_1().min_w(gpui::rems(12.)),
            )
            .child(div().text_role(TextRole::Label).child(label))
            .child(
                div()
                    .text_role(TextRole::Mono)
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(shown),
            );
        kit::stack()
            .items_stretch()
            .child(
                row().child(folder).child(
                    row()
                        .max_w_full()
                        .child(
                            Button::new("reveal-library")
                                .label(reveal_label_in(locale, NativePlatform::host_platform()))
                                .outline()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let path = this.state.read(cx).library().root().to_owned();
                                    cx.reveal_path(&path);
                                })),
                        )
                        .child(
                            Button::new("choose-library")
                                .label(i18n::t_in(locale, Key::SettingsStorageChangeFolder))
                                .outline()
                                .track_focus(&self.library_change_focus)
                                .disabled(env_locked || self.library_switch != LibrarySwitch::Idle)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.choose_library(window, cx)
                                })),
                        ),
                ),
            )
            .when(env_locked, |el| {
                el.child(muted(
                    "settings-library-env",
                    i18n::t_in(locale, Key::SettingsStorageLibraryEnvLocked),
                    cx,
                ))
            })
            .children(self.setting_notice("library", cx))
    }

    /// The meetings whose audio takes the most space, closed until asked for,
    /// so no meeting is named on a shared screen.
    fn render_largest_meetings(&self, cx: &Context<Self>) -> Option<Div> {
        let locale = i18n::locale(cx);
        let meetings = &self.disk_use.as_ref()?.largest_meetings;
        if meetings.is_empty() {
            return None;
        }
        let rows = meetings.iter().enumerate().map(|(ix, meeting)| {
            let title = (meeting.title.as_deref())
                .filter(|title| !title.trim().is_empty())
                .unwrap_or_else(|| i18n::t_in(locale, Key::CommonUntitledMeeting));
            let id = meeting.id.clone();
            kit::field_row(
                ("storage-largest", ix),
                title.to_owned(),
                Some((
                    ("storage-largest-size", ix).into(),
                    format!(
                        "{} · {}",
                        bytes_in(locale, meeting.audio_bytes),
                        local_date_in(locale, &meeting.started_at)
                    )
                    .into(),
                )),
                self.use_vertical_fields(cx),
                |_| {
                    kit::focus_target(
                        Button::new(("storage-largest-open", ix))
                            .label(i18n::t_in(locale, Key::ActionsOpenMeeting))
                            .accessibility_label(i18n::fmt_in(
                                locale,
                                Key::ActivityActionOpenMeetingA11y,
                                &[("title", title)],
                            ))
                            .outline()
                            .small()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.leave_to(Route::Meeting { id: id.clone() }, window, cx);
                            })),
                    )
                },
                cx,
            )
        });
        Some(
            settings_card_row(true, cx)
                .gap(kit::SPACE_2)
                .child(kit::focus_target(kit::disclosure(
                    "storage-largest-toggle",
                    i18n::t_in(locale, Key::SettingsStorageLargestHeading),
                    self.largest_meetings_open,
                    cx,
                    |this, _, cx| {
                        this.largest_meetings_open = !this.largest_meetings_open;
                        cx.notify();
                    },
                )))
                .when(self.largest_meetings_open, |list| {
                    list.child(muted(
                        "storage-largest-note",
                        i18n::t_in(locale, Key::SettingsStorageLargestNote),
                        cx,
                    ))
                    .children(rows)
                }),
        )
    }

    pub(super) fn render_disk_use(&self, cx: &App) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let Some(snapshot) = self.disk_use.as_ref() else {
            return kit::stack()
                .items_stretch()
                .child(super::search::section_heading(
                    "storage-disk-use",
                    i18n::t_in(locale, Key::SettingsStorageDiskUseHeading),
                    cx,
                ))
                .child(kit::status_line(
                    "storage-disk-use-value",
                    StatusKind::Pending,
                    i18n::t_in(locale, Key::SettingsStorageDiskMeasuring),
                    cx,
                ));
        };
        let total_text = match (
            snapshot.models_same_volume,
            snapshot.library_total,
            snapshot.models,
        ) {
            (Some(true), Some(lib), Some(models)) => bytes_in(locale, lib.saturating_add(models)),
            (Some(true), Some(lib), None) => {
                let library = bytes_in(locale, lib);
                i18n::fmt_in(
                    locale,
                    Key::SettingsStorageDiskPartialTotal,
                    &[("library", &library)],
                )
            }
            (Some(false) | None, Some(lib), _) => bytes_in(locale, lib),
            (_, None, _) => i18n::t_in(locale, Key::SettingsStorageDiskUnknown).to_owned(),
        };
        let summary_text =
            disk_usage_summary_in(locale, snapshot.library_total, snapshot.library_free);
        let segments = disk_bar_segments(locale, snapshot, cx);
        let aria_parts = segments
            .iter()
            .map(|(_, _, label, _)| label.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let format_models_and_free = |key: Key| {
            let models = snapshot.models.map_or_else(
                || i18n::t_in(locale, Key::SettingsStorageDiskUnknown).to_owned(),
                |value| bytes_in(locale, value),
            );
            let free = snapshot.models_free.map_or_else(
                || i18n::t_in(locale, Key::SettingsStorageDiskUnknownFree).to_owned(),
                |value| {
                    let formatted = bytes_in(locale, value);
                    i18n::fmt_in(
                        locale,
                        Key::SettingsStorageDiskModelsFree,
                        &[("free", &formatted)],
                    )
                },
            );
            i18n::fmt_in(locale, key, &[("models", &models), ("free", &free)])
        };
        let models_note = match snapshot.models_same_volume {
            Some(true) => match (snapshot.library_total, snapshot.models) {
                (Some(_), Some(_)) => None,
                (Some(_), None) | (None, None) => {
                    Some(i18n::t_in(locale, Key::SettingsStorageDiskModelsUnavailable).to_owned())
                }
                (None, Some(models)) => {
                    let formatted = bytes_in(locale, models);
                    Some(i18n::fmt_in(
                        locale,
                        Key::SettingsStorageDiskModelsSameOnly,
                        &[("models", &formatted)],
                    ))
                }
            },
            Some(false) => Some(format_models_and_free(
                Key::SettingsStorageDiskModelsOtherDisk,
            )),
            None => {
                if snapshot.models.is_none() && snapshot.models_free.is_none() {
                    Some(i18n::t_in(locale, Key::SettingsStorageDiskModelsUnavailable).to_owned())
                } else {
                    Some(format_models_and_free(
                        Key::SettingsStorageDiskModelsSeparate,
                    ))
                }
            }
        };
        let has_segments = !segments.is_empty();
        let non_zero_bar = segments.iter().any(|(_, _, _, bytes)| *bytes > 0);
        kit::stack()
            .items_stretch()
            .gap(kit::SPACE_2)
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .justify_between()
                    .gap(kit::SPACE_2)
                    .w_full()
                    .child(super::search::section_heading(
                        "storage-disk-use",
                        i18n::t_in(locale, Key::SettingsStorageDiskUseHeading),
                        cx,
                    ))
                    .child(
                        text_line("storage-disk-use-total", Role::Label, total_text)
                            .font_weight(FontWeight::SEMIBOLD),
                    ),
            )
            .child(muted("storage-disk-use-value", summary_text, cx))
            .when(has_segments, |stack| {
                stack
                    .child(
                        div()
                            .id("storage-disk-use-bar")
                            .spoken(
                                Role::Image,
                                i18n::fmt_in(
                                    locale,
                                    Key::SettingsStorageDiskBarAria,
                                    &[("parts", &aria_parts)],
                                ),
                            )
                            .flex()
                            .gap(px(2.))
                            .h(rems(0.5))
                            .w_full()
                            .rounded_full()
                            .bg(cx.theme().muted)
                            .overflow_hidden()
                            .when(non_zero_bar, |bar| {
                                bar.children(segments.iter().filter(|(_, _, _, b)| *b > 0).map(
                                    |(_, color, _, bytes)| {
                                        div()
                                            .flex_grow(*bytes as f32)
                                            .flex_basis(px(0.))
                                            .min_w(px(4.))
                                            .h_full()
                                            .bg(*color)
                                    },
                                ))
                            }),
                    )
                    .child(
                        div()
                            .id("storage-disk-use-legend")
                            .flex()
                            .flex_wrap()
                            .gap_x(kit::SPACE_4)
                            .gap_y(kit::SPACE_1)
                            .children(segments.into_iter().map(|(kind, color, label, _)| {
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(kit::SPACE_1)
                                    .child(div().size(px(8.)).rounded_full().bg(color).flex_none())
                                    .child(muted(
                                        match kind {
                                            DiskSegment::Audio => "storage-disk-legend-audio",
                                            DiskSegment::Transcripts => {
                                                "storage-disk-legend-transcripts"
                                            }
                                            DiskSegment::Models => "storage-disk-legend-models",
                                            DiskSegment::Other => "storage-disk-legend-other",
                                        },
                                        label,
                                        cx,
                                    ))
                            })),
                    )
            })
            .when_some(models_note, |stack, text| {
                stack.child(
                    div()
                        .id("storage-disk-use-models")
                        .flex()
                        .items_center()
                        .gap(kit::SPACE_1)
                        .child(
                            div()
                                .size(px(8.))
                                .rounded_full()
                                .bg(cx.theme().muted_foreground)
                                .flex_none(),
                        )
                        .child(muted("storage-disk-use-models-label", text, cx)),
                )
            })
    }
}

/// Storage & retention, shared with the setup assistant's Storage step.
#[allow(clippy::too_many_arguments)]
pub(crate) fn storage_section<V: 'static>(
    config: &Config,
    days_input: &Entity<InputState>,
    retention_guard: &RetentionGuard,
    cx: &mut Context<V>,
    on_handling: impl Fn(&mut V, Handling, &mut Context<V>) + Clone + 'static,
    on_retention: impl Fn(&mut V, Retention, RetentionTrigger, &mut Window, &mut Context<V>)
    + Clone
    + 'static,
    handling_status: Option<Stateful<Div>>,
) -> AnyElement {
    kit::stack()
        .flex_none()
        .items_stretch()
        .gap(kit::SPACE_3)
        .child(storage_imports(
            config.import_handling,
            cx,
            on_handling,
            handling_status,
        ))
        .child(storage_retention(
            config.retention,
            days_input,
            retention_guard,
            cx,
            on_retention,
        ))
        .into_any_element()
}

pub(super) fn storage_imports<V: 'static>(
    handling: Handling,
    cx: &mut Context<V>,
    on_handling: impl Fn(&mut V, Handling, &mut Context<V>) + Clone + 'static,
    handling_status: Option<Stateful<Div>>,
) -> Div {
    let locale = i18n::locale(cx);
    let card = settings_card(cx).child(handling_choices(handling, cx, on_handling));
    kit::stack()
        .flex_none()
        .items_stretch()
        .gap(kit::SPACE_2)
        .child(settings_section(
            "storage-handling-title",
            i18n::t_in(locale, Key::SettingsStorageHandlingHeading),
            None,
            card,
            cx,
        ))
        .child(muted(
            "storage-handling-note",
            recording_file_consequence_in(locale, handling),
            cx,
        ))
        .children(handling_status)
}

pub(super) fn storage_retention<V: 'static>(
    retention: Retention,
    days_input: &Entity<InputState>,
    retention_guard: &RetentionGuard,
    cx: &mut Context<V>,
    on_retention: impl Fn(&mut V, Retention, RetentionTrigger, &mut Window, &mut Context<V>)
    + Clone
    + 'static,
) -> AnyElement {
    let locale = i18n::locale(cx);
    let consequence = retention_consequence_in(locale, retention);
    let card = settings_card(cx).child(retention_choices_with_guard(
        retention,
        Some(retention_guard),
        Some(days_input),
        cx,
        on_retention,
    ));
    let mut el = kit::stack()
        .flex_none()
        .items_stretch()
        .gap(kit::SPACE_2)
        .child(settings_section(
            "storage-retention-title",
            i18n::t_in(locale, Key::SettingsStorageRetentionHeading),
            Some((
                "storage-retention-sub",
                i18n::t_in(locale, Key::SettingsStorageRetentionSub).into(),
            )),
            card,
            cx,
        ));
    if retention_guard.changed_elsewhere() {
        el = el.child(kit::status_line(
            "storage-retention-changed",
            kit::StatusKind::Attention,
            i18n::t_in(locale, Key::SettingsStorageRetentionChangedElsewhere),
            cx,
        ));
    }
    if let Some(status) = retention_guard.status() {
        let kind = match status {
            RetentionStatus::Pending | RetentionStatus::Saving => kit::StatusKind::Pending,
            RetentionStatus::CheckFailed(_)
            | RetentionStatus::OtherLibrary(_)
            | RetentionStatus::SaveFailed(_) => kit::StatusKind::Failed,
        };
        el = el.child(kit::status_line(
            "storage-retention-status",
            kind,
            status.text_in(locale),
            cx,
        ));
    }
    el.child(muted("storage-consequence", consequence, cx))
        .child(muted(
            "storage-older-note",
            i18n::t_in(locale, Key::SettingsStorageOlderNote),
            cx,
        ))
        .child(muted(
            "storage-ssd-caveat",
            ssd_caveat_for_in(locale, NativePlatform::host_platform()),
            cx,
        ))
        .into_any_element()
}

/// How imported recordings are handled, as one divided card radio group.
pub(crate) fn handling_choices<V: 'static>(
    handling: Handling,
    cx: &mut Context<V>,
    on_handling: impl Fn(&mut V, Handling, &mut Context<V>) + Clone + 'static,
) -> ChoiceGroup {
    let locale = i18n::locale(cx);
    let group = ChoiceGroup::new(
        div().flex().flex_col().items_stretch().gap(rems(0.)),
        "storage-handling",
        i18n::t_in(locale, Key::SettingsStorageHandlingHeading),
    )
    .divided_rows()
    .fit_options();
    add_recording_file_options(group, locale, handling, true, true, cx, on_handling)
}

pub(crate) fn recording_file_choices<V: 'static>(
    id: &'static str,
    label: impl Into<SharedString>,
    handling: Handling,
    allow_move: bool,
    cx: &Context<V>,
    on_handling: impl Fn(&mut V, Handling, &mut Context<V>) + Clone + 'static,
) -> ChoiceGroup {
    let group = ChoiceGroup::new(
        div()
            .flex()
            .flex_col()
            .items_stretch()
            .gap(kit::CONTROL_GAP),
        id,
        label,
    );
    add_recording_file_options(
        group,
        i18n::locale(cx),
        handling,
        allow_move,
        false,
        cx,
        on_handling,
    )
}

fn add_recording_file_options<V: 'static>(
    mut group: ChoiceGroup,
    locale: Locale,
    handling: Handling,
    allow_move: bool,
    card_layout: bool,
    cx: &Context<V>,
    on_handling: impl Fn(&mut V, Handling, &mut Context<V>) + Clone + 'static,
) -> ChoiceGroup {
    let append = |group: ChoiceGroup,
                  opt: kit::ChoiceOption,
                  detail: Option<Stateful<Div>>,
                  is_copy: bool| {
        let mut opt = opt;
        if let Some(detail) = detail {
            opt = opt.details(detail);
            if is_copy {
                let badge_label = i18n::t_in(locale, Key::SettingsStorageDefaultBadge);
                opt = opt.trailing(
                    kit::badge(kit::BadgeTone::Quiet, badge_label, cx)
                        .id("handling-copy-default")
                        .spoken(Role::Label, badge_label),
                );
            }
        }
        group.option(opt)
    };
    let on_copy = on_handling.clone();
    group = append(
        group,
        choice(
            "handling-copy",
            i18n::t_in(locale, Key::SettingsStorageHandlingCopy),
            handling == Handling::Copy,
            cx.listener(move |this, _: &bool, _, cx| on_copy(this, Handling::Copy, cx)),
        ),
        card_layout.then(|| {
            muted(
                "handling-copy-detail",
                i18n::t_in(locale, Key::SettingsStorageHandlingCopyDetail),
                cx,
            )
        }),
        true,
    );
    if allow_move {
        let on_move = on_handling.clone();
        group = append(
            group,
            choice(
                "handling-move",
                i18n::t_in(locale, Key::SettingsStorageHandlingMove),
                handling == Handling::Move,
                cx.listener(move |this, _: &bool, _, cx| on_move(this, Handling::Move, cx)),
            ),
            card_layout.then(|| {
                muted(
                    "handling-move-detail",
                    i18n::t_in(locale, Key::SettingsStorageHandlingMoveDetail),
                    cx,
                )
            }),
            false,
        );
    }
    append(
        group,
        choice(
            "handling-reference",
            i18n::t_in(locale, Key::SettingsStorageHandlingReference),
            handling == Handling::Reference,
            cx.listener(move |this, _: &bool, _, cx| on_handling(this, Handling::Reference, cx)),
        ),
        card_layout.then(|| {
            muted(
                "handling-reference-detail",
                i18n::t_in(locale, Key::SettingsStorageHandlingReferenceDetail),
                cx,
            )
        }),
        false,
    )
}

/// How long recordings are kept, as one radio group.
#[cfg(test)]
pub(crate) fn retention_choices<V: 'static>(
    retention: Retention,
    cx: &mut Context<V>,
    on_retention: impl Fn(&mut V, Retention, &mut Context<V>) + Clone + 'static,
) -> ChoiceGroup {
    retention_choices_with_guard(retention, None, None, cx, move |this, value, _, _, cx| {
        on_retention(this, value, cx)
    })
}

fn retention_choices_with_guard<V: 'static>(
    retention: Retention,
    guard: Option<&RetentionGuard>,
    days_input: Option<&Entity<InputState>>,
    cx: &mut Context<V>,
    on_retention: impl Fn(&mut V, Retention, RetentionTrigger, &mut Window, &mut Context<V>)
    + Clone
    + 'static,
) -> ChoiceGroup {
    let locale = i18n::locale(cx);
    let days = match retention {
        Retention::DeleteAfterDays { days } => days,
        _ => 30,
    };
    let group = ChoiceGroup::new(
        kit::stack().items_stretch().gap(px(0.)),
        "storage-retention",
        i18n::t_in(locale, Key::SettingsStorageRetentionHeading),
    )
    .divided_rows();
    let build_opt =
        |mut button: kit::ChoiceOption, trigger: RetentionTrigger, detail: Stateful<Div>| {
            if let Some(guard) = guard {
                // Choosing the saved policy again drops a number just typed.
                button = button
                    .track_focus(guard.focus_for(trigger))
                    .allow_reselect(true);
            }
            if trigger == RetentionTrigger::Days {
                let day_count = i18n::fmt_plural_in(
                    locale,
                    PluralKey::SettingsStorageRetentionDayCount,
                    u64::from(days),
                    &[],
                );
                let unit_key = match i18n::plural_form(locale, u64::from(days)) {
                    i18n::PluralForm::One => Key::SettingsStorageRetentionDaysUnitOne,
                    i18n::PluralForm::Other => Key::SettingsStorageRetentionDaysUnit,
                };
                button = button.footnote(detail);
                if let Some(input) = days_input {
                    use gpui::component::input::NumberInput;
                    button = button
                        .accessibility_label(i18n::fmt_in(
                            locale,
                            Key::SettingsStorageRetentionDaysA11y,
                            &[("count", &day_count)],
                        ))
                        .trailing(
                            row()
                                .child(kit::focus_target(
                                    // As wide in rems: its digits and padding
                                    // grow with the text.
                                    NumberInput::new(input)
                                        .w(gpui::rems(4.5))
                                        .stepper(false)
                                        .accessibility_label(i18n::t_in(
                                            locale,
                                            Key::SettingsStorageRetentionDaysInputA11y,
                                        )),
                                ))
                                .child(text_line(
                                    "storage-retention-days-unit",
                                    Role::Label,
                                    i18n::t_in(locale, unit_key),
                                )),
                        );
                }
            } else {
                button = button.details(detail);
            }
            button
        };
    let on_keep = on_retention.clone();
    let on_immediate = on_retention.clone();
    let on_named = on_retention.clone();
    let typed_days = days_input.cloned();
    group
        .option(build_opt(
            choice(
                "retention-keep",
                i18n::t_in(locale, Key::SettingsStorageRetentionForever),
                retention == Retention::KeepForever,
                cx.listener(move |this, _: &bool, window, cx| {
                    on_keep(
                        this,
                        Retention::KeepForever,
                        RetentionTrigger::Keep,
                        window,
                        cx,
                    )
                }),
            ),
            RetentionTrigger::Keep,
            muted(
                "retention-keep-detail",
                i18n::t_in(locale, Key::SettingsStorageRetentionForeverDetail),
                cx,
            ),
        ))
        .option(build_opt(
            choice(
                "retention-immediate",
                i18n::t_in(locale, Key::SettingsStorageRetentionImmediate),
                retention
                    == Retention::DeleteImmediately {
                        wait_until_named: false,
                    },
                cx.listener(move |this, _: &bool, window, cx| {
                    on_immediate(
                        this,
                        Retention::DeleteImmediately {
                            wait_until_named: false,
                        },
                        RetentionTrigger::Immediate,
                        window,
                        cx,
                    )
                }),
            ),
            RetentionTrigger::Immediate,
            muted(
                "retention-immediate-detail",
                i18n::t_in(locale, Key::SettingsStorageRetentionImmediateDetail),
                cx,
            ),
        ))
        .option(build_opt(
            choice(
                "retention-named",
                i18n::t_in(locale, Key::SettingsStorageRetentionNamed),
                retention
                    == Retention::DeleteImmediately {
                        wait_until_named: true,
                    },
                cx.listener(move |this, _: &bool, window, cx| {
                    on_named(
                        this,
                        Retention::DeleteImmediately {
                            wait_until_named: true,
                        },
                        RetentionTrigger::Named,
                        window,
                        cx,
                    )
                }),
            ),
            RetentionTrigger::Named,
            muted(
                "retention-named-detail",
                i18n::t_in(locale, Key::SettingsStorageRetentionNamedDetail),
                cx,
            ),
        ))
        .option(build_opt(
            choice(
                "retention-days",
                i18n::t_in(locale, Key::SettingsStorageRetentionDays),
                retention == Retention::DeleteAfterDays { days },
                cx.listener(move |this, _: &bool, window, cx| {
                    let days = match &typed_days {
                        Some(input) => parse_retention_days(&input.read(cx).value()),
                        None => Some(days),
                    };
                    // The field already says why its number cannot be used.
                    let Some(days) = days else { return };
                    on_retention(
                        this,
                        Retention::DeleteAfterDays { days },
                        RetentionTrigger::Days,
                        window,
                        cx,
                    )
                }),
            ),
            RetentionTrigger::Days,
            muted(
                "retention-days-detail",
                i18n::t_in(locale, Key::SettingsStorageRetentionDaysDetail),
                cx,
            ),
        ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::settings::tests::{draw_twice, settings_root_window_with};
    use gpui::{Render, TestAppContext};

    #[gpui::test]
    fn storage_can_reset_the_remembered_manual_action_choice(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let mut initial = Config::default();
        initial.actions.on_meeting_delete = MeetingDeleteActions::Delete;
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), initial, dir.path().join("synthetic-cli"));
        visual.simulate_resize(gpui::size(px(1120.), px(2600.)));
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::Storage, window, cx);
            });
        });
        visual.run_until_parked();
        for (id, value) in [
            ("manual-action-option-1", MeetingDeleteActions::Keep),
            ("manual-action-option-0", MeetingDeleteActions::Ask),
        ] {
            kit::dialog_gate::click(visual, id, gpui::Role::RadioButton);
            visual.update(|_, cx| {
                let app = state.read(cx);
                assert_eq!(app.config().actions.on_meeting_delete, value);
                let saved = Config::load(&app.paths().data_dir).unwrap();
                assert_eq!(saved.actions.on_meeting_delete, value);
            });
        }
    }

    #[gpui::test]
    fn disk_use_renders_multi_root_same_and_separate_volume_breakdowns(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (_, view, visual) = settings_root_window_with(
            cx,
            dir.path(),
            Config::default(),
            dir.path().join("synthetic-cli"),
        );
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::Storage, window, cx);
            });
        });
        visual.run_until_parked();

        let apply_snapshot = |visual: &mut gpui::VisualTestContext, snapshot: DiskUseSnapshot| {
            visual.update(|_, cx| {
                view.update(cx, |view, cx| {
                    view.disk_use = Some(snapshot);
                    cx.notify();
                });
            });
            draw_twice(visual);
        };

        // 1. Same-volume breakdown includes Audio, Transcripts, Models, Other and sums library + models.
        apply_snapshot(
            visual,
            DiskUseSnapshot {
                library_total: Some(1_500_000_000),
                audio: Some(1_000_000_000),
                transcripts: Some(400_000_000),
                other: Some(100_000_000),
                library_free: Some(10_000_000_000),
                models: Some(500_000_000),
                models_free: Some(10_000_000_000),
                models_same_volume: Some(true),
                largest_meetings: Vec::new(),
            },
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("storage-disk-use-total")).1, "2.0 GB");
            let bar = &tree.nodes[tree.find("storage-disk-use-bar")];
            assert_eq!(bar.role, "Image");
            assert!(bar.name.contains("Audio 1.0 GB"), "{}", bar.name);
            assert!(bar.name.contains("Transcripts 400 MB"), "{}", bar.name);
            assert!(bar.name.contains("Models 500 MB"), "{}", bar.name);
            assert!(bar.name.contains("Other 100 MB"), "{}", bar.name);
            assert!(!tree.all("storage-disk-legend-audio").is_empty());
            assert!(!tree.all("storage-disk-legend-transcripts").is_empty());
            assert!(!tree.all("storage-disk-legend-models").is_empty());
            assert!(!tree.all("storage-disk-legend-other").is_empty());
            assert!(tree.all("storage-disk-use-models-label").is_empty());
        });

        // 2. Same-volume with models measurement unavailable (None) marks total partial and never fabricates `Models 0 B`.
        apply_snapshot(
            visual,
            DiskUseSnapshot {
                library_total: Some(1_500_000_000),
                audio: Some(1_500_000_000),
                transcripts: Some(0),
                other: Some(0),
                library_free: Some(10_000_000_000),
                models: None,
                models_free: None,
                models_same_volume: Some(true),
                largest_meetings: Vec::new(),
            },
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("storage-disk-use-total")).1,
                "1.5 GB (partial)"
            );
            assert_eq!(
                tree.read(tree.find("storage-disk-use-models-label")).1,
                i18n::t_in(Locale::EnUs, Key::SettingsStorageDiskModelsUnavailable)
            );
            assert!(tree.all("storage-disk-legend-models").is_empty());
        });

        // 2b. Same-volume with library measurement failed hides the bar and shows measured Models separately.
        apply_snapshot(
            visual,
            DiskUseSnapshot {
                library_total: None,
                audio: None,
                transcripts: None,
                other: Some(128),
                library_free: Some(10_000_000_000),
                models: Some(500_000_000),
                models_free: Some(10_000_000_000),
                models_same_volume: Some(true),
                largest_meetings: Vec::new(),
            },
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("storage-disk-use-total")).1,
                i18n::t_in(Locale::EnUs, Key::SettingsStorageDiskUnknown)
            );
            assert!(tree.all("storage-disk-use-bar").is_empty());
            assert_eq!(
                tree.read(tree.find("storage-disk-use-models-label")).1,
                "Models: 500 MB"
            );
        });

        // 3. Separate-volume models keeps library total and shows Models (other disk) separately.
        apply_snapshot(
            visual,
            DiskUseSnapshot {
                library_total: Some(1_000_000_000),
                audio: Some(800_000_000),
                transcripts: Some(200_000_000),
                other: Some(0),
                library_free: Some(5_000_000_000),
                models: Some(2_000_000_000),
                models_free: Some(20_000_000_000),
                models_same_volume: Some(false),
                largest_meetings: Vec::new(),
            },
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("storage-disk-use-total")).1, "1.0 GB");
            let lib_line = tree.read(tree.find("storage-disk-use-value")).1;
            assert!(lib_line.contains("1.0 GB"), "{lib_line}");
            assert!(lib_line.contains("5.0 GB free on this disk"), "{lib_line}");
            assert!(!lib_line.contains("25 GB"), "{lib_line}");
            let models_line = tree.read(tree.find("storage-disk-use-models-label")).1;
            assert!(models_line.contains("2.0 GB"), "{models_line}");
            assert!(
                models_line.contains("20 GB free on its disk"),
                "{models_line}"
            );
            assert!(!models_line.contains("25 GB"), "{models_line}");
            assert!(tree.all("storage-disk-legend-models").is_empty());
            assert!(tree.all("storage-disk-legend-other").is_empty());
        });

        // 3b. Unknown volume relationship (`None`) avoids summing models and uses neutral wording.
        apply_snapshot(
            visual,
            DiskUseSnapshot {
                library_total: Some(1_000_000_000),
                audio: Some(800_000_000),
                transcripts: Some(200_000_000),
                other: Some(0),
                library_free: Some(5_000_000_000),
                models: Some(2_000_000_000),
                models_free: Some(20_000_000_000),
                models_same_volume: None,
                largest_meetings: Vec::new(),
            },
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("storage-disk-use-total")).1, "1.0 GB");
            let models_line = tree.read(tree.find("storage-disk-use-models-label")).1;
            assert_eq!(models_line, "Models: 2.0 GB · 20 GB free on its disk");
            assert!(!models_line.contains("other disk"), "{models_line}");
            assert!(tree.all("storage-disk-legend-models").is_empty());
        });

        // 4. Unknown (None) and zero (Some(0)) snapshots render cleanly without panicking.
        apply_snapshot(
            visual,
            DiskUseSnapshot {
                library_total: None,
                audio: None,
                transcripts: None,
                other: None,
                library_free: None,
                models: None,
                models_free: None,
                models_same_volume: Some(false),
                largest_meetings: Vec::new(),
            },
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("storage-disk-use-total")).1,
                i18n::t_in(Locale::EnUs, Key::SettingsStorageDiskUnknown)
            );
            assert!(tree.all("storage-disk-use-bar").is_empty());
        });

        apply_snapshot(
            visual,
            DiskUseSnapshot {
                library_total: Some(0),
                audio: Some(0),
                transcripts: Some(0),
                other: Some(0),
                library_free: Some(1_000_000_000),
                models: Some(0),
                models_free: Some(1_000_000_000),
                models_same_volume: Some(true),
                largest_meetings: Vec::new(),
            },
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("storage-disk-use-total")).1, "0 B");
            assert!(!tree.all("storage-disk-use-bar").is_empty());
        });
    }

    #[gpui::test]
    fn handling_choices_shows_default_badge_while_shared_import_choices_stay_uncarded(
        cx: &mut TestAppContext,
    ) {
        struct Probe {
            card_mode: bool,
        }
        impl Render for Probe {
            fn render(&mut self, _: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
                let el = if self.card_mode {
                    handling_choices(Handling::Copy, cx, |_, _, _| {})
                } else {
                    recording_file_choices(
                        "import-handling",
                        "Imported files",
                        Handling::Copy,
                        true,
                        cx,
                        |_, _, _| {},
                    )
                };
                div().w_full().child(el)
            }
        }

        cx.update(crate::ui::theme::init);
        let default_label = i18n::t_in(Locale::EnUs, Key::SettingsStorageDefaultBadge);

        let card_win = cx.add_window(|_, _| Probe { card_mode: true });
        let card_vcx = &mut gpui::VisualTestContext::from_window(card_win.into(), cx);
        draw_twice(card_vcx);
        card_vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(!tree.all("handling-copy-detail").is_empty());
            assert!(
                tree.nodes.iter().any(|n| n.name == default_label),
                "missing Default badge on card handling choices"
            );
        });

        let plain_win = cx.add_window(|_, _| Probe { card_mode: false });
        let plain_vcx = &mut gpui::VisualTestContext::from_window(plain_win.into(), cx);
        draw_twice(plain_vcx);
        plain_vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("handling-copy-detail").is_empty());
            assert!(
                !tree.nodes.iter().any(|n| n.name == default_label),
                "unexpected Default badge on uncarded import choices"
            );
        });
    }

    #[gpui::test]
    fn import_recording_file_choices_and_consequence_follow_the_locale(cx: &mut TestAppContext) {
        struct Probe;
        impl Render for Probe {
            fn render(&mut self, _: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
                div().w_full().child(recording_file_choices(
                    "import-handling",
                    "Imported files",
                    Handling::Copy,
                    true,
                    cx,
                    |_, _, _| {},
                ))
            }
        }

        cx.update(|cx| {
            crate::ui::theme::init(cx);
            let _ = crate::i18n::apply_locale(Locale::FrFr, cx);
        });
        let win = cx.add_window(|_, _| Probe);
        let vcx = &mut gpui::VisualTestContext::from_window(win.into(), cx);
        draw_twice(vcx);
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("handling-copy")).1,
                i18n::t_in(Locale::FrFr, Key::SettingsStorageHandlingCopy)
            );
            assert_eq!(
                tree.read(tree.find("handling-move")).1,
                i18n::t_in(Locale::FrFr, Key::SettingsStorageHandlingMove)
            );
            assert_eq!(
                tree.read(tree.find("handling-reference")).1,
                i18n::t_in(Locale::FrFr, Key::SettingsStorageHandlingReference)
            );
            assert_eq!(
                recording_file_consequence_in(i18n::locale(cx), Handling::Copy),
                i18n::t_in(Locale::FrFr, Key::SettingsStorageHandlingCopyConsequence)
            );
        });
    }

    #[gpui::test]
    fn retention_days_unit_and_a11y_respect_singular_and_plural_locales(cx: &mut TestAppContext) {
        struct Probe {
            days: u32,
            input: Entity<InputState>,
        }
        impl Render for Probe {
            fn render(&mut self, _: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
                div().w_full().child(retention_choices_with_guard(
                    Retention::DeleteAfterDays { days: self.days },
                    None,
                    Some(&self.input),
                    cx,
                    |_, _, _, _, _| {},
                ))
            }
        }

        cx.update(crate::ui::theme::init);
        let cases = [
            (Locale::EnUs, 1, "day", "Delete after 1 day"),
            (Locale::EnUs, 30, "days", "Delete after 30 days"),
            (Locale::FrFr, 1, "jour", "Supprimer après 1 jour"),
            (Locale::FrFr, 30, "jours", "Supprimer après 30 jours"),
            (Locale::PtBr, 1, "dia", "Apagar depois de 1 dia"),
            (Locale::PtBr, 30, "dias", "Apagar depois de 30 dias"),
        ];
        for (locale, days, expected_unit, expected_a11y) in cases {
            cx.update(|cx| {
                let _ = crate::i18n::apply_locale(locale, cx);
            });
            let win = cx.add_window(|window, cx| Probe {
                days,
                input: cx.new(|cx| InputState::new(window, cx)),
            });
            let vcx = &mut gpui::VisualTestContext::from_window(win.into(), cx);
            draw_twice(vcx);
            vcx.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("storage-retention-days-unit")).1,
                    expected_unit,
                    "{locale:?} days={days}"
                );
                assert_eq!(
                    tree.read(tree.find("retention-days")).1,
                    expected_a11y,
                    "{locale:?} days={days}"
                );
            });
        }
    }

    #[gpui::test]
    fn largest_meetings_are_named_only_when_opened_and_open_the_meeting(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let id = broscribe_core::MeetingId::parse("m-0000aa").unwrap();
        let (state, view, visual) = settings_root_window_with(
            cx,
            dir.path(),
            Config::default(),
            dir.path().join("synthetic-cli"),
        );
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::Storage, window, cx);
            });
        });
        visual.run_until_parked();
        visual.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.disk_use.as_mut().unwrap().largest_meetings =
                    vec![broscribe_core::library::MeetingAudioUse {
                        id: id.clone(),
                        title: Some("Synthetic planning".into()),
                        started_at: "2026-03-02T10:00:00+00:00".parse().unwrap(),
                        audio_bytes: 1_200_000_000,
                    }];
                cx.notify();
            });
        });
        draw_twice(visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(!tree.nodes.iter().any(|n| n.name.contains("Synthetic")));
        });

        crate::ui::kit::dialog_gate::click(visual, "storage-largest-toggle", Role::Button);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.nodes.iter().any(|n| n.name == "Synthetic planning"));
            assert!(tree.nodes.iter().any(|n| n.name.starts_with("1.2 GB · ")));
            assert!(
                (tree.nodes.iter())
                    .any(|n| n.role == "Button" && n.name == "Open meeting Synthetic planning")
            );
        });
        crate::ui::kit::dialog_gate::click(visual, "storage-largest-open-0", Role::Button);
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &Route::Meeting { id });
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::General, window, cx);
                assert!(!view.largest_meetings_open);
            });
        });
    }

    #[gpui::test]
    fn measure_disk_use_cancels_when_superseded_left_or_dropped(cx: &mut TestAppContext) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingSystemInfo {
            free_calls: AtomicUsize,
        }
        impl broscribe_platform::SystemInfo for CountingSystemInfo {
            fn application_installed(&self, _: &[String]) -> Option<bool> {
                None
            }
            fn preferred_locales(&self) -> Vec<String> {
                Vec::new()
            }
            fn chip(&self) -> String {
                "Fake".into()
            }
            fn memory_bytes(&self) -> u64 {
                16 << 30
            }
            fn free_disk_bytes(&self, _: &std::path::Path) -> broscribe_core::Result<u64> {
                self.free_calls.fetch_add(1, Ordering::SeqCst);
                Ok(10 << 30)
            }
            fn cpu_cores(&self) -> usize {
                4
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        std::fs::create_dir_all(dir.path().join("2026/01/m1")).unwrap();
        std::fs::write(dir.path().join("2026/01/m1/audio.m4a"), b"1234").unwrap();
        std::fs::create_dir_all(&models).unwrap();

        let system = CountingSystemInfo {
            free_calls: AtomicUsize::new(0),
        };
        let superseded = AtomicU64::new(2);
        assert_eq!(
            measure_disk_use_snapshot(dir.path(), &models, &system, 1, &superseded),
            None
        );
        assert_eq!(system.free_calls.load(Ordering::SeqCst), 0);

        let current = AtomicU64::new(2);
        let measured = measure_disk_use_snapshot(dir.path(), &models, &system, 2, &current)
            .expect("matching generation completes");
        assert_eq!(measured.audio, Some(4));
        assert!(system.free_calls.load(Ordering::SeqCst) > 0);

        let (_, view, visual) = settings_root_window_with(
            cx,
            dir.path(),
            Config::default(),
            dir.path().join("synthetic-cli"),
        );
        let gen_counter = visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::Storage, window, cx);
                let after_open = view.disk_use_generation.load(Ordering::Acquire);
                assert!(after_open >= 1);
                view.disk_use = Some(measured);
                view.set_page(SettingsPage::General, window, cx);
                assert!(view.disk_use.is_none());
                assert_eq!(
                    view.disk_use_generation.load(Ordering::Acquire),
                    after_open + 1
                );
                Arc::clone(&view.disk_use_generation)
            })
        });
        let before_drop = gen_counter.load(Ordering::Acquire);
        visual.update(|window, _| window.remove_window());
        drop(view);
        visual.run_until_parked();
        assert!(
            gen_counter.load(Ordering::Acquire) > before_drop,
            "dropping SettingsView should bump disk_use_generation"
        );
    }
}
