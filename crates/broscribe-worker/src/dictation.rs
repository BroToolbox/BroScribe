//! Local microphone recognition and opt-in text transforms, on a dedicated pipe.

use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use broscribe_core::config::Config;
use broscribe_core::dictation::{
    DictationStore, MAX_TEXT_BYTES, RewriteReview, clean_dictation_text, rewrite_warning,
};
use broscribe_core::{Error, Result};
use broscribe_ipc::dictation::{DictationText, MAX_CAPTURE_SECONDS, WorkerReply, WorkerRequest};
use broscribe_models::llm::{LlmProvider, ProviderRegistry, SearchPaths};
use broscribe_models::{
    Asr, AsrLanguage, ExecutionContext, Health, ModelStore, Registry, Role, SherpaProvider, Vad,
};
use broscribe_pipeline::audio::{TARGET_RATE, decode_16k};
use broscribe_pipeline::dictation::{TRANSLATE, rewrite_instruction, transform};
use broscribe_platform::SecretStore;
use broscribe_platform_native::NativePlatform;

const MAX_WINDOW: usize = 28 * TARGET_RATE as usize;
const QUIET_SEARCH: usize = 3 * TARGET_RATE as usize;
const ENERGY_FRAME: usize = TARGET_RATE as usize / 50;
const SPEECH_FLOOR: f32 = 0.003;

pub fn run(data_dir: &Path) -> Result<()> {
    let (send, mut receive) = mpsc::sync_channel(2);
    let stopped = Arc::new(AtomicBool::new(false));
    let active_cancels: Arc<Mutex<VecDeque<Arc<AtomicBool>>>> =
        Arc::new(Mutex::new(VecDeque::new()));
    let reader_stopped = stopped.clone();
    let reader_cancels = active_cancels.clone();
    std::thread::spawn(move || {
        read_commands(
            std::io::stdin().lock(),
            send,
            &reader_stopped,
            &reader_cancels,
        )
    });
    let mut worker = Worker {
        data_dir,
        asr: None,
        loaded_model: None,
        local_config: None,
        decoders: NativePlatform::decoder_chain(),
        exec_ctx: None,
        secret_store: None,
    };
    while let Ok((request, cancelled)) = receive.recv() {
        if stopped.load(Ordering::Acquire)
            || matches!(
                request,
                WorkerRequest::Shutdown | WorkerRequest::TargetDecision { .. }
            )
        {
            break;
        }
        let fence = request.fence().cloned();
        let answers = &mut receive;
        let outcome = worker.handle(request, &cancelled, &mut move |reply| {
            write_reply(&mut std::io::stdout().lock(), &reply)?;
            wait_for_target(answers, &reply)
        });
        {
            let mut flags = active_cancels.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = flags.iter().position(|f| Arc::ptr_eq(f, &cancelled)) {
                flags.remove(pos);
            }
        }
        let reply = match outcome {
            _ if cancelled.load(Ordering::Acquire) => break,
            Ok(reply) => reply,
            Err(error) => {
                let code = error.code().into();
                match fence {
                    Some(fence) => WorkerReply::Failed { fence, code },
                    None => WorkerReply::WarmupFailed { code },
                }
            }
        };
        write_reply(&mut std::io::stdout().lock(), &reply)?;
    }
    Ok(())
}

fn wait_for_target(
    answers: &mpsc::Receiver<(WorkerRequest, Arc<AtomicBool>)>,
    reply: &WorkerReply,
) -> Result<()> {
    let WorkerReply::CheckTarget { fence, attempt } = reply else {
        return Ok(());
    };
    // Inference is serialized. Consume exactly the next answer on our
    // private pipe. A stale answer cannot authorize a different request.
    match answers.recv_timeout(std::time::Duration::from_secs(2)) {
        Ok((
            WorkerRequest::TargetDecision {
                fence: current,
                attempt: n,
                allowed: true,
            },
            _,
        )) if current == *fence && n == *attempt => Ok(()),
        _ => Err(target_blocked()),
    }
}

fn write_reply(out: &mut impl Write, reply: &WorkerReply) -> Result<()> {
    serde_json::to_writer(&mut *out, reply).map_err(std::io::Error::other)?;
    writeln!(out)?;
    Ok(out.flush()?)
}

/// Read independently of inference so a Cancel reaches both the active request
/// and any queued requests while the worker is decoding or waiting for a
/// provider.
fn read_commands(
    mut input: impl BufRead,
    send: mpsc::SyncSender<(WorkerRequest, Arc<AtomicBool>)>,
    stopped: &AtomicBool,
    active_cancels: &Mutex<VecDeque<Arc<AtomicBool>>>,
) {
    let cancel_all = || {
        let flags = active_cancels.lock().unwrap_or_else(|e| e.into_inner());
        for flag in flags.iter() {
            flag.store(true, Ordering::Release);
        }
    };
    loop {
        let mut line = Vec::new();
        let mut limited = std::io::Read::take(&mut input, broscribe_ipc::MAX_LINE_BYTES as u64);
        if !matches!(limited.read_until(b'\n', &mut line), Ok(1..))
            || line.len() >= broscribe_ipc::MAX_LINE_BYTES
        {
            break;
        }
        match serde_json::from_slice::<WorkerRequest>(&line) {
            Ok(WorkerRequest::Cancel) => cancel_all(),
            Ok(answer @ WorkerRequest::TargetDecision { .. }) => {
                if send
                    .try_send((answer, Arc::new(AtomicBool::new(false))))
                    .is_err()
                {
                    break;
                }
            }
            Ok(WorkerRequest::Shutdown) | Err(_) => break,
            Ok(request) => {
                let flag = Arc::new(AtomicBool::new(false));
                {
                    let mut flags = active_cancels.lock().unwrap_or_else(|e| e.into_inner());
                    flags.push_back(flag.clone());
                }
                if send.try_send((request, flag.clone())).is_err() {
                    let mut flags = active_cancels.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(pos) = flags.iter().position(|f| Arc::ptr_eq(f, &flag)) {
                        flags.remove(pos);
                    }
                    break;
                }
            }
        }
    }
    cancel_all();
    stopped.store(true, Ordering::Release);
}

