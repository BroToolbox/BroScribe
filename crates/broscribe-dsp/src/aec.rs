//! Offline AEC3 (`sonora`) over whole tracks and ERLE measurement.

use sonora::config::{EchoCanceller, EchoCanceller3Config};
use sonora::{AudioProcessing, Config, StreamConfig};

use crate::DspError;
use crate::activity::{frame_energies, frame_len, mean_square};
use crate::align::{AlignedReference, Alignment};

/// Acceptance bar for full AEC (plan §12.9): echo return loss enhancement on
/// far-end-only speech. Below it the chain falls back to residue gating and
/// reports degraded mode.
pub const AEC_MIN_ERLE_DB: f32 = 15.0;

/// Minimum track duration (seconds) before offline AEC partitions into
/// chunks, keeping short tracks/tests single-pass.
const PARALLEL_MIN_S: usize = 120;
/// Minimum owned duration per chunk (10 ms frames = 60 s), keeping warm-up
/// overhead bounded and chunk boundaries deterministic from track length alone.
const MIN_CHUNK_FRAMES: usize = 6_000;
/// Maximum number of deterministic AEC chunks per track (independent of CPU
/// core count, while keeping up to 16 cores busy and reducing straggler tail
/// latency when chunks have uneven far-end activity).
const MAX_CHUNKS: usize = 16;
/// Aligned render mean-square threshold below which far-end audio is treated
/// as digital/room silence (-100 dBFS, far below the -60 dBFS VAD floor).
const RENDER_SILENCE_E: f32 = 1e-10;
/// Continuous aligned render silence (10 ms frames = 1.5 s) processed through
/// AEC3 before entering bypass so room reverb and the 512 ms delay buffer drain.
const SILENCE_HOLD_FRAMES: usize = 150;
/// Pre-roll frames (150 ms) processed through AEC3 before render resumes or a
/// chunk ends so OLA/framing buffers flush cleanly before echo returns.
const WAKE_PREROLL_FRAMES: usize = 15;
/// Initial wake frames fed into AEC3 to flush its stale 80-sample framing tail
/// from before the bypass while continuing to emit clean captured audio.
const WAKE_FLUSH_FRAMES: usize = 2;
/// Minimum silent far-end span (300 ms) required to engage bypass.
const BYPASS_MIN_SPAN_FRAMES: usize = 30;
/// Minimum active far-end speech (10 ms frames) required in a worker's warm-up
/// window so its adaptive filter converges before its owned slice starts.
const WARMUP_MIN_ACTIVE_FRAMES: usize = 300;
/// Minimum warm-up window (10 ms frames = 3 s).
const WARMUP_MIN_FRAMES: usize = 300;
/// Maximum warm-up lookback (10 ms frames = 30 s).
const WARMUP_MAX_FRAMES: usize = 3_000;

fn build_apm(rate: u32, stream_delay_ms: i32, aligned_known: bool) -> (AudioProcessing, usize) {
    let stream = StreamConfig::new(rate, 1);
    let config = Config {
        echo_canceller: Some(EchoCanceller::default()),
        ..Config::default()
    };
    // When `broscribe-dsp` has a consistent global linear alignment across the
    // track (`is_consistent_linear_fit`) with a fixed causal `stream_delay_ms`
    // inside Sonora's supported range (0..=500 ms), bypass AEC3's redundant
    // 5×512-tap time-domain `MatchedFilter` delay search (>50% of AEC3 CPU)
    // and align directly from `stream_delay_ms`. When alignment has outliers,
    // incomplete coverage, or lies outside the range, keep WebRTC's adaptive
    // delay estimator so mid-call delay jumps re-converge automatically.
    let mut aec3 = EchoCanceller3Config::default();
    if aligned_known && (0..=500).contains(&stream_delay_ms) {
        aec3.delay.use_external_delay_estimator = true;
        aec3.delay.down_sampling_factor = 8;
        // With `num_filters = 0` and default `refined.length_blocks = 13`,
        // sonora-aec3's RenderDelayBuffer allocates 47 blocks (188 ms; 33-block
        // max delay, with residual echo reading offset `delay + 14`). Keeping
        // `stream_delay_ms <= 112` (28 blocks + up to 2 render-ahead blocks =
        // 30; `30 + 14 = 44 < 47`) leaves 3+ blocks (12 ms) of ring margin.
        if (0..=112).contains(&stream_delay_ms) {
            aec3.delay.num_filters = 0;
        }
    }
    let mut apm = AudioProcessing::builder()
        .config(config)
        .echo_canceller3_config(aec3)
        .capture_config(stream)
        .render_config(stream)
        .build();
    // Clamping (outside 0..=500 ms) is reported as an error but processing
    // proceeds with the clamped value; sonora persists the delay across frames.
    let _ = apm.set_stream_delay_ms(stream_delay_ms);
    (apm, stream.num_frames())
}

