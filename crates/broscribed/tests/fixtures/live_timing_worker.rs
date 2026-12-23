//! The fake worker of the live watchdog and daemon tests: the running test
//! binary, started again for the ignored test below. The system has loaded and
//! checked that file already, so a start adds only milliseconds of silence.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

fn emit(out: &mut impl Write, line: &str) -> io::Result<()> {
    writeln!(out, "{line}")?;
    out.flush()
}

fn append_line(path: &Path, line: &str) -> io::Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())?;
    file.flush()
}

fn ended(eof: &Receiver<io::Result<()>>, period: Duration) -> io::Result<bool> {
    match eof.recv_timeout(period) {
        Ok(result) => result.map(|()| true),
        Err(RecvTimeoutError::Timeout) => Ok(false),
        Err(RecvTimeoutError::Disconnected) => Err(io::Error::other("stdin reader disconnected")),
    }
}

/// The program and first arguments that play `scenario`. The test harness
/// prints two lines of its own first, which the daemon skips as unreadable.
pub fn fake_worker(scenario: &[&str]) -> (PathBuf, Vec<OsString>) {
    let (_, module) = module_path!().split_once("::").unwrap();
    let test = format!("{module}::live_timing_worker");
    // On a single thread the harness would print the test's name on the same
    // line as the first line of the scenario.
    let harness = [
        "--exact",
        &test,
        "--ignored",
        "--nocapture",
        "--test-threads=2",
        "--",
    ];
    let args = harness.iter().chain(scenario).map(OsString::from).collect();
    (std::env::current_exe().unwrap(), args)
}

#[test]
#[ignore = "the fake worker that other tests start"]
fn live_timing_worker() {
    let args: Vec<_> = std::env::args()
        .skip_while(|arg| arg != "--")
        .skip(1)
        .collect();
    if args.is_empty() {
        return;
    }
    let played = play(&args);
    if let Err(e) = &played {
        eprintln!("fake worker: {e}");
    }
    // Ends here: the harness must not add its result to the worker's output.
    std::process::exit(i32::from(played.is_err()));
}