struct Worker<'a> {
    data_dir: &'a Path,
    asr: Option<Box<dyn Asr + Send>>,
    // The configuration can change between warmup and the final reply.
    loaded_model: Option<String>,
    local_config: Option<Config>,
    decoders: broscribe_platform::DecoderChain,
    /// Reused across warm AI-transform requests so TLS trust store loading and
    /// HTTP keep-alive pools are not rebuilt on every dictation.
    exec_ctx: Option<ExecutionContext>,
    secret_store: Option<Box<dyn SecretStore>>,
}

impl Worker<'_> {
    fn handle(
        &mut self,
        request: WorkerRequest,
        cancelled: &AtomicBool,
        progress: &mut (impl FnMut(WorkerReply) -> Result<()> + Send),
    ) -> Result<WorkerReply> {
        check_cancelled(cancelled)?;
        let (config, fresh_err) = match (&request, Config::load_effective(self.data_dir)) {
            (_, Ok((config, _))) => {
                self.local_config = Some(config.clone());
                (config, None)
            }
            (WorkerRequest::Warmup, Err(error)) => return Err(error),
            (_, Err(error)) => match self.local_config.clone() {
                Some(saved) => (saved, Some(error)),
                None => return Err(error),
            },
        };
        if self.asr.is_none() && matches!(request, WorkerRequest::Warmup) {
            let model = config
                .dictation
                .asr_model
                .as_deref()
                .unwrap_or(&config.profile.asr);
            self.asr = Some(SherpaProvider::from_data_dir(self.data_dir)?.load_any_asr(model)?);
            self.loaded_model = Some(model.to_owned());
        }
        let asr = self
            .asr
            .as_deref_mut()
            .ok_or_else(|| Error::NotConfigured("dictation ASR needs warmup".into()))?;
        apply_hotwords(asr, &config.hotwords)?;
        let literal = matches!(request, WorkerRequest::FinishLiteral { .. });
        let check_speech = matches!(
            request,
            WorkerRequest::Finish {
                check_speech: true,
                verify_target: true,
                ..
            }
        ) && fresh_err.is_none()
            && config.visual_context.dictation;
        let (fence, wav, transforms) = match request {
            WorkerRequest::Warmup => return Ok(WorkerReply::Ready),
            WorkerRequest::TranscribeChunk { fence, wav }
            | WorkerRequest::FinishLiteral { fence, wav } => (fence, wav, None),
            WorkerRequest::Finish {
                check_speech: _,
                fence,
                wav,
                ai_rewrite,
                translate_to,
                report_transform_inputs,
                verify_target,
            } => (
                fence,
                wav,
                Some((
                    ai_rewrite,
                    translate_to,
                    report_transform_inputs,
                    verify_target,
                )),
            ),
            WorkerRequest::Cancel
            | WorkerRequest::Shutdown
            | WorkerRequest::TargetDecision { .. } => {
                unreachable!("handled by the command reader")
            }
        };
        check_cancelled(cancelled)?;
        let audio = decode_16k(&self.decoders, &wav)?;
        let language = config.dictation.language.as_deref();
        check_cancelled(cancelled)?;
        let detector = if check_speech {
            speech_detector(self.data_dir, &config.profile.vad)
        } else {
            None
        };
        let (raw, cleanup_language, speech_detected) =
            recognize(asr, &audio.samples, language, detector, cancelled)?;
        // Literal requests have no path to cleanup, translation or providers.
        if literal {
            return Ok(WorkerReply::Finished {
                fence,
                speech_detected: false,
                result: DictationText {
                    asr_model: self.loaded_model.clone(),
                    text: raw,
                    original_text: None,
                    source_language: language.map(str::to_owned),
                    target_language: None,
                    ai_rewritten: false,
                },
            });
        }
        let Some((rewrite, target, report_transform_inputs, verify_target)) = transforms else {
            return Ok(WorkerReply::Partial { fence, text: raw });
        };
        let cleaned = if !rewrite && target.is_none() {
            DictationStore::new(self.data_dir).plain_text(
                &raw,
                cleanup_language.as_deref(),
                config.dictation.remove_hesitations,
            )
        } else if config.dictation.remove_hesitations {
            clean_dictation_text(&raw, cleanup_language.as_deref())
        } else {
            raw.clone()
        };
        let mut result = DictationText {
            asr_model: None,
            text: cleaned,
            original_text: None,
            source_language: language.map(str::to_owned),
            target_language: None,
            ai_rewritten: false,
        };
        if !result.text.is_empty() && (target.is_some() || rewrite) {
            let progress = Mutex::new(progress);
            let send = |reply| progress.lock().unwrap_or_else(|e| e.into_inner())(reply);
            let report = |input: &DictationText| {
                if report_transform_inputs {
                    send(WorkerReply::TransformInput {
                        fence: fence.clone(),
                        result: DictationText {
                            // Until the last transform finishes, distinguish a
                            // matching original from one too long to retain.
                            original_text: (raw.len() <= MAX_TEXT_BYTES).then(|| raw.clone()),
                            ..input.clone()
                        },
                    })?;
                } else if input.target_language.is_none() {
                    // Legacy agents understand only the first progress reply.
                    send(WorkerReply::Recognized {
                        fence: fence.clone(),
                        text: input.text.clone(),
                        source_language: input.source_language.clone(),
                    })?;
                }
                Ok(())
            };
            report(&result)?;
            check_cancelled(cancelled)?;
            if let Some(error) = fresh_err {
                return Err(error);
            }
            if !verify_target {
                return Err(target_blocked());
            }
            let attempt = AtomicU64::new(0);
            let verify = || {
                send(WorkerReply::CheckTarget {
                    fence: fence.clone(),
                    attempt: attempt.fetch_add(1, Ordering::Relaxed) + 1,
                })
                .is_ok()
            };
            // Reject a lost target before opening secrets or probing an
            // executable. This does not authorize any later text handoff.
            if !verify() {
                return Err(target_blocked());
            }
            check_cancelled(cancelled)?;
            let secret_store = self
                .secret_store
                .get_or_insert_with(|| NativePlatform::secret_store(self.data_dir));
            let exec_ctx = self.exec_ctx.get_or_insert_with(|| {
                ExecutionContext::new(
                    NativePlatform::process_tree_control(),
                    NativePlatform::trust_store(),
                )
            });
            let transform_outcome: Result<Option<RewriteReview>> = (|| {
                let (providers, _) = broscribe_pipeline::enrich::open_llm_providers_at(
                    &config,
                    &ProviderRegistry::load_with_config(self.data_dir, &config)?,
                    &SearchPaths::from_env(),
                    secret_store.as_ref(),
                    None,
                    None,
                    exec_ctx,
                    self.data_dir,
                )?;
                let providers: Vec<_> = providers.iter().map(Box::as_ref).collect();
                let custom = config.dictation.ai_prompt.as_deref().unwrap_or_default();
                apply_transforms(
                    &providers,
                    &mut result,
                    target,
                    rewrite.then_some((custom, cleanup_language.as_deref())),
                    cancelled,
                    &verify,
                    report,
                )
            })();
            // Drop a cached context if an HTTPS probe found the OS trust store
            // unavailable (even if a local/CLI fallback succeeded), without
            // eagerly probing TLS when only non-HTTPS providers ran.
            if exec_ctx.tls_is_unavailable() {
                self.exec_ctx = None;
            }
            if let Some(review) = transform_outcome? {
                check_cancelled(cancelled)?;
                return Ok(WorkerReply::ReviewRewrite { fence, review });
            }
        }
        // A missing oversized original must not look like the processed text
        // also came directly from recognition.
        let speech_detected = speech_detected && raw.len() <= MAX_TEXT_BYTES;
        result.original_text = (result.text != raw && raw.len() <= MAX_TEXT_BYTES).then_some(raw);
        check_cancelled(cancelled)?;
        Ok(WorkerReply::Finished {
            fence,
            result,
            speech_detected,
        })
    }
}

