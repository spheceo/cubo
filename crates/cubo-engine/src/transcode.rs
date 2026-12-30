//! ffprobe for playback sessions: which codecs a source carries, which audio
//! track to use, how long it runs and its chapters. The tight probe caps keep
//! cold-torrent startup fast; the remux itself lives in `remuxer.rs`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::sync::Mutex;

const PROBE_TIMEOUT: Duration = Duration::from_secs(45);

/// A timeout is the only probe failure worth retrying: the swarm keeps
/// fetching while ffprobe stalls, so the second attempt lands on warm pieces.
enum ProbeError {
    TimedOut,
    Failed(String),
}

/// Codecs the remux path can pass through with `-c:v copy`. HEVC remuxes to
/// fMP4 with an `hvc1` tag; the client only routes HEVC here after detecting
/// decode support, so anything else (AV1, …) is still refused and the client
/// falls to the next source.
const COPYABLE_VIDEO: [&str; 2] = ["h264", "hevc"];
/// Audio codecs browsers decode natively; everything else becomes AAC.
const COPYABLE_AUDIO: [&str; 3] = ["aac", "mp3", "opus"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaProbe {
    pub video_codec: Option<String>,
    /// Interlaced video (broadcast HDTV captures). Browsers on macOS cannot
    /// decode interlaced H.264 at all, so these always re-encode.
    pub interlaced: bool,
    /// Coded height of the video, for sizing a re-encode.
    pub video_height: Option<u32>,
    pub video_fps: Option<f64>,
    /// Codec of the audio stream the remux will actually use.
    pub audio_codec: Option<String>,
    /// Absolute index of the chosen audio stream, for `-map 0:N`. Releases
    /// with several audio tracks often list a dub first, so the remux must
    /// never blindly take `0:a:0`.
    pub audio_stream_index: Option<u32>,
    /// Every audio track in the file, in container order, so a session can
    /// honour the viewer's language choice and report what else is there.
    pub audio_tracks: Vec<AudioTrack>,
    pub duration_seconds: Option<f64>,
    /// ffprobe's container name list, e.g. `matroska,webm` or
    /// `mov,mp4,m4a,3gp,3g2,mj2`.
    pub format_name: Option<String>,
    /// Container chapters — named ones ("Intro", "Credits", "OP"/"ED") give
    /// exact, provider-independent skip windows.
    pub chapters: Vec<Chapter>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioTrack {
    /// Absolute stream index (`-map 0:N`).
    pub index: u32,
    pub codec: Option<String>,
    /// ISO 639-1 code when the tag is recognisable ("ger" → "de"), else the
    /// raw lowercase tag; `None` for untagged or `und` tracks.
    pub language: Option<String>,
    pub default: bool,
    #[serde(default)]
    pub auxiliary: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Chapter {
    pub start_seconds: f64,
    pub end_seconds: f64,
    pub title: String,
}

#[derive(Debug, Clone, Copy)]
pub struct SkipSegment {
    pub start: f64,
    pub end: f64,
}

/// A chapter (or crowd-sourced equivalent) with its section type, for the
/// player's dev timeline overlay.
#[derive(Debug, Clone)]
pub struct SkipSection {
    pub start: f64,
    pub end: f64,
    pub kind: &'static str,
    pub label: String,
}

/// Classifies one chapter title into a section kind. `chapter` is the
/// catch-all for real but generic markers ("Scene 2", "Chapter 4") — the
/// dev overlay still shows them so label coverage is visible at a glance.
fn chapter_kind(title: &str) -> &'static str {
    let title = title.trim().to_ascii_lowercase();
    let tagged = |prefix: &str| {
        title.starts_with(prefix)
            && title[prefix.len()..]
                .chars()
                .all(|ch| ch.is_ascii_digit() || ch.is_whitespace())
    };
    if title.contains("intro")
        || title.contains("opening")
        || tagged("op")
        || title.contains("title sequence")
        || title.contains("main title")
    {
        return "intro";
    }
    if title.contains("recap") || title.contains("previously") || title.contains("last time") {
        return "recap";
    }
    if title.contains("post credit")
        || title.contains("post-credit")
        || title.contains("postcredit")
        || title.contains("mid credit")
        || title.contains("mid-credit")
        || title.contains("after credit")
        || title.contains("stinger")
    {
        return "postcredits";
    }
    if title.contains("credits")
        || title.contains("ending")
        || tagged("ed")
        || title.contains("outro")
        || title.contains("closing")
    {
        return "credits";
    }
    if title.contains("preview")
        || title.contains("next time")
        || title.contains("coming up")
        || title.contains("next on")
    {
        return "preview";
    }
    "chapter"
}

/// Every chapter as a typed section, keeping the container's own labels.
/// Unlike `chapter_skip_segments` there are no position bounds — the dev
/// overlay should show what the file actually declares, mislabeled or not.
pub fn chapter_sections(chapters: &[Chapter]) -> Vec<SkipSection> {
    chapters
        .iter()
        .filter(|chapter| {
            chapter.start_seconds.is_finite()
                && chapter.end_seconds.is_finite()
                && chapter.end_seconds > chapter.start_seconds
        })
        .map(|chapter| SkipSection {
            start: chapter.start_seconds,
            end: chapter.end_seconds,
            kind: chapter_kind(&chapter.title),
            label: chapter.title.clone(),
        })
        .collect()
}

/// Maps named container chapters to skip windows. Returns (intro, credits).
/// Names are release-dependent, so anything unrecognized is ignored and the
/// API fallbacks in the skip-segments endpoint cover the gap. Sanity bounds
/// keep a mislabeled chapter from producing an absurd skip: an intro must sit
/// in the first half, credits must start past the 40% mark.
pub fn chapter_skip_segments(
    chapters: &[Chapter],
    duration_seconds: f64,
) -> (Option<SkipSegment>, Option<SkipSegment>) {
    let mut intro = None;
    let mut credits = None;
    for chapter in chapters {
        if !chapter.start_seconds.is_finite()
            || !chapter.end_seconds.is_finite()
            || chapter.end_seconds <= chapter.start_seconds
        {
            continue;
        }
        // The position bounds guard against a mislabeled mid-file chapter;
        // an unknown duration skips them — a chapter literally named "Intro"
        // is trustworthy on its own.
        match chapter_kind(&chapter.title) {
            "intro"
                if intro.is_none()
                    && (duration_seconds <= 0.0
                        || chapter.start_seconds < duration_seconds * 0.5) =>
            {
                intro = Some(SkipSegment {
                    start: chapter.start_seconds,
                    end: chapter.end_seconds,
                });
            }
            "credits"
                if credits.is_none()
                    && (duration_seconds <= 0.0
                        || chapter.start_seconds > duration_seconds * 0.4) =>
            {
                credits = Some(SkipSegment {
                    start: chapter.start_seconds,
                    end: chapter.end_seconds,
                });
            }
            _ => {}
        }
    }
    (intro, credits)
}

/// How far past a crowd credits start the file's own credits chapter may
/// begin and still be the same credits.
const CREDITS_ALIGN_MAX_SHIFT_SECONDS: f64 = 180.0;
/// A final chapter longer than this is story, not an end-credits roll.
const CREDITS_CHAPTER_MAX_SECONDS: f64 = 300.0;
const CREDITS_CHAPTER_MIN_SECONDS: f64 = 10.0;

/// Crowd databases time credits on someone else's copy of the episode, and
/// some submissions mark the closing scene as the outro (IntroDB starts
/// Wayward Pines' credits 60–100 s before they roll in the Blu-ray rips).
/// Releases put a chapter mark where the credits roll even when they leave
/// it unnamed, so a crowd start that falls mid-chapter shortly before a
/// short final chapter moves to that chapter. Only ever later: ending the
/// episode early skips story, a late prompt costs seconds of credits.
pub fn align_credits_to_chapters(
    credits: SkipSegment,
    chapters: &[Chapter],
    duration_seconds: f64,
) -> Option<SkipSegment> {
    if duration_seconds <= 0.0 || chapters.len() < 2 {
        return None;
    }
    let last = chapters
        .iter()
        .filter(|chapter| {
            chapter.start_seconds.is_finite()
                && chapter.end_seconds.is_finite()
                && chapter.end_seconds > chapter.start_seconds
        })
        .max_by(|a, b| a.start_seconds.total_cmp(&b.start_seconds))?;
    let length = duration_seconds - last.start_seconds;
    let shift = last.start_seconds - credits.start;
    let runs_to_end = last.end_seconds >= duration_seconds - 2.0;
    (runs_to_end
        && (CREDITS_CHAPTER_MIN_SECONDS..=CREDITS_CHAPTER_MAX_SECONDS).contains(&length)
        && shift > 5.0
        && shift <= CREDITS_ALIGN_MAX_SHIFT_SECONDS)
        .then_some(SkipSegment {
            start: last.start_seconds,
            end: f64::MAX,
        })
}

/// How far a crowd intro may sit from the file's own intro chapter and still
/// be the same title sequence.
const INTRO_ALIGN_MAX_SHIFT_SECONDS: f64 = 30.0;
/// How much longer or shorter than the crowd intro that chapter may run.
const INTRO_ALIGN_MAX_LENGTH_DIFF_SECONDS: f64 = 10.0;

/// Crowd intros are timed on someone else's copy too: IntroDB's single
/// Wayward Pines submissions sit 8–17 s early in the Blu-ray rips, where a
/// chapter brackets the title sequence exactly (fades to black at both
/// marks). The chapter nearest the crowd window, about as long and starting
/// within 30 s of it, replaces the crowd timing. Unlike credits this moves
/// either way: a mark that close and that long is the same sequence.
pub fn align_intro_to_chapters(intro: SkipSegment, chapters: &[Chapter]) -> Option<SkipSegment> {
    if !intro.end.is_finite() || intro.end <= intro.start {
        return None;
    }
    let length = intro.end - intro.start;
    let (chapter, miss) = chapters
        .iter()
        .filter(|chapter| {
            chapter.start_seconds.is_finite()
                && chapter.end_seconds.is_finite()
                && chapter.end_seconds > chapter.start_seconds
                && (chapter.start_seconds - intro.start).abs() <= INTRO_ALIGN_MAX_SHIFT_SECONDS
                && ((chapter.end_seconds - chapter.start_seconds) - length).abs()
                    <= INTRO_ALIGN_MAX_LENGTH_DIFF_SECONDS.min(length * 0.3)
        })
        .map(|chapter| {
            let miss = (chapter.start_seconds - intro.start).abs()
                + (chapter.end_seconds - intro.end).abs();
            (chapter, miss)
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))?;
    // Within a second at both ends is the same window already.
    (miss > 1.0).then_some(SkipSegment {
        start: chapter.start_seconds,
        end: chapter.end_seconds,
    })
}

/// ffprobe's `field_order`: `progressive`, `unknown`, or a field order
/// (`tt`, `bb`, `tb`, `bt`) for interlaced video.
fn is_interlaced(field_order: &str) -> bool {
    matches!(field_order, "tt" | "bb" | "tb" | "bt")
}

fn parse_frame_rate(raw: &str) -> Option<f64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let fps = match raw.split_once('/') {
        Some((numerator, denominator)) => {
            let numerator = numerator.trim().parse::<f64>().ok()?;
            let denominator = denominator.trim().parse::<f64>().ok()?;
            numerator / denominator
        }
        None => raw.parse::<f64>().ok()?,
    };
    (fps.is_finite() && (10.0..=240.0).contains(&fps)).then_some(fps)
}

impl MediaProbe {
    pub fn video_copyable(&self) -> bool {
        self.video_codec
            .as_deref()
            .is_some_and(|codec| COPYABLE_VIDEO.contains(&codec))
    }

    pub fn audio_copyable(&self) -> bool {
        match self.audio_codec.as_deref() {
            None => true,
            Some(codec) => COPYABLE_AUDIO.contains(&codec),
        }
    }

    /// True when the chosen audio is the file's first audio track — the one
    /// a browser plays when it opens the file directly.
    pub fn audio_is_first(&self) -> bool {
        self.audio_tracks
            .first()
            .is_none_or(|track| Some(track.index) == self.audio_stream_index)
    }

    /// Choose dialogue in the requested language, then the original, then
    /// the container default. A commentary track never supplants dialogue.
    pub fn with_audio_language(mut self, language: Option<&str>, original: Option<&str>) -> Self {
        let Some(wanted) = language.and_then(audio_tag) else {
            return self;
        };
        let original = original.and_then(audio_tag);
        let track = self.audio_tracks.iter().min_by_key(|track| {
            // Cached probes may still have region or three-letter tags.
            let language = track.language.as_deref().and_then(audio_tag);
            (
                track.auxiliary,
                language.as_deref() != Some(wanted.as_str()),
                original.is_some() && language != original,
                !track.default,
            )
        });
        if let Some(track) = track {
            self.audio_stream_index = Some(track.index);
            self.audio_codec = track.codec.clone();
        }
        self
    }
}

/// ISO 639-1 code for a language tag or name: "ger", "deu", "German" and
/// "de" all give "de". `None` for unknown or undetermined tags.
pub fn language_code(tag: &str) -> Option<&'static str> {
    const CODES: &[(&str, &[&str])] = &[
        ("en", &["en", "eng", "english"]),
        ("de", &["de", "ger", "deu", "german", "deutsch"]),
        ("fr", &["fr", "fre", "fra", "french"]),
        ("es", &["es", "spa", "spanish", "castellano"]),
        ("it", &["it", "ita", "italian"]),
        ("pt", &["pt", "por", "portuguese"]),
        ("ru", &["ru", "rus", "russian"]),
        ("uk", &["uk", "ukr", "ukrainian"]),
        ("pl", &["pl", "pol", "polish"]),
        ("nl", &["nl", "dut", "nld", "dutch"]),
        ("sv", &["sv", "swe", "swedish"]),
        ("da", &["da", "dan", "danish"]),
        ("no", &["no", "nb", "nn", "nor", "nob", "nno", "norwegian"]),
        ("fi", &["fi", "fin", "finnish"]),
        ("is", &["is", "ice", "isl", "icelandic"]),
        ("cs", &["cs", "cze", "ces", "czech"]),
        ("hu", &["hu", "hun", "hungarian"]),
        ("ro", &["ro", "rum", "ron", "romanian"]),
        ("el", &["el", "gre", "ell", "greek"]),
        ("tr", &["tr", "tur", "turkish"]),
        ("he", &["he", "heb", "hebrew"]),
        ("ar", &["ar", "ara", "arabic"]),
        ("fa", &["fa", "per", "fas", "persian"]),
        ("hi", &["hi", "hin", "hindi"]),
        ("ta", &["ta", "tam", "tamil"]),
        ("te", &["te", "tel", "telugu"]),
        ("ml", &["ml", "mal", "malayalam"]),
        ("th", &["th", "tha", "thai"]),
        ("vi", &["vi", "vie", "vietnamese"]),
        ("id", &["id", "ind", "indonesian"]),
        ("ms", &["ms", "may", "msa", "malay"]),
        ("tl", &["tl", "tgl", "fil", "tagalog", "filipino"]),
        ("ja", &["ja", "jpn", "jap", "japanese"]),
        ("ko", &["ko", "kor", "korean"]),
        ("zh", &["zh", "chi", "zho", "cn", "chinese", "mandarin", "cmn"]),
    ];
    let tag = tag.trim().split(['-', '_']).next()?.to_ascii_lowercase();
    CODES
        .iter()
        .find(|(_, names)| names.contains(&tag.as_str()))
        .map(|(code, _)| *code)
}

