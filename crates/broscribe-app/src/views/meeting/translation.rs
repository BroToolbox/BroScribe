//! Display overlays use the core's segment checks. Original lines stay untouched.
use super::*;
use crate::ui::format::{LANGUAGE_NAMES, language_display_name_in};
use crate::ui::select::{OptionItem, Picker};
use crate::views::providers::ProviderRow;
use crate::views::settings::args;
use broscribe_core::queue::{JobId, JobState, Queue};
use broscribe_core::translation::{Line, View};

#[derive(serde::Deserialize)]
struct Receipt {
    job_id: JobId,
    run: Option<String>,
}

// Keep each receipt alive when reading another language. A completed
// request stays pending until its saved result reaches the meeting view.
enum Submission {
    Queued { _monitor: gpui::Task<()> },
    AwaitingReload,
    Failed,
}

#[derive(Default)]
pub(super) struct Reading {
    language: String,
    providers: Option<Vec<ProviderRow>>,
    submitting: bool,
    lookup: Option<gpui::Task<()>>,
    submissions: BTreeMap<String, Submission>,
    // A missing entry means this entire turn should fall back to the original.
    lines: Option<Vec<Option<String>>>,
    // Folded translated lines for Find; `None` entries reuse `MeetingData::folded_line_texts`.
    folded: Option<Vec<Option<String>>>,
    any_stale: bool,
}

impl Reading {
    pub(super) fn loaded(&mut self) {
        self.submissions
            .retain(|_, state| !matches!(state, Submission::AwaitingReload));
    }

    fn outcome(&self) -> Option<Key> {
        match self.submissions.get(&self.language)? {
            Submission::Queued { .. } | Submission::AwaitingReload => {
                Some(Key::MeetingTranslationQueued)
            }
            Submission::Failed => Some(Key::MeetingTranslationFailed),
        }
    }

    pub(super) fn language(&self) -> &str {
        &self.language
    }

    pub(super) fn active(&self) -> bool {
        self.lines.is_some()
    }

    pub(super) fn text<'a>(&'a self, ix: usize, original: &'a str) -> &'a str {
        self.lines
            .as_ref()
            .and_then(|lines| lines.get(ix))
            .and_then(Option::as_deref)
            .unwrap_or(original)
    }

    pub(super) fn folded_text<'a>(&'a self, ix: usize, original_folded: &'a str) -> &'a str {
        self.folded
            .as_ref()
            .and_then(|lines| lines.get(ix))
            .and_then(Option::as_deref)
            .unwrap_or(original_folded)
    }

    pub(super) fn any_stale(&self) -> bool {
        self.any_stale
    }

    pub(super) fn refresh(&mut self, data: &MeetingData) -> bool {
        let mut any_stale = false;
        let built = View::new(&data.meeting, &self.language).ok().map(|view| {
            let mut lines = Vec::with_capacity(data.lines.len());
            let mut folded = Vec::with_capacity(data.lines.len());
            for line in &data.lines {
                let mut pieces = Vec::new();
                let mut stale = false;
                for id in &line.segment_ids {
                    match view.line(*id) {
                        Line::Current(s) => pieces.push(s),
                        Line::Blank => {}
                        Line::Stale => {
                            stale = true;
                            break;
                        }
                    }
                }
                let translated = (!stale && !pieces.is_empty()).then(|| pieces.join(" "));
                if translated.is_none() {
                    any_stale = true;
                }
                folded.push(
                    translated
                        .as_deref()
                        .map(broscribe_core::names::fold_search_text),
                );
                lines.push(translated);
            }
            (lines, folded)
        });
        let (new_lines, new_folded, new_any_stale) = match built {
            Some((lines, folded)) => (Some(lines), Some(folded), any_stale),
            None => (None, None, false),
        };
        let changed = self.lines != new_lines;
        self.lines = new_lines;
        self.folded = new_folded;
        self.any_stale = new_any_stale;
        changed
    }
}

impl MeetingView {
    fn resplice_transcript_rows(&mut self) {
        let start = self.transcript_item(0);
        self.transcript_list.splice_focusable(
            start..start + self.transcript_rows.len(),
            self.transcript_rows.iter().cloned().map(Some),
        );
        self.hint_transcript_row_heights();
    }

