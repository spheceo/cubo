//! Pure-Rust audio/subtitle alignment.
//!
//! The synchronizer compares a 50 Hz speech-activity envelope extracted from
//! the already-available audio with speech cues rasterized onto the same frame
//! grid. FFT cross-correlation then scores every possible shift in one pass.
//!
//! Sign convention: [`SyncMatch::offset_seconds`] is the value to **add** to a
//! raw subtitle cue timestamp so it lands on the video/audio timeline:
//! `synced_cue_time = raw_cue_time + offset_seconds`. A cue at `10s` whose
//! speech is heard at `12s` therefore has an offset of `+2s`; a cue at `13.5s`
//! whose speech is heard at `10s` has an offset of `-3.5s`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

pub const SAMPLE_RATE: u32 = 16_000;
pub const FRAME_MS: usize = 20; // 50 Hz frame rate -> 320 samples per frame
pub const FRAME_HOP: usize = (SAMPLE_RATE as usize * FRAME_MS) / 1000; // 320
pub const FFT_WIN: usize = 512; // 32 ms window for STFT

pub const MIN_WINDOW_SECONDS: usize = 24;
const FRAME_SECONDS: f64 = FRAME_MS as f64 / 1000.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CueSpan {
    pub start: f64,
    pub end: f64,
    #[serde(default)]
    pub non_speech: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncCandidate {
    pub id: String,
    pub cues: Vec<CueSpan>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncMatch {
    pub track_id: String,
    /// Shift to add to every raw subtitle cue timestamp:
    /// `synced_cue_time = raw_cue_time + offset_seconds`.
    pub offset_seconds: f64,
    /// Normalized confidence in `[0, 1]`, derived from the correlation peak's
    /// z-score and its margin over the runner-up.
    pub confidence: f64,
    pub audio_start_seconds: f64,
    pub audio_duration_seconds: f64,
}

/// Iterative radix-2 Cooley-Tukey FFT over `(real, imaginary)` values.
/// Forward transforms use a negative exponent; inverse transforms use a
/// positive exponent and divide by the transform length.
pub fn fft_in_place(buf: &mut [(f64, f64)], inverse: bool) {
    let len = buf.len();
    if len <= 1 {
        return;
    }
    assert!(len.is_power_of_two(), "FFT length must be a power of two");

    let bits = len.trailing_zeros();
    for index in 0..len {
        let reversed = index.reverse_bits() >> (usize::BITS - bits);
        if reversed > index {
            buf.swap(index, reversed);
        }
    }

    let sign = if inverse { 1.0 } else { -1.0 };
    let mut width = 2;
    while width <= len {
        let half = width / 2;
        let step = sign * std::f64::consts::TAU / width as f64;
        let twiddles: Vec<(f64, f64)> = (0..half)
            .map(|index| {
                let angle = step * index as f64;
                (angle.cos(), angle.sin())
            })
            .collect();
        for block in (0..len).step_by(width) {
            for lane in 0..half {
                let even = buf[block + lane];
                let odd = buf[block + lane + half];
                let (wr, wi) = twiddles[lane];
                let spun = (odd.0 * wr - odd.1 * wi, odd.0 * wi + odd.1 * wr);
                buf[block + lane] = (even.0 + spun.0, even.1 + spun.1);
                buf[block + lane + half] = (even.0 - spun.0, even.1 - spun.1);
            }
        }
        width *= 2;
    }

    if inverse {
        let scale = 1.0 / len as f64;
        for value in buf {
            value.0 *= scale;
            value.1 *= scale;
        }
    }
}

/// Extracts a speech-activity envelope in `[0, 1]` at 50 Hz from 16 kHz mono
/// signed PCM. Frames are 20 ms apart and use a zero-padded 32 ms Hann window,
/// so `seconds * 50` frames are produced for exactly `seconds` of audio.
pub fn detect_speech_activity(samples_i16: &[i16]) -> Vec<f32> {
    if samples_i16.is_empty() {
        return Vec::new();
    }
    let frame_count = samples_i16.len().div_ceil(FRAME_HOP);
    let hann: Vec<f64> = (0..FFT_WIN)
        .map(|index| {
            0.5 - 0.5 * (2.0 * std::f64::consts::PI * index as f64 / (FFT_WIN - 1) as f64).cos()
        })
        .collect();

    let mut log_energy = Vec::with_capacity(frame_count);
    let mut voice_ratios = Vec::with_capacity(frame_count);
    let mut tonalities = Vec::with_capacity(frame_count);
    for frame in 0..frame_count {
        let start = frame * FRAME_HOP;
        let mut spectrum = vec![(0.0, 0.0); FFT_WIN];
        for (index, slot) in spectrum.iter_mut().enumerate() {
            let sample = samples_i16.get(start + index).copied().unwrap_or(0) as f64 / 32768.0;
            slot.0 = sample * hann[index];
        }
        fft_in_place(&mut spectrum, false);

        let mut power = vec![0.0; FFT_WIN / 2 + 1];
        for (bin, value) in spectrum[..=FFT_WIN / 2].iter().enumerate() {
            power[bin] = value.0 * value.0 + value.1 * value.1;
        }
        let voice_energy: f64 = power[10..=109].iter().sum();
        let total_energy: f64 = power[1..=255].iter().sum();
        let voice_ratio = voice_energy / (total_energy + 1e-12);

        let mut log_sum = 0.0;
        let mut arithmetic = 0.0;
        for value in &power[10..=109] {
            log_sum += value.max(1e-300).ln();
            arithmetic += value;
        }
        let count = (109 - 10 + 1) as f64;
        let geometric = (log_sum / count).exp();
        let arithmetic = arithmetic / count + 1e-300;
        let spectral_flatness = (geometric / arithmetic).clamp(0.0, 1.0);
        let tonality = (1.0 - spectral_flatness).clamp(0.0, 1.0);

        log_energy.push((voice_energy + 1e-12).ln());
        voice_ratios.push(voice_ratio);
        tonalities.push(tonality);
    }

    let floor = percentile(&log_energy, 0.20);
    let ceiling = percentile(&log_energy, 0.85);
    if ceiling - floor < 1.5 {
        return vec![0.0; frame_count];
    }

    let mut raw = vec![0.0; frame_count];
    for index in 0..frame_count {
        let rel_e = ((log_energy[index] - floor) / (ceiling - floor)).clamp(0.0, 1.0);
        // Syllabic modulation: human speech fluctuates across ~200 ms windows
        // whereas sustained background music pads and drones stay steady.
        let win_from = index.saturating_sub(5);
        let win_to = (index + 5).min(frame_count - 1);
        let local_min = log_energy[win_from..=win_to]
            .iter()
            .copied()
            .fold(f64::INFINITY, f64::min);
        let local_max = log_energy[win_from..=win_to]
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let modulation = ((local_max - local_min) / 3.0).clamp(0.0, 1.0);
        raw[index] = rel_e
            * (0.4 + 0.6 * voice_ratios[index])
            * (0.35 + 0.65 * tonalities[index])
            * (0.55 + 0.45 * modulation);
    }

    // Symmetric five-frame smoothing preserves the envelope's timing (unlike
    // a trailing average, which would bias every offset by two frames).
    let mut smoothed = vec![0.0f32; frame_count];
    for index in 0..frame_count {
        let from = index.saturating_sub(2);
        let to = (index + 2).min(frame_count - 1);
        let sum: f64 = raw[from..=to].iter().sum();
        smoothed[index] = (sum / (to - from + 1) as f64).clamp(0.0, 1.0) as f32;
    }
    smoothed
}

fn percentile(values: &[f64], quantile: f64) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let position = quantile * (sorted.len() - 1) as f64;
    let lower = position.floor() as usize;
    let upper = (lower + 1).min(sorted.len() - 1);
    let fraction = position - lower as f64;
    sorted[lower] * (1.0 - fraction) + sorted[upper] * fraction
}

/// Rasterizes speech cues into binary 50 Hz frames covering
/// `[window_start, window_start + num_frames * 0.02]`. Non-speech cues
/// (music, sound effects, atmosphere) are intentionally ignored.
pub fn rasterize_cues(cues: &[CueSpan], window_start: f64, num_frames: usize) -> Vec<f32> {
    let mut raster = vec![0.0f32; num_frames];
    let window_end = window_start + num_frames as f64 * FRAME_SECONDS;
    for cue in cues.iter().filter(|cue| !cue.non_speech) {
        if !cue.start.is_finite()
            || !cue.end.is_finite()
            || cue.end <= cue.start
            || cue.end <= window_start
            || cue.start >= window_end
        {
            continue;
        }
        // Frames are half-open 20 ms intervals. A cue touching a frame only at
        // its exact boundary does not overlap that frame.
        let first = ((cue.start - window_start) / FRAME_SECONDS - 1.0).floor() as isize + 1;
        let end_exclusive = ((cue.end - window_start) / FRAME_SECONDS).ceil() as isize;
        let first = first.max(0) as usize;
        let end_exclusive = end_exclusive.min(num_frames as isize).max(0) as usize;
        for value in &mut raster[first..end_exclusive] {
            *value = 1.0;
        }
    }
    raster
}

#[derive(Debug)]
struct CandidateScore {
    candidate_index: usize,
    offset_seconds: f64,
    confidence: f64,
    base_score: f64,
    score: f64,
}

/// Scores every subtitle candidate against the audio speech envelope and
/// returns the highest-scoring statistically confident alignment.
///
/// `audio_start` is the video-timeline time of `audio_vad[0]`. The returned
/// offset follows the module-level sign convention: add it to subtitle cue
/// timestamps. For example, speech at `12s` represented by a raw cue at `10s`
/// yields `+2s`, while speech at `10s` represented by a raw cue at `13.5s`
/// yields `-3.5s`.
pub fn align_candidates(
    audio_vad: &[f32],
    audio_start: f64,
    candidates: &[SyncCandidate],
    max_offset_seconds: f64,
) -> Option<SyncMatch> {
    if audio_vad.len() < MIN_WINDOW_SECONDS * 1000 / FRAME_MS
        || !audio_start.is_finite()
        || !max_offset_seconds.is_finite()
    {
        return None;
    }
    let audio_duration = audio_vad.len() as f64 * FRAME_SECONDS;
    let mut scored = score_window(audio_vad, audio_start, candidates, max_offset_seconds, 5)?;
    // Searching minutes of possible offsets on a short sample routinely
    // matches unrelated dialogue. Require independent agreement on both
    // halves before moving a track by more than two seconds.
    scored.retain(|score| {
        if score.offset_seconds.abs() <= 2.0 {
            return true;
        }
        if audio_duration < 60.0 {
            return false;
        }
        let (first, second) = audio_vad.split_at(audio_vad.len() / 2);
        let candidate = std::slice::from_ref(&candidates[score.candidate_index]);
        [
            (first, audio_start),
            (second, audio_start + first.len() as f64 * FRAME_SECONDS),
        ]
        .into_iter()
        .all(|(samples, start)| {
            score_window(samples, start, candidate, max_offset_seconds, 3)
                .and_then(|scores| scores.into_iter().next())
                .is_some_and(|part| (part.offset_seconds - score.offset_seconds).abs() <= 0.40)
        })
    });
    select_match(scored, candidates, audio_start, audio_duration)
}

fn score_window(
    audio_vad: &[f32],
    audio_start: f64,
    candidates: &[SyncCandidate],
    max_offset_seconds: f64,
    min_dialogue: usize,
) -> Option<Vec<CandidateScore>> {
    let audio_len = audio_vad.len();
    let audio_duration = audio_len as f64 * FRAME_SECONDS;
    let audio_end = audio_start + audio_duration;
    let audio_mean =
        audio_vad.iter().map(|value| f64::from(*value)).sum::<f64>() / audio_len as f64;
    let audio_variance = audio_vad
        .iter()
        .map(|value| {
            let centered = f64::from(*value) - audio_mean;
            centered * centered
        })
        .sum::<f64>()
        / audio_len as f64;
    if audio_variance <= 1e-5 {
        return None;
    }

    let mut audio: Vec<f64> = audio_vad
        .iter()
        .map(|value| f64::from(*value) - audio_mean)
        .collect();
    normalize_l2(&mut audio)?;

    let max_offset_seconds = max_offset_seconds.max(0.0);
    let max_offset_frames = (max_offset_seconds / FRAME_SECONDS).ceil() as usize;
    let raster_len = audio_len + 2 * max_offset_frames;
    let valid_lags = raster_len - audio_len + 1;
    let subtitle_window_start = audio_start - max_offset_seconds;
    let fft_len = (raster_len + audio_len).next_power_of_two();
    let mut audio_fft = vec![(0.0, 0.0); fft_len];
    for (index, value) in audio.iter().enumerate() {
        audio_fft[index].0 = *value;
    }
    fft_in_place(&mut audio_fft, false);

    let mut scored = Vec::new();
    for (candidate_index, candidate) in candidates.iter().enumerate() {
        if candidate.cues.iter().filter(|cue| !cue.non_speech).count() < 4 {
            continue;
        }
        let raster = rasterize_cues(&candidate.cues, subtitle_window_start, raster_len);
        let raster_mean =
            raster.iter().map(|value| f64::from(*value)).sum::<f64>() / raster_len as f64;
        let mut subtitle: Vec<f64> = raster
            .iter()
            .map(|value| f64::from(*value) - raster_mean)
            .collect();
        if normalize_l2(&mut subtitle).is_none() {
            continue;
        }

        let mut subtitle_fft = vec![(0.0, 0.0); fft_len];
        for (index, value) in subtitle.iter().enumerate() {
            subtitle_fft[index].0 = *value;
        }
        fft_in_place(&mut subtitle_fft, false);
        for index in 0..fft_len {
            let (sr, si) = subtitle_fft[index];
            let (ar, ai) = audio_fft[index];
            // `IFFT(FFT(S) * conj(FFT(A)))[j] = sum_k S[j + k] * A[k]`.
            // With `S` beginning at `audio_start - max_offset`, the matching
            // shift is therefore `offset = max_offset - j * frame_seconds`.
            subtitle_fft[index] = (sr * ar + si * ai, si * ar - sr * ai);
        }
        fft_in_place(&mut subtitle_fft, true);
        let correlation: Vec<f64> = subtitle_fft[..valid_lags]
            .iter()
            .map(|value| value.0)
            .collect();
        let (peak_index, peak) = correlation
            .iter()
            .copied()
            .enumerate()
            .max_by(|(_, left), (_, right)| left.total_cmp(right))?;
        if !peak.is_finite() {
            continue;
        }
        let refined_index = parabolic_peak(&correlation, peak_index);
        let offset_seconds = max_offset_seconds - refined_index * FRAME_SECONDS;

        let outside: Vec<f64> = correlation
            .iter()
            .copied()
            .enumerate()
            .filter(|(index, _)| ((*index as f64 - refined_index).abs() * FRAME_SECONDS) > 1.5)
            .map(|(_, value)| value)
            .collect();
        if outside.len() < 10 {
            continue;
        }
        let mean = outside.iter().sum::<f64>() / outside.len() as f64;
        let sigma = (outside
            .iter()
            .map(|value| {
                let centered = value - mean;
                centered * centered
            })
            .sum::<f64>()
            / outside.len() as f64)
            .sqrt();
        if sigma <= 1e-9 {
            continue;
        }
        let runner_up = outside.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let z_score = (peak - mean) / sigma;
        let margin = (peak - runner_up) / sigma;

        let cue_window_start = audio_start - offset_seconds;
        let cue_window_end = audio_end - offset_seconds;
        let overlapping_speech_cues = candidate
            .cues
            .iter()
            .filter(|cue| {
                !cue.non_speech && cue.start < cue_window_end && cue.end > cue_window_start
            })
            .count();
        if z_score >= 3.3 && margin >= 0.85 && overlapping_speech_cues >= min_dialogue {
            let z_part = (z_score / 7.0).clamp(0.0, 1.0);
            let margin_part = (margin / 2.5).clamp(0.0, 1.0);
            let confidence = (0.7 * z_part + 0.3 * margin_part).clamp(0.0, 1.0);
            let base_score = z_score + margin;
            scored.push(CandidateScore {
                candidate_index,
                offset_seconds,
                confidence,
                base_score,
                score: base_score,
            });
        } else {
            tracing::debug!(
                target: "subtitle-sync",
                track_id = %candidate.id,
                offset_seconds = (offset_seconds * 100.0).round() / 100.0,
                z_score = (z_score * 100.0).round() / 100.0,
                margin = (margin * 100.0).round() / 100.0,
                overlapping_speech_cues,
                "subtitle sync candidate below confidence gate"
            );
        }
    }

    Some(scored)
}

fn select_match(
    mut scored: Vec<CandidateScore>,
    candidates: &[SyncCandidate],
    audio_start: f64,
    audio_duration: f64,
) -> Option<SyncMatch> {
    if scored.is_empty() {
        return None;
    }

    // Correlation scores can be nearly identical for duplicate or near-
    // duplicate tracks. Only inside that near-tie band, prefer the smaller
    // absolute offset by giving it the specified small +0.15 bonus.
    let best_base = scored
        .iter()
        .map(|score| score.base_score)
        .fold(f64::NEG_INFINITY, f64::max);
    let smallest_near_tie_offset = scored
        .iter()
        .filter(|score| best_base - score.base_score <= 0.15)
        .map(|score| score.offset_seconds.abs())
        .fold(f64::INFINITY, f64::min);
    for score in &mut scored {
        if best_base - score.base_score <= 0.15
            && (score.offset_seconds.abs() - smallest_near_tie_offset).abs() < 1e-9
        {
            score.score += 0.15;
        }
    }

    let best = scored.iter().max_by(|left, right| {
        left.score.total_cmp(&right.score).then_with(|| {
            right
                .offset_seconds
                .abs()
                .total_cmp(&left.offset_seconds.abs())
        })
    })?;
    let candidate = &candidates[best.candidate_index];
    Some(SyncMatch {
        track_id: candidate.id.clone(),
        offset_seconds: best.offset_seconds,
        confidence: best.confidence,
        audio_start_seconds: audio_start,
        audio_duration_seconds: audio_duration,
    })
}

fn normalize_l2(values: &mut [f64]) -> Option<()> {
    let norm = values.iter().map(|value| value * value).sum::<f64>().sqrt();
    if !norm.is_finite() || norm <= 1e-12 {
        return None;
    }
    for value in values {
        *value /= norm;
    }
    Some(())
}

fn parabolic_peak(values: &[f64], peak: usize) -> f64 {
    if peak == 0 || peak + 1 >= values.len() {
        return peak as f64;
    }
    let before = values[peak - 1];
    let at = values[peak];
    let after = values[peak + 1];
    let denominator = before - 2.0 * at + after;
    if denominator.abs() < 1e-15 {
        return peak as f64;
    }
    let delta = (0.5 * (before - after) / denominator).clamp(-1.0, 1.0);
    peak as f64 + delta
}

fn pcm_bytes(bytes: &[u8]) -> Result<Vec<i16>, String> {
    if bytes.len() % 2 != 0 {
        return Err("ffmpeg returned a truncated PCM sample".into());
    }
    Ok(bytes
        .chunks_exact(2)
        .map(|sample| i16::from_le_bytes([sample[0], sample[1]]))
        .collect())
}

fn ffmpeg_error(prefix: &str, output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if stderr.is_empty() {
        format!("{prefix}: ffmpeg exited with {}", output.status)
    } else {
        format!("{prefix}: {stderr}")
    }
}

/// Extracts 16 kHz mono PCM from already-converted fMP4 init+segment bytes.
/// The returned start is on the session/movie timeline. It is derived from the
/// first audio `tfdt` when available (removing ffmpeg's output timestamp
/// offset and the source origin); otherwise `fallback_start` is used.
pub async fn extract_pcm_from_hls(
    ffmpeg: &Path,
    init: Bytes,
    segments: &[PathBuf],
    fallback_start: f64,
    origin: f64,
    output_ts_offset: f64,
) -> Result<(f64, Vec<i16>), String> {
    if segments.is_empty() {
        return Err("no converted segments are available".into());
    }
    let mut first_segment = Vec::new();
    tokio::fs::File::open(&segments[0])
        .await
        .map_err(|error| format!("could not open first converted segment: {error}"))?
        .take(128 * 1024)
        .read_to_end(&mut first_segment)
        .await
        .map_err(|error| format!("could not read first converted segment: {error}"))?;
    let start = crate::fmp4::audio_start_time(&init, &first_segment)
        .filter(|time| time.is_finite())
        .map(|time| time - output_ts_offset - origin)
        .unwrap_or(fallback_start);

    let mut command = Command::new(ffmpeg);
    command
        .args(["-v", "error"])
        .args(["-analyzeduration", "10M", "-probesize", "5M"])
        .args(["-i", "pipe:0"])
        .args(["-map", "0:a:0", "-vn"])
        .args(["-ac", "1", "-ar", "16000", "-f", "s16le", "pipe:1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| format!("could not start ffmpeg: {error}"))?;
    let mut stdin = child.stdin.take().ok_or("ffmpeg has no stdin")?;
    let paths = segments.to_vec();
    let writer = tokio::spawn(async move {
        if let Err(error) = stdin.write_all(&init).await {
            return Err(format!("could not stream init segment to ffmpeg: {error}"));
        }
        for path in paths {
            let mut file = match tokio::fs::File::open(&path).await {
                Ok(file) => file,
                Err(error) => {
                    return Err(format!(
                        "could not open converted segment {}: {error}",
                        path.display()
                    ))
                }
            };
            if let Err(error) = tokio::io::copy(&mut file, &mut stdin).await {
                return Err(format!(
                    "could not stream converted segment {}: {error}",
                    path.display()
                ));
            }
        }
        if let Err(error) = stdin.shutdown().await {
            return Err(format!("could not finish ffmpeg input: {error}"));
        }
        Ok::<(), String>(())
    });

    let output = tokio::time::timeout(Duration::from_secs(12), child.wait_with_output())
        .await
        .map_err(|_| {
            writer.abort();
            "audio extraction timed out".to_string()
        })?
        .map_err(|error| format!("ffmpeg did not exit cleanly: {error}"))?;
    if !output.status.success() {
        writer.abort();
        return Err(ffmpeg_error("audio extraction failed", &output));
    }
    let write_result = writer
        .await
        .map_err(|error| format!("ffmpeg input task failed: {error}"))?;
    write_result?;
    Ok((start, pcm_bytes(&output.stdout)?))
}

/// Extracts up to `duration_seconds` of 16 kHz mono PCM directly from a
/// seekable media stream. The returned start is the clamped request start on
/// the source/video timeline.
pub async fn extract_pcm_from_direct(
    ffmpeg: &Path,
    stream_url: &str,
    audio_index: Option<u32>,
    start_seconds: f64,
    duration_seconds: f64,
) -> Result<(f64, Vec<i16>), String> {
    let start = start_seconds.max(0.0);
    let duration = duration_seconds.max(0.0);
    if duration == 0.0 {
        return Ok((start, Vec::new()));
    }
    let output = tokio::time::timeout(
        Duration::from_secs(12),
        Command::new(ffmpeg)
            .args(["-nostdin", "-v", "error"])
            .args(["-ss", &format!("{start:.3}")])
            .args(["-i", stream_url])
            .args(["-t", &format!("{duration:.3}")])
            .args([
                "-map",
                &audio_index.map_or_else(|| "0:a:0".into(), |i| format!("0:{i}")),
                "-vn",
            ])
            .args(["-ac", "1", "-ar", "16000", "-f", "s16le", "pipe:1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "direct audio extraction timed out".to_string())?
    .map_err(|error| format!("could not start ffmpeg: {error}"))?;
    if !output.status.success() {
        return Err(ffmpeg_error("direct audio extraction failed", &output));
    }
    Ok((start, pcm_bytes(&output.stdout)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fft_round_trip() {
        let original: Vec<(f64, f64)> = (0..32)
            .map(|index| {
                let x = index as f64;
                ((x * 0.37).sin(), (x * 0.19).cos())
            })
            .collect();
        let mut values = original.clone();
        fft_in_place(&mut values, false);
        fft_in_place(&mut values, true);
        for (actual, expected) in values.iter().zip(&original) {
            assert!((actual.0 - expected.0).abs() < 1e-10);
            assert!((actual.1 - expected.1).abs() < 1e-10);
        }
    }

    #[test]
    fn fft_inverse_restores_input() {
        fft_round_trip();
    }

    #[test]
    fn fft_matches_naive_dft() {
        let input: Vec<(f64, f64)> = (0..16)
            .map(|index| {
                let x = index as f64;
                ((x * 0.41).sin(), (x * 0.23).cos())
            })
            .collect();
        let mut actual = input.clone();
        fft_in_place(&mut actual, false);
        for (bin, actual) in actual.iter().enumerate() {
            let mut expected = (0.0, 0.0);
            for (index, value) in input.iter().enumerate() {
                let angle = -std::f64::consts::TAU * bin as f64 * index as f64 / input.len() as f64;
                let twiddle = (angle.cos(), angle.sin());
                expected.0 += value.0 * twiddle.0 - value.1 * twiddle.1;
                expected.1 += value.0 * twiddle.1 + value.1 * twiddle.0;
            }
            assert!((actual.0 - expected.0).abs() < 1e-10);
            assert!((actual.1 - expected.1).abs() < 1e-10);
        }
    }

    /// Fifteen irregular dialogue spans across one minute. Irregular spacing
    /// avoids accidental runner-up peaks from periodic test data.
    fn true_dialogue_cues() -> Vec<CueSpan> {
        let mut cues = Vec::new();
        let mut start = 1.7;
        for index in 0..15 {
            let duration = (0.90 + ((index * 37) % 11) as f64 * 0.07) * 0.8;
            cues.push(CueSpan {
                start,
                end: start + duration,
                non_speech: false,
            });
            start += duration + (1.35 + ((index * 23) % 7) as f64 * 0.31) * 1.3;
        }
        assert!(cues.last().unwrap().end < 58.0);
        cues
    }

    fn synthesize_formant_speech(cues: &[CueSpan], seconds: f64) -> Vec<i16> {
        let len = (seconds * SAMPLE_RATE as f64) as usize;
        let mut pcm = vec![0i16; len];
        for (cue_index, cue) in cues.iter().enumerate() {
            let first = (cue.start * SAMPLE_RATE as f64).max(0.0) as usize;
            let last = ((cue.end * SAMPLE_RATE as f64) as usize).min(len);
            if last <= first {
                continue;
            }
            let pitch = 145.0 + (cue_index % 5) as f64 * 17.0;
            let phase = cue_index as f64 * 0.71;
            for sample_index in first..last {
                let t = sample_index as f64 / SAMPLE_RATE as f64;
                let position = (sample_index - first) as f64 / (last - first) as f64;
                let attack = (position / 0.12).min(1.0);
                let release = ((1.0 - position) / 0.12).min(1.0);
                let envelope = attack.min(release);
                let vibrato = 1.0 + 0.018 * (2.0 * std::f64::consts::PI * 5.2 * t).sin();
                let wave = 0.34 * (2.0 * std::f64::consts::PI * pitch * vibrato * t + phase).sin()
                    + 0.28 * (2.0 * std::f64::consts::PI * (pitch * 3.1) * t + phase * 0.3).sin()
                    + 0.22 * (2.0 * std::f64::consts::PI * (pitch * 5.7) * t + phase * 0.5).sin()
                    + 0.16 * (2.0 * std::f64::consts::PI * (pitch * 8.9) * t + phase * 0.8).sin();
                let amplitude = envelope * wave * 0.62;
                pcm[sample_index] = (amplitude * i16::MAX as f64) as i16;
            }
        }
        pcm
    }

    fn shifted_cues(cues: &[CueSpan], desired_offset: f64) -> Vec<CueSpan> {
        cues.iter()
            .map(|cue| CueSpan {
                start: cue.start - desired_offset,
                end: cue.end - desired_offset,
                non_speech: cue.non_speech,
            })
            .collect()
    }

    fn assert_alignment_at_offset(desired_offset: f64) {
        let true_cues = true_dialogue_cues();
        let pcm = synthesize_formant_speech(&true_cues, 60.0);
        let vad = detect_speech_activity(&pcm);
        assert_eq!(vad.len(), 3000);
        assert!(vad.iter().any(|value| *value > 0.5));
        let candidate = SyncCandidate {
            id: format!("offset-{desired_offset}"),
            cues: shifted_cues(&true_cues, desired_offset),
        };
        let result = align_candidates(&vad, 0.0, &[candidate], 10.0)
            .unwrap_or_else(|| panic!("no confident match for offset {desired_offset}"));
        assert!(
            (result.offset_seconds - desired_offset).abs() <= 0.08,
            "offset {} should be {desired_offset}, error {}",
            result.offset_seconds,
            result.offset_seconds - desired_offset
        );
    }

    #[test]
    fn aligns_positive_negative_and_zero_offsets() {
        assert_alignment_at_offset(4.35);
        assert_alignment_at_offset(-7.80);
        assert_alignment_at_offset(0.0);
    }

    #[test]
    fn large_corrections_need_two_matching_samples() {
        let cues = true_dialogue_cues();
        let vad = rasterize_cues(&cues, 0.0, 3000);
        let mut track = SyncCandidate {
            id: "other-cut".into(),
            cues: shifted_cues(&cues, -107.68),
        };
        for count in [595, 1500, 2999] {
            assert!(align_candidates(&vad[..count], 0.0, &[track.clone()], 120.0).is_none());
        }
        let matched = align_candidates(&vad, 0.0, &[track.clone()], 120.0).unwrap();
        assert!((matched.offset_seconds + 107.68).abs() < 0.04);
        // An edit after the break makes a single global shift unsafe.
        for cue in track.cues.iter_mut().skip(8) {
            cue.start += 1.4;
            cue.end += 1.4;
        }
        assert!(align_candidates(&vad, 0.0, &[track], 120.0).is_none());
    }

    #[test]
    fn picks_the_matching_candidate_among_distractors() {
        let true_cues = true_dialogue_cues();
        let pcm = synthesize_formant_speech(&true_cues, 60.0);
        let vad = detect_speech_activity(&pcm);
        let mut bogus_cues = Vec::new();
        for index in 0..12 {
            let start = 4.2 + index as f64 * 4.7 + (index % 3) as f64 * 0.41;
            bogus_cues.push(CueSpan {
                start,
                end: start + 0.8,
                non_speech: false,
            });
        }
        let bogus = SyncCandidate {
            id: "bogus".into(),
            cues: bogus_cues,
        };
        let shifted = SyncCandidate {
            id: "true-track".into(),
            cues: shifted_cues(&true_cues, 4.35),
        };
        let result = align_candidates(&vad, 0.0, &[bogus, shifted], 10.0).expect("confident match");
        assert_eq!(result.track_id, "true-track");
        assert!((result.offset_seconds - 4.35).abs() <= 0.08);
        assert!(result.confidence > 0.4);
    }

    #[test]
    fn silence_and_uniform_noise_do_not_align() {
        let cues = true_dialogue_cues();
        let candidate = SyncCandidate {
            id: "candidate".into(),
            cues: shifted_cues(&cues, 2.0),
        };

        let silence = vec![0i16; SAMPLE_RATE as usize * 12];
        let silence_vad = detect_speech_activity(&silence);
        assert!(silence_vad.iter().all(|value| *value == 0.0));
        assert!(
            align_candidates(&silence_vad, 0.0, std::slice::from_ref(&candidate), 10.0).is_none()
        );

        // Deterministic full-band uniform noise. It has energy but neither a
        // useful dynamic range nor speech-like tonality, so the VAD collapses
        // to zero instead of inventing a correlation peak.
        let mut state = 0x1234_5678u32;
        let noise: Vec<i16> = (0..SAMPLE_RATE as usize * 12)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((state >> 16) % 1200) as i16 - 600
            })
            .collect();
        let noise_vad = detect_speech_activity(&noise);
        assert!(align_candidates(&noise_vad, 0.0, &[candidate], 10.0).is_none());
    }

    #[test]
    fn non_speech_cues_are_ignored() {
        let cues: Vec<CueSpan> = true_dialogue_cues()
            .into_iter()
            .map(|cue| CueSpan {
                non_speech: true,
                ..cue
            })
            .collect();
        let raster = rasterize_cues(&cues, 0.0, 3000);
        assert!(raster.iter().all(|value| *value == 0.0));
        let pcm = synthesize_formant_speech(&true_dialogue_cues(), 60.0);
        let vad = detect_speech_activity(&pcm);
        let candidate = SyncCandidate {
            id: "music-only".into(),
            cues,
        };
        assert!(align_candidates(&vad, 0.0, &[candidate], 10.0).is_none());
    }
}