/// Processes 10 ms frames `[warmup_start_frame..end_frame)` on one `AudioProcessing`
/// instance, discarding frames before `emit_start_frame`, writing emitted frames
/// into `out` (and optional per-frame energies), and optionally producing one
/// extra tail frame at `end_frame` for smooth seam crossfading into the next chunk.
#[allow(clippy::too_many_arguments)]
fn run_aec_chunk(
    mic: &[f32],
    reference: &AlignedReference<'_>,
    rate: u32,
    stream_delay_ms: i32,
    aligned_known: bool,
    warmup_start_frame: usize,
    emit_start_frame: usize,
    end_frame: usize,
    out: &mut [f32],
    mut energies: Option<(&mut [f32], &mut [f32], &mut [f32])>,
    mut seam_tail: Option<&mut [f32]>,
) -> Result<(), DspError> {
    let (mut apm, n) = build_apm(rate, stream_delay_ms, aligned_known);
    let mut render_buf = vec![0.0f32; n];
    let mut render_out = vec![0.0f32; n];
    let mut capture_buf = vec![0.0f32; n];
    let mut capture_out = vec![0.0f32; n];

    let total_end = if seam_tail.is_some() {
        (end_frame + 1).min(mic.len().div_ceil(n))
    } else {
        end_frame
    };

    // Only allow silence bypass at single-band sample rates (`<= 16 kHz`).
    // Multi-band rates (32/48 kHz) route capture through Sonora APM's QMF
    // splitting filterbank with non-zero group delay; crossfading delayed
    // `capture_out` against raw `cap_in` would introduce comb filtering.
    let allow_bypass = rate <= 16_000
        && end_frame.saturating_sub(emit_start_frame)
            > SILENCE_HOLD_FRAMES + WAKE_PREROLL_FRAMES + BYPASS_MIN_SPAN_FRAMES;
    let mut peek_buf = if allow_bypass {
        vec![0.0f32; n]
    } else {
        Vec::new()
    };
    let mut is_render_silent = |f_idx: usize| -> bool {
        let start = f_idx * n;
        if start >= mic.len() {
            return true;
        }
        let count = (mic.len() - start).min(n);
        if count == n
            && let Some(src) = reference.borrow_range(start, n)
        {
            return mean_square(src) <= RENDER_SILENCE_E;
        }
        reference.fill_range(start, &mut peek_buf);
        mean_square(&peek_buf[..count]) <= RENDER_SILENCE_E
    };

    let mut silent_render_run = 0usize;
    let mut in_bypass = false;
    let mut wake_stage = 0usize;

    for frame_idx in warmup_start_frame..total_end {
        let start = frame_idx * n;
        if start >= mic.len() {
            break;
        }
        let end = (start + n).min(mic.len());
        let count = end - start;
        let cap_in: &[f32] = if count == n {
            &mic[start..end]
        } else {
            fill(&mut capture_buf, &mic[start..end]);
            &capture_buf
        };

        if in_bypass {
            let wake_idx = frame_idx + WAKE_PREROLL_FRAMES;
            let must_wake = wake_idx >= end_frame || !is_render_silent(wake_idx);
            if must_wake {
                in_bypass = false;
                wake_stage = WAKE_FLUSH_FRAMES + 1;
                silent_render_run = 0;
            } else {
                let rel_frame = frame_idx - emit_start_frame;
                let out_start = rel_frame * n;
                let out_end = out_start + count;
                out[out_start..out_end].copy_from_slice(&cap_in[..count]);
                if let Some((be, ae, re)) = energies.as_mut() {
                    let cap_e = mean_square(&cap_in[..count]);
                    be[rel_frame] = cap_e;
                    ae[rel_frame] = cap_e;
                    let borrowed_ref = (count == n)
                        .then(|| reference.borrow_range(start, n))
                        .flatten();
                    re[rel_frame] = match borrowed_ref {
                        Some(src) => mean_square(src),
                        None => {
                            reference.fill_range(start, &mut render_buf);
                            mean_square(&render_buf[..count])
                        }
                    };
                }
                continue;
            }
        }

        let borrowed_ref = if count == n {
            reference.borrow_range(start, n)
        } else {
            None
        };
        let render_slice: &[f32] = match borrowed_ref {
            Some(src) => src,
            None => {
                reference.fill_range(start, &mut render_buf);
                &render_buf
            }
        };
        let render_e = if allow_bypass || energies.is_some() {
            mean_square(&render_slice[..count])
        } else {
            0.0
        };
        apm.process_render_f32(&[render_slice], &mut [&mut render_out])
            .map_err(|e| DspError::Aec(e.to_string()))?;

        if frame_idx < emit_start_frame {
            apm.process_capture_f32(&[cap_in], &mut [&mut capture_out])
                .map_err(|e| DspError::Aec(e.to_string()))?;
            if allow_bypass {
                if render_e <= RENDER_SILENCE_E {
                    silent_render_run += 1;
                } else {
                    silent_render_run = 0;
                }
            }
            continue;
        }

        if frame_idx == end_frame {
            // One extra seam frame past this chunk's boundary for linear crossfade.
            if let Some(tail) = seam_tail.as_deref_mut() {
                if count == n && tail.len() == n {
                    apm.process_capture_f32(&[cap_in], &mut [tail])
                        .map_err(|e| DspError::Aec(e.to_string()))?;
                } else {
                    apm.process_capture_f32(&[cap_in], &mut [&mut capture_out])
                        .map_err(|e| DspError::Aec(e.to_string()))?;
                    let take = count.min(tail.len());
                    tail[..take].copy_from_slice(&capture_out[..take]);
                }
            }
            break;
        }

        let rel_frame = frame_idx - emit_start_frame;
        let out_start = rel_frame * n;
        let out_end = out_start + count;
        if wake_stage > 0 {
            apm.process_capture_f32(&[cap_in], &mut [&mut capture_out])
                .map_err(|e| DspError::Aec(e.to_string()))?;
            if wake_stage > 1 {
                // Flush stale pre-bypass OLA/blocker tail while emitting clean capture.
                out[out_start..out_end].copy_from_slice(&cap_in[..count]);
            } else {
                // Smooth 10 ms linear crossfade back into warm AEC output.
                let inv = 1.0 / count.max(1) as f32;
                for (i, dst) in out[out_start..out_end].iter_mut().enumerate() {
                    let alpha = (i + 1) as f32 * inv;
                    *dst = cap_in[i] * (1.0 - alpha) + capture_out[i] * alpha;
                }
            }
            wake_stage -= 1;
            silent_render_run = 0;
        } else {
            if count == n {
                apm.process_capture_f32(&[cap_in], &mut [&mut out[out_start..out_end]])
                    .map_err(|e| DspError::Aec(e.to_string()))?;
            } else {
                apm.process_capture_f32(&[cap_in], &mut [&mut capture_out])
                    .map_err(|e| DspError::Aec(e.to_string()))?;
                out[out_start..out_end].copy_from_slice(&capture_out[..count]);
            }
            if allow_bypass {
                if render_e <= RENDER_SILENCE_E {
                    silent_render_run += 1;
                    let lookahead_end = frame_idx + WAKE_PREROLL_FRAMES + BYPASS_MIN_SPAN_FRAMES;
                    if silent_render_run >= SILENCE_HOLD_FRAMES
                        && lookahead_end < end_frame
                        && (frame_idx + 1..=lookahead_end).all(&mut is_render_silent)
                    {
                        // Smooth 10 ms linear crossfade from AEC into clean capture bypass.
                        let inv = 1.0 / count.max(1) as f32;
                        for (i, dst) in out[out_start..out_end].iter_mut().enumerate() {
                            let alpha = (i + 1) as f32 * inv;
                            *dst = *dst * (1.0 - alpha) + cap_in[i] * alpha;
                        }
                        in_bypass = true;
                    }
                } else {
                    silent_render_run = 0;
                }
            }
        }
        if let Some((be, ae, re)) = energies.as_mut() {
            be[rel_frame] = mean_square(&cap_in[..count]);
            ae[rel_frame] = mean_square(&out[out_start..out_end]);
            re[rel_frame] = render_e;
        }
    }
    Ok(())
}

