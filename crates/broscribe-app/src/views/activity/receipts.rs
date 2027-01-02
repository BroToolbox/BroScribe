//! Persistent notices have fixed IDs but older versions can store different
//! sentences. Translate only complete, recognized receipts. Copy details
//! and the original words in the snapshot stay untouched.
use broscribe_core::activity::{
    ActivityItem, MANUAL_FOLDER_RECEIPT_ROW, SCHEDULED_STORAGE_ROW, UNREADABLE_QUEUE_ROW,
};
use broscribe_core::ledger::older;

use crate::i18n::{self, Key, Locale, PluralForm, PluralKey, fmt_in, t_in};
use crate::ui::format::count_in;

pub(super) fn heading(item: &ActivityItem) -> Option<Key> {
    let key = match item.id.as_str() {
        SCHEDULED_STORAGE_ROW if item.label == t_in(Locale::EnUs, Key::ActivityReceiptStopped) => {
            Key::ActivityReceiptStopped
        }
        SCHEDULED_STORAGE_ROW => Key::ActivityReceiptStorage,
        MANUAL_FOLDER_RECEIPT_ROW => Key::ActivityReceiptFolder,
        "recording-recovery" => Key::ActivityReceiptRecovery,
        "saved-captions" => Key::ActivityReceiptCaptions,
        "manual-journal" => Key::ActivityReceiptJournal,
        "profile-merge" => Key::ActivityReceiptMerged,
        "template-files" => Key::ActivityReceiptTemplates,
        older::ROW => Key::ActivityReceiptOlder,
        UNREADABLE_QUEUE_ROW => Key::ActivityReceiptQueue,
        "profile-claims-unreadable" => Key::ActivityReceiptClaims,
        "profile-copy" => Key::ActivityReceiptCopied,
        _ => return None,
    };
    (item.label == t_in(Locale::EnUs, key)).then_some(key)
}

pub(super) fn words_in(locale: Locale, key: Key, words: &str) -> String {
    translated(locale, key, words).unwrap_or_else(|| words.to_owned())
}

fn translated(locale: Locale, key: Key, words: &str) -> Option<String> {
    let detail = match key {
        Key::ActivityReceiptQueue => Key::ActivityReceiptQueueRestore,
        Key::ActivityReceiptClaims => Key::ActivityReceiptClaimsRestore,
        Key::ActivityReceiptCopied => Key::ActivityReceiptCopiedScope,
        Key::ActivityReceiptJournal => Key::ActivityReceiptJournalCleared,
        Key::ActivityReceiptOlder => {
            if let Some(text) = plural(locale, PluralKey::ActivityReceiptOlderCount, words) {
                return Some(text);
            }
            Key::ActivityReceiptOlderUnknown
        }
        Key::ActivityReceiptStorage | Key::ActivityReceiptStopped => {
            return scheduled(locale, key == Key::ActivityReceiptStopped, words);
        }
        Key::ActivityReceiptCaptions => {
            let file = |lang| {
                fmt_in(
                    lang,
                    Key::ActivityReceiptCaptionsFile,
                    &[("file", "captions.jsonl")],
                )
            };
            if words == file(Locale::EnUs) {
                return Some(file(locale));
            }
            return counted(locale, Key::ActivityReceiptCaptionsFiles, words);
        }
        _ => return cleanup(locale, key, words),
    };
    (words == t_in(Locale::EnUs, detail)).then(|| t_in(locale, detail).to_owned())
}

// CleanupReceipt::publish can append the same sentence to several outcomes.
fn cleanup(locale: Locale, key: Key, words: &str) -> Option<String> {
    let retained = Key::ActivityReceiptRetained;
    let base = words
        .strip_suffix(t_in(Locale::EnUs, retained))
        .and_then(|s| s.strip_suffix(' '));
    let body = base.unwrap_or(words);
    let mut text = match key {
        Key::ActivityReceiptFolder => {
            let index = Key::ActivityReceiptFolderIndex;
            let playback = Key::ActivityReceiptFolderPlayback;
            let rest = body.strip_prefix(t_in(Locale::EnUs, index))?;
            let mut text = t_in(locale, index).to_owned();
            if !rest.is_empty() {
                if rest.strip_prefix(' ')? != t_in(Locale::EnUs, playback) {
                    return None;
                }
                text.push(' ');
                text.push_str(t_in(locale, playback));
            }
            text
        }
        Key::ActivityReceiptRecovery => {
            let key = match body {
                "Finished processing a recording." => Key::ActivityReceiptProcessed,
                _ => [
                    Key::ActivityReceiptRestore,
                    Key::ActivityReceiptUnverified,
                    Key::ActivityReceiptImported,
                    Key::ActivityReceiptMoved,
                ]
                .into_iter()
                .find(|&k| body == t_in(Locale::EnUs, k))?,
            };
            t_in(locale, key).to_owned()
        }
        Key::ActivityReceiptMerged if body.strip_suffix('.')? == t_in(Locale::EnUs, key) => {
            format!("{}.", t_in(locale, key))
        }
        Key::ActivityReceiptTemplates
            if body == t_in(Locale::EnUs, Key::ActivityReceiptTemplatesKept) =>
        {
            t_in(locale, Key::ActivityReceiptTemplatesKept).to_owned()
        }
        _ => return None,
    };
    if base.is_some() {
        text.push(' ');
        text.push_str(t_in(locale, retained));
    }
    Some(text)
}

