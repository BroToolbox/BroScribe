//! Phase zero rejection probe. The nominal pass gets the entire track and
//! unlimited compute. Even this optimistic replay must preserve final quality.
use super::{LanguageSpan, MAX_ASR_S, assemble_words, part_s, split_at_languages, split_even};
use crate::bench::metrics::{normalize_words, word_errors};
use broscribe_capture::resample::resample;
use broscribe_models::{Asr, AsrOutput, Diarizer, SherpaProvider, Vad};
use std::{
    env,
    io::Write,
    ops::Range,
    path::Path,
    process::{Command, Stdio},
    time::Instant,
};

const RATE: usize = 16000;
const SCRIPT: [(&str, &str); 4] = [
    (
        "en",
        "The first train leaves the station at seven and the next train arrives at nine.",
    ),
    (
        "en",
        "We should review the budget together before the team starts working on the next release.",
    ),
    (
        "pt-br",
        "A equipe vai revisar o projeto amanhã antes de começar a próxima etapa.",
    ),
    (
        "pt-br",
        "Precisamos confirmar o horário da reunião e preparar os documentos para a próxima semana.",
    ),
];

fn speak(voice: &str, text: &str) -> Vec<f32> {
    let mut child = Command::new("espeak-ng")
        .args(["--stdin", "--stdout", "-v", voice])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success());
    let wav = result.stdout;
    assert_eq!(&wav[36..40], b"data");
    assert_eq!(&wav[20..24], &[1, 0, 1, 0]);
    assert_eq!(&wav[34..36], &[16, 0]);
    let rate = u32::from_le_bytes(wav[24..28].try_into().unwrap());
    let samples: Vec<_> = wav[44..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| f32::from(i16::from_le_bytes(*p)) / 32768.)
        .collect();
    resample(&samples, rate.into(), RATE as f64)
}

struct Piece {
    range: Range<usize>,
    lang: String,
    output: AsrOutput,
}
type Parent = Vec<Piece>;

fn plan(vad: &mut dyn Vad, pcm: &[f32], languages: &[LanguageSpan]) -> Vec<Parent> {
    // The production adapter feeds one continuous stream of windows. Contiguous
    // split_long pieces belong to the same padded parent.
    let speech = vad.offline_segments(pcm).unwrap();
    let detected = speech.detected_samples.expect("requires padded VAD");
    let mut parents = Vec::new();
    let mut last = None;
    for seg in speech.regions {
        if last != Some(seg.start_s) {
            parents.push(Parent::new());
        }
        last = Some(seg.end_s);
        for (span, lang) in split_at_languages((seg.start_s, seg.end_s), languages) {
            for (a, b) in split_even(span, MAX_ASR_S) {
                let range = part_s(pcm.len(), a, b);
                if !range.is_empty()
                    && detected
                        .iter()
                        .any(|&(s, e)| s < range.end && range.start < e)
                {
                    parents.last_mut().unwrap().push(Piece {
                        range,
                        lang: lang.unwrap().into(),
                        output: AsrOutput::default(),
                    });
                }
            }
        }
    }
    parents.retain(|p| !p.is_empty());
    parents
}

fn compatible(old: &Parent, new: &Parent, ratio: f64, tolerance: f64) -> bool {
    let near = |a: usize, b: usize| (a as f64 / ratio - b as f64).abs() <= tolerance;
    old.len() == new.len()
        && old.iter().zip(new).all(|(a, b)| {
            a.lang == b.lang && near(a.range.start, b.range.start) && near(a.range.end, b.range.end)
        })
}

fn decode(asr: &dyn Asr, pcm: &[f32], parents: &mut [Parent]) -> f64 {
    let now = Instant::now();
    for (i, piece) in parents.iter_mut().flatten().enumerate() {
        piece.output = asr
            .transcribe_with(&pcm[piece.range.clone()], Some(&piece.lang))
            .unwrap();
        eprintln!(
            "piece={} elapsed_s={:.2}",
            i + 1,
            now.elapsed().as_secs_f64()
        );
    }
    now.elapsed().as_secs_f64()
}

fn errors(reference: &str, hypothesis: &str) -> (f64, f64) {
    let words = normalize_words(reference);
    let hyp = normalize_words(hypothesis);
    let chars = |w: &[String]| {
        w.concat()
            .chars()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
    };
    let percent =
        |r: &[String], h: &[String]| 100. * word_errors(r, h).edits() as f64 / r.len() as f64;
    (percent(&words, &hyp), percent(&chars(&words), &chars(&hyp)))
}