fn audio_tag(tag: &str) -> Option<String> {
    if let Some(code) = language_code(tag) {
        return Some(code.to_owned());
    }
    // Support exact matches for languages outside the alias table.
    let primary = tag.trim().split(['-', '_']).next()?.to_ascii_lowercase();
    ((2..=3).contains(&primary.len())
        && primary.bytes().all(|b| b.is_ascii_alphabetic())
        && !matches!(primary.as_str(), "und" | "mul" | "zxx"))
    .then_some(primary)
}

fn track_language(stream: &FfprobeStream) -> Option<String> {
    stream.tags.language.as_deref().and_then(audio_tag).or_else(|| {
        // Some muxers leave the tag undetermined and name the audio track
        // "Japanese [Original]" or "English (Dub)". Only trust a leading
        // language name/code, never a mention in the middle of a sentence.
        let title = stream.tags.title.as_deref()?.trim();
        let first = title.split([' ', '(', '[', '.', ':']).next()?;
        language_code(first).map(str::to_owned)
    })
}

fn audio_tracks(streams: &[FfprobeStream]) -> Vec<AudioTrack> {
    streams
        .iter()
        .filter(|stream| stream.codec_type.as_deref() == Some("audio"))
        .filter_map(|stream| {
            Some(AudioTrack {
                index: stream.index?,
                codec: stream.codec_name.clone(),
                language: track_language(stream),
                default: stream.disposition.default == Some(1),
                auxiliary: auxiliary_audio(stream),
            })
        })
        .collect()
}