    pub(super) fn resume_translation(&mut self, cx: &mut Context<Self>) {
        if self.translation.language.is_empty() || self.translation.active() {
            return;
        }
        if let Some(data) = &self.data {
            let _ = self.translation.refresh(data);
            if self.translation.active() {
                // The editor or tab change owns focus on this path.
                self.close_line_actions(None, cx);
                self.update_find(cx);
                self.resplice_transcript_rows();
            }
        }
    }

    pub(super) fn close_line_actions(
        &mut self,
        mut restore: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if let (Some(menu), Some(window)) = (self.transcript_menu.take(), restore.as_deref_mut()) {
            menu.restore_focus(window, cx);
        }
        if let Some(naming) = &self.naming
            && naming.line().is_some()
        {
            if let Some(window) = restore
                && (naming.picker.read(cx).search_focused(window, cx)
                    || self
                        .active_transcript_row()
                        .is_some_and(|row| self.transcript_rows[row].contains_focused(window, cx)))
            {
                self.dismiss_line_naming(window, cx);
            } else {
                self.end_naming(cx);
            }
        }
        self.close_merge(cx);
        self.clear_uncommitted_line_clip(cx);
    }

    pub(super) fn select_translation(
        &mut self,
        language: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.translation.submitting || self.line_edit.is_some() {
            return;
        }
        let Some(data) = &self.data else {
            return;
        };
        self.translation.language = language.to_owned();
        let _ = self.translation.refresh(data);
        self.close_line_actions(Some(window), cx);
        self.transcript_copy_status = None;
        self.lookup_translation_providers(cx);
        self.update_find(cx);
        self.resplice_transcript_rows();
        cx.notify();
    }

    fn lookup_translation_providers(&mut self, cx: &mut Context<Self>) {
        self.translation.lookup = None;
        if !self.translation.language.is_empty() {
            self.translation.providers = None;
            let lookup = self
                .state
                .update(cx, |state, cx| state.generation_providers(cx));
            let requested = self.translation.language.clone();
            self.translation.lookup = Some(cx.spawn(async move |this, cx| {
                let providers = lookup
                    .await
                    .map(crate::views::generate::usable_providers)
                    .unwrap_or_default();
                let _ = this.update(cx, |this, cx| {
                    if this.translation.language == requested {
                        this.translation.providers = Some(providers);
                        cx.notify();
                    }
                });
            }));
        }
    }

    pub(super) fn language_picker(&self, data: &MeetingData, cx: &Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let mut options = vec![OptionItem::new(
            "",
            i18n::t(Key::MeetingTranslationOriginal, cx),
        )];
        let mut seen = BTreeSet::new();
        let languages = data
            .meeting
            .translations
            .keys()
            .map(String::as_str)
            .chain(LANGUAGE_NAMES.iter().map(|(tag, _)| *tag));
        for tag in languages {
            if seen.insert(tag) {
                let name = language_display_name_in(locale, tag);
                let saved = data
                    .meeting
                    .translations
                    .contains_key(tag)
                    .then(|| i18n::t_in(locale, Key::MeetingTranslationSaved).to_owned());
                options.push(OptionItem::new(tag, name).detail(saved));
            }
        }
        div().w(rems(14.)).max_w_full().child(
            Picker::new(
                "transcript-language",
                i18n::t(Key::MeetingTranslationLanguage, cx),
                options,
                &self.translation.language,
                cx,
                Self::select_translation,
            )
            .compact()
            .disabled(
                self.translation.submitting || self.line_edit.is_some() || self.busy.is_some(),
            ),
        )
    }

