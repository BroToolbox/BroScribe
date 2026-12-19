//! Display the fixed cleanup vocabulary shared by Settings, Activity and
//! retention previews. The CLI currently supplies English sentences here.
//! Match whole phrases only, never titles, file names or Copy details.
use broscribe_core::activity::{ActivityItem, GeneratedTitle};

use crate::i18n::{self, Key, Locale, PluralKey};

pub(super) fn heading_key(label: &str) -> Option<Key> {
    const HEADINGS: &[Key] = &[
        Key::CleanupMeeting,
        Key::CleanupRecording,
        Key::CleanupDiscard,
        Key::CleanupPerson,
        Key::CleanupVoice,
        Key::CleanupReadings,
        Key::CleanupPlayback,
        Key::CleanupMeetingWait,
        Key::CleanupDiscardWait,
        Key::CleanupPersonWait,
        Key::CleanupVoiceWait,
        Key::CleanupReadingsWait,
        Key::CleanupPlaybackWait,
        Key::CleanupConfirmDiscard,
        Key::CleanupConfirmDelete,
        Key::CleanupInterrupted,
        Key::CleanupListDamaged,
        Key::CleanupListDenied,
    ];
    HEADINGS
        .iter()
        .copied()
        .find(|&key| label == i18n::t_in(Locale::EnUs, key))
}

pub(crate) fn pending_removal_label_in(item: &ActivityItem, locale: Locale) -> String {
    heading_key(&item.label)
        .map_or_else(|| item.label.clone(), |key| i18n::t_in(locale, key).into())
}

pub(crate) fn pending_list_problem_in(item: &ActivityItem, locale: Locale) -> String {
    list_problem_in(
        heading_key(&item.label) == Some(Key::CleanupListDamaged),
        locale,
    )
}

pub(super) fn list_problem_in(damaged: bool, locale: Locale) -> String {
    i18n::fmt_in(
        locale,
        if damaged {
            Key::CleanupDamaged
        } else {
            Key::CleanupDenied
        },
        &[("file", broscribe_core::cleanup::PENDING_FILE)],
    )
}

// PendingEntry::summary writes "items" only on the first count. The voice,
// discard and only-copy phrases differ slightly from the desktop vocabulary.
fn count_in(part: &str, locale: Locale) -> Option<String> {
    const COUNTS: &[PluralKey] = &[
        PluralKey::CleanupRetained,
        PluralKey::CleanupOld,
        PluralKey::CleanupNewConfirmation,
        PluralKey::DeleteReasonDamaged,
        PluralKey::DeleteReasonDuplicate,
        PluralKey::DeleteReasonInUse,
        PluralKey::DeleteReasonLedger,
        PluralKey::DeleteReasonLegacy,
        PluralKey::DeleteReasonMeeting,
        PluralKey::DeleteReasonNotRemoved,
        PluralKey::DeleteReasonNotUpdated,
        PluralKey::DeleteReasonOnlyCopy,
        PluralKey::DeleteReasonOtherProfile,
        PluralKey::DeleteReasonOwner,
        PluralKey::DeleteReasonProfile,
        PluralKey::DeleteReasonRecording,
        PluralKey::DeleteReasonRemoval,
        PluralKey::DeleteReasonType,
        PluralKey::DeleteReasonUnlisted,
        PluralKey::DeleteReasonUnreadable,
        PluralKey::DeleteReasonUnsaved,
        PluralKey::DeleteReasonVoice,
        PluralKey::DeleteReasonWaiting,
    ];
    let (number, words) = part.split_once(' ')?;
    let n: u64 = number.parse().ok()?;
    let reason = words
        .strip_prefix(if n == 1 { "item " } else { "items " })
        .unwrap_or(words);
    let form = i18n::plural_form(Locale::EnUs, n);
    let key = match reason {
        "needs readable voiceprints to plan a speaker recheck"
        | "need readable voiceprints to plan a speaker recheck" => PluralKey::DeleteReasonVoice,
        "may be the only copy of an original file" => PluralKey::DeleteReasonOnlyCopy,
        "contains a recording BroScribe left in place" => PluralKey::CleanupRetained,
        "needs a new discard confirmation" => PluralKey::CleanupNewConfirmation,
        _ => COUNTS.iter().copied().find(|&k| {
            let template = i18n::plural_template_in(Locale::EnUs, k, form);
            template
                .splitn(3, ' ')
                .nth(2)
                .and_then(|line| line.strip_suffix('.'))
                == Some(reason)
        })?,
    };
    Some(i18n::plural_in(locale, key, n))
}

fn summary_in(words: &str, locale: Locale) -> Option<(String, &str)> {
    let (summary, next) = words.split_once('.')?;
    let counts = summary
        .split("; ")
        .map(|part| count_in(part, locale))
        .collect::<Option<Vec<_>>>()?;
    Some((counts.join(" "), next.trim_start()))
}

// Core prepends the exact saved target to session and People entries.
// A name can itself contain colons, braces or a whole cleanup sentence.
pub(super) fn detail_in(
    words: &str,
    name: Option<&str>,
    generated: Option<GeneratedTitle>,
    locale: Locale,
) -> String {
    if let Some(name) = name
        && let Some(reason) = words.strip_prefix(name).and_then(|s| s.strip_prefix(": "))
    {
        let localized = generated.map(|title| super::model::generated_title_in(title, locale));
        let name = localized.as_deref().unwrap_or(name);
        return i18n::fmt_in(
            locale,
            Key::RetentionItem,
            &[("name", name), ("words", &removal_words_in(reason, locale))],
        );
    }
    removal_words_in(words, locale)
}