#[derive(Deserialize)]
struct FfprobeOutput {
    #[serde(default)]
    streams: Vec<FfprobeStream>,
    #[serde(default)]
    format: FfprobeFormat,
    #[serde(default)]
    chapters: Vec<FfprobeChapter>,
}

#[derive(Deserialize)]
struct FfprobeChapter {
    start_time: Option<String>,
    end_time: Option<String>,
    #[serde(default)]
    tags: FfprobeChapterTags,
}

#[derive(Default, Deserialize)]
struct FfprobeChapterTags {
    title: Option<String>,
}

#[derive(Default, Deserialize)]
struct FfprobeFormat {
    duration: Option<String>,
    format_name: Option<String>,
}

#[derive(Deserialize)]
struct FfprobeStream {
    index: Option<u32>,
    codec_type: Option<String>,
    codec_name: Option<String>,
    field_order: Option<String>,
    height: Option<u32>,
    avg_frame_rate: Option<String>,
    r_frame_rate: Option<String>,
    #[serde(default)]
    tags: FfprobeTags,
    #[serde(default)]
    disposition: FfprobeDisposition,
}

#[derive(Default, Deserialize)]
struct FfprobeTags {
    language: Option<String>,
    title: Option<String>,
}

#[derive(Default, Deserialize)]
struct FfprobeDisposition {
    default: Option<u8>,
    comment: Option<u8>,
    visual_impaired: Option<u8>,
}

