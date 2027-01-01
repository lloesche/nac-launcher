//! Non-blocking whole-segment byte queue between the stream worker and playback worker.
//!
//! The stream worker starts a download only while queued bytes are below 3.0 MiB, so
//! [`StreamQueue::push_segment`] never blocks (ceiling `3 + 4 = 7 MiB`). On stop or seek,
//! [`StreamQueue::clear`] frees all queued segments immediately.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// Stream worker starts the next segment only when queued bytes drop below 3.0 MiB.
pub const FETCH_LOW_WATER_BYTES: usize = 3 * 1024 * 1024;

pub(crate) enum PopResult {
    /// A segment and the time in the film at which it starts.
    Segment {
        start_ms: u64,
        bytes: Vec<u8>,
    },
    Empty,
    Eof,
    Stopped,
}

pub(crate) struct StreamQueue {
    inner: Mutex<StreamQueueInner>,
    not_full: Condvar,
    not_empty: Condvar,
    peak_bytes: AtomicUsize,
}

struct StreamQueueInner {
    segments: VecDeque<(u64, Vec<u8>)>,
    bytes: usize,
    eof: bool,
    buffered: bool,
    prebuf_bytes: usize,
}

impl StreamQueue {
    pub(crate) fn new(prebuf_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(StreamQueueInner {
                segments: VecDeque::new(),
                bytes: 0,
                eof: false,
                buffered: false,
                prebuf_bytes,
            }),
            not_full: Condvar::new(),
            not_empty: Condvar::new(),
            peak_bytes: AtomicUsize::new(0),
        }
    }

    pub(crate) fn wait_below(
        &self,
        low_water: usize,
        timeout: Duration,
        stop: &AtomicBool,
    ) -> bool {
        let mut g = self.inner.lock().unwrap();
        if g.bytes < low_water || stop.load(Ordering::Acquire) {
            return g.bytes < low_water && !stop.load(Ordering::Acquire);
        }
        let (ng, _) = self.not_full.wait_timeout(g, timeout).unwrap();
        g = ng;
        g.bytes < low_water && !stop.load(Ordering::Acquire)
    }

    /// Queues a segment that starts at `start_ms` in the film.
    pub(crate) fn push_segment(&self, start_ms: u64, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        g.bytes += bytes.len();
        g.segments.push_back((start_ms, bytes));
        if g.bytes >= g.prebuf_bytes {
            g.buffered = true;
        }
        let cur = g.bytes;
        self.peak_bytes.fetch_max(cur, Ordering::Relaxed);
        self.not_empty.notify_one();
    }

    pub(crate) fn set_eof(&self) {
        let mut g = self.inner.lock().unwrap();
        g.eof = true;
        g.buffered = true;
        self.not_empty.notify_all();
    }

    pub(crate) fn clear(&self) {
        let mut g = self.inner.lock().unwrap();
        g.segments.clear();
        g.bytes = 0;
        g.eof = false;
        g.buffered = false;
        self.not_full.notify_all();
        self.not_empty.notify_all();
    }

    pub(crate) fn is_eof(&self) -> bool {
        self.inner.lock().unwrap().eof
    }

    pub(crate) fn is_buffered(&self, has_local_data: bool) -> bool {
        let g = self.inner.lock().unwrap();
        if g.buffered {
            return true;
        }
        has_local_data && (g.bytes >= g.prebuf_bytes || g.eof)
    }

    pub(crate) fn mark_starved_if_empty(&self) {
        let mut g = self.inner.lock().unwrap();
        if g.bytes == 0 && !g.eof {
            g.buffered = false;
        }
    }

    pub(crate) fn pop(&self, timeout: Duration, stop: &AtomicBool) -> PopResult {
        let mut g = self.inner.lock().unwrap();
        if let Some((start_ms, bytes)) = g.segments.pop_front() {
            g.bytes = g.bytes.saturating_sub(bytes.len());
            self.not_full.notify_one();
            return PopResult::Segment { start_ms, bytes };
        }
        if g.eof {
            return PopResult::Eof;
        }
        if stop.load(Ordering::Acquire) {
            return PopResult::Stopped;
        }
        let (mut g, _) = self.not_empty.wait_timeout(g, timeout).unwrap();
        if stop.load(Ordering::Acquire) {
            return PopResult::Stopped;
        }
        if let Some((start_ms, bytes)) = g.segments.pop_front() {
            g.bytes = g.bytes.saturating_sub(bytes.len());
            self.not_full.notify_one();
            PopResult::Segment { start_ms, bytes }
        } else if g.eof {
            PopResult::Eof
        } else {
            PopResult::Empty
        }
    }

    pub(crate) fn wake_all(&self) {
        self.not_full.notify_all();
        self.not_empty.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn peak_bytes(&self) -> usize {
        self.peak_bytes.load(Ordering::Relaxed)
    }
}
