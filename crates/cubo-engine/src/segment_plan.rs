//! The fixed segment layout of a session's VOD playlist.
//!
//! Boundaries are decided once, before conversion starts, from the source's
//! keyframe index. Every remux job — whichever segment it starts at — files
//! its output under the same boundaries, so a segment's URL always names the
//! same stretch of the movie and the player sees one ordinary, full-length
//! video.

/// Preferred segment length. Copy-mode segments can only start on keyframes,
/// so real lengths are "the first keyframe at least this far on".
pub const TARGET_SECONDS: f64 = 6.0;
/// The player shows nothing before it has a whole segment, so the first ones
/// at the position a session opens at are shorter (when the keyframes allow).
/// Otherwise the third segment can span two long GOPs and arrive after
/// the first two have run out on a source just faster than playback.
const OPENING_TARGETS: [f64; 4] = [2.0, 4.0, 4.0, 4.0];
/// Without a keyframe index the grid must be coarse enough that almost every
/// cell contains a keyframe.
pub(crate) const GRID_SECONDS: f64 = 10.0;
/// A final sliver shorter than this merges into the previous segment.
const MIN_TAIL_SECONDS: f64 = 1.0;
/// ffmpeg may report a fragment's decode time slightly before the keyframe's
/// index time (B-frame reordering); it still belongs to that boundary.
pub const BOUNDARY_TOLERANCE: f64 = 0.15;

#[derive(Debug, Clone, PartialEq)]
pub struct SegmentPlan {
    /// Start time of every segment, ascending, `starts[0] == 0`.
    starts: Vec<f64>,
    duration: f64,
    /// True when boundaries come from a real keyframe index.
    exact: bool,
}

fn next_target(opening: &mut std::slice::Iter<f64>) -> f64 {
    opening.next().copied().unwrap_or(TARGET_SECONDS)
}

impl SegmentPlan {
    /// `keyframes` are presentation times from the container index, and
    /// `opening` is where this session starts playing: a segment starts at the
    /// keyframe right before it, so nothing earlier has to be fetched, and the
    /// first segments from there on are short.
    pub fn from_keyframes(keyframes: &[f64], duration: f64, opening: f64) -> Self {
        let usable = || {
            keyframes
                .iter()
                .copied()
                .filter(|keyframe| *keyframe > 0.0 && *keyframe < duration)
        };
        let anchor = usable().take_while(|keyframe| *keyframe <= opening).last().unwrap_or(0.0);
        let mut starts = vec![0.0];
        let mut opening_targets = OPENING_TARGETS.iter();
        let mut target = if anchor > 0.0 { TARGET_SECONDS } else { next_target(&mut opening_targets) };
        for keyframe in usable() {
            let last = starts.last().copied().unwrap_or(0.0);
            if keyframe == anchor && keyframe > last {
                starts.push(keyframe);
                target = next_target(&mut opening_targets);
            } else if keyframe - last >= target {
                starts.push(keyframe);
                if keyframe > anchor {
                    target = next_target(&mut opening_targets);
                }
            }
        }
        Self::finish(starts, duration, true)
    }

    /// Fallback for files without an index: fixed cells. A job that starts
    /// at cell `k` seeks to the keyframe before `k * GRID` and drops what
    /// precedes the cell, so every cell's content starts at its first
    /// keyframe.
    pub fn grid(duration: f64) -> Self {
        let count = (duration / GRID_SECONDS).ceil().max(1.0) as usize;
        let starts = (0..count).map(|index| index as f64 * GRID_SECONDS).collect();
        Self::finish(starts, duration, false)
    }

    fn finish(mut starts: Vec<f64>, duration: f64, exact: bool) -> Self {
        while starts.len() > 1 && duration - starts[starts.len() - 1] < MIN_TAIL_SECONDS {
            starts.pop();
        }
        Self {
            starts,
            duration,
            exact,
        }
    }

    pub fn len(&self) -> usize {
        self.starts.len()
    }

    pub fn duration(&self) -> f64 {
        self.duration
    }

    pub fn is_exact(&self) -> bool {
        self.exact
    }

    pub fn start(&self, index: usize) -> f64 {
        self.starts[index]
    }

    pub fn end(&self, index: usize) -> f64 {
        self.starts.get(index + 1).copied().unwrap_or(self.duration)
    }

    /// Segment containing presentation time `seconds`.
    pub fn index_at(&self, seconds: f64) -> usize {
        match self.starts.partition_point(|start| *start <= seconds) {
            0 => 0,
            after => after - 1,
        }
    }

    /// Segment a remuxed fragment belongs to, from its first decode time.
    pub fn index_for_fragment(&self, decode_seconds: f64) -> usize {
        self.index_at(decode_seconds + BOUNDARY_TOLERANCE)
    }

    /// Whether media decoded up to `decode_seconds` fills segment `index`:
    /// the fragment that follows would belong to the next one. Only a real
    /// keyframe index says where a segment ends.
    pub fn is_filled(&self, index: usize, decode_seconds: f64) -> bool {
        self.exact && index + 1 < self.len() && self.index_for_fragment(decode_seconds) > index
    }

    /// Where ffmpeg's input seek should aim to begin producing `index`.
    /// Slightly past the boundary so an exact keyframe is not rounded to the
    /// previous one; `-noaccurate_seek` then lands on that keyframe.
    pub fn seek_target(&self, index: usize) -> Option<f64> {
        if index == 0 {
            return None;
        }
        let start = self.starts[index];
        Some(if self.exact { start + 0.005 } else { start })
    }