fn auxiliary_audio(stream: &FfprobeStream) -> bool {
    stream.disposition.comment == Some(1)
        || stream.disposition.visual_impaired == Some(1)
        || stream.tags.title.as_ref().is_some_and(|title| {
            let title = title.to_ascii_lowercase().replace(['.', '_', '-'], " ");
            title.contains("commentary")
                || title.contains("audio description")
                || title.contains("audio described")
                || title.contains("described audio")
                || title.contains("descriptive audio")
                || title.contains("visually impaired")
                || title
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|word| word == "ad")
        })
}

/// Prefer normal dialogue, then English and the container default.
fn pick_audio_stream(streams: &[FfprobeStream]) -> Option<&FfprobeStream> {
    streams
        .iter()
        .filter(|s| s.codec_type.as_deref() == Some("audio"))
        .min_by_key(|stream| {
            let english = track_language(stream).as_deref() == Some("en");
            (
                auxiliary_audio(stream),
                !english,
                stream.disposition.default != Some(1),
            )
        })
}

/// Finds ffmpeg/ffprobe and probes sources. Probe results are kept per
/// `torrent:file` for the skip-segments endpoint (chapters).
pub struct TranscodeManager {
    ffmpeg: Option<PathBuf>,
    ffprobe: Option<PathBuf>,
    probes: Mutex<HashMap<String, MediaProbe>>,
}

impl Default for TranscodeManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TranscodeManager {
    pub fn new() -> Self {
        Self {
            ffmpeg: find_tool("ffmpeg"),
            ffprobe: find_tool("ffprobe"),
            probes: Mutex::new(HashMap::new()),
        }
    }

    pub fn ffmpeg_path(&self) -> Option<&Path> {
        self.ffmpeg.as_deref()
    }

    pub fn available(&self) -> bool {
        self.ffmpeg.is_some() && self.ffprobe.is_some()
    }

    pub async fn probe(&self, input_url: &str) -> Result<MediaProbe, String> {
        let ffprobe = self.ffprobe.as_ref().ok_or("ffprobe is not available")?;
        let fast = self.probe_with_caps(ffprobe, input_url, "2M", "1M", Duration::from_secs(15)).await;
        let incomplete = fast
            .as_ref()
            .is_ok_and(|probe| probe.video_codec.is_none() || probe.duration_seconds.is_none());
        let result = if fast.is_err() || incomplete {
            tracing::info!(target: "probe", incomplete, "tight source probe did not finish; using full probe caps");
            self.probe_with_caps(ffprobe, input_url, "10M", "5M", PROBE_TIMEOUT).await
        } else {
            fast
        };
        result.map_err(|error| match error {
            ProbeError::TimedOut => "probing the source timed out".to_string(),
            ProbeError::Failed(error) => error,
        })
    }

    async fn probe_with_caps(
        &self,
        ffprobe: &Path,
        input_url: &str,
        analyze_duration: &str,
        probe_size: &str,
        timeout: Duration,
    ) -> Result<MediaProbe, ProbeError> {
        let output = tokio::time::timeout(
            timeout,
            Command::new(ffprobe)
                .args([
                    "-v",
                    "error",
                    "-print_format",
                    "json",
                    "-show_streams",
                    "-show_format",
                    "-show_chapters",
                    // Stream info for MKV lives in the header; a 20M budget
                    // made cold starts wait on megabytes of torrent data that
                    // add nothing. These caps bound the worst case tightly.
                    "-analyzeduration",
                    analyze_duration,
                    "-probesize",
                    probe_size,
                ])
                .arg(input_url)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| ProbeError::TimedOut)?
        .map_err(|error| ProbeError::Failed(format!("could not run ffprobe: {error}")))?;

        if !output.status.success() {
            return Err(ProbeError::Failed("ffprobe could not read the source".into()));
        }
        let parsed: FfprobeOutput = serde_json::from_slice(&output.stdout).map_err(|error| {
            ProbeError::Failed(format!("unexpected ffprobe output: {error}"))
        })?;

        let video = parsed
            .streams
            .iter()
            .find(|stream| stream.codec_type.as_deref() == Some("video"));
        let video_codec = video.and_then(|stream| stream.codec_name.clone());
        let interlaced = video
            .and_then(|stream| stream.field_order.as_deref())
            .is_some_and(is_interlaced);
        let video_fps = video
            .and_then(|stream| stream.avg_frame_rate.as_deref().and_then(parse_frame_rate))
            .or_else(|| video.and_then(|stream| stream.r_frame_rate.as_deref().and_then(parse_frame_rate)));
        let audio = pick_audio_stream(&parsed.streams);
        let duration_seconds = parsed
            .format
            .duration
            .as_deref()
            .and_then(|duration| duration.parse::<f64>().ok())
            .filter(|duration| duration.is_finite() && *duration > 0.0);
        tracing::info!(
            target: "probe",
            video_codec = video_codec.as_deref().unwrap_or("-"),
            interlaced,
            audio_codec = audio.and_then(|stream| stream.codec_name.clone()).as_deref().unwrap_or("-"),
            audio_stream_index = audio.and_then(|stream| stream.index).unwrap_or(u32::MAX),
            duration_seconds = duration_seconds.unwrap_or(0.0),
            "source probe complete"
        );
        let chapters = parsed
            .chapters
            .iter()
            .filter_map(|chapter| {
                Some(Chapter {
                    start_seconds: chapter.start_time.as_deref()?.parse().ok()?,
                    end_seconds: chapter.end_time.as_deref()?.parse().ok()?,
                    title: chapter.tags.title.clone().unwrap_or_default(),
                })
            })
            .collect();
        Ok(MediaProbe {
            video_codec,
            interlaced,
            video_height: video.and_then(|stream| stream.height),
            video_fps,
            audio_codec: audio.and_then(|stream| stream.codec_name.clone()),
            audio_stream_index: audio.and_then(|stream| stream.index),
            audio_tracks: audio_tracks(&parsed.streams),
            duration_seconds,
            format_name: parsed.format.format_name.clone(),
            chapters,
        })
    }

