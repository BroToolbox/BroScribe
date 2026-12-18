use std::path::{Path, PathBuf};

use broscribe_core::cleanup::{Left, LeftItem};
use gpui::{ClipboardItem, Context, ElementId, IntoElement};
use serde_json::Value;

use crate::i18n::{self, Key, Locale};
use crate::ui::kit;

#[derive(Clone, Debug)]
pub(crate) struct LeftInPlace {
    pub words: String,
    pub details: String,
    pub folder: Option<PathBuf>,
}

impl LeftInPlace {
    pub(crate) fn read(report: &Value) -> Option<Self> {
        Self::read_with_tense(report, false, false, Locale::EnUs)
    }

    pub(crate) fn read_in(report: &Value, locale: Locale) -> Option<Self> {
        Self::read_with_tense(report, false, false, locale)
    }

    pub(crate) fn recording_preview(report: &Value, audio_stays: bool) -> Option<Self> {
        Self::read_with_tense(report, true, audio_stays, Locale::EnUs)
    }

    fn read_with_tense(
        report: &Value,
        preview: bool,
        audio_stays: bool,
        locale: Locale,
    ) -> Option<Self> {
        let (items, has_legacy_audio) = Self::items(report)?;
        Some(Self {
            words: Self::describe_in(&items, has_legacy_audio, preview, audio_stays, locale),
            details: Self::details(report, &items),
            folder: Self::folder(report, &items, has_legacy_audio),
        })
    }

    pub(super) fn details(report: &Value, items: &[LeftItem]) -> String {
        report["left_in_place_details"]
            .as_str()
            .map_or_else(|| LeftItem::details(items), str::to_owned)
    }

    pub(super) fn folder(
        report: &Value,
        items: &[LeftItem],
        has_legacy_audio: bool,
    ) -> Option<PathBuf> {
        let primary = report.get("legacy_recording_kept");
        primary
            .and_then(Value::as_str)
            .and_then(|path| Path::new(path).parent().map(Path::to_owned))
            .or_else(|| {
                (primary.is_none() && has_legacy_audio)
                    .then(|| legacy_folder(items))
                    .flatten()
            })
            .or_else(|| {
                items.iter().find_map(|item| match item.reason {
                    Left::LegacyStagedAudio => item.path.parent().map(Path::to_owned),
                    Left::LegacyJournal => Some(item.path.clone()),
                    _ => None,
                })
            })
    }

    pub(crate) fn items(report: &Value) -> Option<(Vec<LeftItem>, bool)> {
        let items: Vec<LeftItem> =
            serde_json::from_value(report.get("left_in_place")?.clone()).ok()?;
        if items.is_empty() {
            return None;
        }
        let primary = report.get("legacy_recording_kept");
        let has_legacy_audio = primary.map_or_else(
            || items.iter().any(|item| item.reason == Left::LegacyAudio),
            Value::is_string,
        );
        Some((items, has_legacy_audio))
    }

    pub(crate) fn words_in(items: &[LeftItem], has_legacy_audio: bool, locale: Locale) -> String {
        Self::describe_in(items, has_legacy_audio, false, false, locale)
    }

    pub(super) fn preview_words_in(
        items: &[LeftItem],
        has_legacy_audio: bool,
        locale: Locale,
    ) -> String {
        Self::describe_in(items, has_legacy_audio, true, false, locale)
    }

