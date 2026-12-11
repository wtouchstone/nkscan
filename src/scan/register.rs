//! nkcolor: place each published frame on the window the thumbnail shows
//!
//! A masked holder publishes where its windows are, and Nikon Scan scans those
//! rectangles as given. A holder that does not sit where its table says (a
//! printed FH-835S, user report 2026-12-04) puts each window a little off its
//! published rectangle, by a different amount for each strip and each frame.
//! The thumbnail already covers the whole sensor width and the whole feed, so
//! each window's edges can be found on it.
//!
//! For each frame and each axis this:
//! 1. reads each pixel's brightest channel as a share of that channel's
//!    brightest light on the strip, in log10. The opaque holder is far below
//!    film, and film is below bare light;
//! 2. takes the profile across the axis: the median over the middle half of
//!    the frame on the other axis;
//! 3. takes the film level (the median of the middle half of the rectangle)
//!    and the holder level (the lowest value within reach). The threshold is
//!    half way between them;
//! 4. walks out from the middle of the rectangle to the first point below the
//!    threshold on each side, between thumbnail pixels.
//!
//! The rectangle keeps its published size and is centred on the window. One
//! edge alone places the window by the median window size of the holder. A
//! frame with no edge on an axis takes the median shift of its strip on that
//! axis. The Python reference is
//! `diagnostics/fh835-thumbnails/register_prototype.py` in nkcolor.

use crate::protocol::{
    caps::{Capabilities, address::Axis},
    data::{Boundary, Rect},
    decode::Image,
};
use tracing::*;

/// How far past its published rectangle a window edge may be, in addresses
const REACH: f64 = 1000.0;
/// Film must stand this far above the holder, in log10, for an edge to count
const MIN_CONTRAST: f64 = 0.5;
/// The lowest share of the brightest light the signal keeps, so log10 stays finite
const FLOOR: f64 = 1e-3;

/// The published table with each rectangle centred on its window
///
/// `columns` is the feed address of each thumbnail column and `rows` the X
/// address of each row, as discovery reports them. A table the thumbnail does
/// not cover comes back unchanged.
pub fn published(
    caps: &Capabilities,
    image: &Image,
    columns: &[u32],
    rows: &[u32],
    table: &Boundary,
) -> Boundary {
    let Some(signal) = Signal::of(image, columns.len(), rows.len()) else {
        return table.clone();
    };
    let rows: Vec<f64> = rows[..signal.rows].iter().map(|&a| f64::from(a)).collect();
    let columns: Vec<f64> = columns[..signal.cols]
        .iter()
        .map(|&a| f64::from(a))
        .collect();

    let edges: Vec<[Edges; 2]> = table
        .frames
        .iter()
        .map(|frame| {
            [
                signal.edges(frame, Axis2::X, &rows, &columns),
                signal.edges(frame, Axis2::Feed, &rows, &columns),
            ]
        })
        .collect();
    let size = |axis: usize| {
        median(
            edges
                .iter()
                .filter_map(|e| Some(e[axis].upper? - e[axis].lower?))
                .collect(),
        )
    };
    let sizes = [size(0), size(1)];

    let mut shifts: Vec<[Option<f64>; 2]> = table
        .frames
        .iter()
        .zip(&edges)
        .map(|(frame, found)| {
            let middles = [
                f64::from(frame.left + frame.right) / 2.0,
                f64::from(frame.top + frame.bottom) / 2.0,
            ];
            std::array::from_fn(|axis| {
                let centre = found[axis].centre(sizes[axis])?;
                let shift = centre - middles[axis];
                (shift.abs() <= REACH).then_some(shift)
            })
        })
        .collect();
    // A frame with no edge takes the median shift of its strip, the frames
    // published at the same X
    for axis in 0..2 {
        for index in 0..shifts.len() {
            if shifts[index][axis].is_some() {
                continue;
            }
            let left = table.frames[index].left;
            let mates = table
                .frames
                .iter()
                .zip(&shifts)
                .filter(|(f, s)| f.left == left && s[axis].is_some())
                .filter_map(|(_, s)| s[axis])
                .collect();
            shifts[index][axis] = median(mates);
        }
    }

    let frames = table
        .frames
        .iter()
        .zip(&shifts)
        .enumerate()
        .map(|(n, (frame, shift))| {
            let [x, feed] = shift.map(|s| s.unwrap_or(0.0).round() as i64);
            let (left, right) = moved(frame.left, frame.right, x, &caps.address.x_axis);
            let (top, bottom) = moved(frame.top, frame.bottom, feed, &caps.address.y_axis);
            let placed = Rect {
                top,
                left,
                bottom,
                right,
            };
            info!(
                frame = n + 1,
                published = ?frame,
                ?placed,
                x,
                feed,
                "placed a published frame on its window"
            );
            placed
        })
        .collect();
    Boundary { frames }
}

