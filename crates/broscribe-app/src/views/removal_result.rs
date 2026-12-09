use std::path::{Path, PathBuf};

use broscribe_core::cleanup::{LEGACY_AUDIO_LEFT_MESSAGE, Left, LeftItem};
use gpui::{ClipboardItem, Context, ElementId, IntoElement};
use serde_json::Value;

use crate::ui::kit;

#[derive(Clone, Debug)]
pub(crate) struct LeftInPlace {
    pub words: String,
    pub details: String,
    pub folder: Option<PathBuf>,
}

impl LeftInPlace {
    pub(crate) fn read(report: &Value) -> Option<Self> {
        Self::read_with_tense(report, false, false)
    }

    pub(crate) fn preview(report: &Value) -> Option<Self> {
        Self::read_with_tense(report, true, false)
    }

    pub(crate) fn recording_preview(report: &Value, audio_stays: bool) -> Option<Self> {
        Self::read_with_tense(report, true, audio_stays)
    }

    fn read_with_tense(report: &Value, preview: bool, audio_stays: bool) -> Option<Self> {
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
        let folder = primary
            .and_then(Value::as_str)
            .and_then(|path| Path::new(path).parent().map(Path::to_owned))
            .or_else(|| {
                (primary.is_none() && has_legacy_audio)
                    .then(|| legacy_folder(&items))
                    .flatten()
            })
            .or_else(|| {
                items.iter().find_map(|item| match item.reason {
                    Left::LegacyStagedAudio => item.path.parent().map(Path::to_owned),
                    Left::LegacyJournal => Some(item.path.clone()),
                    _ => None,
                })
            });
        let mut names = items
            .iter()
            .filter(|item| item.reason != Left::LegacyJob)
            .map(|item| {
                let name = item.path.file_name().unwrap_or_default().to_string_lossy();
                if let Some(copy) = playback_copy_label(&item.path) {
                    format!("{copy} ({})", item.reason.words())
                } else if item.reason == Left::NotEmpty {
                    format!("meeting folder “{name}” ({})", item.reason.words())
                } else if item.reason == Left::LegacyStagedAudio {
                    format!("staged audio file “{name}” from an older job")
                } else if item.reason == Left::LegacyJournal {
                    "capture journal from an older version of BroScribe".into()
                } else {
                    format!("“{name}” ({})", item.reason.words())
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        if let Some(first) = names.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        let verb = if preview { "will be" } else { "were" };
        let words = if has_legacy_audio {
            if preview {
                "This recording was created by an older version of BroScribe, so it will be left in place. Delete it yourself if you no longer need it.".into()
            } else {
                let other_items = items.iter().any(|item| {
                    !matches!(
                        item.reason,
                        Left::LegacyAudio | Left::NotEmpty | Left::LegacyJob
                    )
                });
                if other_items {
                    format!("{LEGACY_AUDIO_LEFT_MESSAGE} Other items were also left in place.")
                } else {
                    LEGACY_AUDIO_LEFT_MESSAGE.into()
                }
            }
        } else {
            match items.as_slice() {
                [item]
                    if audio_stays
                        && item.reason == Left::Changed
                        && playback_copy_label(&item.path).is_none() =>
                {
                    let name = item.path.file_name().unwrap_or_default().to_string_lossy();
                    format!(
                        "The recording file “{name}” will stay in place because it {}.",
                        item.reason.words()
                    )
                }
                _ if names.is_empty() => String::new(),
                _ => format!("These items {verb} left in place. {names}."),
            }
        };
        Some(Self {
            words,
            details: report["left_in_place_details"]
                .as_str()
                .map_or_else(|| LeftItem::details(&items), str::to_owned),
            folder,
        })
    }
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

fn playback_copy_label(path: &Path) -> Option<&'static str> {
    if path.parent()?.file_name()? != broscribe_core::retention::PLAYBACK_CACHE_DIR
        || path.extension()? != "wav"
    {
        return None;
    }
    if broscribe_core::ops::legacy_playback_cache_sha(path.file_name()?.to_str()?).is_some() {
        return Some("an older playback copy of this meeting");
    }
    broscribe_core::ops::is_readable_playback_cache_name(path.file_name()?.to_str()?)
        .then_some("the playback copy")
}

pub(crate) fn copy_details<V: 'static>(
    id: impl Into<ElementId>,
    details: String,
    cx: &Context<V>,
) -> impl IntoElement {
    kit::text_action(id, "Copy details", cx, move |_, _, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(details.clone()));
    })
}

pub(crate) fn show_folder<V: 'static>(
    id: impl Into<ElementId>,
    folder: PathBuf,
    cx: &Context<V>,
) -> impl IntoElement {
    kit::text_action(id, "Show folder", cx, move |_, _, cx| {
        super::export::reveal_file(&folder, cx);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r57_legacy_audio_result_uses_plain_message_and_folder_without_inline_path() {
        let report = serde_json::json!({
            "left_in_place": [
                { "path": "/synthetic/2025/01/old-m-000001/audio.m4a", "reason": "legacy_audio" },
                { "path": "/synthetic/2025/01/old-m-000001", "reason": "not_empty" }
            ]
        });
        let result = LeftInPlace::read(&report).expect("legacy left_in_place");
        assert_eq!(result.words, LEGACY_AUDIO_LEFT_MESSAGE);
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