// Restrict this optional check to a verified local model from the shipped
// registry. The built-in WebRTC detector also triggered on loud noise.
fn speech_detector(data_dir: &Path, id: &str) -> Option<Box<dyn Vad + Send>> {
    let provider = SherpaProvider::from_data_dir(data_dir).ok()?;
    let entry = provider.registry().require_as(id, Role::Vad).ok()?;
    if entry.is_built_in()
        || Registry::builtin().ok()?.get(id)? != entry
        || !matches!(
            ModelStore::new(data_dir).doctor(entry, true),
            Ok(Health::Installed)
        )
    {
        return None;
    }
    provider.load_vad(id).ok()
}

fn apply_hotwords(asr: &mut dyn Asr, hotwords: &[String]) -> Result<()> {
    if asr.accepts_hotwords() {
        asr.set_hotwords(hotwords)?;
    }
    Ok(())
}

fn target_blocked() -> Error {
    Error::Service {
        code: broscribe_core::dictation::DICTATION_TARGET_BLOCKED,
        message: "The original editor could not be verified.".into(),
    }
}

fn check_cancelled(flag: &AtomicBool) -> Result<()> {
    if flag.load(Ordering::Acquire) {
        return Err(Error::Service {
            code: "interrupted",
            message: "Dictation was cancelled.".into(),
        });
    }
    Ok(())
}

fn recognize(
    asr: &dyn Asr,
    samples: &[f32],
    language: Option<&str>,
    mut detector: Option<Box<dyn Vad + Send>>,
    cancelled: &AtomicBool,
) -> Result<(String, Option<String>, bool)> {
    let mut text = Vec::new();
    let mut consensus = None;
    let mut remaining = &samples[..samples
        .len()
        .min(MAX_CAPTURE_SECONDS as usize * TARGET_RATE as usize)];
    while !remaining.is_empty() {
        check_cancelled(cancelled)?;
        let end = if remaining.len() > MAX_WINDOW {
            // Prefer a quiet point near the window boundary; continuous speech
            // still gets a hard 28-second ceiling on each inference.
            (0..=QUIET_SEARCH / ENERGY_FRAME)
                .map(|steps| MAX_WINDOW - steps * ENERGY_FRAME)
                .find(|&pos| rms(&remaining[pos - ENERGY_FRAME..pos]) < SPEECH_FLOOR)
                .unwrap_or(MAX_WINDOW)
        } else {
            remaining.len()
        };
        let (window, rest) = remaining.split_at(end);
        if window
            .chunks(ENERGY_FRAME)
            .any(|frame| rms(frame) >= SPEECH_FLOOR)
        {
            let (result, reported) = asr.transcribe_with_language(window, language)?;
            if !result.text.trim().is_empty() {
                // Speech elsewhere in a long dictation cannot vouch for a
                // noisy window. Losing evidence never loses the transcript.
                if let Some(vad) = detector.as_mut() {
                    check_cancelled(cancelled)?;
                    if !vad.segments(window).is_ok_and(|spans| !spans.is_empty()) {
                        detector = None;
                    }
                }
                // Cleanup runs on the joined text. A single unknown or
                // conflicting window must disable language-specific rules
                // for the whole utterance, even if later windows agree.
                consensus = Some(match consensus {
                    Some(previous) if previous != reported => AsrLanguage::Unreported,
                    _ => reported,
                });
                text.push(result.text.trim().to_owned());
            }
        }
        remaining = rest;
    }
    check_cancelled(cancelled)?;
    let cleanup_language = match consensus {
        Some(AsrLanguage::Accepted(code) | AsrLanguage::Detected(code)) => Some(code),
        Some(AsrLanguage::Skipped | AsrLanguage::Unreported) | None => None,
    };
    let speech_detected = detector.is_some() && !text.is_empty();
    Ok((text.join(" "), cleanup_language, speech_detected))
}

