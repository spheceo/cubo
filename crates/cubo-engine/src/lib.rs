//! Cubo Core: the torrent engine, HTTP bridge, and ffmpeg remux pipeline.
//! The `cubo` CLI exposes the /v1 API the web app talks to.

pub mod cache;
pub mod catalog;
mod catalog_cache;
pub mod engine;
pub mod fmp4;
pub mod logging;
pub mod mkv_index;
pub mod mp4_index;
pub mod pairing;
pub mod paths;
pub mod preview;
pub mod remuxer;
pub mod segment_plan;
pub mod session;
mod source_memory;
#[cfg(test)]
mod soak_tests;
#[cfg(test)]
mod source_race_bench;
#[cfg(test)]
mod startup_bench;
pub mod store;
pub mod subtitle_sync;
pub mod system;
#[cfg(test)]
mod test_support;
pub mod transcode;
mod trim;
pub mod update;
pub mod web_static;

#[cfg(unix)]
/// macOS launches apps with a soft limit of ~256 open file descriptors.
/// A torrent engine plus HTTP bridge plus ffmpeg blows through that in
/// minutes, after which everything degrades semi-randomly: rqbit's internal
/// API refuses connections (playback 502s), streams stall, and even
/// directory scans fail with "too many open files". Raise the soft limit to
/// the allowed maximum before anything else starts.
pub fn raise_file_descriptor_limit() {
    unsafe {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
            // macOS caps per-process descriptors at OPEN_MAX (10240) even
            // when rlim_max reports infinity.
            let target = std::cmp::min(10_240, limit.rlim_max);
            if limit.rlim_cur < target {
                limit.rlim_cur = target;
                if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                    eprintln!("Cubo could not raise the open-file limit");
                }
            }
        }
    }
}

#[cfg(not(unix))]
pub fn raise_file_descriptor_limit() {}
