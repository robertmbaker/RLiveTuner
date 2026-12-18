//! Recent samples for the live graphs, kept per channel. A Push row carries up
//! to three values, so storing whole rows would waste nearly all the memory.

use std::collections::VecDeque;

use rt_core::snapshot::SampleFrame;

const SPAN_US: i64 = 120_000_000;
/// Memory limit. The fastest Push layout plus polling is about 100,000 rows.
const MAX_ROWS: usize = 200_000;

/// One channel's samples, oldest first: microseconds since worker start, value.
#[derive(Clone, Default)]
pub struct Series {
    points: VecDeque<(i64, f64)>,
    changed_at: Option<i64>,
}

impl Series {
    fn push(&mut self, t: i64, value: f64) {
        if self.points.back().is_some_and(|&(_, last)| last != value) {
            self.changed_at = Some(t);
        }
        self.points.push_back((t, value));
    }

    /// Samples from `from` to `to`, plus one on each side so that lines reach
    /// the edges of a graph.
    pub fn window(&self, from: i64, to: i64) -> impl Iterator<Item = (i64, f64)> + Clone + '_ {
        let start = self
            .points
            .partition_point(|p| p.0 < from)
            .saturating_sub(1);
        let end = (self.points.partition_point(|p| p.0 <= to) + 1).min(self.points.len());
        self.points.range(start.min(end)..end).copied()
    }

    /// The latest sample at or before `t`.
    pub fn at(&self, t: i64) -> Option<(i64, f64)> {
        let end = self.points.partition_point(|p| p.0 <= t);
        self.points.get(end.checked_sub(1)?).copied()
    }

    /// True when every stored sample has the same value.
    pub fn is_flat(&self) -> bool {
        match (self.changed_at, self.points.front()) {
            (Some(changed), Some(&(first, _))) => changed <= first,
            _ => true,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }
}

/// The last two minutes of samples.
#[derive(Clone, Default)]
pub struct History {
    times: VecDeque<i64>,
    columns: Vec<Series>,
}

impl History {
    pub fn push(&mut self, frame: &SampleFrame) {
        let t = frame.t_micros;
        self.times.push_back(t);
        while self.times.len() > MAX_ROWS || self.times.front().is_some_and(|&f| t - f > SPAN_US) {
            self.times.pop_front();
        }
        let oldest = self.times.front().copied().unwrap_or(t);
        if self.columns.len() < frame.values.len() {
            self.columns
                .resize_with(frame.values.len(), Series::default);
        }
        for (column, &value) in self.columns.iter_mut().zip(&frame.values) {
            if value.is_finite() {
                column.push(t, value);
            }
            while column.points.front().is_some_and(|p| p.0 < oldest) {
                column.points.pop_front();
            }
        }
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Number of rows received, however few values each one had.
    pub fn len(&self) -> usize {
        self.times.len()
    }

    pub fn is_empty(&self) -> bool {
        self.times.is_empty()
    }

    /// Times of the first and last row.
    pub fn span(&self) -> Option<(i64, i64)> {
        Some((*self.times.front()?, *self.times.back()?))
    }

    pub fn column(&self, index: usize) -> Option<&Series> {
        self.columns.get(index)
    }

    /// Up to `limit` rows from the last `span_us`, newest first. Values that a
    /// row did not carry are NaN.
    pub fn rows(&self, span_us: i64, limit: usize) -> Vec<SampleFrame> {
        let from = self.times.back().map_or(0, |t| t - span_us);
        let start = self.times.partition_point(|&t| t < from);
        let step = (self.times.len() - start).div_ceil(limit.max(1)).max(1);
        self.times
            .range(start..)
            .rev()
            .step_by(step)
            .map(|&t| SampleFrame {
                t_micros: t,
                values: self
                    .columns
                    .iter()
                    .map(|c| c.at(t).filter(|p| p.0 == t).map_or(f64::NAN, |p| p.1))
                    .collect(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(t_micros: i64, values: &[f64]) -> SampleFrame {
        SampleFrame {
            t_micros,
            values: values.into(),
        }
    }

    #[test]
    fn full_rate_push_keeps_two_minutes_of_every_channel() {
        let mut h = History::default();
        // 750 rows/s for 130 s, each carrying one of 100 channels
        for row in 0..97_500i64 {
            let mut values = vec![f64::NAN; 100];
            values[(row % 100) as usize] = if row % 100 == 7 { 5.0 } else { row as f64 };
            h.push(&frame(row * 4_000 / 3, &values));
        }
        let (first, last) = h.span().unwrap();
        assert!((119_900_000..=SPAN_US).contains(&(last - first)));
        let one = h.column(3).unwrap();
        assert_eq!(one.window(first, last).count(), one.points.len());
        assert!((899..=901).contains(&one.points.len()));
        assert!(h.column(7).unwrap().is_flat() && !one.is_flat());
        let rows = h.rows(1_000_000, 240);
        assert!(rows.len() > 150 && rows.len() <= 240);
        assert_eq!(rows[0].t_micros, last);
        assert_eq!(rows[0].values.iter().filter(|v| v.is_finite()).count(), 1);
    }

    #[test]
    fn a_channel_is_flat_again_once_its_last_change_has_aged_out() {
        let mut h = History::default();
        h.push(&frame(0, &[1.0]));
        h.push(&frame(1_000_000, &[2.0]));
        assert!(!h.column(0).unwrap().is_flat());
        h.push(&frame(121_000_000, &[2.0]));
        assert!(h.column(0).unwrap().is_flat());
        assert_eq!(h.column(0).unwrap().at(120_000_000), Some((1_000_000, 2.0)));
        assert_eq!(h.column(0).unwrap().at(999_999), None);
    }
}
