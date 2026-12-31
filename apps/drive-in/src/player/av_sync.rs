//! Audio-master A/V synchronization pacing decisions.

/// Lead threshold (20 ms): frames further ahead than this wait for the audio clock.
pub const EARLY_THRESHOLD_US: i64 = 20_000;
/// Lag threshold (-60 ms): frames further behind than this are dropped to catch up.
pub const LATE_THRESHOLD_US: i64 = -60_000;

/// What to do with the front frame of the decoded video queue relative to the audio clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncDecision {
    /// Frame is too early; keep it in the queue until the audio clock catches up.
    Wait,
    /// Frame is within the presentation window; display it now.
    Show,
    /// Frame is too late behind the audio clock; drop it (unless it is the only frame).
    Drop,
}

/// Decides whether to wait, show, or drop a video frame at `frame_pts_us` given `audio_clock_us`.
pub fn decide(
    frame_pts_us: Option<u64>,
    audio_clock_us: Option<u64>,
    queue_len: usize,
) -> SyncDecision {
    let (Some(vpts), Some(apts)) = (frame_pts_us, audio_clock_us) else {
        return SyncDecision::Show;
    };
    let diff = (vpts as i64) - (apts as i64);
    if diff > EARLY_THRESHOLD_US {
        SyncDecision::Wait
    } else if diff < LATE_THRESHOLD_US && queue_len > 1 {
        SyncDecision::Drop
    } else {
        SyncDecision::Show
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paces_early_ontime_and_late_frames_against_audio_clock() {
        assert_eq!(decide(Some(1_050_000), Some(1_000_000), 2), SyncDecision::Wait);
        assert_eq!(decide(Some(1_010_000), Some(1_000_000), 2), SyncDecision::Show);
        assert_eq!(decide(Some(980_000), Some(1_000_000), 2), SyncDecision::Show);
        assert_eq!(decide(Some(900_000), Some(1_000_000), 2), SyncDecision::Drop);
        // Never drop the sole remaining frame (better to show slightly late than freeze).
        assert_eq!(decide(Some(900_000), Some(1_000_000), 1), SyncDecision::Show);
        assert_eq!(decide(None, Some(1_000_000), 1), SyncDecision::Show);
    }
}