/// Runs AEC3 continuously in 10 ms frames over `mic` with `reference` (the
/// aligned system track, same rate, same timeline) as the far end. Returns
/// the echo-cancelled mic track (same length).
///
/// `stream_delay_ms` is the render → capture delay hint; after
/// [`crate::align_reference`] it is the lead used there.
pub fn run_aec(
    mic: &[f32],
    reference: &[f32],
    rate: u32,
    stream_delay_ms: i32,
) -> Result<Vec<f32>, DspError> {
    if !(8_000..=384_000).contains(&rate) || !rate.is_multiple_of(100) {
        return Err(DspError::UnsupportedRate(rate));
    }
    let aligned = AlignedReference::new(reference, mic.len(), rate, &Alignment::zero(), 0.0);
    let n = StreamConfig::new(rate, 1).num_frames();
    let n_frames = mic.len().div_ceil(n);
    let mut out = vec![0.0f32; mic.len()];
    run_aec_chunk(
        mic,
        &aligned,
        rate,
        stream_delay_ms,
        false,
        0,
        0,
        n_frames,
        &mut out,
        None,
        None,
    )?;
    Ok(out)
}

/// Output of [`run_aec_aligned`]: echo-cancelled mic track plus the 10 ms
/// frame energies accumulated on-the-fly while each frame is in L1 cache.
pub(crate) struct AecRunOutput {
    pub(crate) cancelled: Vec<f32>,
    pub(crate) before_e: Vec<f32>,
    pub(crate) after_e: Vec<f32>,
    pub(crate) ref_e: Vec<f32>,
}

/// Picks `(warmup_start, active_seen)` before `chunk_start` looking back up to
/// [`WARMUP_MAX_FRAMES`] until at least [`WARMUP_MIN_ACTIVE_FRAMES`] of aligned
/// far-end activity is covered (and at least [`WARMUP_MIN_FRAMES`] total).
fn warmup_start_for(
    chunk_start: usize,
    reference: &AlignedReference<'_>,
    frame_len: usize,
    system_active: &[bool],
) -> (usize, usize) {
    if chunk_start == 0 {
        return (0, 0);
    }
    let min_start = chunk_start.saturating_sub(WARMUP_MAX_FRAMES);
    let mut active_seen = 0usize;
    let mut cursor = chunk_start;
    while cursor > min_start {
        cursor -= 1;
        if reference
            .source_frame_for(cursor, frame_len)
            .and_then(|sf| system_active.get(sf))
            == Some(&true)
        {
            active_seen += 1;
            if active_seen >= WARMUP_MIN_ACTIVE_FRAMES && chunk_start - cursor >= WARMUP_MIN_FRAMES
            {
                return (cursor, active_seen);
            }
        }
    }
    (min_start, active_seen)
}