/// `start..end` moved by `by`, kept the same length inside the axis
fn moved(start: u32, end: u32, by: i64, axis: &Axis) -> (u32, u32) {
    let length = i64::from(end - start);
    let first = i64::from(axis.address_range.start);
    let last = (i64::from(axis.address_range.last) + 1 - length).max(first);
    let at = (i64::from(start) + by).clamp(first, last);
    (at as u32, (at + length) as u32)
}

#[derive(Debug, Clone, Copy)]
enum Axis2 {
    X,
    Feed,
}

/// A window's two edges on one axis, in addresses, lower address first
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Edges {
    lower: Option<f64>,
    upper: Option<f64>,
}

impl Edges {
    /// The window's middle, from both edges or from one and the holder's window size
    fn centre(&self, size: Option<f64>) -> Option<f64> {
        match (self.lower, self.upper, size) {
            (Some(lo), Some(hi), _) => Some((lo + hi) / 2.0),
            (Some(lo), None, Some(size)) => Some(lo + size / 2.0),
            (None, Some(hi), Some(size)) => Some(hi - size / 2.0),
            _ => None,
        }
    }
}

/// Each pixel's brightest channel as a share of the strip's brightest light, log10
struct Signal {
    values: Vec<f64>,
    rows: usize,
    cols: usize,
}

impl Signal {
    fn of(image: &Image, cols: usize, rows: usize) -> Option<Self> {
        let rows = rows.min(image.rows);
        let cols = cols.min(image.cols);
        if rows < 4 || cols < 4 || image.colors.is_empty() {
            return None;
        }
        let at = |c: usize, y: usize, x: usize| f64::from(image.colors[c][y * image.stride + x]);
        let brightest: Vec<f64> = (0..image.colors.len())
            .map(|c| {
                let mut all: Vec<f64> = (0..rows)
                    .flat_map(|y| (0..cols).map(move |x| (y, x)))
                    .map(|(y, x)| at(c, y, x))
                    .collect();
                percentile(&mut all, 0.999).max(1.0)
            })
            .collect();
        let values = (0..rows)
            .flat_map(|y| (0..cols).map(move |x| (y, x)))
            .map(|(y, x)| {
                let share = (0..brightest.len())
                    .map(|c| at(c, y, x) / brightest[c])
                    .fold(0.0, f64::max);
                share.max(FLOOR).log10()
            })
            .collect();
        Some(Self { values, rows, cols })
    }

