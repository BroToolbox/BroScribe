//! One local model and session per parent recognizer. Linking this binary
//! separately keeps transcribe.cpp's GGML symbols out of whisper.cpp.
use std::io::{self, BufRead};
use std::path::Path;
use std::process::ExitCode;
use std::sync::mpsc;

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

/// The parent is gone or the protocol failed. Native inference may still
/// own Metal buffers, so running C++ exit handlers here would race their
/// use and can abort during device teardown. Replies are already flushed.
fn stop_helper(status: i32) -> ! {
    // SAFETY: _exit takes only an integer status and never returns.
    unsafe { libc::_exit(status) }
}

/// The recognizer keeps stdin open for the entire session, with at most
/// one request outstanding. Observe its death even while native code is
/// blocked loading a model or decoding a region. The parent's timeout and
/// Drop handler cannot help once the worker itself has been killed.
fn regions() -> mpsc::Receiver<(Option<String>, Vec<f32>)> {
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut input = io::stdin().lock();
        loop {
            match input.fill_buf() {
                Ok([]) => stop_helper(0),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => stop_helper(1),
            }
            let Ok(region) = read_region(&mut input) else {
                stop_helper(1);
            };
            // Never block the EOF observer behind a stalled decoder.
            if tx.try_send(region).is_err() {
                stop_helper(1);
            }
        }
    });
    rx
}

fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let path = args.next().ok_or("missing model")?;
    let n_threads = args
        .next()
        .ok_or("missing thread count")?
        .to_string_lossy()
        .parse::<i32>()?;
    let requests = regions();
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
    let mut output = io::stdout().lock();
    Reply::Ready {
        backend: model.backend(),
    }
    .write(&mut output)?;
    for (language, samples) in requests {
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