#[test]
#[ignore = "requires installed registry models and espeak-ng"]
fn drift_replay() {
    let get = |key| env::var(key).unwrap();
    let root = get("REPLAY_DATA");
    let dir = Path::new(&root);
    let provider = SherpaProvider::from_data_dir(dir).unwrap();
    let vad_id = get("REPLAY_VAD");
    let entry = provider.registry().require(&vad_id).unwrap();
    let frame = entry.param_i64("window_size").unwrap().unwrap() as f64;
    let pad = entry.param_i64("offline_pad_ms").unwrap().unwrap() as f64 * 16.;
    let tolerance = (frame * 2.).min(pad / 2.);
    let mut vad = provider.load_vad(&vad_id).unwrap();
    let mut pcm = vec![0.; RATE];
    let mut reference = String::new();
    let mut languages: Vec<LanguageSpan> = Vec::new();
    let sparse = env::var_os("REPLAY_SPARSE").is_some();
    let clips = SCRIPT.map(|(voice, text)| speak(voice, text));
    for (i, clip) in clips.iter().cycle().enumerate() {
        let (voice, text) = SCRIPT[i % SCRIPT.len()];
        let from_s = pcm.len() as f64 / RATE as f64;
        pcm.extend_from_slice(clip);
        pcm.resize(
            if sparse {
                (i + 1) * RATE * 85
            } else {
                pcm.len() + RATE * 2
            },
            0.,
        );
        reference.push_str(text);
        reference.push(' ');
        // A language change belongs in the preceding two seconds of
        // silence. Cutting at clip onset would split off the VAD padding.
        let lang = &voice[..2];
        let to_s = pcm.len() as f64 / RATE as f64;
        if let Some(last) = languages.last_mut()
            && last.lang == lang
        {
            last.to_s = to_s;
        } else {
            let boundary = from_s - 1.;
            if let Some(last) = languages.last_mut() {
                last.to_s = boundary;
            }
            languages.push(LanguageSpan {
                lang: lang.into(),
                from_s: boundary,
                to_s,
            });
        }
        if pcm.len() > 330 * RATE {
            break;
        }
    }
    let mut old = plan(&mut *vad, &pcm, &languages);
    if sparse {
        assert_eq!(old.len(), SCRIPT.len());
        assert!(old.iter().all(|p| p.len() == 1));
    }
    let id = get("REPLAY_ASR");
    let asr = provider.load_any_asr(&id).unwrap();
    let mut registry = provider.registry().clone();
    registry
        .models
        .iter_mut()
        .find(|m| m.id == id)
        .unwrap()
        .params
        .insert("num_threads".into(), 2.into());
    let worker = SherpaProvider::new(registry, dir)
        .load_any_asr(&id)
        .unwrap();
    let diar = provider
        .load_diarizer(&get("REPLAY_DIAR"), &get("REPLAY_EMBED"))
        .unwrap();
    let start = Instant::now();
    let turns = diar.diarize(&pcm).unwrap();
    assert!(!turns.is_empty());
    eprintln!(
        "duration={} diar_s={:.3}",
        pcm.len() as f64 / RATE as f64,
        start.elapsed().as_secs_f64()
    );
    eprintln!("worker_s={:.3}", decode(&*worker, &pcm, &mut old));
    for ppm in [0, 50, 250, 900] {
        let ratio = 1. + f64::from(ppm) / 1e6;
        let corrected = resample(&pcm, RATE as f64 * ratio, RATE as f64);
        let mut spans = languages.clone();
        for s in &mut spans {
            s.from_s /= ratio;
            s.to_s /= ratio;
        }
        let mut final_plan = plan(&mut *vad, &corrected, &spans);
        if sparse {
            assert_eq!(final_plan.len(), SCRIPT.len());
            assert!(final_plan.iter().all(|p| p.len() == 1));
        }
        let seconds = decode(&*asr, &corrected, &mut final_plan);
        let mut total = 0;
        let mut exact = 0;
        let mut approx = 0;
        let mut changed = 0;
        let mut baseline = String::new();
        let mut replay = String::new();
        let mut shifts = Vec::new();
        let mut next = 0;
        for parent in &final_plan {
            let candidate = old[next..]
                .iter()
                .position(|p| compatible(p, parent, ratio, tolerance))
                .map(|i| {
                    next += i + 1;
                    &old[next - 1]
                });
            let len: usize = parent.iter().map(|p| p.range.len()).sum();
            total += len;
            if let Some(c) = candidate {
                approx += len;
                if c.iter().zip(parent).all(|(a, b)| {
                    pcm[a.range.clone()]
                        .iter()
                        .map(|x| x.to_bits())
                        .eq(corrected[b.range.clone()].iter().map(|x| x.to_bits()))
                }) {
                    exact += len;
                }
            }
            for (i, p) in parent.iter().enumerate() {
                let a = &p.output;
                let b = candidate.map_or(a, |c| &c[i].output);
                changed += usize::from(a != b);
                baseline.push_str(&a.text);
                baseline.push(' ');
                replay.push_str(&b.text);
                replay.push(' ');
                let left = assemble_words(&a.tokens, 0., None);
                let right = assemble_words(&b.tokens, 0., None);
                if left
                    .iter()
                    .map(|w| &w.text)
                    .eq(right.iter().map(|w| &w.text))
                {
                    shifts.extend(
                        left.iter()
                            .zip(right)
                            .map(|(x, y)| (x.start - y.start).abs() * 1000.),
                    );
                }
            }
        }
        assert!(total > 0);
        if ppm == 0 {
            assert_eq!(exact, total);
        }
        shifts.sort_by(f64::total_cmp);
        let pct = |n| 100. * n as f64 / total as f64;
        eprintln!(
            "ppm={ppm} asr_s={seconds:.3} samples={total} strict={:.2}% mapped={:.2}% changed={changed} WER,CER={:?} -> {:?} matched_words={} p95_ms={:?}",
            pct(exact),
            pct(approx),
            errors(&reference, &baseline),
            errors(&reference, &replay),
            shifts.len(),
            shifts.get(shifts.len() * 95 / 100)
        );
    }
}
