//! Offline GGUF speech recognition. The companion process owns one reusable
//! transcribe.cpp session, isolated from the parent's whisper.cpp runtime.
use std::io::{self, BufReader, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use broscribe_core::{Error, Result};
use broscribe_ipc::asr::{Reply, TimedWord, write_region};

use crate::{Asr, AsrLanguage, AsrOutput, AsrToken, ModelEntry, normalize_lang_tag};

pub const RUNTIME: &str = "transcribe";
const TIMEOUT: Duration = Duration::from_secs(120);

struct Launch {
    program: PathBuf,
    model: PathBuf,
    threads: i32,
}

impl Launch {
    fn start(&self, cpu_only: bool) -> Result<Worker> {
        let mut command = Command::new(&self.program);
        broscribe_platform::bounded::hide_console_window(&mut command);
        let mut child = command
            .arg(&self.model)
            .arg(self.threads.to_string())
            .arg(if cpu_only { "cpu" } else { "auto" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => Error::NotFound(
                    "broscribe-transcribe is missing. Reinstall BroScribe or build the speech helper alongside the CLI.".into(),
                ),
                _ => Error::io("starting broscribe-transcribe", e),
            })?;
        let input = BufWriter::with_capacity(64 * 1024, child.stdin.take().expect("piped stdin"));
        let output =
            BufReader::with_capacity(64 * 1024, child.stdout.take().expect("piped stdout"));
        let mut worker = Worker::new(child, input, output)?;
        let Reply::Ready { backend } = worker.exchange(|_| Ok(()))? else {
            return Err(Error::Inference(
                "unexpected transcribe.cpp startup response".into(),
            ));
        };
        if worker.was_killed() {
            return Err(Error::Inference(
                "transcribe.cpp stopped responding during startup".into(),
            ));
        }
        worker.accelerated = !cpu_only && !backend.eq_ignore_ascii_case("cpu");
        tracing::debug!(%backend, "transcribe.cpp ready");
        Ok(worker)
    }
}

struct WatchdogState {
    child: Child,
    deadline: Option<Instant>,
    killed: bool,
    shutdown: bool,
}

fn watchdog_loop(shared: Arc<(Mutex<WatchdogState>, Condvar)>) {
    let (lock, cvar) = &*shared;
    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if state.shutdown {
            return;
        }
        match state.deadline {
            None => {
                state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    state.killed = true;
                    let _ = state.child.kill();
                    state.deadline = None;
                } else {
                    let (guard, _) = cvar
                        .wait_timeout(state, deadline.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner());
                    state = guard;
                }
            }
        }
    }
}