fn rms(samples: &[f32]) -> f32 {
    broscribe_platform::capture::levels(samples).1
}

fn apply_transforms(
    providers: &[&dyn LlmProvider],
    result: &mut DictationText,
    target: Option<String>,
    rewrite: Option<(&str, Option<&str>)>,
    cancelled: &AtomicBool,
    verify_target: &(dyn Fn() -> bool + Sync),
    mut report: impl FnMut(&DictationText) -> Result<()>,
) -> Result<Option<RewriteReview>> {
    if let Some(tag) = target {
        result.text = transform(
            providers,
            TRANSLATE,
            Some(&tag),
            &result.text,
            cancelled,
            verify_target,
        )?;
        result.target_language = Some(tag);
        if rewrite.is_some() {
            report(result)?;
        }
    }
    if let Some((custom, recognized_language)) = rewrite {
        let custom = (!custom.is_empty()).then_some(custom);
        check_cancelled(cancelled)?;
        let suggestion = transform(
            providers,
            &rewrite_instruction(custom),
            result
                .target_language
                .as_deref()
                .or(result.source_language.as_deref()),
            &result.text,
            cancelled,
            verify_target,
        )?;
        // This is a valid response, not a transport/JSON failure. A
        // warning must never trigger retries or provider fallback.
        // A requested language can disambiguate "no" for this warning
        // when the decoder reports none. It never controls cleanup.
        let language = result
            .target_language
            .as_deref()
            .or(recognized_language)
            .or(result.source_language.as_deref());
        if let Some(warning) = rewrite_warning(&result.text, &suggestion, language, custom) {
            return Ok(Some(RewriteReview {
                warning,
                suggestion,
            }));
        }
        result.text = suggestion;
        result.ai_rewritten = true;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use broscribe_models::AsrOutput;
    use broscribe_models::llm::FakeLlm;
    use serde_json::json;

    use super::*;

    #[derive(Default)]
    struct TestAsr {
        accepts: bool,
        hints: Vec<Vec<String>>,
        calls: Arc<Mutex<Vec<usize>>>,
    }

    impl Asr for TestAsr {
        fn transcribe(&self, samples: &[f32]) -> Result<AsrOutput> {
            self.calls.lock().unwrap().push(samples.len());
            Ok(AsrOutput {
                text: "quero um café. the the answer".into(),
                ..AsrOutput::default()
            })
        }

        fn accepts_hotwords(&self) -> bool {
            self.accepts
        }

        fn set_hotwords(&mut self, hints: &[String]) -> Result<()> {
            self.hints.push(hints.to_vec());
            Ok(())
        }
    }

    #[test]
    fn hotwords_are_passed_only_to_supporting_runtimes() {
        let mut asr = TestAsr::default();
        let hints = vec!["Synthetic name".into()];
        apply_hotwords(&mut asr, &hints).unwrap();
        assert!(asr.hints.is_empty());
        asr.accepts = true;
        apply_hotwords(&mut asr, &hints).unwrap();
        apply_hotwords(&mut asr, &[]).unwrap();
        assert_eq!(asr.hints, [hints, vec![]]);
    }

    #[test]
    fn custom_rewrite_instructions_extend_the_default() {
        let instruction = rewrite_instruction(Some("Use short sentences."));
        assert!(instruction.starts_with("Rewrite the supplied dictation"));
        assert!(instruction.ends_with("Use short sentences."));
    }

    #[test]
    fn speech_is_required_in_every_window_that_contributes_words() {
        let cancelled = AtomicBool::new(false);
        let asr = TestAsr::default();
        let decode = |samples: &[f32]| {
            let vad = Box::new(broscribe_models::fakes::EnergyVad::default());
            recognize(&asr, samples, None, Some(vad), &cancelled).unwrap()
        };
        let mut samples = vec![0.25; MAX_WINDOW + TARGET_RATE as usize];
        let (words, _, detected) = decode(&samples);
        assert!(detected);
        let (ordinary, _, detected) = recognize(&asr, &samples, None, None, &cancelled).unwrap();
        assert!(!detected);
        assert_eq!(ordinary, words);

        // Above the ASR floor, below the fake detector's speech threshold.
        // The ASR still produces exactly the same words in both windows.
        for quiet in [0..MAX_WINDOW, MAX_WINDOW..samples.len()] {
            samples.fill(0.25);
            samples[quiet].fill(0.005);
            let (mixed, _, detected) = decode(&samples);
            assert_eq!(mixed, ordinary);
            assert!(!detected);
        }
        samples.fill(0.);
        assert_eq!(decode(&samples), (String::new(), None, false));
    }

    #[test]
    fn audio_is_split_at_quiet_boundaries_and_hard_capped_per_decode() {
        let asr = TestAsr::default();
        let mut speech = vec![0.25; TARGET_RATE as usize * 60];
        let quiet = MAX_WINDOW - TARGET_RATE as usize;
        speech[quiet - ENERGY_FRAME..quiet].fill(0.);
        let (output, language, _) =
            recognize(&asr, &speech, None, None, &AtomicBool::new(false)).unwrap();
        assert_eq!(output, ["quero um café. the the answer"; 3].join(" "));
        assert_eq!(language, None);
        let calls = asr.calls.lock().unwrap();
        assert_eq!(calls[0], quiet);
        assert!(calls.iter().all(|&n| n <= MAX_WINDOW));
        assert_eq!(calls.iter().sum::<usize>(), speech.len());
    }

    #[test]
    fn only_consistent_nonempty_decodes_can_select_cleanup_rules() {
        use AsrLanguage::{Accepted, Detected, Unreported};

        struct Script(Mutex<VecDeque<(&'static str, AsrLanguage)>>);
        impl Asr for Script {
            fn transcribe(&self, _: &[f32]) -> Result<AsrOutput> {
                unreachable!()
            }
            fn transcribe_with_language(
                &self,
                _: &[f32],
                hint: Option<&str>,
            ) -> Result<(AsrOutput, AsrLanguage)> {
                let (text, decision) = self.0.lock().unwrap().pop_front().unwrap();
                if let Accepted(code) = &decision {
                    assert_eq!(hint, Some(code.as_str()));
                }
                Ok((
                    AsrOutput {
                        text: text.into(),
                        ..Default::default()
                    },
                    decision,
                ))
            }
            fn accepts_hotwords(&self) -> bool {
                false
            }
        }

        let speech = vec![0.25; 3 * MAX_WINDOW];
        let pt = || Detected("pt".into());
        let en = || Detected("en".into());
        for (requested, windows, expected) in [
            (
                Some("en"),
                [
                    ("the", Accepted("en".into())),
                    ("the answer", Accepted("en".into())),
                    ("", Unreported),
                ],
                "The answer",
            ),
            (
                None,
                [("eu", pt()), (" ", Unreported), ("eu quero um café", pt())],
                "Eu quero um café",
            ),
            (
                None,
                [("the the", en()), ("quero um", pt()), ("café", en())],
                "The the quero um café",
            ),
            (
                None,
                [("the the", Unreported), ("um", en()), ("answer", en())],
                "The the um answer",
            ),
        ] {
            let asr = Script(Mutex::new(windows.into()));
            let (raw, language, _) =
                recognize(&asr, &speech, requested, None, &AtomicBool::new(false)).unwrap();
            assert_eq!(clean_dictation_text(&raw, language.as_deref()), expected);
        }
    }

    #[test]
    fn only_a_matching_positive_answer_on_the_worker_pipe_allows_one_send() {
        use broscribe_core::dictation::DictationId;
        use broscribe_ipc::dictation::WorkerFence;
        let id = DictationId::generate();
        let check = WorkerReply::CheckTarget {
            fence: WorkerFence {
                dictation_id: id.clone(),
                seq: 5,
            },
            attempt: 2,
        };
        for (dictation_id, seq, attempt, allowed, accept) in [
            (id.clone(), 5, 2, true, true),
            (DictationId::generate(), 5, 2, true, false),
            (id.clone(), 4, 2, true, false),
            (id.clone(), 5, 1, true, false),
            (id.clone(), 5, 2, false, false),
        ] {
            let (send, receive) = mpsc::sync_channel(2);
            let mut answer = serde_json::to_vec(&WorkerRequest::TargetDecision {
                fence: WorkerFence { dictation_id, seq },
                attempt,
                allowed,
            })
            .unwrap();
            answer.push(b'\n');
            read_commands(
                answer.as_slice(),
                send,
                &AtomicBool::new(false),
                &Mutex::new(VecDeque::new()),
            );
            assert_eq!(wait_for_target(&receive, &check).is_ok(), accept);
            assert!(wait_for_target(&receive, &check).is_err());
        }
    }

    #[test]
    fn protected_changed_or_unknown_editor_blocks_every_provider_before_the_first_send() {
        use broscribe_platform::{
            DictationOutput, FocusedControl, TargetApp, fakes::FakeDictationOutput,
        };
        let pinned = TargetApp {
            pid: std::process::id().wrapping_add(1),
            bundle_id: None,
            window_id: Some(10),
            control: Some(FocusedControl::new(1_u32)),
            app_name: "Synthetic".into(),
            secure_input: false,
        };
        let output = FakeDictationOutput::new(pinned.clone());
        assert!(output.verify_dictation_target(&pinned));
        for change in 0..7 {
            let mut initial = pinned.clone();
            let mut current = pinned.clone();
            match change {
                0 => initial.secure_input = true,
                1 => current.secure_input = true,
                2 => current.window_id = Some(11),
                3 => current.control = Some(FocusedControl::new(2_u32)),
                4 => current.control = None,
                5 => initial.window_id = None,
                _ => output.capture_fails.store(true, Ordering::Relaxed),
            }
            *output.target.lock().unwrap() = current;
            let primary = FakeLlm::new("primary");
            let fallback = FakeLlm::new("fallback");
            let error = transform(
                &[&primary, &fallback],
                TRANSLATE,
                Some("fr"),
                "Sample",
                &AtomicBool::new(false),
                &|| output.verify_dictation_target(&initial),
            )
            .unwrap_err();
            assert_eq!(
                error.code(),
                broscribe_core::dictation::DICTATION_TARGET_BLOCKED
            );
            assert_eq!((primary.calls(), fallback.calls()), (0, 0));
        }
    }

    #[test]
    fn checks_again_before_retry_fallback_and_rewrite() {
        for allowed_calls in 1..=2 {
            let primary = FakeLlm::new("primary");
            let fallback = FakeLlm::new("fallback");
            primary.push_reply(json!({"invalid": true}));
            primary.push_reply(json!({"invalid": true}));
            let err = transform(
                &[&primary, &fallback],
                TRANSLATE,
                Some("fr"),
                "Sample",
                &AtomicBool::new(false),
                &|| primary.calls() < allowed_calls,
            )
            .unwrap_err();
            assert_eq!(
                err.code(),
                broscribe_core::dictation::DICTATION_TARGET_BLOCKED
            );
            assert_eq!((primary.calls(), fallback.calls()), (allowed_calls, 0));
        }
        let provider = FakeLlm::new("primary");
        provider.push_reply(json!({"text":"Sample"}));
        let mut result = DictationText {
            asr_model: None,
            text: "Sample".into(),
            original_text: None,
            source_language: None,
            target_language: None,
            ai_rewritten: false,
        };
        let reported = AtomicBool::new(false);
        let err = apply_transforms(
            &[&provider],
            &mut result,
            Some("fr".into()),
            Some(("Rewrite.", None)),
            &AtomicBool::new(false),
            &|| !reported.load(Ordering::Relaxed),
            |input| {
                assert_eq!(input.target_language.as_deref(), Some("fr"));
                reported.store(true, Ordering::Relaxed);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(
            err.code(),
            broscribe_core::dictation::DICTATION_TARGET_BLOCKED
        );
        assert_eq!(provider.calls(), 1);
        assert!(reported.load(Ordering::Relaxed));
        assert!(!result.ai_rewritten);
    }

    #[test]
    fn valid_but_suspicious_rewrites_stop_after_one_reply_and_keep_the_step_input() {
        use broscribe_core::dictation::RewriteWarning;
        for (suggestion, warning) in [
            ("Confirmo 15.", Some(RewriteWarning::Negation)),
            ("Nesse caso, não confirmo 15.", None),
        ] {
            let provider = FakeLlm::new("local-fake");
            provider.push_reply(json!({"text": "No caso, não confirmo 15."}));
            provider.push_reply(json!({"text": suggestion}));
            let mut result = DictationText {
                asr_model: None,
                text: "I do not confirm fifteen.".into(),
                original_text: None,
                source_language: Some("en".into()),
                target_language: None,
                ai_rewritten: false,
            };
            let review = apply_transforms(
                &[&provider],
                &mut result,
                Some("pt-BR".into()),
                Some(("Use short sentences.", Some("en"))),
                &AtomicBool::new(false),
                &|| true,
                |_| Ok(()),
            )
            .unwrap();
            assert_eq!(provider.calls(), 2);
            assert_eq!(
                review,
                warning.map(|warning| RewriteReview {
                    warning,
                    suggestion: suggestion.into()
                })
            );
            assert_eq!(result.ai_rewritten, warning.is_none());
            assert_eq!(
                result.text,
                if warning.is_some() {
                    "No caso, não confirmo 15."
                } else {
                    suggestion
                }
            );
        }
    }

    #[test]
    fn translation_is_reported_before_a_failing_rewrite() {
        let provider = FakeLlm::new("local-fake");
        provider.push_reply(json!({"text": "Bonjour"}));
        for _ in 0..2 {
            provider.push_error(Error::Inference("rewrite failed".into()));
        }
        let mut result = DictationText {
            asr_model: None,
            text: "Hello".into(),
            original_text: None,
            source_language: Some("en".into()),
            target_language: None,
            ai_rewritten: false,
        };
        let mut inputs = Vec::new();
        apply_transforms(
            &[&provider],
            &mut result,
            Some("fr".into()),
            Some(("Rewrite.", Some("en"))),
            &AtomicBool::new(false),
            &|| true,
            |translated| {
                assert_eq!(provider.calls(), 1);
                inputs.push(translated.clone());
                Ok(())
            },
        )
        .unwrap_err();
        // Every rewrite attempt must use the translated input.
        let prompts = provider.prompts();
        assert!(prompts.len() > 1);
        assert!(
            prompts[1..]
                .iter()
                .all(|prompt| prompt.contains(r#""text":"Bonjour""#))
        );
        assert_eq!(inputs, [result]);
        assert_eq!(inputs[0].text, "Bonjour");
        assert_eq!(inputs[0].target_language.as_deref(), Some("fr"));
        assert!(!inputs[0].ai_rewritten);
    }

    #[test]
    fn cancellation_reaches_scripted_inference_and_the_outbound_boundary() {
        let asr = TestAsr::default();
        let llm = FakeLlm::new("local-fake");
        let cancel = AtomicBool::new(true);
        let speech = vec![0.5; TARGET_RATE as usize];
        assert_eq!(
            recognize(&asr, &speech, None, None, &cancel)
                .unwrap_err()
                .code(),
            "interrupted"
        );
        assert!(asr.calls.lock().unwrap().is_empty());
        assert_eq!(
            transform(&[&llm], "Rewrite.", None, "Something", &cancel, &|| true)
                .unwrap_err()
                .code(),
            "interrupted"
        );
        assert_eq!(llm.calls(), 0);

        let (send, receive) = mpsc::sync_channel(2);
        let mut commands = Vec::new();
        for command in [WorkerRequest::Warmup, WorkerRequest::Shutdown] {
            serde_json::to_writer(&mut commands, &command).unwrap();
            commands.push(b'\n');
        }
        let stopped = AtomicBool::new(false);
        read_commands(
            commands.as_slice(),
            send,
            &stopped,
            &Mutex::new(VecDeque::new()),
        );
        let (_, flag) = receive.recv().unwrap();
        assert!(flag.load(Ordering::Acquire));
        assert!(stopped.load(Ordering::Acquire));
    }

    fn write_speech_wav(path: &Path) {
        let samples = TARGET_RATE / 4;
        let data_bytes = samples * 2;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&TARGET_RATE.to_le_bytes());
        wav.extend_from_slice(&(TARGET_RATE * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..samples {
            let sample = if i % 2 == 0 { 8192i16 } else { -8192i16 };
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        std::fs::write(path, wav).unwrap();
    }

    #[test]
    fn worker_reports_recoverable_input_but_never_connects_on_absent_or_denied_target() {
        use broscribe_core::dictation::DictationId;
        use broscribe_ipc::dictation::WorkerFence;
        use broscribe_platform::fakes::{FakeProcessTreeControl, FakeSecretStore, FakeTrustStore};

        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("chunk.wav");
        write_speech_wav(&wav);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut config = Config::default();
        config.providers.insert(
            "openai-http".into(),
            broscribe_core::config::ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                base_url: Some(format!("http://{}/v1", listener.local_addr().unwrap())),
                model: Some("synthetic".into()),
                ..Default::default()
            },
        );
        config.save(dir.path()).unwrap();
        let mut worker = Worker {
            data_dir: dir.path(),
            asr: Some(Box::new(TestAsr::default())),
            loaded_model: None,
            local_config: None,
            decoders: NativePlatform::decoder_chain(),
            exec_ctx: Some(ExecutionContext::new(
                Arc::new(FakeProcessTreeControl::default()),
                Arc::new(FakeTrustStore::default()),
            )),
            secret_store: Some(Box::new(FakeSecretStore::default())),
        };
        // No pin, denial before opening providers, then denial at handoff.
        for deny_at in 0..=2 {
            let verify_target = deny_at != 0;
            let fence = WorkerFence {
                dictation_id: DictationId::generate(),
                seq: 1,
            };
            let mut wire = serde_json::to_value(WorkerRequest::Finish {
                check_speech: false,
                fence: fence.clone(),
                wav: wav.clone(),
                verify_target,
                ai_rewrite: true,
                translate_to: Some("fr".into()),
                report_transform_inputs: true,
            })
            .unwrap();
            assert_eq!(wire["type"], "finish_guarded");
            if !verify_target {
                wire["type"] = json!("finish");
                wire.as_object_mut().unwrap().remove("verify_target");
            }
            let mut progress = Vec::new();
            let err = worker
                .handle(
                    serde_json::from_value(wire).unwrap(),
                    &AtomicBool::new(false),
                    &mut |reply| {
                        let denied = matches!(reply, WorkerReply::CheckTarget { attempt, .. } if attempt == deny_at);
                        progress.push(reply);
                        if denied { Err(target_blocked()) } else { Ok(()) }
                    },
                )
                .unwrap_err();
            assert_eq!(
                err.code(),
                broscribe_core::dictation::DICTATION_TARGET_BLOCKED
            );
            assert!(
                matches!(&progress[0], WorkerReply::TransformInput { result, .. } if !result.text.is_empty())
            );
            assert_eq!(progress.len(), 1 + deny_at as usize);
            for (index, reply) in progress.iter().enumerate().skip(1) {
                assert!(
                    matches!(reply, WorkerReply::CheckTarget { fence: current, attempt } if current == &fence && *attempt == index as u64)
                );
            }
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn unreadable_config_preserves_local_recognition_before_outbound_check() {
        use broscribe_core::dictation::DictationId;
        use broscribe_ipc::dictation::WorkerFence;

        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("chunk.wav");
        write_speech_wav(&wav);
        let mut config = Config::default();
        config.dictation.language = Some("en".into());
        config.save(dir.path()).unwrap();

        let mut worker = Worker {
            data_dir: dir.path(),
            asr: Some(Box::new(TestAsr::default())),
            loaded_model: Some("synthetic-warm".into()),
            local_config: None,
            decoders: NativePlatform::decoder_chain(),
            exec_ctx: None,
            secret_store: None,
        };
        let cancel = AtomicBool::new(false);
        assert!(matches!(
            worker
                .handle(WorkerRequest::Warmup, &cancel, &mut |_| Ok(()))
                .unwrap(),
            WorkerReply::Ready
        ));

        std::fs::write(dir.path().join("config.toml"), "not = [valid").unwrap();

        DictationStore::new(dir.path())
            .set_spelling(
                &broscribe_core::dictation::Spelling {
                    heard: "café".into(),
                    written: "Café".into(),
                },
                true,
            )
            .unwrap();
        let literal = WorkerFence {
            dictation_id: DictationId::generate(),
            seq: 1,
        };
        let reply = worker
            .handle(
                WorkerRequest::FinishLiteral {
                    fence: literal.clone(),
                    wav: wav.clone(),
                },
                &cancel,
                &mut |_| panic!("literal dictation should return the final text directly"),
            )
            .unwrap();
        assert!(matches!(
            reply,
            WorkerReply::Finished { fence, result, speech_detected: false }
            if fence == literal && result.text == "quero um café. the the answer"
                && result.asr_model.as_deref() == Some("synthetic-warm")
                && result.original_text.is_none() && !result.ai_rewritten
                && result.target_language.is_none() && result.source_language.as_deref() == Some("en")
        ));
        assert!(worker.exec_ctx.is_none() && worker.secret_store.is_none());

        let plain = WorkerFence {
            dictation_id: DictationId::generate(),
            seq: 2,
        };
        let reply = worker
            .handle(
                WorkerRequest::Finish {
                    check_speech: false,
                    fence: plain.clone(),
                    wav: wav.clone(),
                    ai_rewrite: false,
                    translate_to: None,
                    report_transform_inputs: false,
                    verify_target: false,
                },
                &cancel,
                &mut |_| Ok(()),
            )
            .unwrap();
        assert!(matches!(
            reply,
            WorkerReply::Finished { fence, result, speech_detected: false }
            if fence == plain && result.text == "Quero um Café. The the answer"
                && result.original_text.as_deref() == Some("quero um café. the the answer")
                && result.source_language.as_deref() == Some("en")
        ));

        let mut progress = Vec::new();
        let rewrite = WorkerFence {
            dictation_id: DictationId::generate(),
            seq: 3,
        };
        for report_transform_inputs in [false, true] {
            let request = WorkerRequest::Finish {
                check_speech: false,
                fence: rewrite.clone(),
                wav: wav.clone(),
                ai_rewrite: true,
                translate_to: None,
                report_transform_inputs,
                verify_target: true,
            };
            let wire = serde_json::to_value(request).unwrap();
            assert_eq!(
                wire.get("report_transform_inputs").is_some(),
                report_transform_inputs
            );
            let err = worker
                .handle(
                    serde_json::from_value(wire).unwrap(),
                    &cancel,
                    &mut |reply| {
                        progress.push(reply);
                        Ok(())
                    },
                )
                .unwrap_err();
            assert_eq!(err.code(), "invalid_input");
        }
        assert!(matches!(
            progress.as_slice(),
            [WorkerReply::Recognized { fence, text, source_language },
             WorkerReply::TransformInput { fence: current, result }]
            if *fence == rewrite && text == "Quero um café. The the answer"
                && source_language.as_deref() == Some("en")
                && current == fence && result.text == *text && result.source_language == *source_language
                && result.original_text.as_deref() == Some("quero um café. the the answer")
        ));
    }

    #[test]
    fn cancel_cancels_both_active_and_queued_requests() {
        use broscribe_core::dictation::DictationId;
        use broscribe_ipc::dictation::WorkerFence;
        use std::io::{self, Read};

        struct ChannelReader {
            rx: mpsc::Receiver<Vec<u8>>,
            buf: Vec<u8>,
            pos: usize,
        }
        impl Read for ChannelReader {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                while self.pos >= self.buf.len() {
                    match self.rx.recv() {
                        Ok(chunk) => {
                            self.buf = chunk;
                            self.pos = 0;
                        }
                        Err(_) => return Ok(0),
                    }
                }
                let n = (self.buf.len() - self.pos).min(out.len());
                out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }

        let encode = |req: &WorkerRequest| -> Vec<u8> {
            let mut s = serde_json::to_string(req).unwrap();
            s.push('\n');
            s.into_bytes()
        };

        let (wire_tx, wire_rx) = mpsc::channel();
        let (send, recv) = mpsc::sync_channel(2);
        let stopped = Arc::new(AtomicBool::new(false));
        let active_cancels = Arc::new(Mutex::new(VecDeque::new()));
        let reader_stopped = Arc::clone(&stopped);
        let reader_cancels = Arc::clone(&active_cancels);
        let handle = std::thread::spawn(move || {
            read_commands(
                io::BufReader::new(ChannelReader {
                    rx: wire_rx,
                    buf: Vec::new(),
                    pos: 0,
                }),
                send,
                &reader_stopped,
                &reader_cancels,
            );
        });

        let f1 = WorkerFence {
            dictation_id: DictationId::generate(),
            seq: 1,
        };
        let f2 = WorkerFence {
            dictation_id: DictationId::generate(),
            seq: 2,
        };
        wire_tx
            .send(encode(&WorkerRequest::TranscribeChunk {
                fence: f1,
                wav: std::path::PathBuf::from("a.wav"),
            }))
            .unwrap();
        // Establish request 1 as active (dequeued) while request 2 remains
        // genuinely queued inside `sync_channel(2)`.
        let (_, flag1) = recv.recv().unwrap();
        wire_tx
            .send(encode(&WorkerRequest::TranscribeChunk {
                fence: f2,
                wav: std::path::PathBuf::from("b.wav"),
            }))
            .unwrap();
        let queued_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let flag2_ref = loop {
            if let Some(flag) = active_cancels.lock().unwrap().get(1).cloned() {
                break flag;
            }
            assert!(
                std::time::Instant::now() < queued_deadline,
                "reader did not enqueue request 2 before Cancel"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert!(!flag1.load(Ordering::Acquire));
        assert!(!flag2_ref.load(Ordering::Acquire));

        // Send Cancel while request 2 is still unread in the channel and the
        // command stream remains open (no Shutdown yet).
        wire_tx.send(encode(&WorkerRequest::Cancel)).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !(flag1.load(Ordering::Acquire) && flag2_ref.load(Ordering::Acquire)) {
            assert!(
                std::time::Instant::now() < deadline,
                "Cancel did not cancel both active and queued requests while reader remained open"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Now dequeue request 2 and confirm its cancellation flag is already set.
        let (_, flag2) = recv.recv().unwrap();
        assert!(flag2.load(Ordering::Acquire));

        wire_tx.send(encode(&WorkerRequest::Shutdown)).unwrap();
        handle.join().unwrap();
        assert!(stopped.load(Ordering::Acquire));
    }
}