    /// Renders the complete VOD playlist. `query` is appended to every URI
    /// (tokens ride in the query string because players fetch URIs verbatim).
    pub fn playlist(&self, query: &str) -> String {
        let longest = (0..self.len())
            .map(|index| self.end(index) - self.start(index))
            .fold(0.0f64, f64::max);
        let mut out = String::with_capacity(64 + self.len() * 48);
        out.push_str("#EXTM3U\n#EXT-X-VERSION:7\n");
        out.push_str(&format!("#EXT-X-TARGETDURATION:{}\n", longest.ceil().max(1.0) as u64));
        out.push_str("#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-INDEPENDENT-SEGMENTS\n");
        out.push_str(&format!("#EXT-X-MAP:URI=\"init.mp4?{query}\"\n"));
        for index in 0..self.len() {
            let length = self.end(index) - self.start(index);
            out.push_str(&format!("#EXTINF:{length:.6},\n{index}.m4s?{query}\n"));
        }
        out.push_str("#EXT-X-ENDLIST\n");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boundaries_follow_keyframes() {
        let keyframes = [0.0, 3.7, 7.4, 11.1, 14.8, 18.5, 22.2];
        // Opened at the end: ordinary segments all the way there.
        let plan = SegmentPlan::from_keyframes(&keyframes, 24.0, 23.0);
        assert_eq!(plan.starts, vec![0.0, 7.4, 14.8, 22.2]);
        assert_eq!(plan.end(3), 24.0);
        assert_eq!(plan.index_at(7.39), 0);
        assert_eq!(plan.index_at(7.4), 1);
        assert_eq!(plan.index_at(1000.0), 3);
    }

    #[test]
    fn first_segments_where_playback_opens_are_short() {
        let keyframes: Vec<f64> = (0..40).map(f64::from).collect();
        let from_start = SegmentPlan::from_keyframes(&keyframes, 40.0, 0.0);
        assert_eq!(from_start.starts[..6], [0.0, 2.0, 6.0, 10.0, 14.0, 20.0]);

        // Resuming at 0:20.4 starts a segment right there, and the ones after
        // it grow back to full length.
        let resumed = SegmentPlan::from_keyframes(&keyframes, 40.0, 20.4);
        assert_eq!(
            resumed.starts,
            vec![0.0, 6.0, 12.0, 18.0, 20.0, 22.0, 26.0, 30.0, 34.0]
        );
        assert_eq!(resumed.index_at(20.4), 4);

        // Sparse keyframes leave nothing to shorten.
        let sparse = SegmentPlan::from_keyframes(&[0.0, 10.0, 20.0, 30.0], 40.0, 12.0);
        assert_eq!(sparse.starts, vec![0.0, 10.0, 20.0, 30.0]);
    }

    #[test]
    fn opening_does_not_double_the_third_request_on_four_second_keyframes() {
        let points = [
            0.0, 4.213, 6.131, 7.549, 8.425, 9.468, 12.638, 16.808, 21.021, 23.357,
        ];
        let plan = SegmentPlan::from_keyframes(&points, 30.0, 0.0);
        assert_eq!(
            plan.starts[..6],
            [0.0, 4.213, 8.425, 12.638, 16.808, 23.357]
        );
    }

    #[test]
    fn a_segment_is_filled_by_its_last_fragment() {
        let plan = SegmentPlan::from_keyframes(&[0.0, 6.2, 12.4], 20.0, 0.0);
        assert!(!plan.is_filled(0, 3.1));
        // Decode times run slightly ahead of the keyframe's own time.
        assert!(plan.is_filled(0, 6.117));
        // The last segment ends when the file does.
        assert!(!plan.is_filled(2, 20.0));
        assert!(!SegmentPlan::grid(95.0).is_filled(0, 12.0));
    }

    #[test]
    fn fragments_just_before_a_boundary_file_under_it() {
        let plan = SegmentPlan::from_keyframes(&[0.0, 6.2, 12.4], 20.0, 0.0);
        assert_eq!(plan.index_for_fragment(6.117), 1);
        assert_eq!(plan.index_for_fragment(5.0), 0);
    }

    #[test]
    fn tiny_tail_merges() {
        let plan = SegmentPlan::from_keyframes(&[0.0, 6.0, 12.0], 12.5, 0.0);
        assert_eq!(plan.len(), 2);
        assert_eq!(plan.end(1), 12.5);
    }

    #[test]
    fn grid_covers_duration() {
        let plan = SegmentPlan::grid(95.0);
        assert_eq!(plan.len(), 10);
        assert_eq!(plan.end(9), 95.0);
        assert_eq!(plan.seek_target(3), Some(30.0));
    }

    #[test]
    fn playlist_is_complete_vod() {
        let plan = SegmentPlan::from_keyframes(&[0.0, 6.5], 13.0, 0.0);
        let text = plan.playlist("token=t");
        assert!(text.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
        assert!(text.contains("#EXT-X-MAP:URI=\"init.mp4?token=t\""));
        assert!(text.contains("#EXTINF:6.500000,\n0.m4s?token=t"));
        assert!(text.contains("#EXTINF:6.500000,\n1.m4s?token=t"));
        assert!(text.trim_end().ends_with("#EXT-X-ENDLIST"));
        assert!(text.contains("#EXT-X-TARGETDURATION:7"));
    }
}
