//! Offline GGUF speech recognition. The companion process owns one reusable
//! transcribe.cpp session, isolated from the parent's whisper.cpp runtime.
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use broscribe_core::{Error, Result};
use broscribe_ipc::asr::{Reply, TimedWord, write_region};

use crate::{Asr, AsrOutput, AsrToken, ModelEntry, normalize_lang_tag};

pub const RUNTIME: &str = "transcribe";
const TIMEOUT: Duration = Duration::from_secs(120);

struct Launch {
    program: PathBuf,
    model: PathBuf,
    threads: i32,
}

impl Launch {
    fn start(&self, cpu_only: bool) -> Result<Worker> {
        let mut child = Command::new(&self.program)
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
        let mut worker = Worker {
            input: child.stdin.take().expect("piped stdin"),
            output: child.stdout.take().expect("piped stdout"),
            child,
            accelerated: false,
        };
        let Reply::Ready { backend } = worker.exchange(|_| Ok(()))? else {
            return Err(Error::Inference(
                "unexpected transcribe.cpp startup response".into(),
            ));
        };
        worker.accelerated = !cpu_only && !backend.eq_ignore_ascii_case("cpu");
        tracing::debug!(%backend, "transcribe.cpp ready");
        Ok(worker)
    }
}

struct Worker {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    accelerated: bool,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Worker {
    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Bound both directions, including a driver hang before the child reads
    /// the first sample. The timeout thread only owns the process handle.
    fn exchange(&mut self, send: impl FnOnce(&mut ChildStdin) -> io::Result<()>) -> Result<Reply> {
        let result = std::thread::scope(|scope| {
            let (done, wait) = mpsc::channel::<()>();
            let child = &mut self.child;
            scope.spawn(move || {
                if let Err(mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(TIMEOUT) {
                    let _ = child.kill();
                }
            });
            let result = send(&mut self.input).and_then(|()| Reply::read(&mut self.output));
            drop(done);
            result
        });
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
    worker: Mutex<Worker>,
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
            worker: Mutex::new(worker),
        })
    }
}

fn language_for(entry: &ModelEntry, hint: Option<&str>) -> Result<Option<String>> {
    let code = normalize_lang_tag(hint.unwrap_or_default());
    match code.as_str() {
        "" | "auto" | "und" => Ok(None),
        _ if entry.supports_language(&code) => Ok(Some(code)),
        _ => Err(Error::InvalidInput(format!(
            "{} requires a supported language. Choose Automatic or one of {}.",
            entry.id,
            entry.languages.join(", ")
        ))),
    }
}

impl Asr for TranscribeAsr {
    fn transcribe(&self, audio: &[f32]) -> Result<AsrOutput> {
        self.transcribe_with(audio, None)
    }

    fn transcribe_with(&self, audio: &[f32], language: Option<&str>) -> Result<AsrOutput> {
        if audio.is_empty() {
            return Ok(AsrOutput::default());
        }
        let code = language_for(&self.entry, language)?;
        let mut worker = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        match worker.decode(audio, code.as_deref()) {
            Err(_) if worker.accelerated => {
                tracing::warn!("transcribe.cpp failed on GPU, retrying this region on CPU");
                worker.stop();
                *worker = self.launch.start(true)?;
                worker.decode(audio, code.as_deref())
            }
            result => result,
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
        for hint in [None, Some("und"), Some("auto")] {
            assert_eq!(language_for(entry, hint).unwrap(), None);
        }
        for (hint, code) in [("pt-BR", "pt"), ("FR_ca", "fr"), ("zh-Hans", "zh")] {
            assert_eq!(
                language_for(entry, Some(hint)).unwrap().as_deref(),
                Some(code)
            );
        }
        assert!(language_for(entry, Some("ru")).is_err());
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
            worker: Mutex::new(worker),
        };
        let output = asr.transcribe(&crate::sample_clip_5s_pcm16k()).unwrap();
        assert!(output.text.to_lowercase().contains("fellow"));
        assert!(!output.tokens.is_empty());
        let pid = {
            let worker = asr.worker.lock().unwrap();
            assert!(!worker.accelerated);
            worker.child.id()
        };
        let silence = asr.transcribe(&[0.0; 8000]).unwrap();
        assert!(silence.text.is_empty() && silence.tokens.is_empty());
        assert_eq!(asr.worker.lock().unwrap().child.id(), pid);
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
        for broken in [words(), vec![]] {
            let result = assemble("One, two. Three!".into(), broken, 16000);
            assert!(result.tokens.is_empty());
            assert_eq!(result.text, "One, two. Three!");
        }
    }
}
