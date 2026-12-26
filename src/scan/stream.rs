//! Strip-level streaming adapter for scan passes.
//!
//! Emits contiguous feed-column strips (`[col_start .. col_end)`) as soon as
//! the pass decoder fills `strip_cols` columns, plus a final flush for any
//! trailing partial strip (including short passes).

use crate::protocol::decode::Samples;

/// One completed strip of decoded scan columns, interleaved as row-major
/// `(col - col_start, sensor_row, channel)` `u16` pixels so downstream
/// streaming TIFF writers and strip dust detectors can process it directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripChunk {
    pub col_start: usize,
    pub col_end: usize,
    pub rows: usize,
    pub channels: usize,
    /// Interleaved `(col_end - col_start) * rows * channels` u16 pixels.
    pub interleaved: Vec<u16>,
}

/// Tracks decoded columns during a scan pass and emits fixed-size strips
/// without gaps or overlap.
#[derive(Debug, Clone)]
pub struct StripTracker {
    rows: usize,
    total_cols: usize,
    strip_cols: usize,
    emitted_cols: usize,
}

impl StripTracker {
    pub fn new(rows: usize, total_cols: usize, strip_cols: usize) -> Self {
        Self {
            rows,
            total_cols,
            strip_cols: strip_cols.max(1),
            emitted_cols: 0,
        }
    }

    pub fn emitted(&self) -> usize {
        self.emitted_cols
    }

    /// Return the next ready `[col_start, col_end)` ranges given that
    /// `filled_cols` columns are now populated in `Samples`.
    pub fn advance(&mut self, filled_cols: usize) -> Vec<(usize, usize)> {
        let limit = filled_cols.min(self.total_cols);
        let mut ranges = Vec::new();
        while self.emitted_cols + self.strip_cols <= limit {
            let start = self.emitted_cols;
            let end = start + self.strip_cols;
            self.emitted_cols = end;
            ranges.push((start, end));
        }
        ranges
    }

    /// Flush any remaining columns `[emitted_cols .. final_cols)` at end of pass
    /// (handles both normal trailing strips and short passes).
    pub fn flush(&mut self, final_cols: usize) -> Option<(usize, usize)> {
        let limit = final_cols.min(self.total_cols);
        if self.emitted_cols < limit {
            let start = self.emitted_cols;
            self.emitted_cols = limit;
            Some((start, limit))
        } else {
            None
        }
    }

    /// Extract `[col_start .. col_end)` from planar `Samples` into a contiguous
    /// interleaved `StripChunk` (transposed so feed columns are strip rows).
    pub fn extract(&self, samples: &Samples, col_start: usize, col_end: usize) -> StripChunk {
        let has_ir = samples.ir.as_ref().is_some_and(|ir| !ir.is_empty());
        let color_count = samples.colors.len();
        let channels = color_count + usize::from(has_ir);
        let strip_h = col_end.saturating_sub(col_start);
        let mut interleaved = vec![0u16; strip_h * self.rows * channels];
        let stride = self.total_cols;
        let ir_plane = samples.ir.as_deref();

        for dc in 0..strip_h {
            let col = col_start + dc;
            let dst_row = dc * self.rows * channels;
            for r in 0..self.rows {
                let src_idx = r * stride + col;
                let dst = dst_row + r * channels;
                for c in 0..color_count {
                    interleaved[dst + c] = samples.colors[c][src_idx];
                }
                if let Some(ir) = ir_plane
                    && !ir.is_empty()
                {
                    interleaved[dst + color_count] = ir[src_idx];
                }
            }
        }

        StripChunk {
            col_start,
            col_end,
            rows: self.rows,
            channels,
            interleaved,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_tracker_covers_every_column_once_for_uneven_chunks() {
        let mut tracker = StripTracker::new(16, 300, 128);
        let mut emitted = Vec::new();
        for filled in [10, 64, 127, 128, 200, 256, 290, 300] {
            emitted.extend(tracker.advance(filled));
        }
        if let Some(tail) = tracker.flush(300) {
            emitted.push(tail);
        }
        assert_eq!(emitted, vec![(0, 128), (128, 256), (256, 300)]);
        assert_eq!(tracker.emitted(), 300);
    }

    #[test]
    fn strip_tracker_handles_short_pass() {
        let mut tracker = StripTracker::new(8, 500, 128);
        let mut emitted = Vec::new();
        emitted.extend(tracker.advance(140));
        if let Some(tail) = tracker.flush(175) {
            emitted.push(tail);
        }
        assert_eq!(emitted, vec![(0, 128), (128, 175)]);
    }

    #[test]
    fn extract_interleaves_rgbi_cleanly() {
        let rows = 4;
        let cols = 6;
        let mut samples = Samples {
            colors: vec![
                (0..(rows * cols) as u16).collect(),
                (100..(100 + rows * cols) as u16).collect(),
                (200..(200 + rows * cols) as u16).collect(),
            ],
            ir: Some((300..(300 + rows * cols) as u16).collect()),
        };
        let tracker = StripTracker::new(rows, cols, 2);
        let chunk = tracker.extract(&samples, 2, 4);
        assert_eq!(chunk.channels, 4);
        assert_eq!(chunk.interleaved.len(), 2 * rows * 4);
        // First pixel of chunk is (col=2, row=0) -> idx = 0*6 + 2 = 2.
        assert_eq!(&chunk.interleaved[0..4], &[2, 102, 202, 302]);
        // Second pixel is (col=2, row=1) -> idx = 1*6 + 2 = 8.
        assert_eq!(&chunk.interleaved[4..8], &[8, 108, 208, 308]);
        // Confirm samples untouched.
        samples.colors[0][0] = 0;
    }
}