// Counts are ungrouped on disk, even for four or more digits.
fn number(words: &str, template: &str) -> Option<u64> {
    let (before, after) = template.split_once("{n}")?;
    let digits = words.strip_prefix(before)?.strip_suffix(after)?;
    let n: u64 = digits.parse().ok()?;
    (digits == n.to_string()).then_some(n)
}

fn counted(locale: Locale, key: Key, words: &str) -> Option<String> {
    let n = number(words, t_in(Locale::EnUs, key))?;
    Some(fmt_in(locale, key, &[("n", &count_in(locale, n))]))
}

fn plural(locale: Locale, key: PluralKey, words: &str) -> Option<String> {
    [PluralForm::One, PluralForm::Other]
        .into_iter()
        .find_map(|form| {
            let n = number(words, i18n::plural_template_in(Locale::EnUs, key, form))?;
            (i18n::plural_form(Locale::EnUs, n) == form).then(|| i18n::plural_in(locale, key, n))
        })
}

// publish_storage_receipt emits two required totals, optional visual and
// leftover counts, pending notices and finally any StopReason::summary.
fn scheduled(locale: Locale, stopped: bool, words: &str) -> Option<String> {
    // Split only the totals and the stop reason. The notice about retained
    // files is one message made up of two sentences.
    fn sentence(text: &str) -> (&str, &str) {
        match text.find(". ") {
            Some(i) => (&text[..=i], &text[i + 2..]),
            None => (text, ""),
        }
    }

    if !words.ends_with('.') {
        return None;
    }
    let (recordings, rest) = sentence(words);
    let (readings, mut rest) = sentence(rest);
    let mut parts = vec![
        counted(locale, Key::ActivityReceiptRecordings, recordings)?,
        counted(locale, Key::ActivityReceiptReadings, readings)?,
    ];
    for key in [
        Key::ActivityReceiptVisualRemoved,
        Key::ActivityReceiptCropsRemoved,
        Key::ActivityReceiptLeftovers,
    ] {
        let (line, tail) = sentence(rest);
        if let Some(text) = counted(locale, key, line) {
            parts.push(text);
            rest = tail;
        }
    }
    for key in [
        Key::ActivityReceiptVisualPending,
        Key::ActivityReceiptCropsPending,
        Key::ActivityReceiptRetained,
    ] {
        // A detailed receipt can outlive a successful retry. Describe that
        // pass in the past tense even for the earlier wording on disk.
        let tail = rest
            .strip_prefix(t_in(Locale::EnUs, key))
            .or_else(|| match key {
                Key::ActivityReceiptVisualPending => {
                    rest.strip_prefix("Visual text cleanup is pending.")
                }
                _ => None,
            });
        if let Some(tail) = tail {
            parts.push(t_in(locale, key).to_owned());
            rest = if tail.is_empty() {
                tail
            } else {
                tail.strip_prefix(' ')?
            };
        }
    }
    if stopped {
        let (reason, line) = sentence(rest);
        let key = [
            Key::MaintenanceStopRecording,
            Key::MaintenanceStopReadings,
            Key::MaintenanceStopPolicy,
            Key::MaintenanceStopPending,
            Key::MaintenanceStopProgress,
            Key::MaintenanceStopBusy,
            Key::MaintenanceStopFailed,
        ]
        .into_iter()
        .find(|&k| reason == t_in(Locale::EnUs, k))?;
        parts.push(t_in(locale, key).to_owned());
        if !line.is_empty() {
            let forms = match key {
                Key::MaintenanceStopRecording | Key::MaintenanceStopReadings => [
                    PluralKey::MaintenanceUntouchedOther,
                    PluralKey::MaintenanceUntouchedOtherRemovals,
                ],
                _ => [
                    PluralKey::MaintenanceUntouched,
                    PluralKey::MaintenanceUntouchedRemovals,
                ],
            };
            parts.push(
                forms
                    .into_iter()
                    .find_map(|form| plural(locale, form, line))?,
            );
        }
    } else if !rest.is_empty() {
        return None;
    }
    Some(parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_core::retention::StopReason;

    #[test]
    fn scheduled_totals_keep_the_interruption_and_reject_partial_matches() {
        let totals = "Recordings removed: 1234. Kept voice readings removed: 0.";
        let interrupted = format!(
            "{totals} Visual text files removed: 3. Leftover recording files removed: 2. Visual text cleanup was incomplete. Some files stayed in place. See Copy details. {}",
            StopReason::TargetChanged.summary(Some("readings:a"), ["readings:b", "meeting:c"])
        );
        for locale in Locale::ALL {
            let done = format!("{totals} Some files stayed in place. See Copy details.");
            assert!(
                words_in(locale, Key::ActivityReceiptStorage, &done)
                    .ends_with(t_in(locale, Key::ActivityReceiptRetained))
            );
            let result = words_in(locale, Key::ActivityReceiptStopped, &interrupted);
            let older = interrupted.replace("was incomplete.", "is pending.");
            assert_eq!(
                words_in(locale, Key::ActivityReceiptStopped, &older),
                result
            );
            assert!(result.starts_with(&words_in(locale, Key::ActivityReceiptStorage, totals)));
            assert!(result.contains(&count_in(locale, 1234)));
            assert!(result.contains(&fmt_in(
                locale,
                Key::ActivityReceiptVisualRemoved,
                &[("n", "3")]
            )));
            assert!(result.contains(t_in(locale, Key::ActivityReceiptVisualPending)));
            assert!(result.contains(t_in(locale, Key::ActivityReceiptRetained)));
            assert!(result.contains(t_in(locale, Key::MaintenanceStopReadings)));
            assert!(result.ends_with(&i18n::plural_in(
                locale,
                PluralKey::MaintenanceUntouchedOtherRemovals,
                2
            )));
            let mixed = interrupted
                .replace(
                    " Leftover recording",
                    " Screen crop files removed: 1. Leftover recording",
                )
                .replace(
                    " Some files",
                    " Screen crop cleanup was incomplete. Some files",
                );
            let rendered = words_in(locale, Key::ActivityReceiptStopped, &mixed);
            assert!(rendered.contains(&fmt_in(
                locale,
                Key::ActivityReceiptCropsRemoved,
                &[("n", "1")]
            )));
            assert!(rendered.contains(t_in(locale, Key::ActivityReceiptCropsPending)));
            assert!(rendered.contains(t_in(locale, Key::ActivityReceiptVisualPending)));
            let custom = format!("{interrupted} Custom note.");
            assert_eq!(
                words_in(locale, Key::ActivityReceiptStopped, &custom),
                custom
            );
        }
    }

    #[test]
    fn older_counts_captions_and_recovery_follow_the_display_language() {
        for locale in Locale::ALL {
            for count in [None, Some(1), Some(1234)] {
                let words = older::Notice { count }.words();
                let expected = count.map_or_else(
                    || t_in(locale, Key::ActivityReceiptOlderUnknown).to_owned(),
                    |n| i18n::plural_in(locale, PluralKey::ActivityReceiptOlderCount, n as u64),
                );
                assert_eq!(
                    words_in(locale, Key::ActivityReceiptOlder, &words),
                    expected
                );
            }
            let captions = "Kept captions.jsonl in place without using it. See Copy details.";
            let text = words_in(locale, Key::ActivityReceiptCaptions, captions);
            assert!(text.contains("captions.jsonl"));
            assert!(text.contains(t_in(locale, Key::CommonCopyDetails)));
            let recovery =
                "Finished processing a recording. Some files stayed in place. See Copy details.";
            assert_eq!(
                words_in(locale, Key::ActivityReceiptRecovery, recovery),
                format!(
                    "{} {}",
                    t_in(locale, Key::ActivityReceiptProcessed),
                    t_in(locale, Key::ActivityReceiptRetained)
                )
            );
        }
    }
}