    fn describe_in(
        items: &[LeftItem],
        has_legacy_audio: bool,
        preview: bool,
        audio_stays: bool,
        locale: Locale,
    ) -> String {
        let mut names = items
            .iter()
            .filter(|item| item.reason != Left::LegacyJob)
            .map(|item| {
                let name = item.path.file_name().unwrap_or_default().to_string_lossy();
                let reason = left_reason_in(&item.reason, locale);
                if let Some(copy) = playback_copy_label_in(&item.path, locale) {
                    i18n::fmt_in(
                        locale,
                        Key::ActivityLeftItemPlayback,
                        &[("copy", copy), ("reason", reason)],
                    )
                } else if item.reason == Left::NotEmpty {
                    i18n::fmt_in(
                        locale,
                        Key::ActivityLeftItemMeetingFolder,
                        &[("name", name.as_ref()), ("reason", reason)],
                    )
                } else if item.reason == Left::LegacyStagedAudio {
                    i18n::fmt_in(
                        locale,
                        Key::ActivityLeftItemStagedAudio,
                        &[("name", name.as_ref())],
                    )
                } else if item.reason == Left::LegacyJournal {
                    i18n::t_in(locale, Key::ActivityLeftItemLegacyJournal).to_owned()
                } else {
                    i18n::fmt_in(
                        locale,
                        Key::ActivityLeftItemGeneric,
                        &[("name", name.as_ref()), ("reason", reason)],
                    )
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        if let Some(first) = names.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        if has_legacy_audio {
            if preview {
                i18n::t_in(locale, Key::ActivityLeftLegacyPreview).to_owned()
            } else {
                let legacy = i18n::t_in(locale, Key::ActivityFeedbackLegacyLeftInPlace);
                let other_items = items.iter().any(|item| {
                    !matches!(
                        item.reason,
                        Left::LegacyAudio | Left::NotEmpty | Left::LegacyJob
                    )
                });
                if other_items {
                    i18n::fmt_in(
                        locale,
                        Key::ActivityLeftLegacyWithOthers,
                        &[("legacy", legacy)],
                    )
                } else {
                    legacy.to_owned()
                }
            }
        } else {
            match items {
                [item]
                    if audio_stays
                        && item.reason == Left::Changed
                        && playback_copy_label_in(&item.path, locale).is_none() =>
                {
                    let name = item.path.file_name().unwrap_or_default().to_string_lossy();
                    let reason = left_reason_in(&item.reason, locale);
                    i18n::fmt_in(
                        locale,
                        Key::ActivityLeftRecordingStaysChanged,
                        &[("name", name.as_ref()), ("reason", reason)],
                    )
                }
                _ if names.is_empty() => String::new(),
                _ => {
                    let key = if preview {
                        Key::ActivityLeftItemsWillBe
                    } else {
                        Key::ActivityLeftItemsWere
                    };
                    i18n::fmt_in(locale, key, &[("names", &names)])
                }
            }
        }
    }
}

fn left_reason_in(reason: &Left, locale: Locale) -> &'static str {
    let key = match reason {
        Left::Changed => Key::ActivityLeftReasonChanged,
        Left::UnverifiedChunk => Key::ActivityLeftReasonUnverifiedChunk,
        Left::Unlisted => Key::ActivityLeftReasonUnlisted,
        Left::UnverifiedStaging => Key::ActivityLeftReasonUnverifiedStaging,
        Left::Original => Key::ActivityLeftReasonOriginal,
        Left::Shared => Key::ActivityLeftReasonShared,
        Left::LegacyAudio => Key::ActivityLeftReasonLegacyAudio,
        Left::LegacyJob => Key::ActivityLeftReasonLegacyJob,
        Left::LegacyStagedAudio => Key::ActivityLeftReasonLegacyStagedAudio,
        Left::LegacyJournal => Key::ActivityLeftReasonLegacyJournal,
        Left::UnreadableLedger => Key::ActivityLeftReasonUnreadableLedger,
        Left::LegacyPlayback => Key::ActivityLeftReasonLegacyPlayback,
        Left::OtherProfile => Key::ActivityLeftReasonOtherProfile,
        Left::NotEmpty => Key::ActivityLeftReasonNotEmpty,
        Left::Unreadable => Key::ActivityLeftReasonUnreadable,
    };
    i18n::t_in(locale, key)
}

pub(crate) fn legacy_folder(items: &[LeftItem]) -> Option<PathBuf> {
    if let Some(folder) = items
        .iter()
        .find(|item| item.reason == Left::NotEmpty)
        .map(|item| item.path.clone())
    {
        return Some(folder);
    }
    items
        .iter()
        .find(|item| item.reason == Left::LegacyAudio)
        .map(|item| {
            if item.path.is_dir() || item.path.extension().is_none() {
                item.path.clone()
            } else {
                item.path
                    .parent()
                    .map_or_else(|| item.path.clone(), Path::to_path_buf)
            }
        })
}

fn playback_copy_label_in(path: &Path, locale: Locale) -> Option<&'static str> {
    if path.parent()?.file_name()? != broscribe_core::retention::PLAYBACK_CACHE_DIR
        || path.extension()? != "wav"
    {
        return None;
    }
    if broscribe_core::ops::legacy_playback_cache_sha(path.file_name()?.to_str()?).is_some() {
        return Some(i18n::t_in(locale, Key::ActivityLeftPlaybackCopyOlder));
    }
    broscribe_core::ops::is_readable_playback_cache_name(path.file_name()?.to_str()?)
        .then_some(i18n::t_in(locale, Key::ActivityLeftPlaybackCopyCurrent))
}

pub(crate) fn copy_details<V: 'static>(
    id: impl Into<ElementId>,
    details: String,
    cx: &Context<V>,
) -> impl IntoElement {
    kit::text_action(
        id,
        i18n::t(Key::CommonCopyDetails, cx),
        cx,
        move |_, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(details.clone()));
        },
    )
}