/// Deterministic chunk plan `(warmup_start, emit_start, end_frame)` derived
/// purely from track length and aligned far-end activity (independent of CPU
/// core count). Any split preceded by fewer than [`WARMUP_MIN_ACTIVE_FRAMES`]
/// of active far-end speech within [`WARMUP_MAX_FRAMES`] is merged into the
/// preceding chunk so no worker ever starts with an unconverged filter.
fn plan_aec_chunks(
    n_frames: usize,
    target_chunks: usize,
    reference: &AlignedReference<'_>,
    frame_len: usize,
    system_active: &[bool],
) -> Vec<(usize, usize, usize)> {
    if n_frames == 0 || target_chunks <= 1 {
        return vec![(0, 0, n_frames)];
    }
    let target_chunks = target_chunks.min(n_frames);
    let base = n_frames / target_chunks;
    let rem = n_frames % target_chunks;
    let mut chunks: Vec<(usize, usize, usize)> = Vec::with_capacity(target_chunks);
    let mut f = 0usize;
    for idx in 0..target_chunks {
        let end = f + base + usize::from(idx < rem);
        if f == 0 {
            chunks.push((0, 0, end));
        } else {
            let (warmup_start, active_seen) =
                warmup_start_for(f, reference, frame_len, system_active);
            if active_seen < WARMUP_MIN_ACTIVE_FRAMES {
                if let Some(prev) = chunks.last_mut() {
                    prev.2 = end;
                }
            } else {
                chunks.push((warmup_start, f, end));
            }
        }
        f = end;
    }
    chunks
}

/// Dispatches `jobs` across `workers` scoped threads, explicitly releasing the
/// queue mutex before invoking `run` so workers execute concurrently.
fn dispatch_work_queue<T: Send>(
    jobs: std::collections::VecDeque<T>,
    workers: usize,
    run: impl Fn(T) + Sync,
) {
    let workers = workers.clamp(1, jobs.len().max(1));
    if workers == 1 {
        for job in jobs {
            run(job);
        }
        return;
    }
    let queue = std::sync::Mutex::new(jobs);
    std::thread::scope(|s| {
        for _ in 0..workers {
            let queue = &queue;
            let run = &run;
            s.spawn(move || {
                loop {
                    let job = queue.lock().expect("aec job queue").pop_front();
                    let Some(job) = job else {
                        break;
                    };
                    run(job);
                }
            });
        }
    });
}

/// Runs AEC3 in 10 ms frames over `mic`, streaming the aligned reference
/// directly into the 10 ms render buffer without materialising a full-track
/// shifted reference copy, and computing 10 ms energies in the same pass.
/// Long tracks (`>= 120 s`) partition deterministically by track length and
/// far-end activity (at least 60 s per chunk, up to 8 chunks), with `>= 3 s`
/// active-speech warm-up and 10 ms linear seam crossfades, then dispatch those
/// chunks across available worker threads so output is identical regardless of
/// CPU core count.
pub(crate) fn run_aec_aligned(
    mic: &[f32],
    reference: &AlignedReference<'_>,
    rate: u32,
    stream_delay_ms: i32,
    aligned_known: bool,
    system_active: &[bool],
) -> Result<AecRunOutput, DspError> {
    if !(8_000..=384_000).contains(&rate) || !rate.is_multiple_of(100) {
        return Err(DspError::UnsupportedRate(rate));
    }
    let n = StreamConfig::new(rate, 1).num_frames();
    let n_frames = mic.len().div_ceil(n);
    let min_parallel_samples = PARALLEL_MIN_S.saturating_mul(rate as usize);
    let target_chunks = if mic.len() >= min_parallel_samples && n_frames >= MIN_CHUNK_FRAMES * 2 {
        (n_frames / MIN_CHUNK_FRAMES).clamp(1, MAX_CHUNKS)
    } else {
        1
    };
    let workers = if target_chunks > 1 {
        std::thread::available_parallelism()
            .map_or(1, |w| w.get())
            .clamp(1, target_chunks)
    } else {
        1
    };
    run_aec_aligned_with_plan(
        mic,
        reference,
        rate,
        stream_delay_ms,
        aligned_known,
        system_active,
        target_chunks,
        workers,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_aec_aligned_with_plan(
    mic: &[f32],
    reference: &AlignedReference<'_>,
    rate: u32,
    stream_delay_ms: i32,
    aligned_known: bool,
    system_active: &[bool],
    target_chunks: usize,
    workers: usize,
) -> Result<AecRunOutput, DspError> {
    let n = StreamConfig::new(rate, 1).num_frames();
    let n_frames = mic.len().div_ceil(n);
    let mut out = vec![0.0f32; mic.len()];
    let mut before_e = vec![0.0f32; n_frames];
    let mut after_e = vec![0.0f32; n_frames];
    let mut ref_e = vec![0.0f32; n_frames];
    let chunks = plan_aec_chunks(n_frames, target_chunks, reference, n, system_active);
    let num_chunks = chunks.len();
    let mut seam_tails = vec![0.0f32; num_chunks.saturating_sub(1) * n];
    let mut errors: Vec<Option<DspError>> = (0..num_chunks).map(|_| None).collect();

    struct ChunkJob<'a> {
        warmup_start: usize,
        f_start: usize,
        f_end: usize,
        out: &'a mut [f32],
        be: &'a mut [f32],
        ae: &'a mut [f32],
        re: &'a mut [f32],
        tail: Option<&'a mut [f32]>,
        err: &'a mut Option<DspError>,
    }

    let mut jobs = std::collections::VecDeque::with_capacity(num_chunks);
    {
        let mut out_rest = out.as_mut_slice();
        let mut be_rest = before_e.as_mut_slice();
        let mut ae_rest = after_e.as_mut_slice();
        let mut re_rest = ref_e.as_mut_slice();
        let mut tail_iter = seam_tails.chunks_exact_mut(n);
        for (&(warmup_start, f_start, f_end), err) in chunks.iter().zip(errors.iter_mut()) {
            let chunk_frames = f_end - f_start;
            let sample_start = f_start * n;
            let sample_end = (f_end * n).min(mic.len());
            let chunk_samples = sample_end - sample_start;

            let (out_chunk, rest) = out_rest.split_at_mut(chunk_samples);
            out_rest = rest;
            let (be_chunk, rest) = be_rest.split_at_mut(chunk_frames);
            be_rest = rest;
            let (ae_chunk, rest) = ae_rest.split_at_mut(chunk_frames);
            ae_rest = rest;
            let (re_chunk, rest) = re_rest.split_at_mut(chunk_frames);
            re_rest = rest;
            jobs.push_back(ChunkJob {
                warmup_start,
                f_start,
                f_end,
                out: out_chunk,
                be: be_chunk,
                ae: ae_chunk,
                re: re_chunk,
                tail: tail_iter.next(),
                err,
            });
        }
    }

    let run_job = |job: ChunkJob<'_>| {
        if let Err(e) = run_aec_chunk(
            mic,
            reference,
            rate,
            stream_delay_ms,
            aligned_known,
            job.warmup_start,
            job.f_start,
            job.f_end,
            job.out,
            Some((job.be, job.ae, job.re)),
            job.tail,
        ) {
            *job.err = Some(e);
        }
    };

    dispatch_work_queue(jobs, workers, run_job);

    if let Some(err) = errors.into_iter().flatten().next() {
        return Err(err);
    }

    // Smoothly crossfade 10 ms at each chunk boundary so adaptive filter
    // handoffs never introduce an audible step.
    for (idx, tail) in seam_tails.chunks_exact(n).enumerate() {
        let f_start = chunks[idx + 1].1;
        let sample_start = f_start * n;
        let count = n.min(out.len().saturating_sub(sample_start));
        if count == 0 {
            continue;
        }
        let inv = 1.0 / count as f32;
        for (i, dst) in out[sample_start..sample_start + count]
            .iter_mut()
            .enumerate()
        {
            let alpha = (i + 1) as f32 * inv;
            *dst = tail[i] * (1.0 - alpha) + *dst * alpha;
        }
        after_e[f_start] = mean_square(&out[sample_start..sample_start + count]);
    }

    Ok(AecRunOutput {
        cancelled: out,
        before_e,
        after_e,
        ref_e,
    })
}