pub(crate) fn removal_words_in(words: &str, locale: Locale) -> String {
    const SENTENCES: &[Key] = &[
        Key::CleanupKeepForTranscript,
        Key::CleanupSaveMeeting,
        Key::CleanupListed,
        Key::CleanupSaved,
        Key::CleanupDismissSession,
        Key::CleanupAbsentCleanup,
        Key::CleanupAbsentCopies,
        Key::CleanupAbsent,
        Key::CleanupOverride,
        Key::CleanupInUse,
        Key::CleanupWaitingRecording,
        Key::CleanupWaitingJob,
        Key::CleanupRetryFinished,
        Key::CleanupPending,
        Key::CleanupConfirm,
        Key::CleanupReviewDeletion,
        Key::CleanupFinishDiscard,
        Key::CleanupUnknown,
        Key::CleanupWarning,
        Key::CleanupRetryOnly,
        Key::CleanupOfferDismiss,
        Key::CleanupReview,
        Key::CleanupAccess,
        Key::CleanupCheckFiles,
        Key::CleanupDiscardAccess,
        Key::CleanupKeep,
        Key::CleanupLegacy,
        Key::CleanupClearing,
        Key::CleanupLocate,
        Key::CleanupMismatch,
        Key::CleanupLedger,
        Key::CleanupLegacyLedger,
        Key::DeleteAdviceAccess,
        Key::DeleteAdviceDuplicate,
        Key::DeleteAdviceFinish,
        Key::DeleteAdviceLedger,
        Key::DeleteAdviceLegacy,
        Key::DeleteAdviceMeeting,
        Key::DeleteAdviceMove,
        Key::DeleteAdviceOwner,
        Key::DeleteAdvicePeople,
        Key::DeleteAdviceProfile,
        Key::DeleteAdviceRecords,
        Key::DeleteWaitBoth,
        Key::DeleteWaitJob,
        Key::DeleteWaitRecording,
        Key::DeleteDismissForeign,
        Key::DeleteDismissLeftovers,
        Key::ActivityFeedbackLegacyLeftInPlace,
        Key::ActivityCleanupNothingRemoved,
        Key::ActivityCleanupDeleted,
        Key::ActivityCleanupRemovalComplete,
        Key::ActivityCleanupKept,
        Key::ActivityCleanupPlaybackCacheReady,
        Key::ActivityCleanupAlreadyGone,
    ];
    let mut remaining = words;
    let mut localized = Vec::new();
    while !remaining.is_empty() {
        if remaining.starts_with(|c: char| c.is_ascii_digit())
            && let Some((counts, rest)) = summary_in(remaining, locale)
        {
            localized.push(counts);
            remaining = rest;
            continue;
        }
        let Some((key, rest)) = SENTENCES.iter().find_map(|&key| {
            let phrase = i18n::t_in(Locale::EnUs, key);
            let rest = remaining.strip_prefix(phrase)?;
            (rest.is_empty() || rest.starts_with(' ')).then_some((key, rest))
        }) else {
            // An older/newer CLI can supply a custom note. Keep it as given.
            localized.push(remaining.to_owned());
            break;
        };
        localized.push(i18n::t_in(locale, key).into());
        remaining = rest.trim_start();
    }
    localized.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_core::cleanup::{self, Doubt, PendingEntry, PendingItem, Target};

    #[test]
    fn localizes_retention_counts_and_advice_without_rewriting_custom_notes() {
        let entry = PendingEntry {
            target: Target::PlaybackCache,
            items: [Doubt::Damaged,Doubt::NotUpdated,Doubt::NotUpdated]
                .map(|reason| PendingItem { path: "/synthetic".into(), reason }).into(),
            advice: cleanup::ADVICE.into(),
            ..serde_json::from_value(serde_json::json!({
                "target": Target::PlaybackCache, "items":[], "advice":"", "at": broscribe_core::schema::now(), "untouched":false
            })).unwrap()
        };
        let voice = format!("1 item {}.", Doubt::RestoreVoiceprints.words());
        for locale in Locale::ALL {
            assert_eq!(
                removal_words_in(&voice, locale),
                i18n::plural_in(locale, PluralKey::DeleteReasonVoice, 1)
            );
            let text = removal_words_in(&entry.message(), locale);
            for expected in [
                i18n::plural_in(locale, PluralKey::DeleteReasonDamaged, 1),
                i18n::plural_in(locale, PluralKey::DeleteReasonNotUpdated, 2),
                i18n::t_in(locale, Key::DeleteAdviceMove).into(),
                i18n::t_in(locale, Key::CleanupWarning).into(),
            ] {
                assert!(text.contains(&expected), "{text}");
            }
            // A retry can leave confirmation pending or resume a discard.
            // These are the exact replies from the CLI and the agent.
            let replies = [
                "Choose Try again to review and confirm the deletion.",
                "Choose Try again to finish discarding this recording.",
            ];
            assert_eq!(
                replies.map(|words| removal_words_in(words, locale)),
                [Key::CleanupReviewDeletion, Key::CleanupFinishDiscard]
                    .map(|key| i18n::t_in(locale, key))
            );
            assert_eq!(removal_words_in("1 custom note.", locale), "1 custom note.");
        }
    }
}
