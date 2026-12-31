# Incremental final ASR — phase zero rejection probe

**Decision: stop before building the worker.** For the tested Whisper profile,
exact input reuse missed the 70% sample coverage target under clock correction.
At 900 ppm the mapped rule accepted every piece, but word starts shifted
by 140 ms at p95, above the 80 ms limit. Word error rate improved in that
comparison. This leaves final recognition and global diarization
unchanged. A different eligibility rule would need its own evidence.

## Reproduction

Use the repository toolchain and verified native libraries. Point REPLAY_DATA
at a local data directory with the following registry models already installed.
The ignored test synthesizes its own speech with eSpeak NG. It prints aggregate
results and timing, never recognized text. No microphone or meeting is needed.

```sh
export REPLAY_DATA=/path/to/data
export REPLAY_VAD=silero-vad REPLAY_DIAR=pyannote-segmentation-3.0
export REPLAY_EMBED=nemo-titanet-large
REPLAY_ASR=whisper-large-v3-turbo REPLAY_SPARSE=1 \
  cargo test -p broscribe-pipeline --lib analyze::replay::drift_replay -- --ignored --nocapture
REPLAY_ASR=parakeet-tdt-0.6b-v3 \
  cargo test -p broscribe-pipeline --lib analyze::replay::drift_replay -- --ignored --nocapture
```

The test checks the zero-drift input control. A passing test means the probe
completed. Evaluate its measurements separately. The acceptance targets are at
least 70% of final ASR samples reusable, WER and CER increases at most 0.10
percentage points each, and a word-start p95 shift at most 25 ms. Increases
over 0.25 points or p95 above 80 ms block rollout.

## Method and limits

One 16 kHz system track contains four synthetic English and Portuguese
sentences. Sparse mode places one utterance in each 85-second interval.
The denser control cycles the same script with two seconds of silence after
each clip. Consecutive clips with the same language share a span. Language
changes occur one second before the next clip, in silence. The sparse test
requires four parents with one piece each on both clocks. This avoids
artificial cuts through the detector's 500 ms of context.

The probe injects a known constant clock ratio into the capture
resampler. For a single uninterrupted run starting at zero, mapping a nominal
sample index to the corrected clock divides it by that ratio. Language
boundaries follow the same clock. This isolates the effect of resampling
without estimating drift from device timestamps. The nominal 16 kHz pass
copies the input while correction uses a sinc filter. At 48 kHz both paths
would resample.

Both passes use the continuous offline Silero detector. The nominal pass gets
full context and unlimited time. Adjacent VAD pieces reconstruct a padded
parent before language and length cuts. The probe compares parents in order,
requiring the same piece count, languages and both mapped endpoints of every
piece within the smaller of two VAD frames and half the padding (64 ms here).
Strict coverage counts bit-identical f32 inputs among these mapped candidates.
It can undercount independent exact matches when mapping is partial. Coverage is
weighted by final decoded sample count. Misses use the final output.

The reference is the script normalized with the bench scorer. CER uses
normalized characters without spaces. The p95 compares word starts only in
pieces with identical word sequences, including unchanged fallback pieces.
It measures disagreement with final ASR. There are no human timing labels.
The nominal decoder uses two threads and the final decoder uses the registry
default (eight on this host). Both receive the same language hints and no
hotwords. Outputs including token metadata matched at zero drift in both
completed fixtures. This does not establish general thread invariance.

## Observations

Linux x64, Ryzen 7 5700U, eSpeak NG 1.52.0, local CPU inference. The sparse
Whisper fixture lasted 340 seconds and contained 57 normalized reference words.
One word accounts for 1.75 percentage points. The final baseline also varies
with drift, so paired differences show sensitivity to the input and cannot
establish systematic degradation. Rates below are percentages. A is corrected final ASR and B substitutes eligible
nominal outputs. Times are indicative because the host was shared.

| ppm | Strict | Mapped | WER A → B | CER A → B | Matched words | p95 ms |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 0 | 100 | 100 | 3.51 → 3.51 | 3.33 → 3.33 | 57 | 0 |
| 50 | 0 | 75.94 | 15.79 → 8.77 | 8.15 → 5.56 | 44 | 30 |
| 250 | 0 | 75.94 | 8.77 → 8.77 | 5.19 → 5.19 | 58 | 50 |
| 900 | 0 | 100 | 5.26 → 3.51 | 4.44 → 3.33 | 44 | 140 |

At 900 ppm all four pieces passed the mapping filter. None had identical
PCM. The p95 is the 42nd of 44 sorted shifts, so a few words determine
the result. This fails the paired timing requirement on this input even
though the recognized text scored better.

Global nominal diarization took 17.3 s, nominal ASR 381.0 s and corrected
ASR 77.3–78.1 s at nonzero drift.

The separate 331.8 s Parakeet control had 49 pieces on every pass.
At 900 ppm, mapped coverage was 72.87% and WER fell from 10.59% to 10.01%.
At 250 ppm, CER rose from 6.30% to 6.63% on 71.41% mapped coverage.
Parakeet used for
both live and final recognition would be outside the proposed first release.
The dense Whisper run was interrupted before producing comparable results.

These are counterexamples to transparent substitution on this fixture.
They cannot predict average meeting quality or savings. No production cache,
queue or configuration is enabled. Streaming closure, journal gaps and pauses,
calendar prompts, echo, speaker attribution, other runtimes and device
performance remain unverified. They would be required before a positive
decision. The failed necessary conditions already rule out advancing this
proposal unchanged.
