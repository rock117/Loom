//! Per-line first-appearance timestamps (scrollback-aligned).
//!
//! Index `0` is the oldest history line; the last entry is the bottom of the
//! screen — same absolute ordering as the left line-number gutter
//! (`point.line.0 + history`).

use std::collections::VecDeque;

use alacritty_terminal::grid::{Dimensions, GridCell};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::Term;
use chrono::{DateTime, Local};

use super::event::GpuiEventProxy;

/// Max lines sampled when estimating scroll shift at full scrollback.
const SHIFT_SAMPLE: usize = 64;

#[derive(Debug, Clone, Default)]
pub struct LineTimestamps {
    times: VecDeque<Option<DateTime<Local>>>,
}

impl LineTimestamps {
    pub fn new() -> Self {
        Self::default()
    }

    /// Timestamp for absolute line index (`line.0 + history`), if known.
    pub fn get(&self, abs_index: usize) -> Option<DateTime<Local>> {
        self.times.get(abs_index).copied().flatten()
    }

    /// Keep the deque aligned with `history + screen` after VTE advances.
    ///
    /// `pre_fps` / `pre_len` are from [`sample_fps`] taken before the parser ran,
    /// used to detect ring-buffer rotation when scrollback is already full.
    pub fn sync_after(
        &mut self,
        term: &Term<GpuiEventProxy>,
        pre_fps: &[u64],
        pre_len: usize,
    ) {
        let history = term.history_size();
        let screen = term.screen_lines();
        let total = history + screen;
        let now = Local::now();

        if self.times.is_empty() {
            self.times.resize(total, None);
            self.stamp_screen_content(term, now);
            return;
        }

        let old_len = self.times.len();

        if total > old_len {
            for _ in 0..(total - old_len) {
                self.times.push_back(None);
            }
        } else if total < old_len {
            let drop_n = old_len - total;
            if drop_n > screen.max(1) {
                self.times.clear();
                self.times.resize(total, None);
            } else {
                for _ in 0..drop_n {
                    self.times.pop_front();
                }
            }
        } else if total == pre_len && !pre_fps.is_empty() {
            let shift = estimate_shift(pre_fps, term, total);
            for _ in 0..shift {
                self.times.pop_front();
                self.times.push_back(None);
            }
        }

        self.stamp_screen_content(term, now);

        let max_keep = term.grid().total_lines().max(total);
        while self.times.len() > max_keep {
            self.times.pop_front();
        }
    }

    fn stamp_screen_content(&mut self, term: &Term<GpuiEventProxy>, now: DateTime<Local>) {
        let history = term.history_size() as i32;
        let screen = term.screen_lines();
        for row in 0..screen {
            let abs = (row as i32 + history) as usize;
            let Some(slot) = self.times.get_mut(abs) else {
                continue;
            };
            if slot.is_some() {
                continue;
            }
            let line = Line(row as i32);
            if line_has_content(term, line) {
                *slot = Some(now);
            }
        }
    }
}

/// Snapshot line fingerprints before `process_bytes` advances the grid.
pub fn sample_fps(term: &Term<GpuiEventProxy>, count: usize) -> Vec<u64> {
    let total = term.history_size() + term.screen_lines();
    let n = count.min(total).min(SHIFT_SAMPLE);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(fp_at(term, i));
    }
    out
}

fn estimate_shift(pre_fps: &[u64], term: &Term<GpuiEventProxy>, total: usize) -> usize {
    if pre_fps.is_empty() || total == 0 {
        return 0;
    }
    let new0 = fp_at(term, 0);
    let max_shift = pre_fps.len().min(term.screen_lines()).min(SHIFT_SAMPLE);
    for shift in 1..=max_shift {
        if shift >= pre_fps.len() {
            break;
        }
        if pre_fps[shift] != new0 {
            continue;
        }
        if new0 == 0 && !line_has_content_abs(term, 0) {
            continue;
        }
        if shift + 1 < pre_fps.len() && 1 < total {
            let new1 = fp_at(term, 1);
            if pre_fps[shift + 1] == new1 {
                return shift;
            }
        } else {
            return shift;
        }
    }
    if pre_fps[0] != new0 {
        return 1;
    }
    0
}

fn fp_at(term: &Term<GpuiEventProxy>, abs_index: usize) -> u64 {
    let history = term.history_size() as i32;
    let line = Line(abs_index as i32 - history);
    let top = term.topmost_line();
    let bottom = term.bottommost_line();
    if line < top || line > bottom {
        return 0;
    }
    let grid = term.grid();
    let cols = term.columns().min(32);
    let mut h: u64 = 0xcbf29ce484222325;
    for col in 0..cols {
        let cell = &grid[alacritty_terminal::index::Point::new(line, Column(col))];
        h ^= cell.c as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn line_has_content_abs(term: &Term<GpuiEventProxy>, abs_index: usize) -> bool {
    let history = term.history_size() as i32;
    let line = Line(abs_index as i32 - history);
    line_has_content(term, line)
}

fn line_has_content(term: &Term<GpuiEventProxy>, line: Line) -> bool {
    let top = term.topmost_line();
    let bottom = term.bottommost_line();
    if line < top || line > bottom {
        return false;
    }
    let grid = term.grid();
    let cols = term.columns();
    (0..cols).any(|col| {
        let cell = &grid[alacritty_terminal::index::Point::new(line, Column(col))];
        !GridCell::is_empty(cell)
    })
}