    pub(super) fn translation_status(&self, cx: &Context<Self>) -> Option<Div> {
        let lang = &self.translation.language;
        if lang.is_empty() || self.line_edit.is_some() {
            return None;
        }
        let mut row = div()
            .px(kit::SPACE_3)
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_2);
        if self.translation.active() {
            if !self.translation.any_stale() {
                return None;
            }
            row = row.child(text_line(
                "translation-stale",
                Role::Note,
                i18n::t(Key::MeetingTranslationStale, cx),
            ));
        }
        if let Some(outcome) = self.translation.outcome() {
            let failed = outcome == Key::MeetingTranslationFailed;
            row = row.child(kit::status_line(
                "translation-status",
                if failed {
                    StatusKind::Failed
                } else {
                    StatusKind::Pending
                },
                i18n::t(outcome, cx),
                cx,
            ));
            if !failed {
                return Some(row);
            }
        }
        let Some(providers) = self.translation.providers.as_ref() else {
            return (self.translation.lines.is_some() || self.translation.outcome().is_some())
                .then_some(row);
        };
        let config = self.state.read(cx).config();
        let find = |id: &String| providers.iter().find(|row| &row.id == id);
        let dest = if config.profile.llm.is_empty() {
            config.providers.keys().find_map(find)
        } else {
            config.profile.llm.iter().find_map(find)
        };
        let Some(dest) = dest.filter(|row| row.provider_confirmation.is_some()) else {
            return Some(row.child(text_line(
                "translation-setup",
                Role::Note,
                i18n::t(Key::GenerateEnable, cx),
            )));
        };
        let mut provider = dest.origin.as_ref().map_or_else(
            || dest.name.clone(),
            |origin| format!("{} ({origin})", dest.name),
        );
        if let Some(model) = config
            .providers
            .get(&dest.id)
            .and_then(|p| p.model.as_ref())
        {
            provider = format!("{provider} · {model}");
        }
        let language = language_display_name_in(i18n::locale(cx), lang);
        let prompt = i18n::fmt(
            Key::MeetingTranslationConfirm,
            &[("language", &language), ("provider", &provider)],
            cx,
        );
        let confirmation = dest.provider_confirmation.clone()?;
        let lang = lang.clone();
        Some(
            row.child(
                text_line("translation-confirm", Role::Note, prompt).text_role(TextRole::Caption),
            )
            .child(
                button(
                    "translation-submit",
                    i18n::t(Key::MeetingTranslationSubmit, cx),
                    !self.translation.submitting && self.busy.is_none(),
                    cx,
                    move |view, window, cx| {
                        view.queue_translation(&lang, &confirmation, window, cx);
                    },
                )
                .small(),
            ),
        )
    }

    fn queue_translation(
        &mut self,
        lang: &str,
        confirmation: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.translation.language != lang
            || self.busy.is_some()
            || self.translation.submitting
            || self.line_edit.is_some()
            || (self.translation.active() && !self.translation.any_stale())
            || self.translation.outcome() == Some(Key::MeetingTranslationQueued)
        {
            return;
        }
        self.translation.submitting = true;
        self.translation.submissions.remove(lang);
        let command = args([
            "transcript",
            "translate",
            self.meeting_id.as_str(),
            "--to",
            lang,
            "--queue",
            "--expect-providers",
            confirmation,
        ]);
        // The CLI re-resolves the default and rejects a provider change before enqueueing.
        let task = self.state.read(cx).run_cli(command, ChildKind::Command, cx);
        cx.notify();
        cx.spawn_in(window, async move |view, cx| {
            let receipt = task
                .await
                .ok()
                .and_then(|v| serde_json::from_value::<Receipt>(v).ok());
            let _ = view.update_in(cx, |view, window, cx| {
                view.translation.submitting = false;
                if let Some(receipt) = receipt {
                    view.state.update(cx, |state, cx| state.kick_jobs(cx));
                    view.follow_translation(receipt, window, cx);
                } else {
                    view.translation
                        .submissions
                        .insert(view.translation.language.clone(), Submission::Failed);
                    view.state
                        .update(cx, |state, _| state.invalidate_generation_providers());
                    view.lookup_translation_providers(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    // File notifications may be delayed or lost. Follow only the run returned
    // by this submission. Dropping the meeting view cancels all its monitors.
    fn follow_translation(
        &mut self,
        receipt: Receipt,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let root = self.state.read(cx).library().root().to_owned();
        let language = self.translation.language.clone();
        let monitor = cx.spawn_in(window, async move |view, cx| {
            loop {
                let root = root.clone();
                let id = receipt.job_id.clone();
                let job = cx
                    .background_executor()
                    .spawn(async move { Queue::open_existing(root).ok().flatten()?.get(&id).ok() })
                    .await;
                let failed = match job {
                    Some(job) if job.generation_run == receipt.run => match job.state {
                        JobState::Done => false,
                        JobState::Failed if !job.claimable_state() => true,
                        JobState::Queued
                        | JobState::Running
                        | JobState::Analyzed
                        | JobState::Failed => {
                            cx.background_executor()
                                .timer(std::time::Duration::from_secs(3))
                                .await;
                            continue;
                        }
                    },
                    // A newer run, a removed job or a missed read calls for a
                    // fresh view of the saved text, never an automatic retry.
                    _ => false,
                };
                let _ = view.update_in(cx, |view, window, cx| {
                    // Keep the queued state until the fresh meeting has been
                    // applied. Otherwise the old snapshot offers another send.
                    let status = if failed {
                        Submission::Failed
                    } else {
                        Submission::AwaitingReload
                    };
                    view.translation
                        .submissions
                        .insert(language.clone(), status);
                    if failed {
                        view.state
                            .update(cx, |state, _| state.invalidate_generation_providers());
                        // All languages use the same provider list. Refresh
                        // the currently shown destination, even after a switch.
                        view.lookup_translation_providers(cx);
                    }
                    view.reload(window, cx);
                    cx.notify();
                });
                break;
            }
        });
        self.translation.submissions.insert(
            self.translation.language.clone(),
            Submission::Queued { _monitor: monitor },
        );
    }
}

#[cfg(test)]
mod tests {
    use crate::ui::kit;
    use broscribe_core::schema::{TranscriptTranslation, TranslatedSegment, sha256_hex};

    #[gpui::test]
    fn translation_failure_after_queueing_releases_the_retry_control(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::i18n::Key;
        use broscribe_core::queue::{Queue, TRANSLATE_KIND, translate_job_key};
        use broscribe_platform::fakes::FakeProcessProbe;
        let (meeting, visual, _, lib, synthetic, _dir) =
            super::super::tests::open_edited_rooted(cx, |_, _| {});
        let queue = Queue::open(lib.root()).unwrap();
        let key = translate_job_key(&synthetic.meeting, "fr");
        let job_id = lib
            .write(|tx| {
                queue.restart_finished(
                    tx,
                    TRANSLATE_KIND,
                    &key,
                    serde_json::json!({"meeting_id":synthetic.meeting,"lang":"fr"}),
                )
            })
            .unwrap();
        let run = queue.get(&job_id).unwrap().generation_run;
        queue
            .claim(&lib, &job_id, &FakeProcessProbe::new(4242))
            .unwrap()
            .unwrap()
            .fail_terminal(&lib, "Synthetic refusal")
            .unwrap();
        meeting.update_in(visual, |view, window, cx| {
            view.select_translation("fr", window, cx);
            view.follow_translation(super::Receipt { job_id, run }, window, cx);
            view.select_translation("", window, cx);
            assert_eq!(view.translation.outcome(), None);
            view.select_translation("fr", window, cx);
            assert_eq!(
                view.translation.outcome(),
                Some(Key::MeetingTranslationQueued)
            );
        });
        visual.run_until_parked();
        meeting.read_with(visual, |view, _| {
            assert_eq!(
                view.translation.outcome(),
                Some(Key::MeetingTranslationFailed)
            );
            assert!(!view.translation.submitting);
        });
    }

    #[gpui::test]
    fn translation_is_read_only_and_an_edited_turn_reverts_to_original(
        cx: &mut gpui::TestAppContext,
    ) {
        let (meeting, visual, _app, lib, synthetic, _dir) =
            super::super::tests::open_edited_rooted(cx, |m, _| {
                m.translations.insert(
                    "fr".into(),
                    TranscriptTranslation {
                        target_lang: "fr".into(),
                        provider: "fixture".into(),
                        destination: None,
                        model: None,
                        translated_at: broscribe_core::schema::now(),
                        source_fingerprint: broscribe_core::translation::source_fingerprint(m),
                        segments: m
                            .segments
                            .iter()
                            .map(|s| TranslatedSegment {
                                segment_id: s.id,
                                track: s.track.clone(),
                                start: s.start,
                                end: s.end,
                                source_text_sha256: sha256_hex(s.text.as_bytes()),
                                text: format!("Traduction {}", s.id),
                            })
                            .collect(),
                    },
                );
            });
        kit::dialog_gate::draw(visual);
        let original = visual.debug_bounds("transcript-tools").unwrap();
        let hint = visual.debug_bounds("transcript-navigation-hint").unwrap();
        meeting.update_in(visual, |view, window, cx| {
            // The first read predates the async result already present on disk.
            std::sync::Arc::make_mut(&mut view.data.as_mut().unwrap().meeting)
                .translations
                .clear();
            view.select_translation("fr", window, cx);
            view.open_transcript_text_edit(0, window, cx);
            let edit = view.line_edit.as_ref().unwrap().text().unwrap();
            edit.textarea.update(cx, |input, cx| {
                input.set_value("Synthetic correction", window, cx)
            });
            view.reload(window, cx);
        });
        visual.run_until_parked();
        meeting.update_in(visual, |view, window, cx| {
            assert!(!view.translation.active());
            assert!(view.translation_status(cx).is_none());
            view.queue_translation("fr", "stale", window, cx);
            assert!(!view.translation.submitting);
            let edit = view.line_edit.as_ref().unwrap().text().unwrap();
            assert_eq!(
                edit.textarea.read(cx).value().as_str(),
                "Synthetic correction"
            );
            // Another line can open its picker while this edit defers translation.
            view.start_line_naming(1, window, cx);
            assert!(view.naming.is_some());
            view.cancel_line_edit(window, cx);
            assert!(view.naming.is_none());
            assert!(view.translation.text(0, "").starts_with("Traduction"));
            view.start_line_naming(0, window, cx);
            view.open_transcript_text_edit(0, window, cx);
            view.open_transcript_split_edit(0, window, cx);
            view.preview_merge(0, window, cx);
            view.bookmark_line(0, window, cx);
            assert!(view.line_edit.is_none());
            assert!(view.pending_merge.is_none() && view.naming.is_none());
            assert!(view.bookmark_dialog.is_none());
        });
        kit::dialog_gate::draw(visual);
        assert_eq!(original, visual.debug_bounds("transcript-tools").unwrap());
        let credit = visual.debug_bounds("translation-credit").unwrap();
        assert_eq!(hint, credit);
        let mut m = lib.load_meeting(&synthetic.meeting).unwrap();
        m.segments[0].text = "Changed original".into();
        lib.write(|tx| tx.save_meeting(&m)).unwrap();
        meeting.update_in(visual, |view, w, cx| view.reload(w, cx));
        visual.run_until_parked();
        meeting.update_in(visual, |view, w, cx| {
            assert_eq!(view.translation.text(0, "original"), "original");
            assert!(view.translation.text(1, "").starts_with("Traduction"));
            // Replace all only counts what it finds in a translation.
            view.open_find(w, cx);
            for (input, text) in [(&view.find_input, "traduction"), (&view.replace_input, "x")] {
                input.update(cx, |input, cx| input.set_value(text, w, cx));
            }
            view.replace_all(w, cx);
            assert!(view.busy.is_none() && !view.find_hits.is_empty());
            assert_eq!(view.replacement.replaced, 0);
            assert_eq!(view.replacement.skipped, view.find_hits.len());
            view.select_translation("", w, cx);
            assert!(!view.translation.active());
        });
    }

    #[gpui::test]
    fn translated_find_uses_cached_folds_handles_accents_fallbacks_language_switch_and_reloads(
        cx: &mut gpui::TestAppContext,
    ) {
        let make_translation = |m: &broscribe_core::schema::Meeting,
                                lang: &str,
                                text_for: &dyn Fn(&broscribe_core::schema::Segment) -> String|
         -> TranscriptTranslation {
            TranscriptTranslation {
                target_lang: lang.into(),
                provider: "fixture".into(),
                destination: None,
                model: None,
                translated_at: broscribe_core::schema::now(),
                source_fingerprint: broscribe_core::translation::source_fingerprint(m),
                segments: m
                    .segments
                    .iter()
                    .map(|s| TranslatedSegment {
                        segment_id: s.id,
                        track: s.track.clone(),
                        start: s.start,
                        end: s.end,
                        source_text_sha256: sha256_hex(s.text.as_bytes()),
                        text: text_for(s),
                    })
                    .collect(),
            }
        };
        let (meeting, visual, _app, lib, synthetic, _dir) =
            super::super::tests::open_edited_rooted(cx, |m, _| {
                m.segments[0].text = "First original line".into();
                m.segments[1].text = "Second original line".into();
                let fr = make_translation(m, "fr", &|s| match s.id {
                    id if id == m.segments[0].id => "Café résumé initial".into(),
                    _ => format!("Autre ligne {}", s.id),
                });
                let es = make_translation(m, "es", &|s| match s.id {
                    id if id == m.segments[0].id => "Señor canción único".into(),
                    _ => format!("Otra línea {}", s.id),
                });
                m.translations.insert("fr".into(), fr);
                m.translations.insert("es".into(), es);
            });

        let find = |visual: &mut gpui::VisualTestContext, query: &str| -> Vec<usize> {
            meeting.update_in(visual, |view, window, cx| {
                if !view.find_open {
                    view.open_find(window, cx);
                }
                view.find_input.update(cx, |input, cx| {
                    input.set_value(query.to_owned(), window, cx)
                });
                view.update_find(cx);
                view.find_hits.clone()
            })
        };

        // 1) French active: accent/case folding hits line 0; status is clean (not stale).
        meeting.update_in(visual, |view, w, cx| {
            view.select_translation("fr", w, cx);
            assert!(view.translation.active());
            assert!(!view.translation.any_stale());
            assert!(view.translation_status(cx).is_none());
        });
        assert_eq!(find(visual, "CAFE"), vec![0]);
        assert_eq!(find(visual, "resume"), vec![0]);
        assert!(find(visual, "cancion").is_empty());

        // 2) Switching languages updates cached folds immediately.
        meeting.update_in(visual, |view, w, cx| {
            view.select_translation("es", w, cx);
            assert!(!view.translation.any_stale());
        });
        assert_eq!(find(visual, "senor"), vec![0]);
        assert_eq!(find(visual, "cancion"), vec![0]);
        assert!(find(visual, "resume").is_empty());

        // Switching back to original searches original folded text.
        meeting.update_in(visual, |view, w, cx| view.select_translation("", w, cx));
        assert_eq!(find(visual, "first original"), vec![0]);
        assert!(find(visual, "senor").is_empty());

        // 3) Edit segment 0 on disk: French falls back on line 0, sets any_stale,
        // and Find matches the edited fallback original (not the stale French text).
        meeting.update_in(visual, |view, w, cx| view.select_translation("fr", w, cx));
        let mut edited = lib.load_meeting(&synthetic.meeting).unwrap();
        edited.segments[0].text = "Éclair fallback edited".into();
        lib.write(|tx| tx.save_meeting(&edited)).unwrap();
        meeting.update_in(visual, |view, w, cx| view.reload(w, cx));
        visual.run_until_parked();
        meeting.update(visual, |view, cx| {
            assert!(view.translation.active());
            assert!(view.translation.any_stale());
            assert!(view.translation_status(cx).is_some());
        });
        assert_eq!(find(visual, "eclair"), vec![0]);
        assert!(find(visual, "resume").is_empty());

        // 4) Reloading with a refreshed French translation replaces cached hits and clears stale.
        let mut updated = lib.load_meeting(&synthetic.meeting).unwrap();
        let fr_new = make_translation(&updated, "fr", &|s| match s.id {
            id if id == updated.segments[0].id => "Nouveau résumé brillant".into(),
            _ => format!("Autre ligne {}", s.id),
        });
        updated.translations.insert("fr".into(), fr_new);
        lib.write(|tx| tx.save_meeting(&updated)).unwrap();
        meeting.update_in(visual, |view, w, cx| view.reload(w, cx));
        visual.run_until_parked();
        meeting.update(visual, |view, cx| {
            assert!(view.translation.active());
            assert!(!view.translation.any_stale());
            assert!(view.translation_status(cx).is_none());
        });
        assert_eq!(find(visual, "brillant"), vec![0]);
        assert!(find(visual, "eclair").is_empty());
    }

    #[gpui::test]
    fn translation_monitor_waits_through_retry_backoff_until_retry_succeeds(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::i18n::Key;
        use broscribe_core::queue::{JobState, Queue, TRANSLATE_KIND, translate_job_key};
        use broscribe_platform::fakes::FakeProcessProbe;

        let (meeting, visual, _, lib, synthetic, _dir) =
            super::super::tests::open_edited_rooted(cx, |_, _| {});
        let queue = Queue::open(lib.root()).unwrap();
        let key = translate_job_key(&synthetic.meeting, "fr");
        let job_id = lib
            .write(|tx| {
                queue.restart_finished(
                    tx,
                    TRANSLATE_KIND,
                    &key,
                    serde_json::json!({"meeting_id": synthetic.meeting, "lang": "fr"}),
                )
            })
            .unwrap();
        let run = queue.get(&job_id).unwrap().generation_run;

        // First attempt fails transiently and releases its lease: job stays claimable_state
        // even while waiting out a future not_before backoff.
        let lease = queue
            .claim(&lib, &job_id, &FakeProcessProbe::new(4242))
            .unwrap()
            .unwrap();
        lease.fail(&lib, "Transient timeout").unwrap();
        lease.release(&lib).unwrap();
        let job_path = lib
            .root()
            .join(".queue")
            .join(job_id.as_str())
            .join("job.json");
        let mut raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&job_path).unwrap()).unwrap();
        let future = (chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc3339();
        raw.as_object_mut()
            .unwrap()
            .insert("not_before".into(), serde_json::json!(future));
        std::fs::write(&job_path, serde_json::to_vec(&raw).unwrap()).unwrap();
        let failed_job = queue.get(&job_id).unwrap();
        assert!(failed_job.claimable_state());
        assert!(!failed_job.is_claimable());

        meeting.update_in(visual, |view, window, cx| {
            view.select_translation("fr", window, cx);
            view.follow_translation(
                super::Receipt {
                    job_id: job_id.clone(),
                    run,
                },
                window,
                cx,
            );
        });
        visual.run_until_parked();
        visual
            .executor()
            .advance_clock(std::time::Duration::from_secs(3));
        visual.run_until_parked();
        meeting.read_with(visual, |view, _| {
            assert_eq!(
                view.translation.outcome(),
                Some(Key::MeetingTranslationQueued),
                "retryable failure must keep watching instead of reporting final failure"
            );
        });

        // Expire the retry backoff so the worker can claim and publish the same run.
        raw.as_object_mut().unwrap().remove("not_before");
        std::fs::write(&job_path, serde_json::to_vec(&raw).unwrap()).unwrap();

        let mut updated = lib.load_meeting(&synthetic.meeting).unwrap();
        updated.translations.insert(
            "fr".into(),
            TranscriptTranslation {
                target_lang: "fr".into(),
                provider: "fixture".into(),
                destination: None,
                model: None,
                translated_at: broscribe_core::schema::now(),
                source_fingerprint: broscribe_core::translation::source_fingerprint(&updated),
                segments: updated
                    .segments
                    .iter()
                    .map(|s| TranslatedSegment {
                        segment_id: s.id,
                        track: s.track.clone(),
                        start: s.start,
                        end: s.end,
                        source_text_sha256: sha256_hex(s.text.as_bytes()),
                        text: format!("Réessai {}", s.id),
                    })
                    .collect(),
            },
        );
        lib.write(|tx| tx.save_meeting(&updated)).unwrap();
        queue
            .claim(&lib, &job_id, &FakeProcessProbe::new(4242))
            .unwrap()
            .unwrap()
            .commit(&lib, JobState::Done, |_, _| Ok(()))
            .unwrap();

        visual
            .executor()
            .advance_clock(std::time::Duration::from_secs(3));
        visual.run_until_parked();
        meeting.read_with(visual, |view, _| {
            assert_eq!(view.translation.outcome(), None);
            assert!(view.translation.active());
            assert!(view.translation.text(0, "").starts_with("Réessai"));
        });
    }

    #[gpui::test]
    fn translation_reload_remeasures_shrinking_anchor_and_offscreen_rows(
        cx: &mut gpui::TestAppContext,
    ) {
        use broscribe_core::SpeakerId;
        use broscribe_core::schema::Segment;
        use gpui::px;

        let s1 = SpeakerId::new(1).unwrap();
        let s2 = SpeakerId::new(2).unwrap();
        let long_text = "Long synthetic original sentence that wraps across many visual lines in the transcript viewport. ".repeat(8);
        let (meeting, visual, _app, lib, synthetic, _dir) =
            super::super::tests::open_edited_rooted(cx, |m, _| {
                m.segments = (0..80u32)
                    .map(|ix| {
                        let speaker = if ix % 2 == 0 { s1 } else { s2 };
                        Segment::new(
                            ix + 1,
                            "system",
                            Some(speaker),
                            f64::from(ix) * 3.0,
                            f64::from(ix) * 3.0 + 2.5,
                            long_text.clone(),
                        )
                    })
                    .collect();
            });
        // Pick French before any saved translation exists, then measure a later
        // row so GPUI caches its pre-translation height.
        meeting.update_in(visual, |view, w, cx| {
            view.select_translation("fr", w, cx);
            assert!(!view.translation.active());
        });
        let tail_row = 75usize;
        let item_tail = meeting.read_with(visual, |view, _| view.transcript_item(tail_row));
        meeting.update_in(visual, |view, _, cx| {
            view.transcript_list.scroll_to(gpui::ListOffset {
                item_ix: item_tail,
                offset_in_item: px(0.),
            });
            cx.notify();
        });
        kit::dialog_gate::draw(visual);
        assert!(
            meeting.read_with(visual, |view, _| view
                .transcript_list
                .bounds_for_item(item_tail)
                .is_some()),
            "tail row should be measured when scrolled into view"
        );

        // Scroll up to long row 1 and focus it while the measured tail row sits
        // well beyond the viewport and overdraw (its cached bounds remain Some).
        let anchor_row = 1usize;
        let item_anchor = meeting.read_with(visual, |view, _| view.transcript_item(anchor_row));
        meeting.update_in(visual, |view, w, cx| {
            view.transcript_list.scroll_to(gpui::ListOffset {
                item_ix: item_anchor,
                offset_in_item: px(0.),
            });
            view.transcript_rows[anchor_row].focus(w, cx);
            cx.notify();
        });
        kit::dialog_gate::draw(visual);
        let orig_height = meeting
            .read_with(visual, |view, _| {
                assert!(
                    view.transcript_list.bounds_for_item(item_tail).is_some(),
                    "tail row keeps its pre-translation measurement while off-screen below"
                );
                view.transcript_list
                    .bounds_for_item(item_anchor)
                    .map(|b| b.size.height)
            })
            .expect("anchor row measured");
        let partial_offset = (orig_height - px(10.)).max(px(80.));
        meeting.update_in(visual, |view, _, cx| {
            view.transcript_list.scroll_to(gpui::ListOffset {
                item_ix: item_anchor,
                offset_in_item: partial_offset,
            });
            cx.notify();
        });
        kit::dialog_gate::draw(visual);
        assert_eq!(
            meeting.read_with(visual, |view, _| view.transcript_list.logical_scroll_top()),
            gpui::ListOffset {
                item_ix: item_anchor,
                offset_in_item: partial_offset,
            }
        );
        assert!(
            meeting.read_with(visual, |view, _| view
                .transcript_list
                .bounds_for_item(item_tail)
                .is_some()),
            "tail row measurement must still be present right before reload"
        );

        // A compact saved translation arrives externally and reloads the meeting.
        let mut updated = lib.load_meeting(&synthetic.meeting).unwrap();
        updated.translations.insert(
            "fr".into(),
            TranscriptTranslation {
                target_lang: "fr".into(),
                provider: "fixture".into(),
                destination: None,
                model: None,
                translated_at: broscribe_core::schema::now(),
                source_fingerprint: broscribe_core::translation::source_fingerprint(&updated),
                segments: updated
                    .segments
                    .iter()
                    .map(|s| TranslatedSegment {
                        segment_id: s.id,
                        track: s.track.clone(),
                        start: s.start,
                        end: s.end,
                        source_text_sha256: sha256_hex(s.text.as_bytes()),
                        text: "Court.".into(),
                    })
                    .collect(),
            },
        );
        lib.write(|tx| tx.save_meeting(&updated)).unwrap();
        meeting.update_in(visual, |view, w, cx| view.reload(w, cx));
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);

        meeting.update_in(visual, |view, w, _| {
            assert!(view.translation.active());
            assert!(
                view.transcript_rows[anchor_row].is_focused(w),
                "focused row must stay focused after translation reload"
            );
            assert!(
                view.transcript_list.bounds_for_item(item_tail).is_none(),
                "off-screen tail row must drop its stale pre-translation measurement"
            );
            let new_height = view
                .transcript_list
                .bounds_for_item(item_anchor)
                .expect("anchor row re-measured")
                .size
                .height;
            assert!(
                new_height < partial_offset,
                "compact translation ({new_height:?}) should be shorter than partial offset ({partial_offset:?})"
            );
            let top = view.transcript_list.logical_scroll_top();
            assert_eq!(top.item_ix, item_anchor, "scroll anchor item must be preserved");
            assert!(
                top.offset_in_item <= new_height,
                "shrinking anchor offset ({:?}) must clamp to new row height ({:?})",
                top.offset_in_item,
                new_height
            );
        });

        // An unchanged reload must not clear existing measured bounds.
        meeting.update_in(visual, |view, w, cx| view.reload(w, cx));
        visual.run_until_parked();
        assert!(
            meeting.read_with(visual, |view, _| view
                .transcript_list
                .bounds_for_item(item_anchor)
                .is_some()),
            "unchanged reload must not invalidate transcript row measurements"
        );
    }
}