struct Worker {
    watchdog_state: Arc<(Mutex<WatchdogState>, Condvar)>,
    watchdog: Option<JoinHandle<()>>,
    input: Option<BufWriter<ChildStdin>>,
    output: BufReader<ChildStdout>,
    timeout: Duration,
    accelerated: bool,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Worker {
    fn new(
        child: Child,
        input: BufWriter<ChildStdin>,
        output: BufReader<ChildStdout>,
    ) -> Result<Self> {
        let watchdog_state = Arc::new((
            Mutex::new(WatchdogState {
                child,
                deadline: None,
                killed: false,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let thread_state = Arc::clone(&watchdog_state);
        let watchdog = match std::thread::Builder::new()
            .name("broscribe-transcribe-watchdog".into())
            .spawn(move || watchdog_loop(thread_state))
        {
            Ok(handle) => handle,
            Err(e) => {
                let mut state = watchdog_state.0.lock().unwrap_or_else(|e| e.into_inner());
                let _ = state.child.kill();
                let _ = state.child.wait();
                return Err(Error::io("starting transcribe.cpp watchdog", e));
            }
        };
        Ok(Self {
            watchdog_state,
            watchdog: Some(watchdog),
            input: Some(input),
            output,
            timeout: TIMEOUT,
            accelerated: false,
        })
    }

    #[cfg(test)]
    fn pid(&self) -> u32 {
        self.watchdog_state
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .child
            .id()
    }

    fn was_killed(&self) -> bool {
        self.watchdog_state
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .killed
    }

    fn stop(&mut self) {
        // Close stdin first so the helper can exit cleanly on EOF before kill.
        self.input = None;
        {
            let (lock, cvar) = &*self.watchdog_state;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.shutdown = true;
            state.deadline = None;
            let _ = state.child.kill();
            let _ = state.child.wait();
            cvar.notify_one();
        }
        if let Some(handle) = self.watchdog.take() {
            let _ = handle.join();
        }
    }

    /// Bound both directions, including a driver hang before the child reads
    /// the first sample, reusing one persistent watchdog thread per worker.
    fn exchange(
        &mut self,
        send: impl FnOnce(&mut BufWriter<ChildStdin>) -> io::Result<()>,
    ) -> Result<Reply> {
        let Some(input) = self.input.as_mut() else {
            return Err(Error::Inference(
                "transcribe.cpp stopped responding or failed".into(),
            ));
        };
        {
            let (lock, cvar) = &*self.watchdog_state;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.deadline = Some(Instant::now() + self.timeout);
            cvar.notify_one();
        }
        let result = send(input)
            .and_then(|()| input.flush())
            .and_then(|()| Reply::read(&mut self.output));
        {
            let (lock, cvar) = &*self.watchdog_state;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.deadline = None;
            cvar.notify_one();
        }
        result.map_err(|_| Error::Inference("transcribe.cpp stopped responding or failed".into()))
    }

    fn decode(&mut self, audio: &[f32], language: Option<&str>) -> Result<AsrOutput> {
        match self.exchange(|w| write_region(w, language, audio))? {
            Reply::Transcript { text, words } => Ok(assemble(text, words, audio.len())),
            Reply::Ready { .. } => Err(Error::Inference(
                "unexpected transcribe.cpp response".into(),
            )),
        }
    }
}

pub(crate) struct TranscribeAsr {
    entry: ModelEntry,
    launch: Launch,
    worker: Mutex<Option<Worker>>,
}

impl TranscribeAsr {
    pub(crate) fn load(entry: &ModelEntry, path: &Path, threads: i32) -> Result<Self> {
        let program = broscribe_platform::about::running_executable()?.with_file_name(format!(
            "broscribe-transcribe{}",
            std::env::consts::EXE_SUFFIX
        ));
        let launch = Launch {
            program,
            model: path.to_owned(),
            threads,
        };
        let worker = match launch.start(false) {
            Err(Error::Inference(_)) => {
                tracing::warn!("transcribe.cpp load failed, retrying on CPU");
                launch.start(true)?
            }
            result => result?,
        };
        Ok(Self {
            entry: entry.clone(),
            launch,
            worker: Mutex::new(Some(worker)),
        })
    }
}

fn language_for(entry: &ModelEntry, hint: Option<&str>) -> Option<String> {
    let code = normalize_lang_tag(hint.unwrap_or_default());
    match code.as_str() {
        "" | "auto" | "und" => None,
        _ if entry.supports_language(&code) => Some(code),
        _ => {
            tracing::warn!("unsupported speech language hint, detecting the region automatically");
            None
        }
    }
}

impl Asr for TranscribeAsr {
    fn transcribe(&self, audio: &[f32]) -> Result<AsrOutput> {
        self.transcribe_with(audio, None)
    }

    fn transcribe_with(&self, audio: &[f32], language: Option<&str>) -> Result<AsrOutput> {
        self.transcribe_with_language(audio, language)
            .map(|(output, _)| output)
    }

    fn transcribe_with_language(
        &self,
        audio: &[f32],
        language: Option<&str>,
    ) -> Result<(AsrOutput, AsrLanguage)> {
        // Match broscribe-transcribe's exact silence check before session.run.
        // A nonzero input can still decode to an empty transcript.
        if audio.iter().all(|&sample| sample == 0.0) {
            return Ok((AsrOutput::default(), AsrLanguage::Skipped));
        }
        let code = language_for(&self.entry, language);
        let mut slot = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if slot.is_none() {
                *slot = Some(self.launch.start(true)?);
            }
            let worker = slot.as_mut().expect("worker present");
            let accelerated = worker.accelerated;
            match worker.decode(audio, code.as_deref()) {
                Ok(out) => {
                    // If the watchdog fired right after `Reply::read` succeeded,
                    // reap and clear the dead child now so the next call respawns
                    // cleanly instead of hitting a broken pipe.
                    if worker.was_killed() {
                        *slot = None;
                    }
                    // The helper accepts supported hints but its reply carries
                    // no prediction for automatic recognition.
                    return Ok((
                        out,
                        code.map_or(AsrLanguage::Unreported, AsrLanguage::Accepted),
                    ));
                }
                Err(_) if accelerated => {
                    tracing::warn!("transcribe.cpp failed on GPU, retrying this region on CPU");
                    // Drop reaps the failed GPU child and joins its watchdog;
                    // the single retry starts a CPU worker (`start(true)`).
                    *slot = None;
                }
                Err(e) => {
                    // Reap the dead/timed-out CPU child and clear the slot so no
                    // zombie remains and the next call respawns cleanly.
                    *slot = None;
                    return Err(e);
                }
            }
        }
    }

    fn accepts_hotwords(&self) -> bool {
        false
    }
}

// The pipeline expects a leading space on each new word. If the alignment
// is missing or incomplete keep the whole region, never a partial transcript.
fn assemble(text: String, words: Vec<TimedWord>, samples: usize) -> AsrOutput {
    let mut out = AsrOutput {
        text: text.trim().to_owned(),
        tokens: Vec::new(),
    };
    let mut tokens = Vec::with_capacity(words.len());
    let mut previous = 0;
    for word in words {
        let start = word.start_ms;
        let end = word.end_ms.min((samples / 16) as i64);
        if start < previous || end <= start || word.text.trim().is_empty() {
            return out;
        }
        previous = start;
        tokens.push(AsrToken {
            inferred_start: false,
            inferred_end: end != word.end_ms,
            text: format!(" {}", word.text.trim()),
            start_s: start as f32 / 1000.0,
            duration_s: Some((end - start) as f32 / 1000.0),
        });
    }
    if tokens
        .iter()
        .flat_map(|t| t.text.split_whitespace())
        .eq(out.text.split_whitespace())
    {
        out.tokens = tokens;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Registry;

    #[test]
    fn auto_and_explicit_languages_are_resolved_per_region() {
        let registry = Registry::builtin().unwrap();
        let entry = registry.require("cohere-transcribe-2.0").unwrap();
        for hint in [None, Some("und"), Some("auto"), Some("ru-RU")] {
            assert_eq!(language_for(entry, hint), None);
        }
        for (hint, code) in [("pt-BR", "pt"), ("FR_ca", "fr"), ("zh-Hans", "zh")] {
            assert_eq!(language_for(entry, Some(hint)).as_deref(), Some(code));
        }
    }

    #[test]
    #[ignore = "needs BROSCRIBE_MODEL_MIRROR with the Nano GGUF and BROSCRIBE_TEST_TRANSCRIBE"]
    fn cohere_replays_interrupted_region_on_cpu_and_keeps_the_session() {
        let registry = Registry::builtin().unwrap();
        let entry = registry.require("cohere-transcribe-2.0-nano").unwrap();
        let launch = Launch {
            program: std::env::var_os("BROSCRIBE_TEST_TRANSCRIBE")
                .unwrap()
                .into(),
            model: PathBuf::from(std::env::var_os("BROSCRIBE_MODEL_MIRROR").unwrap())
                .join(entry.files[0].file_name()),
            threads: 4,
        };
        let mut worker = launch.start(false).unwrap();
        // Simulate an interrupted accelerated worker even on a CPU-only host.
        worker.accelerated = true;
        worker.stop();
        let asr = TranscribeAsr {
            entry: entry.clone(),
            launch,
            worker: Mutex::new(Some(worker)),
        };
        let output = asr.transcribe(&crate::sample_clip_5s_pcm16k()).unwrap();
        assert!(output.text.to_lowercase().contains("fellow"));
        assert!(!output.tokens.is_empty());
        let pid = {
            let slot = asr.worker.lock().unwrap();
            let worker = slot.as_ref().unwrap();
            assert!(!worker.accelerated);
            worker.pid()
        };
        let silence = asr.transcribe(&[0.0; 8000]).unwrap();
        assert!(silence.text.is_empty() && silence.tokens.is_empty());
        assert_eq!(asr.worker.lock().unwrap().as_ref().unwrap().pid(), pid);
    }

    #[test]
    #[cfg(unix)]
    fn cpu_worker_reaps_on_failure_and_respawns_on_next_region() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("calls");
        let script = dir.path().join("fake-transcribe.py");
        // Emits length-prefixed JSON Ready, crashes on the first region, then
        // on the respawned invocation replies with a valid Transcript frame.
        let body = format!(
            concat!(
                "#!/usr/bin/env python3\n",
                "import json, os, struct, sys\n",
                "def send(obj):\n",
                "    data = json.dumps(obj).encode()\n",
                "    sys.stdout.buffer.write(struct.pack('<I', len(data)) + data)\n",
                "    sys.stdout.buffer.flush()\n",
                "send({{'Ready': {{'backend': 'cpu'}}}})\n",
                "marker = {marker:?}\n",
                "if not os.path.exists(marker):\n",
                "    open(marker, 'wb').close()\n",
                "    sys.exit(1)\n",
                "while True:\n",
                "    hdr = sys.stdin.buffer.read(4)\n",
                "    if len(hdr) < 4:\n",
                "        break\n",
                "    lang_len = struct.unpack('<I', hdr)[0]\n",
                "    language = sys.stdin.buffer.read(lang_len).decode()\n",
                "    pcm_len = struct.unpack('<I', sys.stdin.buffer.read(4))[0]\n",
                "    sys.stdin.buffer.read(pcm_len)\n",
                "    send({{'Transcript': {{'text': language or 'auto', 'words': []}}}})\n",
            ),
            marker = marker.to_string_lossy().as_ref()
        );
        broscribe_platform::fakes::write_script(&script, body);
        let registry = Registry::builtin().unwrap();
        let entry = registry.require("cohere-transcribe-2.0").unwrap();
        let launch = Launch {
            program: script,
            model: dir.path().join("dummy.gguf"),
            threads: 1,
        };
        let worker = launch.start(true).unwrap();
        let first_pid = worker.pid();
        let asr = TranscribeAsr {
            entry: entry.clone(),
            launch,
            worker: Mutex::new(Some(worker)),
        };
        assert!(asr.transcribe(&[0.1; 160]).is_err());
        assert!(
            asr.worker.lock().unwrap().is_none(),
            "failed CPU worker must be cleared and reaped"
        );
        for silence in [&[][..], &[0.0, -0.0]] {
            assert_eq!(
                asr.transcribe_with_language(silence, Some("en")).unwrap(),
                (AsrOutput::default(), AsrLanguage::Skipped)
            );
        }
        assert!(asr.worker.lock().unwrap().is_none());
        let (recovered, language) = asr
            .transcribe_with_language(&[0.1; 160], Some("pt-BR"))
            .unwrap();
        assert_eq!(recovered.text, "pt");
        assert_eq!(language, AsrLanguage::Accepted("pt".into()));
        let (automatic, unsupported) = asr
            .transcribe_with_language(&[0.1; 160], Some("ru-RU"))
            .unwrap();
        assert_eq!(automatic.text, "auto");
        assert_eq!(unsupported, AsrLanguage::Unreported);
        let second_pid = asr.worker.lock().unwrap().as_ref().unwrap().pid();
        assert_ne!(second_pid, first_pid);
    }

    #[test]
    fn whole_words_have_times_and_incomplete_alignment_keeps_all_text() {
        let words = || {
            vec![
                TimedWord {
                    text: "One,".into(),
                    start_ms: 20,
                    end_ms: 410,
                },
                TimedWord {
                    text: " two.".into(),
                    start_ms: 440,
                    end_ms: 1005,
                },
            ]
        };
        let result = assemble("One, two.".into(), words(), 16000);
        assert_eq!(result.tokens.len(), 2);
        assert_eq!(result.tokens[0].text, " One,");
        assert_eq!(result.tokens[1].start_s, 0.44);
        assert_eq!(result.tokens[1].duration_s, Some(0.56));
        assert!(!result.tokens[0].inferred_end);
        assert!(result.tokens[1].inferred_end);
        for broken in [words(), vec![]] {
            let result = assemble("One, two. Three!".into(), broken, 16000);
            assert!(result.tokens.is_empty());
            assert_eq!(result.text, "One, two. Three!");
        }
    }
}