    /// A probe some session already ran for `key` (`torrent:file`).
    pub async fn cached_probe(&self, key: &str) -> Option<MediaProbe> {
        self.probes.lock().await.get(key).cloned()
    }

    /// Stores a probe for later skip-segment lookups.
    pub async fn remember_probe(&self, key: &str, probe: MediaProbe) {
        let mut probes = self.probes.lock().await;
        // A handful of entries covers previews plus the active title.
        if probes.len() >= 16 {
            probes.clear();
        }
        probes.insert(key.to_owned(), probe);
    }

    /// Forgets every probe (cache clear).
    pub async fn clear_cache(&self) {
        self.probes.lock().await.clear();
    }
}

/// Locates a bundled or system ffmpeg tool. The directory next to the CLI
/// executable is checked first so a release sidecar wins over system installs.
pub(crate) fn find_tool(name: &str) -> Option<PathBuf> {
    let file_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    };

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(&file_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
        candidates.push(Path::new(dir).join(&file_name));
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            candidates.push(dir.join(&file_name));
        }
    }
    candidates.into_iter().find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    mod frame_rate {
        use super::super::parse_frame_rate;

        #[test]
        fn parses_fractional_and_plain_frame_rates() {
            let fps = parse_frame_rate("24000/1001").expect("23.976 fps");
            assert!((fps - 23.976023976).abs() < 1e-6, "{fps}");
            assert_eq!(parse_frame_rate("25/1"), Some(25.0));
            assert_eq!(parse_frame_rate("24/1"), Some(24.0));
            assert_eq!(parse_frame_rate("23.976"), Some(23.976));
        }

        #[test]
        fn rejects_zero_out_of_range_and_invalid_rates() {
            assert_eq!(parse_frame_rate("0/0"), None);
            assert_eq!(parse_frame_rate("1000/1"), None);
            for raw in ["", "abc", "24/0", "9/1", "241/1", "24/1/2", "-24/1"] {
                assert_eq!(parse_frame_rate(raw), None, "{raw}");
            }
        }
    }

    mod audio_language {
        use super::super::{language_code, AudioTrack, MediaProbe};

        fn track(index: u32, codec: &str, language: Option<&str>, default: bool) -> AudioTrack {
            AudioTrack {
                index,
                codec: Some(codec.into()),
                language: language.map(str::to_owned),
                default,
                auxiliary: false,
            }
        }

        #[test]
        fn commentary_and_descriptions_lose_to_dialogue() {
            use super::super::{audio_tracks, pick_audio_stream, FfprobeStream};
            let streams: Vec<FfprobeStream> = serde_json::from_str(r#"[
                {"index":1,"codec_type":"audio","tags":{"language":"eng","title":"Director Commentary"},"disposition":{"default":1}},
                {"index":2,"codec_type":"audio","tags":{"language":"eng"},"disposition":{"visual_impaired":1}},
                {"index":3,"codec_type":"audio","tags":{"language":"eng"}}
            ]"#).unwrap();
            assert_eq!(pick_audio_stream(&streams).unwrap().index, Some(3));
            let mut probe = dual();
            probe.audio_tracks = audio_tracks(&streams);
            assert_eq!(
                probe.with_audio_language(Some("en"), None).audio_stream_index,
                Some(3)
            );
        }

        #[test]
        fn missing_dub_prefers_original_dialogue_over_commentary_and_a_third_language() {
            use super::super::{audio_tracks, FfprobeStream};
            let streams: Vec<FfprobeStream> = serde_json::from_str(r#"[
                {"index":1,"codec_type":"audio","tags":{"language":"ita"},"disposition":{"default":1}},
                {"index":2,"codec_type":"audio","tags":{"language":"eng","title":"English [AD]"}},
                {"index":3,"codec_type":"audio","tags":{"language":"en-GB","title":"Director Commentary"}},
                {"index":4,"codec_type":"audio","tags":{"language":"und","title":"Japanese [Original]"}}
            ]"#).unwrap();
            let mut probe = dual();
            probe.audio_tracks = audio_tracks(&streams);
            assert_eq!(probe.audio_tracks[3].language.as_deref(), Some("ja"));
            let original = probe.clone().with_audio_language(Some("en"), Some("ja"));
            assert_eq!(original.audio_stream_index, Some(4));
            let default = probe.with_audio_language(Some("en"), None);
            assert_eq!(default.audio_stream_index, Some(1));
        }

        #[test]
        fn regional_and_unlisted_language_tags_select_real_dialogue() {
            let mut probe = dual();
            probe.audio_tracks[0].language = Some("bn".into());
            probe.audio_tracks[1].language = Some("eng_US".into());
            let original = probe.clone().with_audio_language(Some("bn-BD"), None);
            assert_eq!(original.audio_stream_index, Some(1));
            let dub = probe.with_audio_language(Some("en"), None);
            assert_eq!(dub.audio_stream_index, Some(2));
        }

        /// Dark's KONTRAST dual release: German original first, English dub
        /// second. The probe's own pick is the English track.
        fn dual() -> MediaProbe {
            MediaProbe {
                video_codec: Some("hevc".into()),
                interlaced: false,
                video_height: Some(1080),
                video_fps: Some(23.976),
                audio_codec: Some("aac".into()),
                audio_stream_index: Some(2),
                audio_tracks: vec![
                    track(1, "eac3", Some("de"), true),
                    track(2, "aac", Some("en"), false),
                ],
                duration_seconds: Some(3000.0),
                format_name: Some("matroska,webm".into()),
                chapters: vec![],
            }
        }

        #[test]
        fn tags_and_names_normalise_to_iso_639_1() {
            assert_eq!(language_code("ger"), Some("de"));
            assert_eq!(language_code("DEU"), Some("de"));
            assert_eq!(language_code("de"), Some("de"));
            assert_eq!(language_code("English"), Some("en"));
            assert_eq!(language_code("und"), None);
        }

        #[test]
        fn original_choice_picks_the_original_track() {
            let probe = dual().with_audio_language(Some("de"), None);
            assert_eq!(probe.audio_stream_index, Some(1));
            assert_eq!(probe.audio_codec.as_deref(), Some("eac3"));
            assert!(probe.audio_is_first());
        }

        #[test]
        fn english_choice_picks_the_dub() {
            let probe = dual().with_audio_language(Some("en"), None);
            assert_eq!(probe.audio_stream_index, Some(2));
            assert_eq!(probe.audio_codec.as_deref(), Some("aac"));
            assert!(!probe.audio_is_first());
        }

        #[test]
        fn missing_language_falls_back_to_the_default_track() {
            let probe = dual().with_audio_language(Some("fr"), None);
            assert_eq!(probe.audio_stream_index, Some(1));
        }

        #[test]
        fn no_choice_keeps_the_probe_pick() {
            assert_eq!(dual().with_audio_language(None, None).audio_stream_index, Some(2));
        }
    }

    mod credits_alignment {
        use super::super::{align_credits_to_chapters, Chapter, SkipSegment};

        fn chapter(start: f64, end: f64) -> Chapter {
            Chapter {
                start_seconds: start,
                end_seconds: end,
                title: "Chapter".to_owned(),
            }
        }

        fn crowd(start: f64, end: f64) -> SkipSegment {
            SkipSegment { start, end }
        }

        /// Wayward Pines S01E04 (Panda Blu-ray rip): IntroDB says the
        /// outro runs 2509–2602; the credits roll at chapter 10, 2605.35.
        fn wayward_pines_e04() -> Vec<Chapter> {
            vec![
                chapter(0.0, 64.856),
                chapter(64.856, 308.934),
                chapter(308.934, 353.979),
                chapter(1726.141, 2110.9),
                chapter(2110.9, 2605.353),
                chapter(2605.353, 2642.452),
            ]
        }

        #[test]
        fn crowd_credits_move_to_the_final_chapter() {
            let aligned = align_credits_to_chapters(crowd(2509.0, 2602.31), &wayward_pines_e04(), 2642.452)
                .expect("aligned");
            assert_eq!(aligned.start, 2605.353);
            assert_eq!(aligned.end, f64::MAX);
        }

        #[test]
        fn a_crowd_end_matching_the_file_does_not_block_the_move() {
            // S01E06 Panda: IntroDB's 2463–2600.6 matches the file's length
            // yet starts 100 s before the credits chapter.
            let chapters = [
                chapter(1884.508, 2207.455),
                chapter(2207.455, 2563.394),
                chapter(2563.394, 2600.489),
            ];
            let aligned = align_credits_to_chapters(crowd(2463.22, 2600.62), &chapters, 2600.489)
                .expect("aligned");
            assert_eq!(aligned.start, 2563.394);
        }

        #[test]
        fn crowd_credits_inside_the_final_chapter_stay() {
            assert!(align_credits_to_chapters(crowd(2610.0, f64::MAX), &wayward_pines_e04(), 2642.452).is_none());
            // Within a few seconds of the mark is the same start.
            assert!(align_credits_to_chapters(crowd(2602.0, f64::MAX), &wayward_pines_e04(), 2642.452).is_none());
        }

        #[test]
        fn a_long_final_chapter_is_story_not_credits() {
            let chapters = [chapter(0.0, 2000.0), chapter(2000.0, 2600.0)];
            assert!(align_credits_to_chapters(crowd(1900.0, f64::MAX), &chapters, 2600.0).is_none());
        }

        #[test]
        fn a_far_later_chapter_is_not_the_same_credits() {
            assert!(align_credits_to_chapters(crowd(2300.0, f64::MAX), &wayward_pines_e04(), 2642.452).is_none());
        }

        #[test]
        fn files_without_chapters_keep_crowd_timing() {
            assert!(align_credits_to_chapters(crowd(2509.0, f64::MAX), &[], 2642.452).is_none());
            assert!(align_credits_to_chapters(crowd(2509.0, f64::MAX), &[chapter(0.0, 2642.452)], 2642.452).is_none());
        }

        #[test]
        fn a_final_chapter_short_of_the_end_is_not_trusted() {
            let chapters = [chapter(0.0, 2605.0), chapter(2605.0, 2620.0)];
            assert!(align_credits_to_chapters(crowd(2509.0, f64::MAX), &chapters, 2642.0).is_none());
        }
    }

    mod intro_alignment {
        use super::super::{align_intro_to_chapters, Chapter, SkipSegment};

        fn chapter(start: f64, end: f64) -> Chapter {
            Chapter {
                start_seconds: start,
                end_seconds: end,
                title: "Chapter".to_owned(),
            }
        }

        fn crowd(start: f64, end: f64) -> SkipSegment {
            SkipSegment { start, end }
        }

        /// Wayward Pines S01E07 (Panda Blu-ray rip): the title sequence fades
        /// in at 304.3 and out at 349.6, chapter 3; IntroDB says 287.68–327.8.
        fn wayward_pines_e07() -> Vec<Chapter> {
            vec![
                chapter(0.0, 59.476),
                chapter(59.476, 304.304),
                chapter(304.304, 349.558),
                chapter(349.558, 1094.093),
            ]
        }

        #[test]
        fn a_crowd_intro_moves_to_the_title_sequence_chapter() {
            let aligned = align_intro_to_chapters(crowd(287.68, 327.8), &wayward_pines_e07()).expect("aligned");
            assert_eq!((aligned.start, aligned.end), (304.304, 349.558));
            // S01E06: IntroDB starts 4 s late; the chapter is earlier.
            let chapters = [chapter(77.703, 163.163), chapter(163.163, 208.25), chapter(208.25, 815.148)];
            let aligned = align_intro_to_chapters(crowd(167.43, 209.91), &chapters).expect("aligned");
            assert_eq!((aligned.start, aligned.end), (163.163, 208.25));
        }

        #[test]
        fn a_matching_crowd_intro_stays() {
            assert!(align_intro_to_chapters(crowd(304.0, 349.9), &wayward_pines_e07()).is_none());
        }

        #[test]
        fn a_chapter_of_another_length_is_not_the_intro() {
            // A 245 s story chapter starting near the crowd intro.
            let chapters = [chapter(0.0, 59.476), chapter(59.476, 304.304)];
            assert!(align_intro_to_chapters(crowd(70.0, 110.0), &chapters).is_none());
        }

        #[test]
        fn a_far_chapter_is_not_the_same_intro() {
            assert!(align_intro_to_chapters(crowd(250.0, 295.0), &wayward_pines_e07()).is_none());
        }

        #[test]
        fn files_without_chapters_or_an_open_ended_intro_keep_crowd_timing() {
            assert!(align_intro_to_chapters(crowd(287.68, 327.8), &[]).is_none());
            assert!(align_intro_to_chapters(crowd(287.68, f64::MAX), &wayward_pines_e07()).is_none());
        }
    }

    mod chapters {
        use super::super::{chapter_skip_segments, Chapter};

        fn chapter(start: f64, end: f64, title: &str) -> Chapter {
            Chapter {
                start_seconds: start,
                end_seconds: end,
                title: title.to_owned(),
            }
        }

        #[test]
        fn named_intro_and_credits_are_picked() {
            // Silo S03E05's real chapter layout.
            let chapters = [
                chapter(0.0, 250.333, "Scene 1"),
                chapter(250.333, 348.125, "Intro"),
                chapter(348.125, 3092.0, "Scene 2"),
                chapter(3092.0, 3153.76, "Credits"),
            ];
            let (intro, credits) = chapter_skip_segments(&chapters, 3153.76);
            let intro = intro.expect("intro");
            assert_eq!(intro.start, 250.333);
            assert_eq!(intro.end, 348.125);
            let credits = credits.expect("credits");
            assert_eq!(credits.start, 3092.0);
            assert_eq!(credits.end, 3153.76);
        }

        #[test]
        fn generic_chapter_names_are_ignored() {
            let chapters = [
                chapter(0.0, 300.0, "Chapter 1"),
                chapter(300.0, 600.0, "Scene 2"),
                chapter(600.0, 900.0, "Chapter 3"),
            ];
            let (intro, credits) = chapter_skip_segments(&chapters, 900.0);
            assert!(intro.is_none());
            assert!(credits.is_none());
        }

        #[test]
        fn anime_op_ed_labels_match() {
            let chapters = [
                chapter(0.0, 90.0, "Prologue"),
                chapter(90.0, 180.0, "OP"),
                chapter(180.0, 1300.0, "Part A"),
                chapter(1300.0, 1390.0, "ED 2"),
            ];
            let (intro, credits) = chapter_skip_segments(&chapters, 1400.0);
            assert_eq!(intro.map(|s| (s.start, s.end)), Some((90.0, 180.0)));
            assert_eq!(credits.map(|s| (s.start, s.end)), Some((1300.0, 1390.0)));
        }

        #[test]
        fn opening_title_sequence_and_closing_match() {
            let chapters = [
                chapter(10.0, 100.0, "Opening Titles"),
                chapter(800.0, 900.0, "Closing"),
            ];
            let (intro, credits) = chapter_skip_segments(&chapters, 900.0);
            assert!(intro.is_some());
            assert!(credits.is_some());
        }

        #[test]
        fn intro_past_the_halfway_mark_is_rejected() {
            // A chapter named "Intro" two thirds in is a mislabel, not an
            // actual title sequence.
            let chapters = [chapter(700.0, 800.0, "Intro")];
            let (intro, _) = chapter_skip_segments(&chapters, 900.0);
            assert!(intro.is_none());
        }

        #[test]
        fn credits_too_early_are_rejected() {
            let chapters = [chapter(100.0, 200.0, "Credits")];
            let (_, credits) = chapter_skip_segments(&chapters, 900.0);
            assert!(credits.is_none());
        }

        #[test]
        fn invalid_ranges_and_values_are_skipped() {
            let chapters = [
                chapter(200.0, 100.0, "Intro"), // reversed
                chapter(f64::NAN, 300.0, "Opening"),
                chapter(50.0, f64::INFINITY, "Intro"),
                chapter(10.0, 90.0, "Intro"),
            ];
            let (intro, _) = chapter_skip_segments(&chapters, 900.0);
            assert_eq!(intro.map(|s| (s.start, s.end)), Some((10.0, 90.0)));
        }

        #[test]
        fn unknown_duration_still_matches_named_chapters() {
            let chapters = [
                chapter(250.0, 348.0, "Intro"),
                chapter(3000.0, 3100.0, "Credits"),
            ];
            let (intro, credits) = chapter_skip_segments(&chapters, 0.0);
            assert!(intro.is_some());
            assert!(credits.is_some());
        }

        #[test]
        fn first_named_match_wins() {
            let chapters = [
                chapter(10.0, 60.0, "Intro"),
                chapter(70.0, 120.0, "Opening"),
            ];
            let (intro, _) = chapter_skip_segments(&chapters, 900.0);
            assert_eq!(intro.map(|s| (s.start, s.end)), Some((10.0, 60.0)));
        }
    }

    #[cfg(unix)]
    mod subprocess {
        use super::super::*;
        use std::os::unix::fs::PermissionsExt;

        struct Fixture(PathBuf);

        impl Fixture {
            fn new() -> Self {
                let dir = std::env::temp_dir().join(format!("cubo-probe-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&dir).unwrap();
                Self(dir)
            }

            fn script(&self, name: &str, body: &str) -> PathBuf {
                let path = self.0.join(name);
                std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
                path
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        async fn assert_process_exits(pid_file: &Path) {
            let pid: i32 = std::fs::read_to_string(pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                // Signal zero checks existence without sending a signal.
                while unsafe { libc::kill(pid, 0) } == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("cancelled ffprobe was left running");
        }

        #[tokio::test]
        async fn cancelling_source_probe_kills_the_subprocess() {
            let fixture = Fixture::new();
            let mut manager = TranscodeManager::new();
            manager.ffprobe = Some(fixture.script(
                "ffprobe",
                r#"for input do :; done
printf '%s' "$$" > "$input"
exec sleep 30"#,
            ));
            let pid_file = fixture.0.join("pid");
            assert!(tokio::time::timeout(
                Duration::from_secs(2),
                manager.probe(pid_file.to_str().unwrap()),
            )
            .await
            .is_err());
            assert_process_exits(&pid_file).await;
        }

        #[tokio::test]
        async fn incomplete_tight_probe_falls_back_to_full_caps() {
            let fixture = Fixture::new();
            let mut manager = TranscodeManager::new();
            manager.ffprobe = Some(fixture.script(
                "ffprobe",
                r#"for input do :; done
probesize=
while [ "$#" -gt 0 ]; do
  if [ "$1" = "-probesize" ]; then
    probesize=$2
    shift
  fi
  shift
done
printf '%s\n' "$probesize" >> "$input"
if [ "$probesize" = "1M" ]; then
  cat <<'JSON'
{"streams":[],"format":{}}
JSON
else
  cat <<'JSON'
{"streams":[{"codec_type":"video","codec_name":"h264"}],"format":{"duration":"2.0"}}
JSON
fi"#,
            ));
            let log = fixture.0.join("caps");
            let probe = manager.probe(log.to_str().unwrap()).await.unwrap();
            assert_eq!(probe.video_codec.as_deref(), Some("h264"));
            let caps = std::fs::read_to_string(log).unwrap();
            assert_eq!(caps.lines().collect::<Vec<_>>(), ["1M", "5M"]);
        }

        #[tokio::test]
        async fn source_probe_reads_named_chapters() {
            let fixture = Fixture::new();
            let mut manager = TranscodeManager::new();
            manager.ffprobe = Some(fixture.script(
                "ffprobe",
                r#"cat <<'JSON'
{"streams":[{"codec_type":"video","codec_name":"h264"},{"codec_type":"audio","codec_name":"aac","index":1}],
 "format":{"duration":"3153.760"},
 "chapters":[
   {"start_time":"0","end_time":"250.333","tags":{"title":"Scene 1"}},
   {"start_time":"250.333","end_time":"348.125","tags":{"title":"Intro"}},
   {"start_time":"348.125","end_time":"3092.0","tags":{"title":"Scene 2"}},
   {"start_time":"3092.0","end_time":"3153.760","tags":{"title":"Credits"}},
   {"start_time":"not-a-number","end_time":"1","tags":{"title":"Broken"}}
 ]}
JSON"#,
            ));
            let probe = manager.probe("unused").await.unwrap();
            assert_eq!(probe.duration_seconds, Some(3153.76));
            assert_eq!(probe.chapters.len(), 4);
            assert_eq!(probe.chapters[1].title, "Intro");
            assert_eq!(probe.chapters[1].start_seconds, 250.333);
            let (intro, credits) = super::super::chapter_skip_segments(
                &probe.chapters,
                probe.duration_seconds.unwrap(),
            );
            assert_eq!(intro.map(|s| (s.start, s.end)), Some((250.333, 348.125)));
            assert_eq!(credits.map(|s| (s.start, s.end)), Some((3092.0, 3153.76)));
        }

        #[tokio::test]
        async fn source_probe_lists_audio_tracks_and_honours_the_choice() {
            // ffprobe's output for a German-first, English-second MKV.
            let fixture = Fixture::new();
            let mut manager = TranscodeManager::new();
            manager.ffprobe = Some(fixture.script(
                "ffprobe",
                r#"cat <<'JSON'
{"streams":[
  {"index":0,"codec_type":"video","codec_name":"h264","avg_frame_rate":"0/0","r_frame_rate":"25/1","tags":{},"disposition":{"default":0}},
  {"index":1,"codec_type":"audio","codec_name":"eac3","tags":{"language":"ger"},"disposition":{"default":1}},
  {"index":2,"codec_type":"audio","codec_name":"aac","tags":{"language":"eng"},"disposition":{"default":0}}
 ],
 "format":{"duration":"2.0"}}
JSON"#,
            ));
            let probe = manager.probe("unused").await.unwrap();
            assert_eq!(probe.video_fps, Some(25.0));
            let languages: Vec<_> = probe.audio_tracks.iter().map(|track| track.language.as_deref()).collect();
            assert_eq!(languages, [Some("de"), Some("en")]);
            // Without a choice the English-first default stands.
            assert_eq!(probe.audio_stream_index, Some(2));
            let original = probe.clone().with_audio_language(Some("de"), None);
            assert_eq!((original.audio_stream_index, original.audio_codec.as_deref()), (Some(1), Some("eac3")));
            assert!(!original.audio_copyable());
        }

    }
}