/// Copies `src` into the frame buffer and zero-pads the rest.
fn fill(frame: &mut [f32], src: &[f32]) {
    let k = src.len().min(frame.len());
    frame[..k].copy_from_slice(&src[..k]);
    frame[k..].fill(0.0);
}

/// ERLE in dB over the 10 ms frames selected by `mask` (frames where only the
/// far end is active): `10·log10(Σ before² / Σ after²)`. `None` when no frame
/// is selected or `before` is silent there.
pub fn erle_db(before: &[f32], after: &[f32], rate: u32, mask: &[bool]) -> Option<f32> {
    let frame = frame_len(rate);
    let eb = frame_energies(before, frame);
    let ea = frame_energies(after, frame);
    let (mut sb, mut sa) = (0.0f64, 0.0f64);
    for ((b, a), m) in eb.iter().zip(&ea).zip(mask) {
        if *m {
            sb += *b as f64;
            sa += *a as f64;
        }
    }
    if sb <= 0.0 {
        return None;
    }
    Some((10.0 * (sb / sa.max(1e-20)).log10()) as f32)
}

/// ERLE estimate plus its measured-frame mask, computed from precomputed
/// 10 ms frame energies (`before_e`, `after_e`).
pub(crate) struct ErleMeasurement {
    pub(crate) erle_db: Option<f32>,
    pub(crate) measured: Vec<bool>,
}

