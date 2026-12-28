//! Synthetic speaker-to-microphone check. Never plays through an active recording tap.
use crate::cli::EchoHandlingArg;
use crate::{Ctx, to_value};
use broscribe_core::config::{AudioCheckChoice, Config};
use broscribe_core::{Error, Result};
use broscribe_dsp::{
    AudioCheckThresholds, EchoHandling, TestSignalSpec, analyze_audio_check, test_signal,
};
use broscribe_ipc::Call;
use broscribe_platform::InputChannel;
use broscribe_platform::devices::{CheckedInput, is_known_pair, recording_pair};
use broscribe_platform::{DeviceDetails, DeviceInfo, MicCapture, MicChunk, PlayerState};
use broscribe_platform_native::NativePlatform;
use serde::Deserialize as _;
use serde_json::Value;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

pub(super) fn run(
    ctx: &mut Ctx<'_>,
    save: bool,
    echo_handling: Option<EchoHandlingArg>,
) -> Result<()> {
    run_with(
        ctx,
        save,
        echo_handling,
        |mic| device_pair(NativePlatform::device_info().as_ref(), mic),
        measure,
    )
}

/// The microphone a recording would open for `config`: the pinned one while
/// the platform lists it, the default input (`None`) otherwise. The rule of
/// `broscribe_capture::session::pinned_input`, which the helper's audio
/// check (protocol 3, `device_id` in its result) applies too.
fn capture_mic(mic: &dyn MicCapture, config: &Config) -> Option<String> {
    broscribe_capture::session::pinned_input(mic, config.audio.pinned_mic.as_deref())
        .map(|device| device.id)
}

/// The microphone a check measured: its result's `device_id` (`null`: the
/// default input).
fn measured_mic(report: &Value) -> Result<Option<String>> {
    match report.get("device_id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id)) if !id.is_empty() => Ok(Some(id.clone())),
        Some(_) => Err(Error::InvalidInput(
            "the audio check named no valid microphone".into(),
        )),
    }
}

