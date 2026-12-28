//! Synthetic setup sound, captured only when no meeting tap is running.
use broscribe_core::{Error, Result};
use broscribe_dsp::{
    AudioCheckReport, AudioCheckThresholds, TestSignalSpec, analyze_audio_check, test_signal,
};
use broscribe_platform::{AudioPlayer, MicCapture, MicOptions, PlayerState, devices::CheckedInput};
use std::{
    io::Write,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// A synchronous device operation, invoked on a blocking thread. Fakes can
/// inject microphone PCM and a player without opening real devices.
pub trait AudioCheck: Send + Sync {
    /// `levels(heard, played)` receives, while the check runs, the mic
    /// samples and test-sound samples since its previous call; it never
    /// blocks. `mic_device` is the microphone recording would open (a
    /// connected pinned one); `None`: the default input. `stopping` reports
    /// whether the daemon began shutting down so preparation never opens
    /// devices after shutdown starts.
    fn run(
        &self,
        seconds: f64,
        cache_dir: &Path,
        mic_device: Option<&str>,
        options: MicOptions,
        stopping: &dyn Fn() -> bool,
        levels: &mut dyn FnMut(&[f32], &[f32]),
    ) -> Result<(AudioCheckReport, CheckedInput)>;
}

pub struct DeviceAudioCheck {
    pub mic: Arc<dyn MicCapture>,
    pub devices: Arc<dyn broscribe_platform::DeviceInfo>,
    /// The !Send player is created and used entirely on the checking thread.
    pub player: Arc<dyn Fn() -> Box<dyn AudioPlayer> + Send + Sync>,
}
impl crate::Daemon {
    pub fn set_audio_check(&self, check: Arc<dyn AudioCheck>) {
        *crate::daemon::lock(&self.shared.audio_check) = check;
    }
}

pub(crate) fn run(
    shared: &crate::daemon::Shared,
    seconds: f64,
    channel_aware: bool,
) -> Result<serde_json::Value, broscribe_ipc::IpcError> {
    use crate::daemon::lock;
    use broscribe_ipc::IpcError;
    if !seconds.is_finite() || !(0.1..=30.0).contains(&seconds) {
        return Err(IpcError::new(
            "invalid_input",
            "audio check duration must be 0.1–30 seconds",
        ));
    }
    // Synchronize admission with record.start; release before using devices.
    let session = lock(&shared.session);
    let _slot = shared.admit_capture(&session, "audio check")?;
    drop(session);
    let config =
        broscribe_core::config::Config::load(&shared.cfg.data_dir).unwrap_or_else(|error| {
            tracing::warn!(
                code = error.code(),
                "audio check: config unreadable; using defaults"
            );
            broscribe_core::config::Config::default()
        });
    // The microphone a recording would open (RT06): the check measures the
    // pair recording uses, and classification describes the same one.
    let mic = lock(&shared.sample_mic).clone();
    let mic_device = crate::setup::capture_mic(mic.as_ref(), &config);
    let check = lock(&shared.audio_check).clone();
    let mut meter = crate::sample::LevelMeter::new(shared, None, true);
    let (report, input) = check
        .run(
            seconds,
            &shared.cfg.cache_dir,
            mic_device.as_deref(),
            MicOptions {
                identify_input: true,
                ..if channel_aware {
                    MicOptions::configured(&config.audio, None)
                } else {
                    MicOptions::default()
                }
            },
            &|| shared.is_shutting_down(),
            &mut |heard, played| {
                meter.others(played);
                meter.me(heard);
                meter.tick(Instant::now());
            },
        )
        .map_err(IpcError::from)?;
    // No level event once the check ended.
    drop(meter);
    let mut value =
        serde_json::to_value(report).map_err(|e| IpcError::new("internal", e.to_string()))?;
    value["setup"] = detected_setup(shared, &config, mic_device.as_deref()).into();
    value["device_id"] = mic_device.into();
    input.add_to(&mut value);
    Ok(value)
}

/// The setup a remote meeting on the current devices (the microphone
/// recording would open) would be recorded with (design §5); advisory,
/// like detection at record start.
fn detected_setup(
    shared: &crate::daemon::Shared,
    config: &broscribe_core::config::Config,
    mic_device: Option<&str>,
) -> Option<String> {
    let devices = crate::daemon::lock(&shared.devices).clone();
    // Only an explicit setup can be refused, and none is given.
    crate::setup::resolve(
        devices.as_ref(),
        &shared.cfg.data_dir,
        config,
        None,
        true,
        mic_device,
    )
    .ok()
    .map(|resolved| resolved.setup)
}

impl AudioCheck for DeviceAudioCheck {
    fn run(
        &self,
        seconds: f64,
        cache_dir: &Path,
        mic_device: Option<&str>,
        options: MicOptions,
        stopping: &dyn Fn() -> bool,
        levels: &mut dyn FnMut(&[f32], &[f32]),
    ) -> Result<(AudioCheckReport, CheckedInput)> {
        const RATE: u32 = 16_000;
        let mut spec = TestSignalSpec::new(RATE);
        spec.lead_silence_s = seconds * 0.1;
        spec.chirp_s = seconds * 0.45;
        spec.noise_s = seconds * 0.3;
        spec.tail_silence_s = seconds * 0.15;
        let played = test_signal(&spec);
        std::fs::create_dir_all(cache_dir).map_err(|e| Error::io_at(cache_dir, e))?;
        let mut wav = tempfile::Builder::new()
            .prefix("audio-check-")
            .rand_bytes(6)
            .suffix(".wav")
            .tempfile_in(cache_dir)
            .map_err(|e| Error::io_at(cache_dir, e))?;
        write_wav(wav.as_file_mut(), &played, RATE)?;
        let mut player = (self.player)();
        let prepared = player
            .prepare(wav.path())
            .and_then(|prep| prep.run())
            .map_err(|e| Error::Internal(format!("test playback: {e}")))?;
        if stopping() {
            player.stop();
            return Err(Error::Service {
                code: broscribe_ipc::IpcError::SHUTTING_DOWN,
                message: "the daemon is stopping".into(),
            });
        }
        let (send, receive) = mpsc::sync_channel(256);
        let overflow = Arc::new(AtomicBool::new(false));
        let dropped = overflow.clone();
        let session = self
            .mic
            .start_with_options(
                mic_device,
                Box::new(move |chunk| {
                    if send.try_send(chunk).is_err() {
                        dropped.store(true, Ordering::Relaxed);
                    }
                }),
                options,
            )
            .map_err(|e| Error::Internal(format!("microphone: {e}")))?;
        let input = CheckedInput::from_session(session.as_ref());
        let played_at = Instant::now();
        if let Err(e) = player.play_prepared(prepared, 0.0, Some(seconds)) {
            let _ = session.stop();
            return Err(Error::Internal(format!("test playback: {e}")));
        }
        let mut chunks = Vec::new();
        let mut count = 0usize;
        let maximum = (seconds * 384_000.0) as usize + 384_000;
        let mut drain = |meter: &mut dyn FnMut(&[f32])| {
            for chunk in receive.try_iter() {
                count += chunk.samples_mono_f32.len();
                if count > maximum {
                    overflow.store(true, Ordering::Relaxed);
                    break;
                }
                meter(&chunk.samples_mono_f32);
                chunks.push(chunk);
            }
        };
        let mut playback_error = false;
        let mut played_cursor = 0usize;
        while played_at.elapsed().as_secs_f64() < seconds {
            let position = ((played_at.elapsed().as_secs_f64() * f64::from(RATE)) as usize)
                .clamp(played_cursor, played.len());
            levels(&[], &played[played_cursor..position]);
            played_cursor = position;
            drain(&mut |heard| levels(heard, &[]));
            if matches!(player.poll(), PlayerState::Failed { .. }) {
                playback_error = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        player.stop();
        let failure = session.failure();
        session
            .stop()
            .map_err(|e| Error::Internal(format!("stopping microphone: {e}")))?;
        drain(&mut |_| {});
        if playback_error {
            return Err(Error::Internal("test playback failed".into()));
        }
        if failure.is_some() {
            return Err(Error::Internal(
                "microphone stopped during audio check".into(),
            ));
        }
        if overflow.load(Ordering::Relaxed) {
            return Err(Error::Internal("audio check capture overrun".into()));
        }
        if chunks.is_empty() {
            return Err(Error::Internal("microphone returned no audio".into()));
        }
        let recorded =
            broscribe_capture::resample::place_chunks(chunks, played_at, played.len(), RATE)?;
        let output_rate = self
            .devices
            .default_output()
            .ok()
            .flatten()
            .filter(|device| {
                matches!(
                    device.transport,
                    broscribe_platform::DeviceTransport::Bluetooth
                        | broscribe_platform::DeviceTransport::BluetoothLe
                )
            })
            .map(|device| device.nominal_rate)
            .filter(|rate| *rate > 0);
        Ok((
            analyze_audio_check(
                &played,
                &recorded,
                RATE,
                output_rate,
                &AudioCheckThresholds::default(),
            ),
            input,
        ))
    }
}

pub(crate) fn write_wav(file: &mut std::fs::File, samples: &[f32], rate: u32) -> Result<()> {
    let length = samples.len() as u32 * 4;
    let result = (|| -> std::io::Result<()> {
        let mut out = std::io::BufWriter::new(file);
        out.write_all(b"RIFF")?;
        out.write_all(&(length + 36).to_le_bytes())?;
        out.write_all(b"WAVEfmt ")?;
        out.write_all(&16u32.to_le_bytes())?;
        out.write_all(&3u16.to_le_bytes())?;
        out.write_all(&1u16.to_le_bytes())?;
        out.write_all(&rate.to_le_bytes())?;
        out.write_all(&(rate * 4).to_le_bytes())?;
        out.write_all(&4u16.to_le_bytes())?;
        out.write_all(&32u16.to_le_bytes())?;
        out.write_all(b"data")?;
        out.write_all(&length.to_le_bytes())?;
        for sample in samples {
            out.write_all(&sample.to_le_bytes())?;
        }
        out.flush()
    })();
    result.map_err(|e| Error::Internal(format!("writing audio check signal: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_platform::{AudioDevice, CaptureSession, MicChunk, MicSink};
    use std::sync::atomic::AtomicUsize;
    /// Captured PCM, and the device each start asked for.
    struct Mic(Vec<f32>, std::sync::Mutex<Vec<Option<String>>>);
    struct Capture;
    impl CaptureSession for Capture {
        fn sample_rate(&self) -> u32 {
            16_000
        }
        fn failure(&self) -> Option<String> {
            None
        }
        fn stop(self: Box<Self>) -> broscribe_platform::Result<()> {
            Ok(())
        }
    }
    impl MicCapture for Mic {
        fn devices(&self) -> broscribe_platform::Result<Vec<AudioDevice>> {
            Ok(Vec::new())
        }
        fn start(
            &self,
            device: Option<&str>,
            mut sink: MicSink,
        ) -> broscribe_platform::Result<Box<dyn CaptureSession>> {
            self.1.lock().unwrap().push(device.map(str::to_owned));
            sink(MicChunk::new(self.0.clone(), 16_000));
            Ok(Box::new(Capture))
        }
    }
    /// Plays nothing, but prepares through the real request bookkeeping: its
    /// probe checks that the signal written is a WAV file.
    struct Player {
        plays: Arc<AtomicUsize>,
        requests: broscribe_platform::player::PlaybackRequests,
        on_probe: Option<Arc<dyn Fn() + Send + Sync>>,
    }
    impl AudioPlayer for Player {
        fn can_play_natively(&self, _: &Path) -> bool {
            true
        }
        fn prepare(
            &mut self,
            path: &Path,
        ) -> broscribe_platform::Result<broscribe_platform::player::PlaybackPreparation> {
            let on_probe = self.on_probe.clone();
            Ok(self.requests.begin(
                path,
                broscribe_platform::player::PREPARE_TIMEOUT,
                Box::new(move |path: &Path, _: &std::sync::atomic::AtomicBool| {
                    if let Some(hook) = &on_probe {
                        hook();
                    }
                    let bytes = std::fs::read(path)?;
                    let wav = bytes.get(..4) == Some(&b"RIFF"[..])
                        && bytes.get(8..12) == Some(&b"WAVE"[..]);
                    if !wav {
                        return Err(Error::Decode("the audio check signal is not a WAV".into()));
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
            self.plays.fetch_add(1, Ordering::SeqCst);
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
            true
        }
        fn poll(&mut self) -> PlayerState {
            PlayerState::Playing { position_s: 0.0 }
        }
    }
    #[test]
    fn plays_synthetic_signal_and_analyzes_captured_mic_with_fakes() {
        let seconds = 0.1;
        let mut spec = TestSignalSpec::new(16_000);
        spec.lead_silence_s = 0.01;
        spec.chirp_s = 0.045;
        spec.noise_s = 0.03;
        spec.tail_silence_s = 0.015;
        let captured = test_signal(&spec).iter().map(|s| s * 0.02).collect();
        let plays = Arc::new(AtomicUsize::new(0));
        let player = plays.clone();
        let mic = Arc::new(Mic(captured, Default::default()));
        let devices = DeviceAudioCheck {
            mic: mic.clone(),
            devices: Arc::new(broscribe_platform::devices::FakeDeviceInfo::default()),
            player: Arc::new(move || {
                Box::new(Player {
                    plays: player.clone(),
                    requests: broscribe_platform::player::PlaybackRequests::new(),
                    on_probe: None,
                })
            }),
        };
        let tmp = tempfile::tempdir().unwrap();
        let mut heard = 0usize;
        let mut played = 0usize;
        let (report, _) = devices
            .run(
                seconds,
                tmp.path(),
                Some("usb-mic"),
                MicOptions::default(),
                &|| false,
                &mut |h, p| {
                    heard += h.len();
                    played += p.len();
                },
            )
            .unwrap();
        // The pinned microphone recording would open, never the default.
        assert_eq!(*mic.1.lock().unwrap(), [Some("usb-mic".to_owned())]);
        assert!(heard > 0 && played > 0);
        assert_eq!(plays.load(Ordering::SeqCst), 1);
        assert!(
            report.delay_ms.is_some_and(|delay| delay.abs() < 1.0),
            "{report:?}"
        );
        assert!(report.correlation_peak > 0.5);
        assert!((-35.0..-33.0).contains(&report.leakage_db.unwrap()));
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn place_chunks_keeps_fractional_block_timing_without_host_times() {
        let mut spec = TestSignalSpec::new(16_000);
        spec.lead_silence_s = 0.4;
        spec.chirp_s = 1.8;
        spec.noise_s = 1.2;
        spec.tail_silence_s = 0.6;
        let played = test_signal(&spec);
        // Generate the exact delayed echo at 48 kHz (25 ms delay, -20 dB)
        // and slice it into 512-sample untimed blocks (512 / 3 = 170.667).
        let at_48k = broscribe_capture::resample::resample(&played, 16_000.0, 48_000.0);
        let delay_samples_48k = 1_200; // 25.0 ms at 48 kHz
        let mut delayed = vec![0.0f32; delay_samples_48k];
        delayed.extend(at_48k.iter().map(|s| s * 0.1));
        let chunks: Vec<MicChunk> = delayed
            .chunks(512)
            .map(|block| MicChunk::new(block.to_vec(), 48_000))
            .collect();
        let placed =
            broscribe_capture::resample::place_chunks(chunks, Instant::now(), played.len(), 16_000)
                .unwrap();
        let report = analyze_audio_check(
            &played,
            &placed,
            16_000,
            None,
            &AudioCheckThresholds::default(),
        );
        let delay = report.delay_ms.expect("measurable delay");
        assert!(
            (delay - 25.0).abs() < 1.0,
            "expected ~25.0 ms without fractional drift, got {delay:.2} ms ({report:?})"
        );
    }

    #[test]
    fn daemon_audio_check_prepares_player_before_starting_mic() {
        let seconds = 0.25;
        let mut spec = TestSignalSpec::new(16_000);
        spec.lead_silence_s = seconds * 0.1;
        spec.chirp_s = seconds * 0.45;
        spec.noise_s = seconds * 0.3;
        spec.tail_silence_s = seconds * 0.15;
        let played = test_signal(&spec);
        let delay_samples = 400usize; // 25.0 ms at 16 kHz
        let mut echo = vec![0.0f32; delay_samples];
        echo.extend(played.iter().map(|s| s * 0.1));

        let sink_slot: Arc<std::sync::Mutex<Option<MicSink>>> = Default::default();
        let mic_early = Arc::new(AtomicBool::new(false));

        struct DelayedMic(Arc<std::sync::Mutex<Option<MicSink>>>);
        impl MicCapture for DelayedMic {
            fn devices(&self) -> broscribe_platform::Result<Vec<AudioDevice>> {
                Ok(Vec::new())
            }
            fn start(
                &self,
                _: Option<&str>,
                sink: MicSink,
            ) -> broscribe_platform::Result<Box<dyn CaptureSession>> {
                *self.0.lock().unwrap() = Some(sink);
                Ok(Box::new(Capture))
            }
        }
        struct SlowPreparePlayer {
            requests: broscribe_platform::player::PlaybackRequests,
            sink: Arc<std::sync::Mutex<Option<MicSink>>>,
            mic_early: Arc<AtomicBool>,
            echo: Vec<f32>,
        }
        impl AudioPlayer for SlowPreparePlayer {
            fn can_play_natively(&self, _: &Path) -> bool {
                true
            }
            fn prepare(
                &mut self,
                path: &Path,
            ) -> broscribe_platform::Result<broscribe_platform::player::PlaybackPreparation>
            {
                let sink = self.sink.clone();
                let mic_early = self.mic_early.clone();
                Ok(self.requests.begin(
                    path,
                    broscribe_platform::player::PREPARE_TIMEOUT,
                    Box::new(move |_, _| {
                        std::thread::sleep(Duration::from_millis(40));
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
                let start = Instant::now();
                let mut guard = self.sink.lock().unwrap();
                let sink = guard.as_mut().expect("mic sink registered");
                for (i, block) in self.echo.chunks(256).enumerate() {
                    let mut chunk = MicChunk::new(block.to_vec(), 16_000);
                    chunk.host_time =
                        Some(start + Duration::from_secs_f64((i * 256) as f64 / 16_000.0));
                    sink(chunk);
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
                true
            }
            fn poll(&mut self) -> PlayerState {
                PlayerState::Playing { position_s: 0.0 }
            }
        }

        let sink_for_player = sink_slot.clone();
        let early_for_player = mic_early.clone();
        let devices = DeviceAudioCheck {
            mic: Arc::new(DelayedMic(sink_slot)),
            devices: Arc::new(broscribe_platform::devices::FakeDeviceInfo::default()),
            player: Arc::new(move || {
                Box::new(SlowPreparePlayer {
                    requests: broscribe_platform::player::PlaybackRequests::new(),
                    sink: sink_for_player.clone(),
                    mic_early: early_for_player.clone(),
                    echo: echo.clone(),
                })
            }),
        };
        let tmp = tempfile::tempdir().unwrap();
        let (report, _) = devices
            .run(
                seconds,
                tmp.path(),
                None,
                MicOptions::default(),
                &|| false,
                &mut |_, _| {},
            )
            .unwrap();
        assert!(
            !mic_early.load(Ordering::SeqCst),
            "daemon audio check must not start mic before prepare finishes"
        );
        let delay = report.delay_ms.expect("measurable delay");
        assert!(
            (delay - 25.0).abs() < 5.0,
            "40 ms prepare must not shift measured delay (got {delay:.2} ms): {report:?}"
        );
    }

    #[tokio::test]
    async fn daemon_audio_check_aborts_before_mic_when_shutdown_begins_during_prepare() {
        let tmp = tempfile::tempdir().unwrap();
        let d = crate::sample::tests::daemon(tmp.path());
        let plays = Arc::new(AtomicUsize::new(0));
        let mic = Arc::new(Mic(vec![0.0; 160], Default::default()));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let entered = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
        let release = Arc::new(std::sync::Mutex::new(Some(release_rx)));
        let on_probe: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(tx) = entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
        });
        let player_plays = plays.clone();
        d.set_audio_check(Arc::new(DeviceAudioCheck {
            mic: mic.clone(),
            devices: Arc::new(broscribe_platform::devices::FakeDeviceInfo::default()),
            player: Arc::new(move || {
                Box::new(Player {
                    plays: player_plays.clone(),
                    requests: broscribe_platform::player::PlaybackRequests::new(),
                    on_probe: Some(on_probe.clone()),
                })
            }),
        }));

        let daemon_req = d.clone();
        let handle = tokio::spawn(async move {
            daemon_req
                .handle(broscribe_ipc::Request::new(
                    broscribe_ipc::Call::audio_check(0.25),
                ))
                .await
        });

        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .expect("audio check should enter player preparation")
            .unwrap();
        d.trigger_shutdown();
        release_tx.send(()).unwrap();

        let response = handle.await.unwrap();
        let err = response
            .outcome
            .expect_err("audio check must fail when shutdown begins during prepare");
        assert_eq!(err.code, broscribe_ipc::IpcError::SHUTTING_DOWN);
        assert!(
            mic.1.lock().unwrap().is_empty(),
            "microphone must not start once shutdown has begun"
        );
        assert_eq!(
            plays.load(Ordering::SeqCst),
            0,
            "play_prepared must not run once shutdown has begun"
        );
        assert_eq!(
            std::fs::read_dir(&d.shared.cfg.cache_dir).unwrap().count(),
            0
        );
        assert!(!d.shared.checking_audio.load(Ordering::SeqCst));
        d.finish().await;
    }
}