/// ERLE estimate without ground truth: median per-frame reduction (dB) over
/// frames where the aligned system track is active (`aligned_system_active`),
/// the mic is above `min_mic_dbfs`, and at least `skip_s` have passed (AEC
/// convergence), together with its per-frame mask of the frames measured.
/// A reduction is not proof of echo removal: AEC3's suppressor also removes
/// near-end sound that it takes for echo, so the echo chain accepts the
/// estimate only where the measured frames carry the system's sound.
pub(crate) fn measured_erle_from_energies(
    eb: &[f32],
    ea: &[f32],
    aligned_system_active: &[bool],
    skip_s: f64,
    min_mic_dbfs: f32,
) -> ErleMeasurement {
    let skip = (skip_s * 100.0) as usize;
    let min_mic_e = 10f32.powf(min_mic_dbfs / 10.0);
    let measured: Vec<bool> = (0..eb.len())
        .map(|i| {
            i >= skip
                && aligned_system_active.get(i) == Some(&true)
                && eb[i].max(crate::activity::SILENCE_ENERGY) >= min_mic_e
        })
        .collect();
    let mut ratios: Vec<f64> = eb
        .iter()
        .zip(ea)
        .zip(&measured)
        .filter(|(_, m)| **m)
        .map(|((&b, &a), _)| {
            f64::from(b.max(crate::activity::SILENCE_ENERGY))
                / f64::from(a.max(crate::activity::SILENCE_ENERGY))
        })
        .collect();
    let erle_db = if ratios.is_empty() {
        None
    } else {
        let idx = ((ratios.len() - 1) as f32 * 0.5).round() as usize;
        let (_, &mut median_ratio, _) = ratios.select_nth_unstable_by(idx, f64::total_cmp);
        Some((10.0 * median_ratio.log10()) as f32)
    };
    ErleMeasurement { erle_db, measured }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::{VadConfig, energy_vad};
    use crate::align::{AlignConfig, estimate_alignment};

    #[test]
    fn parallel_chunked_aec_matches_erle_and_handles_partial_tail() {
        let mut spec = crate::synth::EchoSceneSpec::laptop(12.0);
        spec.near_spans = vec![(5.5, 6.8)];
        let mut scene = crate::synth::echo_scene(&spec);
        // Add a non-frame-aligned tail (37 samples past a 160-sample boundary).
        scene.mic.extend_from_slice(&[0.0; 37]);
        scene.system.extend_from_slice(&[0.0; 37]);
        let rate = scene.rate;
        let frame = frame_len(rate);
        let sys_e = frame_energies(&scene.system, frame);
        let sys_active = energy_vad(&sys_e, &VadConfig::default());
        let alignment =
            estimate_alignment(&scene.mic, &scene.system, rate, &AlignConfig::default())
                .expect("aligned");
        let reference =
            AlignedReference::new(&scene.system, scene.mic.len(), rate, &alignment, 0.01);

        let single =
            run_aec_aligned_with_plan(&scene.mic, &reference, rate, 10, true, &sys_active, 1, 1)
                .unwrap();
        let multi_1w =
            run_aec_aligned_with_plan(&scene.mic, &reference, rate, 10, true, &sys_active, 3, 1)
                .unwrap();
        let multi =
            run_aec_aligned_with_plan(&scene.mic, &reference, rate, 10, true, &sys_active, 3, 3)
                .unwrap();

        // Output is bit-for-bit independent of worker thread count.
        assert_eq!(multi.cancelled, multi_1w.cancelled);
        assert_eq!(multi.before_e, multi_1w.before_e);
        assert_eq!(multi.after_e, multi_1w.after_e);
        assert_eq!(multi.ref_e, multi_1w.ref_e);

        assert_eq!(multi.cancelled.len(), scene.mic.len());
        assert_eq!(multi.before_e, single.before_e);
        assert_eq!(multi.ref_e, single.ref_e);
        let aligned_active = energy_vad(&multi.ref_e, &VadConfig::default());
        let single_erle = measured_erle_from_energies(
            &single.before_e,
            &single.after_e,
            &aligned_active,
            2.0,
            -60.0,
        )
        .erle_db
        .expect("single ERLE");
        let multi_erle = measured_erle_from_energies(
            &multi.before_e,
            &multi.after_e,
            &aligned_active,
            2.0,
            -60.0,
        )
        .erle_db
        .expect("multi ERLE");
        assert!(
            multi_erle >= AEC_MIN_ERLE_DB,
            "parallel AEC ERLE {multi_erle:.1} dB < {AEC_MIN_ERLE_DB} (single {single_erle:.1} dB)"
        );
        // Check energy consistency at chunk boundaries after seam crossfade.
        let recomputed_after = frame_energies(&multi.cancelled, frame);
        for (i, (&got, &want)) in multi.after_e.iter().zip(&recomputed_after).enumerate() {
            assert!(
                (got - want).abs() <= 1e-6 * want.max(1.0),
                "frame {i}: got {got} vs recomputed {want}"
            );
        }
    }

    #[test]
    fn chunk_planner_merges_boundaries_after_long_far_end_silence() {
        let rate = 16_000u32;
        let frame = frame_len(rate);
        let n_frames = 18_000usize; // 180 s -> 3 candidate 60 s chunks at 6_000 and 12_000.
        let dummy = vec![0.0f32; n_frames * frame];
        let reference = AlignedReference::new(&dummy, dummy.len(), rate, &Alignment::zero(), 0.0);
        // Far-end active everywhere EXCEPT a 35 s silent pause from 25 s..60 s
        // right before the first split (frame 6_000).
        let mut sys_active = vec![true; n_frames];
        sys_active[2_500..6_000].fill(false);

        let chunks = plan_aec_chunks(n_frames, 3, &reference, frame, &sys_active);
        // Split at 6_000 had 0 active frames in the prior 30 s and must merge
        // into chunk 0; split at 12_000 had full active far-end and survives.
        assert_eq!(chunks.len(), 2, "{chunks:?}");
        assert_eq!(chunks[0], (0, 0, 12_000));
        assert_eq!(chunks[1].1, 12_000);
        assert_eq!(chunks[1].2, 18_000);
        assert_eq!(12_000 - chunks[1].0, WARMUP_MIN_FRAMES);

        // Remainder distribution preserves the >= 60 s minimum chunk length
        // (18,001 / 3 -> 6,001, 6,000, 6,000 rather than 6,001, 6,001, 5,999).
        let n_rem = 18_001usize;
        let dummy_rem = vec![0.0f32; n_rem * frame];
        let ref_rem =
            AlignedReference::new(&dummy_rem, dummy_rem.len(), rate, &Alignment::zero(), 0.0);
        let all_active = vec![true; n_rem];
        let rem_chunks = plan_aec_chunks(n_rem, 3, &ref_rem, frame, &all_active);
        let lens: Vec<usize> = rem_chunks.iter().map(|&(_, s, e)| e - s).collect();
        assert_eq!(lens, vec![6_001, 6_000, 6_000]);
    }

    #[test]
    fn work_queue_dispatches_jobs_concurrently_across_workers() {
        use std::collections::VecDeque;
        use std::sync::{Condvar, Mutex};
        use std::time::{Duration, Instant};

        // All 3 workers must enter `run` simultaneously before any returns;
        // holding the queue MutexGuard across `run` would time out here.
        let arrived = (Mutex::new(0usize), Condvar::new());
        let jobs: VecDeque<usize> = (0..3).collect();
        dispatch_work_queue(jobs, 3, |_| {
            let (lock, cvar) = &arrived;
            let mut count = lock.lock().unwrap();
            *count += 1;
            if *count >= 3 {
                cvar.notify_all();
                return;
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while *count < 3 {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "workers serialized on queue mutex: only {} entered concurrently",
                    *count
                );
                let (guard, timeout) = cvar.wait_timeout(count, remaining).unwrap();
                count = guard;
                assert!(
                    !timeout.timed_out() || *count >= 3,
                    "workers serialized on queue mutex: only {} entered concurrently",
                    *count
                );
            }
        });
        assert_eq!(*arrived.0.lock().unwrap(), 3);
    }

    /// Non-default timing harness:
    /// `cargo test -p broscribe-dsp --release -- --ignored --nocapture bench_parallel_aec`.
    #[test]
    #[ignore = "benchmark; run explicitly with --ignored"]
    fn bench_parallel_aec_scales_across_workers() {
        let rate = 16_000u32;
        let frame = frame_len(rate);
        let len = 480 * rate as usize; // 8 minutes -> 8 deterministic 60 s chunks
        let system = crate::synth::noise(len, -20.0, 211);
        let mut mic = crate::synth::noise(len, -65.0, 212);
        let delay = 400usize;
        for i in delay..len {
            mic[i] += 0.4 * system[i - delay];
        }
        let sys_e = frame_energies(&system, frame);
        let sys_active = energy_vad(&sys_e, &VadConfig::default());
        let alignment = Alignment {
            offset_s: delay as f64 / f64::from(rate),
            drift_ppm: 0.0,
            windows: Vec::new(),
        };
        let reference = AlignedReference::new(&system, mic.len(), rate, &alignment, 0.01);

        let t1 = std::time::Instant::now();
        let out_1 =
            run_aec_aligned_with_plan(&mic, &reference, rate, 10, true, &sys_active, 8, 1).unwrap();
        let d1 = t1.elapsed();

        let t4 = std::time::Instant::now();
        let out_4 =
            run_aec_aligned_with_plan(&mic, &reference, rate, 10, true, &sys_active, 8, 4).unwrap();
        let d4 = t4.elapsed();

        assert_eq!(out_1.cancelled, out_4.cancelled);
        eprintln!(
            "8 min AEC (8 chunks): 1 worker {d1:?}, 4 workers {d4:?} ({:.2}x)",
            d1.as_secs_f64() / d4.as_secs_f64()
        );
    }

    #[test]
    fn chunked_adaptive_aec_preserves_erle_across_delay_switch_and_worker_seams() {
        // 36 s track split into 3 chunks (seams at 12 s and 24 s) with a
        // +180 ms acoustic delay jump at 18 s: with `aligned_known = false`
        // (adaptive delay estimation kept active), ERLE must pass before the
        // first seam, across the first seam, after the jump, and across the
        // second seam.
        let rate = 16_000u32;
        let frame = frame_len(rate);
        let total_s = 36usize;
        let total_samples = total_s * rate as usize;
        let jump_sample = 18 * rate as usize;
        let system = crate::synth::noise(total_samples, -20.0, 101);
        let mut mic = crate::synth::noise(total_samples, -65.0, 102);
        let delay1 = (0.025 * f64::from(rate)) as usize;
        let delay2 = (0.205 * f64::from(rate)) as usize;
        for i in delay1..jump_sample {
            mic[i] += 0.45 * system[i - delay1];
        }
        for i in jump_sample.max(delay2)..total_samples {
            mic[i] += 0.45 * system[i - delay2];
        }
        let sys_e = frame_energies(&system, frame);
        let sys_active = energy_vad(&sys_e, &VadConfig::default());
        let alignment = Alignment {
            offset_s: 0.025,
            drift_ppm: 0.0,
            windows: Vec::new(),
        };
        let reference = AlignedReference::new(&system, mic.len(), rate, &alignment, 0.01);

        let out = run_aec_aligned_with_plan(&mic, &reference, rate, 10, false, &sys_active, 3, 3)
            .unwrap();

        let n_frames = total_samples / frame;
        // Measure separately: pre-seam (3..11 s), across seam 1 (11.5..17 s),
        // post-jump pre-seam 2 (21..23.5 s), and across seam 2 (23.5..35 s).
        for (label, from, to) in [
            ("chunk0", 300usize, 1100usize),
            ("seam1", 1150, 1700),
            ("post_jump", 2100, 2350),
            ("seam2", 2350, 3500),
        ] {
            let mut mask = vec![false; n_frames];
            mask[from..to].fill(true);
            let erle = erle_db(&mic, &out.cancelled, rate, &mask).expect(label);
            assert!(
                erle >= AEC_MIN_ERLE_DB,
                "{label} ERLE {erle:.1} dB < {AEC_MIN_ERLE_DB}"
            );
        }
    }

    #[test]
    fn far_end_silence_bypass_preserves_erle_near_end_and_energy_consistency() {
        let rate = 16_000u32;
        let frame = frame_len(rate);
        // 16 s track: far-end active [0..4 s] and [11..16 s], silent [4..11 s],
        // with near-end speech during [6..9 s] (deep inside the bypass span).
        let len = 16 * rate as usize;
        let mut system = vec![0.0f32; len];
        let burst1 = crate::synth::noise(4 * rate as usize, -20.0, 201);
        let burst2 = crate::synth::noise(5 * rate as usize, -20.0, 202);
        system[..4 * rate as usize].copy_from_slice(&burst1);
        system[11 * rate as usize..].copy_from_slice(&burst2);

        let delay = 320usize; // 20 ms
        let mut mic = crate::synth::noise(len, -70.0, 203);
        for i in delay..len {
            mic[i] += 0.45 * system[i - delay];
        }
        let near = crate::synth::noise(3 * rate as usize, -18.0, 204);
        for (m, &s) in mic[6 * rate as usize..9 * rate as usize]
            .iter_mut()
            .zip(&near)
        {
            *m += s;
        }

        let sys_e = frame_energies(&system, frame);
        let sys_active = energy_vad(&sys_e, &VadConfig::default());
        let alignment = Alignment {
            offset_s: delay as f64 / f64::from(rate),
            drift_ppm: 0.0,
            windows: Vec::new(),
        };
        let reference = AlignedReference::new(&system, len, rate, &alignment, 0.01);
        let out =
            run_aec_aligned_with_plan(&mic, &reference, rate, 10, true, &sys_active, 1, 1).unwrap();

        let n_frames = len / frame;
        // Both pre-bypass and post-bypass far-end spans must maintain strong ERLE.
        for (label, from, to) in [
            ("pre_bypass", 220usize, 390usize),
            ("post_bypass", 1150, 1580),
        ] {
            let mut mask = vec![false; n_frames];
            mask[from..to].fill(true);
            let erle = erle_db(&mic, &out.cancelled, rate, &mask).expect(label);
            assert!(
                erle >= AEC_MIN_ERLE_DB,
                "{label} ERLE {erle:.1} dB < {AEC_MIN_ERLE_DB}"
            );
        }
        // Near-end speech inside the bypassed span must pass through untouched.
        let near_range = 6 * rate as usize..9 * rate as usize;
        assert_eq!(out.cancelled[near_range.clone()], mic[near_range]);

        // Frame energies reported by `run_aec_chunk` must match recomputed energies.
        let recomputed = frame_energies(&out.cancelled, frame);
        for (i, (&got, &want)) in out.after_e.iter().zip(&recomputed).enumerate() {
            assert!(
                (got - want).abs() <= 1e-6 * want.max(1.0),
                "frame {i}: got {got} != want {want}"
            );
        }
    }

    #[test]
    fn silence_bypass_stays_disabled_at_multiband_sample_rates() {
        let rate = 48_000u32;
        let frame = frame_len(rate);
        // 14 s track with 6 s of silent far-end in the middle; at 48 kHz QMF
        // multi-band processing must run continuously rather than crossfading
        // raw `cap_in` against filterbank-delayed `capture_out`.
        let len = 14 * rate as usize;
        let mut system = vec![0.0f32; len];
        system[..3 * rate as usize].copy_from_slice(&crate::synth::noise(
            3 * rate as usize,
            -20.0,
            211,
        ));
        system[10 * rate as usize..].copy_from_slice(&crate::synth::noise(
            4 * rate as usize,
            -20.0,
            212,
        ));
        let delay = 960usize; // 20 ms at 48 kHz
        let mut mic = crate::synth::noise(len, -70.0, 213);
        for i in delay..len {
            mic[i] += 0.45 * system[i - delay];
        }
        let near = crate::synth::noise(3 * rate as usize, -18.0, 214);
        for (m, &s) in mic[5 * rate as usize..8 * rate as usize]
            .iter_mut()
            .zip(&near)
        {
            *m += s;
        }
        let sys_e = frame_energies(&system, frame);
        let sys_active = energy_vad(&sys_e, &VadConfig::default());
        let alignment = Alignment {
            offset_s: delay as f64 / f64::from(rate),
            drift_ppm: 0.0,
            windows: Vec::new(),
        };
        let reference = AlignedReference::new(&system, len, rate, &alignment, 0.01);
        let out =
            run_aec_aligned_with_plan(&mic, &reference, rate, 10, true, &sys_active, 1, 1).unwrap();
        // Because multi-band QMF stays active instead of bypassing to raw `mic`,
        // the middle near-end span passes through the APM filterbank (not bit-identical raw mic).
        let mid = 6 * rate as usize..7 * rate as usize;
        assert_ne!(out.cancelled[mid.clone()], mic[mid]);
        let recomputed = frame_energies(&out.cancelled, frame);
        for (i, (&got, &want)) in out.after_e.iter().zip(&recomputed).enumerate() {
            assert!(
                (got - want).abs() <= 1e-6 * want.max(1.0),
                "48kHz frame {i}: got {got} != want {want}"
            );
        }
    }
}