fn play(raw_args: &[String]) -> io::Result<()> {
    let mut period_override: Option<Duration> = None;
    let mut busy_step_override: Option<u64> = None;
    let mut i = 0;
    while i < raw_args.len() {
        match raw_args[i].as_str() {
            "--period-ms" => {
                let ms: u64 = raw_args
                    .get(i + 1)
                    .ok_or_else(|| io::Error::other("missing --period-ms value"))?
                    .parse()
                    .map_err(io::Error::other)?;
                period_override = Some(Duration::from_millis(ms));
                i += 2;
            }
            "--busy-step-ms" => {
                let ms: u64 = raw_args
                    .get(i + 1)
                    .ok_or_else(|| io::Error::other("missing --busy-step-ms value"))?
                    .parse()
                    .map_err(io::Error::other)?;
                busy_step_override = Some(ms);
                i += 2;
            }
            _ => break,
        }
    }
    let args = &raw_args[i..];
    match args.first().map(String::as_str) {
        Some("warm-up") => {
            // A worker that ends at once.
            return Ok(());
        }
        Some("profile-effect") => {
            let data = std::env::var_os("BROSCRIBE_DATA_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(&args[1]));
            let library = args
                .windows(2)
                .find(|pair| pair[0] == "--library")
                .ok_or_else(|| io::Error::other("missing library"))?;
            std::fs::create_dir_all(&data)?;
            std::fs::create_dir_all(&library[1])?;
            std::fs::write(data.join("child-effect"), b"synthetic profile write")?;
            std::fs::write(
                Path::new(&library[1]).join("child-effect"),
                b"synthetic library write",
            )?;
            return Ok(());
        }
        Some("stopped") => {
            let first = match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&args[1])
            {
                Ok(_) => true,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
                Err(error) => return Err(error),
            };
            emit(&mut io::stdout().lock(), &args[2])?;
            if first {
                // Match a stopped worker: no stdin consumption or output. The
                // watchdog must kill/reap it before starting its successor.
                loop {
                    std::thread::park();
                }
            }
            io::copy(&mut io::stdin().lock(), &mut io::sink())?;
            return Ok(());
        }
        Some("terminal") => {
            append_line(Path::new(&args[1]), "spawn\n")?;
            {
                let mut out = io::stdout().lock();
                emit(&mut out, &args[3])?;
                emit(&mut out, &args[4])?;
            }
            match args[2].as_str() {
                "exit0" => return Ok(()),
                "exit1" => std::process::exit(1),
                "linger" => {
                    io::copy(&mut io::stdin().lock(), &mut io::sink())?;
                    return Ok(());
                }
                other => return Err(io::Error::other(format!("unknown terminal mode: {other}"))),
            }
        }
        Some("toggle") => {
            let marks = Path::new(&args[1]);
            append_line(marks, "start\n")?;
            let mut input = BufReader::new(io::stdin());
            let mut start = String::new();
            if input.read_line(&mut start)? == 0 || !start.ends_with('\n') {
                return Err(io::Error::other("missing SpeakersStart line"));
            }
            let (tx, eof) = mpsc::channel();
            let reader = std::thread::spawn(move || {
                let result = io::copy(&mut input, &mut io::sink()).map(|_| ());
                let _ = tx.send(result);
            });
            let period = period_override.unwrap_or(Duration::from_millis(100));
            {
                let mut out = io::stdout().lock();
                emit(&mut out, &args[2])?;
                loop {
                    emit(&mut out, &args[3])?;
                    if ended(&eof, period)? {
                        break;
                    }
                }
            }
            reader.join().expect("stdin reader panicked");
            append_line(marks, "eof\n")?;
            return Ok(());
        }
        Some("save-stdin") => {
            let delay_ms: u64 = args[1].parse().map_err(io::Error::other)?;
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            let mut file = File::create(&args[2])?;
            io::copy(&mut io::stdin().lock(), &mut file)?;
            file.flush()?;
            return Ok(());
        }
        Some("touch-and-fail") => {
            append_line(Path::new(&args[1]), "")?;
            std::process::exit(1);
        }
        Some("wait-file") => {
            File::create(&args[1])?;
            let release = Path::new(&args[2]);
            let deadline = Instant::now() + Duration::from_secs(30);
            while !release.is_file() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            return Ok(());
        }
        Some("dump-args") => {
            let out = Path::new(&args[1]);
            let lib_idx = args
                .iter()
                .position(|arg| arg == "--library")
                .ok_or_else(|| io::Error::other("missing --library"))?;
            let mut body = String::new();
            for arg in args.get(lib_idx + 2..).unwrap_or(&[]) {
                body.push_str(arg);
                body.push('\n');
            }
            let tmp = PathBuf::from(format!("{}.tmp", out.display()));
            std::fs::write(&tmp, body)?;
            std::fs::rename(&tmp, out)?;
            return Ok(());
        }
        Some("gate-emit") => {
            let go = Path::new(&args[1]);
            let abort = Path::new(&args[2]);
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline {
                if abort.exists() || !go.parent().is_some_and(Path::exists) {
                    return Ok(());
                }
                if go.exists() {
                    let mut out = io::stdout().lock();
                    for line in &args[3..] {
                        emit(&mut out, line)?;
                    }
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            return Ok(());
        }
        Some("late-gate") => {
            let gates = Path::new(&args[1]);
            let lib_idx = args
                .iter()
                .position(|arg| arg == "--library")
                .ok_or_else(|| io::Error::other("missing --library"))?;
            let mode = args
                .get(lib_idx + 2)
                .map(String::as_str)
                .ok_or_else(|| io::Error::other("missing worker mode"))?;
            let (ready, late, own): (&str, Vec<&str>, Option<&str>) = if mode == "live" {
                (
                    &args[2],
                    vec![args[3].as_str(), args[4].as_str()],
                    Some(args[5].as_str()),
                )
            } else {
                (&args[6], Vec::new(), None)
            };
            let first = match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(gates.join(format!("{mode}.first")))
            {
                Ok(_) => true,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
                Err(error) => return Err(error),
            };
            if first {
                let (program, harness) = fake_worker(&["gate-emit"]);
                let mut helper = Command::new(program);
                helper
                    .args(harness)
                    .arg(gates.join(format!("{mode}.go")))
                    .arg(gates.join(format!("{mode}.abort")))
                    .args(late)
                    .stdin(Stdio::null())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::null());
                let _child = helper.spawn()?;
            }
            {
                let mut out = io::stdout().lock();
                emit(&mut out, ready)?;
                if !first && let Some(own) = own {
                    emit(&mut out, own)?;
                }
            }
            io::copy(&mut io::stdin().lock(), &mut io::sink())?;
            return Ok(());
        }
        _ => {}
    }

    let speakers = match args.first().map(String::as_str) {
        Some("loading" | "unready") => false,
        Some("speakers" | "speakers-busy" | "speakers-unready") => true,
        _ => return Err(io::Error::other("unknown timing fixture scenario")),
    };
    let mut input = BufReader::new(io::stdin());
    if speakers {
        // The daemon must send the real SpeakersStart before the child can
        // report model loading or readiness. Keep the remainder for EOF.
        let mut start = String::new();
        if input.read_line(&mut start)? == 0 || !start.ends_with('\n') {
            return Err(io::Error::other("missing SpeakersStart line"));
        }
    }
    let (tx, eof) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let result = io::copy(&mut input, &mut io::sink()).map(|_| ());
        let _ = tx.send(result);
    });
    let mut out = io::stdout().lock();
    if args[0] == "unready" || args[0] == "speakers-unready" {
        let period = period_override.unwrap_or(Duration::from_millis(50));
        loop {
            emit(&mut out, &args[1])?;
            emit(&mut out, &args[2])?;
            if ended(&eof, period)? {
                break;
            }
        }
    } else if speakers {
        let count: usize = args[1].parse().map_err(io::Error::other)?;
        let load_period = period_override.unwrap_or(Duration::from_millis(100));
        for _ in 0..count {
            emit(&mut out, &args[2])?;
            if ended(&eof, load_period)? {
                reader.join().expect("stdin reader panicked");
                return Ok(());
            }
        }
        emit(&mut out, &args[3])?;
        let beat_period = period_override.unwrap_or(Duration::from_millis(50));
        let busy_step = busy_step_override.unwrap_or(100);
        let mut busy_ms = 0u64;
        loop {
            if args[0] == "speakers-busy" {
                busy_ms += busy_step;
                emit(
                    &mut out,
                    &format!("{{\"type\":\"heartbeat\",\"pending_s\":0.0,\"busy_ms\":{busy_ms}}}"),
                )?;
            } else {
                emit(&mut out, &args[4])?;
            }
            if ended(&eof, beat_period)? {
                break;
            }
        }
    } else {
        let period = period_override.unwrap_or(Duration::from_millis(100));
        loop {
            emit(&mut out, &args[1])?;
            if ended(&eof, period)? {
                break;
            }
        }
    }
    reader.join().expect("stdin reader panicked");
    Ok(())
}
