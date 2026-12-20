//! One local model and session per parent recognizer. Linking this binary
//! separately keeps transcribe.cpp's GGML symbols out of whisper.cpp.
use std::io::{self, BufRead};
use std::path::Path;
use std::process::ExitCode;

use broscribe_ipc::asr::{Reply, TimedWord, read_region};
use transcribe_cpp::{
    Backend, BackendMask, Model, ModelOptions, RunOptions, SessionOptions, TimestampKind,
};

fn main() -> ExitCode {
    // Decoder errors and native diagnostics can contain the recognized text.
    transcribe_cpp::disable_logging();
    match serve() {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let path = args.next().ok_or("missing model")?;
    let n_threads = args
        .next()
        .ok_or("missing thread count")?
        .to_string_lossy()
        .parse::<i32>()?;
    let backend = match args.next().as_deref().and_then(|s| s.to_str()) {
        Some("auto") => Backend::Auto,
        Some("cpu") => {
            // Exclude the GPU before enumeration, including after a driver crash.
            transcribe_cpp::init_backends_with(
                None::<&Path>,
                BackendMask::for_backend(Backend::Cpu),
            )?;
            Backend::Cpu
        }
        _ => return Err("invalid backend".into()),
    };
    let model = Model::load_with(
        path,
        &ModelOptions {
            backend,
            ..Default::default()
        },
    )?;
    let mut session = model.session_with(&SessionOptions {
        n_threads: n_threads.clamp(1, 64),
        ..Default::default()
    })?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    Reply::Ready {
        backend: model.backend(),
    }
    .write(&mut output)?;
    while !input.fill_buf()?.is_empty() {
        let (language, samples) = read_region(&mut input)?;
        // Nano can hallucinate a word on digital silence. Keep very quiet
        // speech untouched and let the normal VAD handle background noise.
        if samples.iter().all(|&sample| sample == 0.0) {
            Reply::Transcript {
                text: String::new(),
                words: Vec::new(),
            }
            .write(&mut output)?;
            continue;
        }
        let result = session.run(
            &samples,
            &RunOptions {
                language,
                timestamps: TimestampKind::Word,
                ..Default::default()
            },
        )?;
        let words = result
            .words
            .into_iter()
            .map(|w| TimedWord {
                text: w.text,
                start_ms: w.t0_ms,
                end_ms: w.t1_ms,
            })
            .collect();
        Reply::Transcript {
            text: result.text,
            words,
        }
        .write(&mut output)?;
    }
    Ok(())
}