    fn edges(&self, frame: &Rect, axis: Axis2, rows: &[f64], columns: &[f64]) -> Edges {
        let quarter = |lo: u32, hi: u32| {
            let (lo, hi) = (f64::from(lo), f64::from(hi));
            let q = (hi - lo) / 4.0;
            move |a: f64| a >= lo + q && a < hi - q
        };
        let in_feed = quarter(frame.top, frame.bottom);
        let in_x = quarter(frame.left, frame.right);
        let feed_core: Vec<usize> = (0..self.cols).filter(|&x| in_feed(columns[x])).collect();
        let x_core: Vec<usize> = (0..self.rows).filter(|&y| in_x(rows[y])).collect();
        let (profile, positions, low, high, core): (Vec<f64>, &[f64], u32, u32, &[usize]) =
            match axis {
                Axis2::X => (
                    (0..self.rows)
                        .map(|y| self.median_of(feed_core.iter().map(|&x| (y, x))))
                        .collect(),
                    rows,
                    frame.left,
                    frame.right,
                    &x_core,
                ),
                Axis2::Feed => (
                    (0..self.cols)
                        .map(|x| self.median_of(x_core.iter().map(|&y| (y, x))))
                        .collect(),
                    columns,
                    frame.top,
                    frame.bottom,
                    &feed_core,
                ),
            };
        if core.is_empty() || profile.iter().any(|v| v.is_nan()) {
            return Edges::default();
        }
        let Some(film) = median(core.iter().map(|&i| profile[i]).collect()) else {
            return Edges::default();
        };
        let (low, high) = (f64::from(low), f64::from(high));
        let holder = profile
            .iter()
            .zip(positions)
            .filter(|(_, a)| **a >= low - REACH && **a < high + REACH)
            .map(|(v, _)| *v)
            .fold(f64::INFINITY, f64::min);
        if film - holder < MIN_CONTRAST {
            return Edges::default();
        }
        let threshold = holder + 0.5 * (film - holder);
        let middle = (0..positions.len())
            .min_by(|&a, &b| {
                let m = (low + high) / 2.0;
                (positions[a] - m)
                    .abs()
                    .total_cmp(&(positions[b] - m).abs())
            })
            .unwrap_or(0);
        let limit = (high - low) / 2.0 + REACH;
        let backward = walk(&profile, positions, middle, false, threshold, limit);
        let forward = walk(&profile, positions, middle, true, threshold, limit);
        // Rows run down in X, so a walk's direction does not say which edge it found
        let centre = (low + high) / 2.0;
        let mut edges = Edges::default();
        for found in [backward, forward].into_iter().flatten() {
            if found < centre {
                edges.lower = Some(found);
            } else {
                edges.upper = Some(found);
            }
        }
        edges
    }

    fn median_of(&self, at: impl Iterator<Item = (usize, usize)>) -> f64 {
        median(at.map(|(y, x)| self.values[y * self.cols + x]).collect()).unwrap_or(f64::NAN)
    }
}

/// From index `start`, step until the profile drops below `threshold`; the
/// crossing's address, between samples. `None` past `limit` or the end
fn walk(
    profile: &[f64],
    positions: &[f64],
    start: usize,
    forward: bool,
    threshold: f64,
    limit: f64,
) -> Option<f64> {
    let mut index = start;
    loop {
        let next = if forward {
            (index + 1 < profile.len()).then(|| index + 1)?
        } else {
            index.checked_sub(1)?
        };
        if (positions[next] - positions[start]).abs() > limit {
            return None;
        }
        if profile[next] < threshold && threshold <= profile[index] {
            let share = (profile[index] - threshold) / (profile[index] - profile[next]);
            return Some(positions[index] + share * (positions[next] - positions[index]));
        }
        index = next;
    }
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let n = values.len();
    Some(if n % 2 == 1 {
        values[n / 2]
    } else {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    })
}

