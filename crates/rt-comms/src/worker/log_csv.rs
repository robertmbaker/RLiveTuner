// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! CSV takes: the writer thread's stream and the parser for saved logs.

use std::io::{BufWriter, Write};
use std::path::Path;

use crossbeam_channel::Receiver;
use rt_core::snapshot::SampleFrame;

use crate::markers::{CSV_MARKER, LogMarker, TakeInput};

/// Blocking CSV consumer: run on its own thread; exits when the
/// worker drops the sender (worker shutdown). Returns sample count.
///
/// Format matches Tactrix OpenPort 2.0 standalone SD-card logging:
/// `sample,time,<param1>,<param2>,...`
/// where `sample` is a 1-based sequential sample index and `time` is
/// elapsed seconds from the first sample (millisecond precision, `{:.3}`).
pub fn write_csv(rx: Receiver<SampleFrame>, names: &[String], path: &Path) -> std::io::Result<u64> {
    write_csv_stream(rx.iter().map(TakeInput::Sample), names, path, false)
}

pub fn write_take_csv(
    rx: Receiver<TakeInput>,
    names: &[String],
    path: &Path,
) -> std::io::Result<u64> {
    write_csv_stream(rx, names, path, true)
}

fn write_csv_stream(
    items: impl IntoIterator<Item = TakeInput>,
    names: &[String],
    path: &Path,
    events: bool,
) -> std::io::Result<u64> {
    let file = std::fs::File::create(path)?;
    let mut w = BufWriter::new(file);
    w.write_all(b"sample,time")?;
    for n in names {
        w.write_all(b",")?;
        let col = n.replace([',', '\r', '\n'], "_");
        if events && col.trim() == CSV_MARKER {
            w.write_all(b"_")?;
        }
        w.write_all(col.as_bytes())?;
    }
    if events {
        write!(w, ",{CSV_MARKER}")?;
    }
    w.write_all(b"\n")?;
    let mut sample_count = 0u64;
    let mut row_count = 0u64;
    let mut first_t_micros = None;
    let mut last_t_micros = i64::MIN;
    let mut pending = Vec::<crate::markers::MarkerEvent>::new();
    let mut row = |timestamp: i64, values: &[f64], marker: Option<&str>| -> std::io::Result<()> {
        row_count += 1;
        let timestamp = timestamp.max(last_t_micros);
        last_t_micros = timestamp;
        let base = *first_t_micros.get_or_insert(timestamp);
        let t_sec = (timestamp - base) as f64 / 1_000_000.0;
        write!(w, "{row_count},{t_sec:.3}")?;
        for i in 0..names.len() {
            w.write_all(b",")?;
            if let Some(v) = values.get(i).filter(|v| v.is_finite()) {
                write!(w, "{v}")?;
            }
        }
        if events {
            w.write_all(b",")?;
            if let Some(text) = marker {
                write!(
                    w,
                    "\"{}\"",
                    text.replace(['\r', '\n'], " ").replace('"', "\"\"")
                )?;
            }
        }
        w.write_all(b"\n")?;
        if row_count.is_multiple_of(300) {
            w.flush()?;
        }
        Ok(())
    };
    for item in items {
        match item {
            TakeInput::Marker(marker) => pending.push(marker),
            TakeInput::Sample(frame) => {
                // The event producer and sample fan-out may race. Merge events into
                // the chronologically adjacent gap, not a telemetry value cell.
                if !pending.is_empty() {
                    pending.sort_by_key(|m| m.t_micros);
                    let count = pending.partition_point(|m| m.t_micros <= frame.t_micros);
                    for m in pending.drain(..count) {
                        row(m.t_micros, &[], Some(&m.label))?;
                    }
                }
                row(frame.t_micros, &frame.values, None)?;
                sample_count += 1;
            }
        }
    }
    pending.sort_by_key(|m| m.t_micros);
    for m in pending {
        row(m.t_micros, &[], Some(&m.label))?;
    }
    w.flush()?;
    Ok(sample_count)
}

/// A recorded log read back from an OpenPort 2.0 CSV file (telemetry viewer).
/// `columns[j][i]` pairs with `times_ms[i]`; NaN = cell was empty.
#[derive(Debug, Clone)]
pub struct LogData {
    pub path: std::path::PathBuf,
    pub names: Vec<String>,
    pub times_ms: Vec<f64>,
    pub columns: Vec<Vec<f64>>,
    pub markers: Vec<LogMarker>,
}

/// Parse an OpenPort 2.0 standalone CSV log (`sample,time,<params...>`,
/// with `time` in seconds) back for the telemetry viewer. Tolerates a
/// partial trailing line from an interrupted writer and rebases `time`
/// relative to the first sample (handles SD logs recorded without
/// `zerotimecount = 1`).
pub fn read_log_csv(path: &Path) -> std::io::Result<LogData> {
    let text = std::fs::read_to_string(path)?;
    let mut lines = text.lines();
    let header = lines
        .next()
        .filter(|l| !l.trim().is_empty())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "empty log file"))?;
    let hdr_cols: Vec<&str> = header.split(',').map(str::trim).collect();
    if hdr_cols.len() < 3
        || !hdr_cols[0].eq_ignore_ascii_case("sample")
        || !hdr_cols[1].eq_ignore_ascii_case("time")
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "expected OpenPort 2.0 CSV header starting with 'sample,time,...'",
        ));
    }
    let has_markers = hdr_cols.last() == Some(&CSV_MARKER);
    let names: Vec<String> = hdr_cols[2..hdr_cols.len() - usize::from(has_markers)]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let mut times_ms = Vec::new();
    let mut columns = vec![Vec::new(); names.len()];
    let mut markers = Vec::new();
    let mut base = None;
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        let mut it = line.splitn(
            if has_markers {
                names.len() + 3
            } else {
                usize::MAX
            },
            ',',
        );
        // column 0: sample index (must parse as a number; skips partial/corrupt lines)
        let Some(_sample) = it.next().and_then(|s| s.trim().parse::<f64>().ok()) else {
            continue;
        };
        // column 1: time in seconds -> store as ms for the telemetry viewer
        let t_sec: f64 = match it.next().and_then(|s| s.trim().parse().ok()) {
            Some(t) => t,
            None => continue, // partial line from a crashed writer
        };
        if !t_sec.is_finite() {
            continue;
        }
        // Use the first valid row (sample or event) as the common time origin.
        let raw_ms = t_sec * 1000.0;
        let time_ms = raw_ms - *base.get_or_insert(raw_ms);
        // The reserved final column is the only quoted/text column. Parse it
        // separately so legacy numeric columns retain their original layout.
        let mut has_values = false;
        for col in &mut columns {
            let cell = it.next().unwrap_or("").trim();
            has_values |= !cell.is_empty();
            col.push(cell.parse::<f64>().unwrap_or(f64::NAN));
        }
        let marker = it.next().filter(|s| has_markers && !s.is_empty()).map(|s| {
            s.strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .map_or_else(|| s.to_owned(), |s| s.replace("\"\"", "\""))
        });
        if let Some(label) = marker {
            markers.push(LogMarker { time_ms, label });
            if !has_values {
                for col in &mut columns {
                    col.pop();
                }
                continue;
            }
        }
        times_ms.push(time_ms);
    }
    if times_ms.is_empty() && markers.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "no samples in log",
        ));
    }
    Ok(LogData {
        path: path.to_path_buf(),
        names,
        times_ms,
        columns,
        markers,
    })
}