pub(crate) fn show_folder<V: 'static>(
    id: impl Into<ElementId>,
    folder: PathBuf,
    cx: &Context<V>,
) -> impl IntoElement {
    kit::text_action(
        id,
        i18n::t(Key::ActivityActionShowFolder, cx),
        cx,
        move |_, _, cx| {
            super::export::reveal_file(&folder, cx);
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_and_result_share_the_file_name_but_keep_their_own_tense() {
        let report = serde_json::json!({
            "left_in_place": [{"path": "/synthetic/private/plan.txt", "reason": "unlisted"}],
            "left_in_place_details": "Synthetic support details"
        });
        let (items, legacy) = LeftInPlace::items(&report).unwrap();
        for (locale, before, after) in [
            (Locale::EnUs, "will be left", "were left"),
            (Locale::PtBr, "serão mantidos", "foram mantidos"),
            (Locale::FrFr, "seront laissés", "ont été laissés"),
        ] {
            let preview = LeftInPlace::preview_words_in(&items, legacy, locale);
            let result = LeftInPlace::read_in(&report, locale).unwrap();
            assert!(preview.contains(before));
            assert!(result.words.contains(after));
            assert_eq!(result.words, LeftInPlace::words_in(&items, legacy, locale));
            assert_eq!(result.details, "Synthetic support details");
            for words in [preview, result.words] {
                assert!(words.contains("plan.txt") && !words.contains("/synthetic"));
            }
        }
    }

    #[test]
    fn r57_legacy_audio_result_uses_plain_message_and_folder_without_inline_path() {
        let report = serde_json::json!({
            "left_in_place": [
                { "path": "/synthetic/2025/01/old-m-000001/audio.m4a", "reason": "legacy_audio" },
                { "path": "/synthetic/2025/01/old-m-000001", "reason": "not_empty" }
            ]
        });
        let result = LeftInPlace::read(&report).expect("legacy left_in_place");
        assert_eq!(
            result.words,
            broscribe_core::cleanup::LEGACY_AUDIO_LEFT_MESSAGE
        );
        assert!(!result.words.contains("/synthetic/"), "{}", result.words);
        assert_eq!(
            result.folder.as_deref(),
            Some(Path::new("/synthetic/2025/01/old-m-000001"))
        );
        assert!(
            result
                .details
                .contains("/synthetic/2025/01/old-m-000001/audio.m4a")
        );
    }
}