fn percentile(values: &mut [f64], share: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    let index = ((values.len() - 1) as f64 * share).round() as usize;
    values[index]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::window::tests::caps;

    const PITCH: u32 = 48;
    const ROWS: usize = 208;
    const COLS: usize = 754;

    /// A strip like the FH-835S: an opaque holder, two strips of six windows
    /// 3750 by 5700, each published as 4000 by 5904. `windows` gives each
    /// window's lower X and feed edge; `film` makes a window hold a picture
    fn strip(windows: &[(u32, u32, bool)]) -> Vec<u16> {
        let mut plane = vec![200u16; ROWS * COLS];
        for &(x0, f0, film) in windows {
            for y in 0..ROWS {
                // The first row is the highest X
                let x = (ROWS - 1 - y) as u32 * PITCH;
                if x < x0 || x >= x0 + 3750 {
                    continue;
                }
                for c in 0..COLS {
                    let f = c as u32 * PITCH;
                    if f < f0 || f >= f0 + 5700 {
                        continue;
                    }
                    plane[y * COLS + c] = if film {
                        // A picture: base with darker bands of scene
                        if (c / 9 + y / 7) % 3 == 0 { 2500 } else { 6000 }
                    } else {
                        16383
                    };
                }
            }
        }
        plane
    }

    fn published_table() -> Boundary {
        let tops = [203, 6188, 12172, 18156, 24140, 30125];
        Boundary {
            frames: [165u32, 5834]
                .iter()
                .flat_map(|&left| {
                    tops.iter().map(move |&top| Rect {
                        top,
                        left,
                        bottom: top + 5904,
                        right: left + 4000,
                    })
                })
                .collect(),
        }
    }

    fn fh835_caps() -> Capabilities {
        let mut caps = caps();
        caps.address.x_axis.address_range = (0..=9999).into();
        caps.address.y_axis.address_range = (0..=36219).into();
        caps
    }

    fn run(windows: &[(u32, u32, bool)]) -> Boundary {
        let plane = strip(windows);
        let image = Image {
            colors: vec![&plane, &plane, &plane],
            ir: &[],
            rows: ROWS,
            cols: COLS,
            stride: COLS,
            bits: 14,
        };
        let rows: Vec<u32> = (0..ROWS as u32).rev().map(|r| r * PITCH).collect();
        let columns: Vec<u32> = (0..COLS as u32).map(|c| c * PITCH).collect();
        published(&fh835_caps(), &image, &columns, &rows, &published_table())
    }

    /// Each window, off its published rectangle by the given shift, and
    /// holding film in the first four frames of the lower strip
    fn windows(shift: impl Fn(usize) -> (i64, i64)) -> Vec<(u32, u32, bool)> {
        published_table()
            .frames
            .iter()
            .enumerate()
            .map(|(n, f)| {
                let (dx, df) = shift(n);
                let x0 = (i64::from(f.left) + 125 + dx) as u32;
                let f0 = (i64::from(f.top) + 102 + df) as u32;
                (x0, f0, n < 4)
            })
            .collect()
    }

    #[test]
    fn a_centred_holder_keeps_its_published_frames() {
        let placed = run(&windows(|_| (0, 0)));
        for (placed, published) in placed.frames.iter().zip(&published_table().frames) {
            assert!(
                placed.left.abs_diff(published.left) <= 24,
                "{placed:?} {published:?}"
            );
            assert!(
                placed.top.abs_diff(published.top) <= 24,
                "{placed:?} {published:?}"
            );
        }
    }

    /// The 2026-12-04 FH-835S: each strip off by its own amount across, and
    /// the feed shift growing down the strip
    #[test]
    fn each_frame_takes_its_own_window() {
        let shift = |n: usize| {
            let across = if n < 6 { -100 } else { 150 };
            (across - (n % 6) as i64 * 8, 120 + (n % 6) as i64 * 15)
        };
        let placed = run(&windows(shift));
        for (n, (placed, published)) in placed
            .frames
            .iter()
            .zip(&published_table().frames)
            .enumerate()
        {
            let (dx, df) = shift(n);
            let x = i64::from(placed.left) - i64::from(published.left);
            let feed = i64::from(placed.top) - i64::from(published.top);
            assert!(
                (x - dx).abs() <= 24,
                "frame {}: across {x}, wanted {dx}",
                n + 1
            );
            assert!(
                (feed - df).abs() <= 24,
                "frame {}: feed {feed}, wanted {df}",
                n + 1
            );
            assert_eq!(placed.right - placed.left, 4000);
            assert_eq!(placed.bottom - placed.top, 5904);
        }
    }

    /// A window cut by the end of the sensor keeps one edge; the holder's
    /// window size places it, and the rectangle stays on the sensor
    #[test]
    fn a_window_past_the_sensor_end_is_placed_by_its_one_edge() {
        let placed = run(&windows(|n| if n < 6 { (-200, 0) } else { (0, 0) }));
        for frame in &placed.frames[..6] {
            assert_eq!(frame.left, 0, "{frame:?}");
            assert_eq!(frame.right, 4000);
        }
    }

    /// A blank thumbnail has no window to find, so nothing moves
    #[test]
    fn no_edge_leaves_the_published_table() {
        let placed = run(&[]);
        assert_eq!(placed, published_table());
    }
}