/// `get_pair(mic)` describes the microphone `mic` (`None`: the default
/// input) and the default output; `measure(ctx, mic)` runs the check on
/// `mic` and reports the microphone it measured as `device_id`.
fn run_with(
    ctx: &mut Ctx<'_>,
    save: bool,
    echo_handling: Option<EchoHandlingArg>,
    mut get_pair: impl FnMut(Option<&str>) -> Result<(DeviceDetails, DeviceDetails)>,
    measure: impl FnOnce(&mut Ctx<'_>, Option<&str>) -> Result<Value>,
) -> Result<()> {
    let config = ctx.config()?;
    let mic = capture_mic(ctx.deps.mic.as_ref(), &config);
    let before = if save {
        Some(get_pair(mic.as_deref())?)
    } else {
        None
    };
    let mut report = measure(ctx, mic.as_deref())?;
    let measured = measured_mic(&report)?;
    let checked = CheckedInput::read(&report, before.as_ref().map(|(input, _)| input.id.as_str()))
        .ok_or_else(|| {
            Error::InvalidInput("the audio check returned an invalid input channel".into())
        })?;
    report["device_id"] = measured.clone().into();
    if let Some(before) = before {
        // The choice is saved for the microphone the check measured, and
        // only when that is the one recording opens here.
        if measured != mic {
            return Err(Error::InvalidInput(
                "the audio check measured another microphone than the one recording uses; run it again".into(),
            ));
        }
        let after = get_pair(measured.as_deref())?;
        if checked.changed(&after.0.id)
            || (&after.0.id, &after.1.id, &after.1.output_data_source)
                != (&before.0.id, &before.1.id, &before.1.output_data_source)
        {
            return Err(Error::InvalidInput(
                "the microphone or output changed during the check; run it again".into(),
            ));
        }
        EchoHandling::deserialize(&report["recommendation"]).map_err(|_| {
            Error::InvalidInput(
                "the audio check returned no valid echo-handling recommendation".into(),
            )
        })?;
        let choice = choice_to_save(&report, &after, &checked, echo_handling);
        let eligible = choice.is_some();
        // Only the data directory's config changes: no library is opened
        // or created.
        let (_, saved) = Config::update(ctx.data_dir(), |config| {
            ctx.check_request_cancelled()?;
            let saved = choice.is_some_and(|choice| config.set_audio_check(choice));
            super::setup::mark(config, "audio_check");
            Ok(saved)
        })?;
        if eligible && !saved {
            report["channel_mismatch"] = true.into();
        }
        report["saved"] = saved.into();
        report["setup_completed"] = true.into();
    }
    emit_report(ctx, report, checked.channel)
}

/// The microphone `mic` (`None`: the default input) and the default output.
fn device_pair(
    devices: &dyn DeviceInfo,
    mic: Option<&str>,
) -> Result<(DeviceDetails, DeviceDetails)> {
    let (input, output) = recording_pair(&devices.devices()?, mic);
    let input = input.ok_or_else(|| {
        Error::InvalidInput(match mic {
            Some(id) => format!(
                "the pinned microphone {id} is not described by the system; run the check again"
            ),
            None => "no default microphone".into(),
        })
    })?;
    let output = output.ok_or_else(|| Error::InvalidInput("no default output device".into()))?;
    Ok((input, output))
}

/// The per-pair choice `--save` writes: only a real measurement (delay and
/// leakage both measured) replaces the pair's saved echo handling, and only
/// for devices the system names.
fn choice_to_save(
    report: &Value,
    (input, output): &(DeviceDetails, DeviceDetails),
    checked: &CheckedInput,
    echo_handling: Option<EchoHandlingArg>,
) -> Option<AudioCheckChoice> {
    let channel = checked.channel;
    if checked.uid.is_none()
        || matches!(channel, InputChannel::Unavailable { .. })
        || report["delay_ms"].as_f64().is_none()
        || report["leakage_db"].as_f64().is_none()
        || !is_known_pair(&input.id, &output.id)
    {
        return None;
    }
    let handling = match echo_handling {
        Some(handling) => handling.as_str().to_owned(),
        None => report["recommendation"].as_str()?.to_owned(),
    };
    Some(AudioCheckChoice {
        saved_order: 0,
        input_uid: input.id.clone(),
        input_channel: channel.selected(),
        output_uid: output.id.clone(),
        output_data_source: output.output_data_source.clone(),
        echo_handling: handling,
    })
}

/// The helper's check (it opens the microphone recording would), else the
/// same check in this process on `mic`.
fn measure(ctx: &mut Ctx<'_>, mic: Option<&str>) -> Result<Value> {
    if let Some(value) = super::daemon::optional_call(ctx.data_dir(), Call::audio_check(4.0))? {
        return Ok(value);
    }
    measure_standalone(
        ctx,
        mic,
        NativePlatform::audio_player(),
        NativePlatform::device_info().as_ref(),
    )
}

fn measure_standalone(
    ctx: &mut Ctx<'_>,
    mic: Option<&str>,
    mut player: Box<dyn broscribe_platform::AudioPlayer>,
    devices: &dyn DeviceInfo,
) -> Result<Value> {
    const RATE: u32 = 16_000;
    let played = test_signal(&TestSignalSpec::new(RATE));
    let temp = tempfile::Builder::new()
        .prefix("broscribe-audio-check-")
        .suffix(".wav")
        .tempfile()
        .map_err(|e| Error::io("creating audio check signal", e))?;
    broscribe_pipeline::worker::write_wav_16k(temp.path(), &played)?;
    let prepared = player.prepare(temp.path())?.run()?;
    if let Err(err) = ctx.check_request_cancelled() {
        player.stop();
        return Err(err);
    }
    let (send, receive) = mpsc::sync_channel::<MicChunk>(256);
    let overflow = Arc::new(AtomicBool::new(false));
    let dropped = overflow.clone();
    let mut options = broscribe_platform::MicOptions::configured(&ctx.config()?.audio, None);
    options.identify_input = true;
    let session = ctx.deps.mic.start_with_options(
        mic,
        Box::new(move |chunk: MicChunk| {
            if send.try_send(chunk).is_err() {
                dropped.store(true, Ordering::Relaxed);
            }
        }),
        options,
    )?;
    let input = CheckedInput::from_session(session.as_ref());
    let played_at = Instant::now();
    if let Err(err) = player.play_prepared(prepared, 0.0, None) {
        let _ = session.stop();
        return Err(err);
    }
    let mut chunks = Vec::new();
    let mut count = 0usize;
    let maximum = (played.len() as f64 / f64::from(RATE) * 384_000.0) as usize + 384_000;
    let drain = |chunks: &mut Vec<MicChunk>, count: &mut usize| {
        for chunk in receive.try_iter() {
            *count += chunk.samples_mono_f32.len();
            if *count > maximum {
                overflow.store(true, Ordering::Relaxed);
                break;
            }
            chunks.push(chunk);
        }
    };
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        drain(&mut chunks, &mut count);
        if let Err(err) = ctx.check_request_cancelled() {
            player.stop();
            let _ = session.stop();
            return Err(err);
        }
        match player.poll() {
            PlayerState::Finished { .. } | PlayerState::Stopped => break,
            PlayerState::Failed { message } => {
                player.stop();
                session.stop()?;
                return Err(Error::Decode(message));
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            player.stop();
            session.stop()?;
            return Err(Error::InvalidInput("audio check playback timed out".into()));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let failure = session.failure();
    session.stop()?;
    drain(&mut chunks, &mut count);
    if let Some(message) = failure {
        return Err(Error::Decode(message));
    }
    if overflow.load(Ordering::Relaxed) {
        return Err(Error::Internal("audio check capture overrun".into()));
    }
    if chunks.is_empty() {
        return Err(Error::Decode("microphone returned no audio".into()));
    }
    let recorded =
        broscribe_capture::resample::place_chunks(chunks, played_at, played.len(), RATE)?;
    let output = devices.default_output()?;
    let mut report = analyze_audio_check(
        &played,
        &recorded,
        RATE,
        output.as_ref().map(|d| d.nominal_rate),
        &AudioCheckThresholds::default(),
    );
    report.bluetooth_call_profile = output
        .as_ref()
        .is_some_and(|d| d.is_bluetooth_call_profile());
    let mut value = to_value(&report)?;
    value["device_id"] = mic.into();
    input.add_to(&mut value);
    Ok(value)
}

fn emit_report(ctx: &mut Ctx<'_>, value: Value, channel: InputChannel) -> Result<()> {
    let delay = value["delay_ms"]
        .as_f64()
        .map(|v| format!("{v:.1} ms"))
        .unwrap_or_else(|| "not measurable".into());
    let leakage = value["leakage_db"]
        .as_f64()
        .map(|v| format!("{v:.1} dB"))
        .unwrap_or_else(|| "not measurable".into());
    let recommendation = value["recommendation"]
        .as_str()
        .unwrap_or("unknown")
        .to_owned();
    let bluetooth = value["bluetooth_call_profile"].as_bool().unwrap_or(false);
    let saved = value["saved"].as_bool();
    let mismatch = value["channel_mismatch"] == true;
    let measured = value["delay_ms"].as_f64().is_some() && value["leakage_db"].as_f64().is_some();
    let setup_completed = value["setup_completed"].as_bool() == Some(true);
    let microphone = match (value.get("input_uid"), value["device_id"].as_str()) {
        (Some(Value::Null), _) => "not confirmed".to_owned(),
        (_, Some(id)) => format!("pinned microphone {id}"),
        (_, None) => "default input".to_owned(),
    };
    ctx.emit(value, |out| {
        writeln!(out, "Microphone: {microphone}")?;
        match channel {
            InputChannel::Average => {}
            InputChannel::Selected(n) => writeln!(out, "Measured microphone channel {n}.")?,
            InputChannel::Unavailable { requested, available } => writeln!(out, "Microphone channel {requested} unavailable ({available} available). Measured the average.")?,
        }
        writeln!(out, "Delay: {delay}")?;
        writeln!(out, "Leakage: {leakage}")?;
        if measured {
            writeln!(out, "Recommendation: {}", recommendation.replace('_', " "))?;
        } else {
            writeln!(
                out,
                "The check ran, but the echo path was not measurable. Headphones, built-in \
                 echo cancellation, an inaudible test sound or a muted microphone can cause this."
            )?;
        }
        if bluetooth {
            writeln!(
                out,
                "Warning: Bluetooth call profile is active; output bandwidth is reduced."
            )?;
        }
        if mismatch {
            writeln!(out, "The measured channel does not match the microphone settings. Pin a microphone that supports channel selection or choose the average.")?;
        } else if measured && saved == Some(false) && !matches!(channel, InputChannel::Unavailable { .. }) {
            writeln!(
                out,
                "The system did not say which microphone or output is in use, so the result \
                 cannot be kept for these devices."
            )?;
        }
        match saved {
            Some(true) => writeln!(out, "Saved for this microphone and output.")?,
            Some(false) => writeln!(
                out,
                "No calibration or requested override was saved; these devices keep their \
                 saved echo handling or setup default."
            )?,
            None => {}
        }
        if setup_completed {
            writeln!(
                out,
                "Setup step marked completed; this is not a calibration pass."
            )?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_platform::{DeviceTransport, devices::FakeDeviceInfo};
    use serde_json::json;
    use std::sync::Mutex;

    fn pair() -> (DeviceDetails, DeviceDetails) {
        let mut output = FakeDeviceInfo::device("out", DeviceTransport::BuiltIn, false, true);
        output.output_data_source = Some("Speakers".into());
        (
            FakeDeviceInfo::device("mic", DeviceTransport::BuiltIn, true, false),
            output,
        )
    }

    fn report(delay: Value, leakage: Value) -> Value {
        serde_json::json!({
            "delay_ms": delay, "leakage_db": leakage, "correlation_peak": 0.0,
            "noise_floor_dbfs": -70.0, "recommendation": "none",
            "bluetooth_call_profile": false
        })
    }

    #[test]
    fn measured_audio_check_saves_the_pair_choice() {
        let measured = report(12.5.into(), (-30.0).into());
        let checked = CheckedInput::read(&measured, Some("mic")).unwrap();
        let choice = choice_to_save(&measured, &pair(), &checked, None).unwrap();
        assert_eq!(
            (
                choice.input_uid.as_str(),
                choice.output_uid.as_str(),
                choice.output_data_source.as_deref(),
                choice.echo_handling.as_str()
            ),
            ("mic", "out", Some("Speakers"), "none")
        );
        let chosen = choice_to_save(
            &measured,
            &pair(),
            &checked,
            Some(EchoHandlingArg::ResidueGating),
        );
        assert_eq!(chosen.unwrap().echo_handling, "residue_gating");
        // Devices the system does not name: the result would be reused on others.
        let mut unnamed = pair();
        unnamed.1.id = "pipewire:output_default".into();
        assert!(
            choice_to_save(&measured, &unnamed, &checked, Some(EchoHandlingArg::None)).is_none()
        );
    }

    fn invoke(
        root: &std::path::Path,
        save: bool,
        handling: Option<EchoHandlingArg>,
        get_pair: impl FnMut(Option<&str>) -> Result<(DeviceDetails, DeviceDetails)>,
        measurement: Result<Value>,
    ) -> (Result<()>, String) {
        invoke_with(
            root,
            broscribe_platform::fakes::FakeMicCapture::new(16_000),
            save,
            handling,
            get_pair,
            move |_, _| measurement,
        )
    }

    fn test_deps(
        root: &std::path::Path,
        mic: Box<dyn MicCapture>,
    ) -> (crate::Deps, broscribe_platform::ResolvedPaths) {
        let deps = crate::Deps {
            mic,
            ..crate::Deps::fake(root)
        };
        let paths =
            broscribe_platform::paths::resolve_paths_from(deps.paths.as_ref(), |_| None).unwrap();
        (deps, paths)
    }

    fn invoke_with(
        root: &std::path::Path,
        mic: broscribe_platform::fakes::FakeMicCapture,
        save: bool,
        handling: Option<EchoHandlingArg>,
        get_pair: impl FnMut(Option<&str>) -> Result<(DeviceDetails, DeviceDetails)>,
        measure: impl FnOnce(&mut Ctx<'_>, Option<&str>) -> Result<Value>,
    ) -> (Result<()>, String) {
        let (deps, paths) = test_deps(root, Box::new(mic));
        let mut out = Vec::new();
        let mut err = Vec::new();
        let result = Ctx::scoped(
            &deps,
            true,
            Some(root.join("library")),
            paths,
            None,
            &mut out,
            &mut err,
            |ctx| run_with(ctx, save, handling, get_pair, measure),
        );
        (result, String::from_utf8(out).unwrap())
    }

    fn seed(root: &std::path::Path) -> broscribe_core::config::Config {
        let mut config = broscribe_core::config::Config::default();
        config.set_audio_check(AudioCheckChoice {
            saved_order: 0,
            input_uid: "mic".into(),
            input_channel: None,
            output_uid: "out".into(),
            output_data_source: Some("Speakers".into()),
            echo_handling: "full_aec".into(),
        });
        config.save(&root.join("data")).unwrap();
        config
    }

    #[test]
    fn audio_check_completes_without_saving_an_unlisted_pipewire_default() {
        let dir = tempfile::tempdir().unwrap();
        let mut devices = pair();
        devices.0.id = "pipewire:input_default".into();
        let mut value = report(12.5.into(), (-30.0).into());
        value["input_uid"] = "pipewire:virtual-source".into();
        value["input_channel"] = "average".into();
        let (result, out) = invoke(dir.path(), true, None, |_| Ok(devices.clone()), Ok(value));
        result.unwrap();
        let emitted: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(emitted["saved"], false);
        assert_eq!(emitted["setup_completed"], true);
    }

    #[test]
    fn audio_check_keeps_the_mix_when_a_channel_is_measured_or_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut original = seed(dir.path());
        original
            .audio
            .mic_channels
            .insert("coreaudio:mic".into(), 2.try_into().unwrap());
        original.save(&dir.path().join("data")).unwrap();
        let mut value = report(12.5.into(), (-30.0).into());
        // A legacy helper reports only the mix, with no route metadata.
        let (result, out) = invoke(dir.path(), true, None, |_| Ok(pair()), Ok(value.clone()));
        result.unwrap();
        let legacy: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(legacy["saved"], false);
        assert_eq!(legacy["channel_mismatch"], true);
        value["input_uid"] = "mic".into();
        value["input_channel"] = json!({"selected": 2});
        invoke(dir.path(), true, None, |_| Ok(pair()), Ok(value.clone()))
            .0
            .unwrap();
        for (uid, channel, rejected) in [
            (json!("mic"), json!("average"), false),
            (json!("mic"), json!({"selected": 1}), false),
            (json!("other"), json!({"selected": 2}), true),
            (json!("mic"), json!({"selected": 0}), true),
            (Value::Null, json!("average"), false),
            (
                json!("mic"),
                json!({"unavailable": {"requested": 2, "available": 1}}),
                false,
            ),
        ] {
            value["input_uid"] = uid;
            value["input_channel"] = channel;
            let (result, out) = invoke(dir.path(), true, None, |_| Ok(pair()), Ok(value.clone()));
            assert_eq!(result.is_err(), rejected);
            if !rejected {
                assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["saved"], false);
            }
        }
        let saved = Config::load(&dir.path().join("data")).unwrap();
        assert_eq!(saved.audio_checks, original.audio_checks);
        assert_eq!(saved.channel_audio_checks.len(), 1);
        assert_eq!(
            saved.channel_audio_checks[0].input_channel.unwrap().get(),
            2
        );
    }

    #[test]
    fn successful_unmeasured_check_completes_without_replacing_calibration() {
        for (delay, leakage) in [
            (Value::Null, Value::Null),
            (12.5.into(), Value::Null),
            (Value::Null, (-30.0).into()),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let previous = seed(dir.path());
            let value = report(delay, leakage);
            for handling in [EchoHandlingArg::None, EchoHandlingArg::FullAec] {
                let (result, out) = invoke(
                    dir.path(),
                    true,
                    Some(handling),
                    |_| Ok(pair()),
                    Ok(value.clone()),
                );
                result.unwrap();
                let emitted: Value = serde_json::from_str(&out).unwrap();
                assert_eq!(emitted["saved"], false);
                assert_eq!(emitted["setup_completed"], true);
                let config =
                    broscribe_core::config::Config::load(&dir.path().join("data")).unwrap();
                assert_eq!(config.audio_checks, previous.audio_checks);
                assert_eq!(config.setup.completed_steps, ["audio_check"]);
            }
            let bytes = std::fs::read(dir.path().join("data/config.toml")).unwrap();
            let (result, out) = invoke(dir.path(), true, None, |_| Ok(pair()), Ok(value));
            result.unwrap();
            assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["saved"], false);
            assert_eq!(
                std::fs::read(dir.path().join("data/config.toml")).unwrap(),
                bytes
            );
        }
    }

    #[test]
    fn measured_check_saves_explicit_choice_and_completion() {
        let dir = tempfile::tempdir().unwrap();
        seed(dir.path());
        let (result, out) = invoke(
            dir.path(),
            true,
            Some(EchoHandlingArg::ResidueGating),
            |_| Ok(pair()),
            Ok(report(12.5.into(), (-30.0).into())),
        );
        result.unwrap();
        let emitted: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(emitted["saved"], true);
        assert_eq!(emitted["setup_completed"], true);
        let config = broscribe_core::config::Config::load(&dir.path().join("data")).unwrap();
        assert_eq!(config.audio_checks.len(), 1);
        assert_eq!(config.audio_checks[0].echo_handling, "residue_gating");
        assert_eq!(config.setup.completed_steps, ["audio_check"]);
        assert!(
            !dir.path().join("library").exists(),
            "saving the check created the library"
        );
    }

    #[test]
    fn diagnostic_check_without_save_keeps_configuration_read_only() {
        let dir = tempfile::tempdir().unwrap();
        seed(dir.path());
        let path = dir.path().join("data/config.toml");
        let bytes = std::fs::read(&path).unwrap();
        let (result, out) = invoke(
            dir.path(),
            false,
            None,
            |_| panic!("diagnostic must not request a save pair"),
            Ok(report(Value::Null, Value::Null)),
        );
        result.unwrap();
        let emitted: Value = serde_json::from_str(&out).unwrap();
        assert!(emitted.get("saved").is_none());
        assert!(emitted.get("setup_completed").is_none());
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        assert!(!dir.path().join("library").exists());
    }

    #[test]
    fn malformed_or_failed_check_does_not_complete_or_create_library() {
        for handling in [None, Some(EchoHandlingArg::FullAec)] {
            for recommendation in [Some("bogus"), None] {
                let dir = tempfile::tempdir().unwrap();
                seed(dir.path());
                let path = dir.path().join("data/config.toml");
                let bytes = std::fs::read(&path).unwrap();
                let mut value = report(12.5.into(), (-30.0).into());
                if let Some(name) = recommendation {
                    value["recommendation"] = name.into();
                } else {
                    value.as_object_mut().unwrap().remove("recommendation");
                }
                assert!(
                    invoke(dir.path(), true, handling, |_| Ok(pair()), Ok(value))
                        .0
                        .is_err()
                );
                assert_eq!(std::fs::read(path).unwrap(), bytes);
                assert!(!dir.path().join("library").exists());
            }
        }
        let dir = tempfile::tempdir().unwrap();
        seed(dir.path());
        let bytes = std::fs::read(dir.path().join("data/config.toml")).unwrap();
        let mut calls = 0;
        let changing_pair = |_: Option<&str>| {
            calls += 1;
            let mut pair = pair();
            if calls > 1 {
                pair.1.output_data_source = Some("Headphones".into());
            }
            Ok(pair)
        };
        assert!(
            invoke(
                dir.path(),
                true,
                None,
                changing_pair,
                Ok(report(12.5.into(), (-30.0).into())),
            )
            .0
            .is_err()
        );
        assert!(
            invoke(
                dir.path(),
                true,
                None,
                |_| Ok(pair()),
                Err(Error::Inference("synthetic playback failure".into())),
            )
            .0
            .is_err()
        );
        assert_eq!(
            std::fs::read(dir.path().join("data/config.toml")).unwrap(),
            bytes
        );
        assert!(!dir.path().join("library").exists());
    }

    #[test]
    fn failed_progress_write_is_not_reported_as_complete() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("data/config.toml")).unwrap();
        let (result, out) = invoke(
            dir.path(),
            true,
            None,
            |_| Ok(pair()),
            Ok(report(Value::Null, Value::Null)),
        );
        assert!(result.is_err());
        assert!(out.is_empty());
        assert!(!dir.path().join("library").exists());
    }

    /// The system's devices: default input `mic`, a connected `usb-mic` and
    /// the default output `out` (on its speakers).
    fn system() -> FakeDeviceInfo {
        let (mic, out) = pair();
        let mut usb = FakeDeviceInfo::device("usb-mic", DeviceTransport::Usb, true, false);
        usb.is_default_input = false;
        FakeDeviceInfo::new(vec![mic, usb, out])
    }

    /// A microphone capture listing the default `fake-mic` and `usb-mic`.
    fn mic_with_usb() -> broscribe_platform::fakes::FakeMicCapture {
        let mut mic = broscribe_platform::fakes::FakeMicCapture::new(16_000);
        mic.devices.push(broscribe_platform::AudioDevice {
            id: "usb-mic".into(),
            name: "USB microphone".into(),
            is_default: false,
            input_channels: None,
            sample_rates: vec![16_000],
        });
        mic
    }

    fn pin(root: &std::path::Path, device: &str) {
        let data = root.join("data");
        let mut config = broscribe_core::config::Config::load(&data).unwrap();
        config.audio.pinned_mic = Some(device.into());
        config.save(&data).unwrap();
    }

    #[test]
    fn a_connected_pinned_microphone_is_measured_and_saved_as_the_pair() {
        let dir = tempfile::tempdir().unwrap();
        seed(dir.path());
        pin(dir.path(), "usb-mic");
        let system = system();
        let (result, out) = invoke_with(
            dir.path(),
            mic_with_usb(),
            true,
            None,
            |mic| device_pair(&system, mic),
            |_, mic| {
                assert_eq!(mic, Some("usb-mic"));
                let mut value = report(12.5.into(), (-30.0).into());
                value["device_id"] = "usb-mic".into();
                Ok(value)
            },
        );
        result.unwrap();
        let emitted: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            (&emitted["saved"], &emitted["device_id"]),
            (&json!(true), &json!("usb-mic"))
        );
        let config = broscribe_core::config::Config::load(&dir.path().join("data")).unwrap();
        let saved: Vec<&str> = config
            .audio_checks
            .iter()
            .map(|c| c.input_uid.as_str())
            .collect();
        // The default microphone's earlier choice is kept beside the pin's.
        assert_eq!(saved.len(), 2);
        assert!(saved.contains(&"usb-mic") && saved.contains(&"mic"));
    }

    #[test]
    fn a_check_of_another_microphone_than_the_pin_saves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        seed(dir.path());
        pin(dir.path(), "usb-mic");
        let path = dir.path().join("data/config.toml");
        let bytes = std::fs::read(&path).unwrap();
        let system = system();
        // The helper measured the default input although the pin is listed.
        let (result, _) = invoke_with(
            dir.path(),
            mic_with_usb(),
            true,
            None,
            |mic| device_pair(&system, mic),
            |_, _| Ok(report(12.5.into(), (-30.0).into())),
        );
        assert_eq!(result.unwrap_err().code(), "invalid_input");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(!dir.path().join("library").exists());
    }

    #[test]
    fn a_check_cancelled_while_it_measures_saves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let previous = seed(dir.path());
        let (result, _) = invoke_with(
            dir.path(),
            broscribe_platform::fakes::FakeMicCapture::new(16_000),
            true,
            None,
            |_| Ok(pair()),
            |ctx, _| {
                ctx.request_cancel = Some(Arc::new(true.into()));
                Ok(report(12.5.into(), (-30.0).into()))
            },
        );
        assert_eq!(result.unwrap_err().code(), "cancelled");
        let config = broscribe_core::config::Config::load(&dir.path().join("data")).unwrap();
        assert_eq!(config.audio_checks, previous.audio_checks);
        assert!(config.setup.completed_steps.is_empty());
    }

    #[test]
    fn an_unplugged_pin_checks_and_saves_the_default_input() {
        let dir = tempfile::tempdir().unwrap();
        seed(dir.path());
        pin(dir.path(), "gone-mic");
        let system = system();
        let (result, out) = invoke_with(
            dir.path(),
            mic_with_usb(),
            true,
            Some(EchoHandlingArg::ResidueGating),
            |mic| device_pair(&system, mic),
            |_, mic| {
                assert_eq!(mic, None);
                Ok(report(12.5.into(), (-30.0).into()))
            },
        );
        result.unwrap();
        let emitted: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(emitted["device_id"], Value::Null);
        let config = broscribe_core::config::Config::load(&dir.path().join("data")).unwrap();
        assert_eq!(config.audio_checks.len(), 1);
        assert_eq!(
            (
                config.audio_checks[0].input_uid.as_str(),
                config.audio_checks[0].echo_handling.as_str()
            ),
            ("mic", "residue_gating")
        );
    }

    /// Captures the mic callback so a synthetic player can emit chunks anchored
    /// at the exact playback start instant.
    struct DrivenMic {
        rate: u32,
        sink: Arc<Mutex<Option<broscribe_platform::MicSink>>>,
    }

    struct DrivenSession(u32);

    impl broscribe_platform::CaptureSession for DrivenSession {
        fn sample_rate(&self) -> u32 {
            self.0
        }
        fn failure(&self) -> Option<String> {
            None
        }
        fn stop(self: Box<Self>) -> broscribe_platform::Result<()> {
            Ok(())
        }
    }

    impl MicCapture for DrivenMic {
        fn devices(&self) -> broscribe_platform::Result<Vec<broscribe_platform::AudioDevice>> {
            Ok(Vec::new())
        }
        fn start(
            &self,
            _: Option<&str>,
            sink: broscribe_platform::MicSink,
        ) -> broscribe_platform::Result<Box<dyn broscribe_platform::CaptureSession>> {
            *self.sink.lock().unwrap() = Some(sink);
            Ok(Box::new(DrivenSession(self.rate)))
        }
    }

    struct TriggerPlayer {
        requests: broscribe_platform::player::PlaybackRequests,
        sink: Arc<Mutex<Option<broscribe_platform::MicSink>>>,
        build_chunks: Option<Box<dyn FnOnce(Instant) -> Vec<MicChunk> + Send>>,
        pending: std::collections::VecDeque<MicChunk>,
        burst: bool,
        prepare_delay: Duration,
        mic_started_during_prepare: Arc<AtomicBool>,
    }

    impl broscribe_platform::AudioPlayer for TriggerPlayer {
        fn can_play_natively(&self, _: &std::path::Path) -> bool {
            true
        }
        fn prepare(
            &mut self,
            path: &std::path::Path,
        ) -> broscribe_platform::Result<broscribe_platform::player::PlaybackPreparation> {
            let delay = self.prepare_delay;
            let sink = self.sink.clone();
            let mic_early = self.mic_started_during_prepare.clone();
            Ok(self.requests.begin(
                path,
                broscribe_platform::player::PREPARE_TIMEOUT,
                Box::new(move |_, _| {
                    if !delay.is_zero() {
                        std::thread::sleep(delay);
                    }
                    if sink.lock().unwrap().is_some() {
                        mic_early.store(true, Ordering::SeqCst);
                    }
                    Ok(broscribe_platform::player::ProbedPlayback {
                        tracks: vec![0],
                        duration_s: None,
                        ..Default::default()
                    })
                }),
            ))
        }
        fn play_prepared(
            &mut self,
            prepared: broscribe_platform::player::PreparedPlayback,
            _: f64,
            _: Option<f64>,
        ) -> broscribe_platform::Result<()> {
            self.requests.accept(&prepared)?;
            if let Some(build) = self.build_chunks.take() {
                let chunks = build(Instant::now());
                if self.burst {
                    let mut guard = self.sink.lock().unwrap();
                    let sink = guard.as_mut().expect("mic sink registered");
                    for chunk in chunks {
                        sink(chunk);
                    }
                } else {
                    self.pending.extend(chunks);
                }
            }
            Ok(())
        }
        fn set_rate(&mut self, rate: f32) -> broscribe_platform::Result<()> {
            broscribe_platform::player::check_rate(rate)
        }
        fn pause(&mut self) {}
        fn resume(&mut self) -> broscribe_platform::Result<()> {
            Ok(())
        }
        fn stop(&mut self) {
            self.requests.supersede();
        }
        fn position_s(&self) -> Option<f64> {
            Some(0.0)
        }
        fn is_playing(&self) -> bool {
            !self.pending.is_empty()
        }
        fn poll(&mut self) -> PlayerState {
            if !self.pending.is_empty() {
                let mut guard = self.sink.lock().unwrap();
                let sink = guard.as_mut().expect("mic sink registered");
                for _ in 0..64 {
                    let Some(chunk) = self.pending.pop_front() else {
                        break;
                    };
                    sink(chunk);
                }
                return PlayerState::Playing { position_s: 0.0 };
            }
            PlayerState::Finished { position_s: 0.0 }
        }
    }

    fn run_standalone_case(
        rate: u32,
        burst: bool,
        prepare_delay: Duration,
        build: impl FnOnce(Instant) -> Vec<MicChunk> + Send + 'static,
    ) -> (Result<Value>, bool) {
        let dir = tempfile::tempdir().unwrap();
        let sink: Arc<Mutex<Option<broscribe_platform::MicSink>>> = Arc::new(Mutex::new(None));
        let sink_for_player = sink.clone();
        let mic_early = Arc::new(AtomicBool::new(false));
        let (deps, paths) = test_deps(dir.path(), Box::new(DrivenMic { rate, sink }));
        let player = Box::new(TriggerPlayer {
            requests: broscribe_platform::player::PlaybackRequests::new(),
            sink: sink_for_player,
            build_chunks: Some(Box::new(build)),
            pending: std::collections::VecDeque::new(),
            burst,
            prepare_delay,
            mic_started_during_prepare: mic_early.clone(),
        });
        let devices = system();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let result = Ctx::scoped(
            &deps,
            true,
            Some(dir.path().join("library")),
            paths,
            None,
            &mut out,
            &mut err,
            |ctx| measure_standalone(ctx, None, player, &devices),
        );
        (result, mic_early.load(Ordering::SeqCst))
    }

    #[test]
    fn standalone_audio_check_preserves_timing_across_rates_preroll_and_gaps() {
        let played = test_signal(&TestSignalSpec::new(16_000));
        // 1. 48 kHz in 512-sample blocks without host timestamps (512 / 3 = 170.667).
        let at_48k = broscribe_capture::resample::resample(&played, 16_000.0, 48_000.0);
        let delay_48k = 1_200usize; // 25.0 ms
        let mut echo_48k = vec![0.0f32; delay_48k];
        echo_48k.extend(at_48k.iter().map(|s| s * 0.1));
        let (value, mic_early) = run_standalone_case(48_000, false, Duration::ZERO, move |_| {
            echo_48k
                .chunks(512)
                .map(|block| MicChunk::new(block.to_vec(), 48_000))
                .collect()
        });
        let value = value.unwrap();
        assert!(!mic_early);
        let delay = value["delay_ms"].as_f64().expect("measurable 48k delay");
        assert!(
            (delay - 25.0).abs() < 1.0,
            "48 kHz untimed 512-sample check drifted to {delay:.2} ms: {value}"
        );

        // 2. 44.1 kHz with irregular blocks, 80 ms pre-roll before playback, and a 30 ms gap.
        let at_44k = broscribe_capture::resample::resample(&played, 16_000.0, 44_100.0);
        let delay_44k = (0.025 * 44_100.0_f64).round() as usize;
        let mut echo_44k = vec![0.0f32; delay_44k];
        echo_44k.extend(at_44k.iter().map(|s| s * 0.1));
        let (value, _) = run_standalone_case(44_100, false, Duration::ZERO, move |played_at| {
            let mut out = Vec::new();
            // 80 ms of pre-roll before playback starts.
            let pre_roll = (0.080 * 44_100.0_f64) as usize;
            let mut pre = MicChunk::new(vec![0.0; pre_roll], 44_100);
            pre.host_time = Some(played_at - Duration::from_millis(80));
            out.push(pre);
            let sizes = [333usize, 512, 777, 257];
            let mut offset = 0usize;
            let mut idx = 0usize;
            let gap_start = (1.1 * 44_100.0_f64) as usize;
            let gap_end = gap_start + (0.030 * 44_100.0_f64) as usize;
            while offset < echo_44k.len() {
                let len = sizes[idx % sizes.len()].min(echo_44k.len() - offset);
                idx += 1;
                if offset + len <= gap_start || offset >= gap_end {
                    let mut chunk = MicChunk::new(echo_44k[offset..offset + len].to_vec(), 44_100);
                    chunk.host_time =
                        Some(played_at + Duration::from_secs_f64(offset as f64 / 44_100.0));
                    out.push(chunk);
                }
                offset += len;
            }
            out
        });
        let value = value.unwrap();
        let delay = value["delay_ms"].as_f64().expect("measurable 44.1k delay");
        assert!(
            (delay - 25.0).abs() < 1.0,
            "44.1 kHz pre-roll/gap check drifted to {delay:.2} ms: {value}"
        );

        // 3. Overrun of the bounded callback channel is reported instead of silently truncating.
        let (overrun, _) = run_standalone_case(48_000, true, Duration::ZERO, |_| {
            (0..300)
                .map(|_| MicChunk::new(vec![0.0; 16], 48_000))
                .collect()
        });
        assert!(overrun.is_err(), "expected capture overrun error");
    }

    #[test]
    fn standalone_audio_check_prepares_player_before_starting_mic() {
        let played = test_signal(&TestSignalSpec::new(16_000));
        let delay_samples = 400usize; // 25.0 ms at 16 kHz
        let mut echo = vec![0.0f32; delay_samples];
        echo.extend(played.iter().map(|s| s * 0.1));
        let (value, mic_early) = run_standalone_case(
            16_000,
            false,
            Duration::from_millis(40),
            move |play_started| {
                echo.chunks(512)
                    .enumerate()
                    .map(|(i, block)| {
                        let mut chunk = MicChunk::new(block.to_vec(), 16_000);
                        chunk.host_time = Some(
                            play_started + Duration::from_secs_f64((i * 512) as f64 / 16_000.0),
                        );
                        chunk
                    })
                    .collect()
            },
        );
        assert!(
            !mic_early,
            "microphone must not start until player preparation completes"
        );
        let value = value.unwrap();
        let delay = value["delay_ms"].as_f64().expect("measurable delay");
        assert!(
            (delay - 25.0).abs() < 5.0,
            "40 ms player preparation must not shift measured delay (got {delay:.2} ms): {value}"
        );
    }
}
