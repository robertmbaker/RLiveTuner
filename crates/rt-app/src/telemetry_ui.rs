//! Telemetry tab: the Live and Log file views, graph layouts, and the activity
//! overview for the timeline. Compare is in `log_compare_ui`.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::Ui;
use rt_agent::history::History;
use rt_comms::log_compare::{Lane, tagged_header};
use rt_comms::worker::{LogData, read_log_csv};

use super::{RtApp, Tab};
use crate::telemetry_graph::{
    ALL_COLORS, Channel, GAP_S, Graphs, LineColors, Style, Trace, View, channel_list, decimate,
    graph_list, timeline, with_unit,
};
use crate::theme;

/// Steps in the timeline's activity overview.
pub(crate) const ACTIVITY_BUCKETS: usize = 480;
const LAYOUT_FILE: &str = "graph_layouts.json";

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum TelemView {
    #[default]
    Live,
    File,
    Compare,
}

/// The live view as it was when it was paused. Logging goes on without it.
#[derive(Clone)]
struct Paused {
    history: Arc<History>,
    left: f64,
}

/// A column of the open log file.
struct FileColumn {
    index: usize,
    lane: Lane,
    name: String,
    unit: String,
    flat: bool,
}

#[derive(Default)]
struct Overview {
    graphs: Graphs,
    made: Option<Instant>,
    span: (f64, f64),
    cells: Vec<ActivityBucket>,
}

#[derive(Default)]
struct Layouts {
    root: PathBuf,
    saved: BTreeMap<String, Graphs>,
    current: String,
    name: String,
    armed: Option<String>,
    /// The file exists but could not be read, so it must not be replaced.
    unreadable: bool,
    error: String,
}

pub(crate) struct Telemetry {
    pub view: TelemView,
    /// One set of graphs for all three views.
    pub graphs: Graphs,
    pub colors: LineColors,
    pub filter: String,
    pub window_s: f64,
    /// Time under the pointer, from the last frame.
    pub cursor: Option<f64>,
    file_left: f64,
    paused: Option<Paused>,
    /// Live columns and their graph keys.
    live: (Vec<(String, String)>, Vec<Lane>),
    file: Vec<FileColumn>,
    overview: Overview,
    layouts: Layouts,
}

impl Default for Telemetry {
    fn default() -> Self {
        Self {
            view: TelemView::default(),
            graphs: Graphs::default(),
            colors: LineColors::default(),
            filter: String::new(),
            window_s: 30.0,
            cursor: None,
            file_left: 0.0,
            paused: None,
            live: Default::default(),
            file: Vec::new(),
            overview: Overview::default(),
            layouts: Layouts::default(),
        }
    }
}

/// A live column's value at `t` seconds, unless its last sample is too old.
fn held(history: &History, i: usize, t: f64) -> Option<f64> {
    let (time, v) = history.column(i)?.at((t * 1e6) as i64)?;
    (t - time as f64 / 1e6 <= GAP_S).then_some(v)
}

impl Telemetry {
    /// Redo the activity strip of the graphed live channels twice a second,
    /// and at once when other channels are graphed.
    fn refresh_overview(
        &mut self,
        history: &History,
        span: (f64, f64),
        channels: &[Channel],
        index: &[usize],
    ) {
        let recent = |made: Instant| made.elapsed() <= Duration::from_millis(500);
        if self.overview.made.is_some_and(recent) && self.overview.graphs == self.graphs {
            return;
        }
        let shown = channels
            .iter()
            .zip(index)
            .filter(|(c, _)| self.graphs.contains(&c.lane))
            .filter_map(|(c, &i)| {
                let all = history.column(i)?.window(i64::MIN, i64::MAX);
                Some((c.name.as_str(), all.map(|(t, v)| (t as f64 / 1e6, v))))
            });
        let cells = activity(span, ACTIVITY_BUCKETS, shown);
        self.overview = Overview {
            cells,
            graphs: self.graphs.clone(),
            made: Some(Instant::now()),
            span,
        };
    }

    /// Show a log file that finished loading.
    pub fn open_file(&mut self, log: &LogData) {
        let columns = log.names.iter().zip(&log.columns).enumerate();
        self.file = columns
            .filter_map(|(index, (header, values))| {
                let mut values = values.iter().copied().filter(|v| v.is_finite());
                // Recordings list every channel. Skip those never logged.
                let first = values.next()?;
                let lane = Lane::from_header(header);
                let (name, unit) = split_header(header, &lane);
                Some(FileColumn {
                    index,
                    name,
                    unit,
                    flat: values.all(|v| v == first),
                    lane,
                })
            })
            .collect();
        self.view = TelemView::File;
        self.file_left = 0.0;
        self.cursor = None;
        self.overview = Overview::default();
    }

    /// Width and graph choices, at the right end of each view's toolbar.
    pub fn view_controls(&mut self, ui: &mut Ui, root: &Path) {
        self.layout_menu(ui, root);
        egui::ComboBox::from_id_salt("telem_window")
            .width(60.0)
            .selected_text(format!("{:.0} s", self.window_s))
            .show_ui(ui, |ui| {
                for s in [5.0, 10.0, 30.0, 60.0] {
                    ui.selectable_value(&mut self.window_s, s, format!("{s:.0} s"));
                }
            });
        ui.label("Show");
    }

    fn layout_menu(&mut self, ui: &mut Ui, root: &Path) {
        if self.layouts.root != root {
            self.layouts = Layouts::open(root);
        }
        let layouts = &mut self.layouts;
        let title = if layouts.saved.get(&layouts.current) == Some(&self.graphs) {
            format!("Graphs: {} \u{25be}", layouts.current)
        } else {
            "Graphs \u{25be}".to_owned()
        };
        theme::sticky_menu(ui, &title, |ui| {
            let (mut apply, mut delete) = (None, None);
            for (name, graphs) in &layouts.saved {
                ui.horizontal(|ui| {
                    if ui.button(name).clicked() {
                        apply = Some((name.clone(), graphs.clone()));
                    }
                    if theme::confirm_delete(ui, &mut layouts.armed, name, "Delete") {
                        delete = Some(name.clone());
                    }
                });
            }
            if let Some((name, graphs)) = apply {
                self.graphs = graphs;
                layouts.current = name;
                ui.close();
            }
            if let Some(name) = delete {
                let mut next = layouts.saved.clone();
                next.remove(&name);
                layouts.store(next);
            }
            if !layouts.saved.is_empty() {
                ui.separator();
            }
            ui.label("Save these graphs as");
            ui.horizontal(|ui| {
                let edit = egui::TextEdit::singleline(&mut layouts.name).desired_width(160.0);
                theme::text_field(ui, edit);
                let name = layouts.name.trim().to_owned();
                let ready =
                    !layouts.unreadable && !name.is_empty() && self.graphs != Graphs::default();
                if ui.add_enabled(ready, egui::Button::new("Save")).clicked() {
                    let mut next = layouts.saved.clone();
                    next.insert(name.clone(), self.graphs.clone());
                    if layouts.store(next) {
                        layouts.current = name;
                        layouts.name.clear();
                    }
                }
            });
            if !layouts.error.is_empty() {
                ui.colored_label(theme::BAD, &layouts.error);
            }
        });
    }
}

impl Layouts {
    fn open(root: &Path) -> Self {
        let mut layouts = Self {
            root: root.to_owned(),
            ..Default::default()
        };
        let body = match std::fs::read(root.join(LAYOUT_FILE)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return layouts,
            body => body.map_err(|e| e.to_string()),
        };
        match body.and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string())) {
            Ok(saved) => {
                let saved: BTreeMap<String, Vec<Vec<Lane>>> = saved;
                layouts.saved = saved.into_iter().map(|(k, g)| (k, Graphs(g))).collect();
            }
            Err(e) => {
                layouts.unreadable = true;
                layouts.error = format!("{LAYOUT_FILE} cannot be read: {e}");
            }
        }
        layouts
    }

    fn store(&mut self, next: BTreeMap<String, Graphs>) -> bool {
        let path = self.root.join(LAYOUT_FILE);
        let plain: BTreeMap<_, _> = next.iter().map(|(name, g)| (name, &g.0)).collect();
        match rt_core::fsutil::write_json_atomic(&path, &plain) {
            Ok(()) => {
                self.error.clear();
                self.saved = next;
                true
            }
            Err(e) => {
                self.error = format!("Not saved: {e}");
                false
            }
        }
    }
}

/// "Boost [psi]" as it is written, split into name and unit.
fn split_header(header: &str, lane: &Lane) -> (String, String) {
    let header = header.trim();
    let cut = lane.unit.as_ref().and(header.rfind(['[', '(']));
    cut.map_or_else(
        || (header.to_owned(), String::new()),
        |i| {
            let unit = header[i + 1..].trim_end_matches([']', ')']);
            (header[..i].trim().to_owned(), unit.trim().to_owned())
        },
    )
}

/// One step of the timeline: how much the channels moved, 0 to 1 against the
/// rest of the recording, and whether a knock event happened. Knock
/// correction and advance are ordinary signals, not events.
#[derive(Clone, Copy, Default, PartialEq)]
pub struct ActivityBucket {
    pub score: f32,
    pub knock: bool,
}

pub fn log_activity_overview(
    ld: &LogData,
    buckets: usize,
    include: Option<&HashSet<String>>,
) -> Vec<ActivityBucket> {
    let (Some(&first), Some(&last)) = (ld.times_ms.first(), ld.times_ms.last()) else {
        return vec![ActivityBucket::default(); buckets];
    };
    let columns = ld
        .names
        .iter()
        .zip(&ld.columns)
        .filter(|(name, _)| include.is_none_or(|set| set.contains(*name)))
        .map(|(name, col)| {
            let points = ld.times_ms.iter().copied().zip(col.iter().copied());
            (name.as_str(), points)
        });
    activity((first, last), buckets, columns)
}

/// The same overview for any channels, given as a name and its (time, value)s.
pub(crate) fn activity<'a, P>(
    (t_lo, t_hi): (f64, f64),
    buckets: usize,
    columns: impl Iterator<Item = (&'a str, P)>,
) -> Vec<ActivityBucket>
where
    P: Iterator<Item = (f64, f64)> + Clone,
{
    let mut raw = vec![0f64; buckets];
    let mut seen = vec![false; buckets];
    let mut knock_hit = vec![false; buckets];
    if buckets == 0 {
        return Vec::new();
    }
    let span = (t_hi - t_lo).max(1e-9);
    let bucket_of = |t: f64| -> usize {
        (((t - t_lo) / span) * buckets as f64).clamp(0.0, (buckets - 1) as f64) as usize
    };
    let is_knock_event = |name: &str| -> bool {
        let n = name.to_lowercase();
        n.contains("knock") && !n.contains("correction") && !n.contains("advance")
    };
    // "activity" = how much each parameter MOVED in this bucket, as a
    // fraction of its own full-log swing. Steady signals (cruise RPM,
    // coolant) contribute ~0; pulls, tip-ins, gear snaps and throttle
    // stabs light up. Mean |value| would just report "engine on".
    let mut bmin = vec![0f64; buckets];
    let mut bmax = vec![0f64; buckets];
    for (name, points) in columns {
        let (vmin, vmax) =
            points
                .clone()
                .fold((f64::INFINITY, f64::NEG_INFINITY), |mut a, (_, v)| {
                    if v.is_finite() {
                        a.0 = a.0.min(v);
                        a.1 = a.1.max(v);
                    }
                    a
                });
        if !vmin.is_finite() || vmax - vmin < 1e-12 {
            continue; // constant column carries no signal
        }
        let range = vmax - vmin;
        let knock = is_knock_event(name);
        bmin.fill(f64::INFINITY);
        bmax.fill(f64::NEG_INFINITY);
        for (t, v) in points.filter(|p| p.1.is_finite()) {
            let b = bucket_of(t);
            if knock {
                // Subaru knock sensor raw: -1 is the NO-EVENT sentinel
                // and 0 is equally quiescent. Only values past the
                // sentinel (retard magnitude, e.g. -8) are real hits --
                // abs()>0 flagged every sample and painted the strip
                // solid red on any car logging its knock columns.
                if v < -1.0 {
                    knock_hit[b] = true; // knock event: always red
                }
                continue;
            }
            if v < bmin[b] {
                bmin[b] = v;
            }
            if v > bmax[b] {
                bmax[b] = v;
            }
            seen[b] = true;
        }
        for b in 0..buckets {
            if bmin[b].is_finite() {
                raw[b] += (bmax[b] - bmin[b]) / range;
            }
        }
    }
    // contrast normalization against THIS log's own baseline: hundreds
    // of columns all wiggle a little, so absolute scores saturate.
    // p60 -> black, p95 -> brightest. A perfectly uniform log has no
    // standout moments and reads as one quiet neutral band instead of
    // a wall of red.
    let mut sorted: Vec<f64> = raw
        .iter()
        .enumerate()
        .filter(|(b, _)| seen[*b])
        .map(|(_, s)| *s)
        .collect();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pct = |q: f64| -> f64 {
        if sorted.is_empty() {
            0.0
        } else {
            let i = ((sorted.len() as f64 - 1.0) * q).round() as usize;
            sorted[i]
        }
    };
    // p10/p99 (not p60/p95): sparse single-column events still reach
    // full brightness because a handful of hot buckets never move p99
    let (lo, hi) = (pct(0.10), pct(0.99));
    let flat = hi - lo < 1e-9;
    (0..buckets)
        .map(|b| {
            if knock_hit[b] {
                ActivityBucket {
                    score: 1.0,
                    knock: true,
                }
            } else if !seen[b] {
                ActivityBucket::default()
            } else if flat {
                // uniform activity everywhere: nothing stands out
                ActivityBucket {
                    score: 0.4,
                    knock: false,
                }
            } else {
                ActivityBucket {
                    score: (((raw[b] - lo) / (hi - lo)).clamp(0.0, 1.0)) as f32,
                    knock: false,
                }
            }
        })
        .collect()
}

impl RtApp {
    pub(super) fn telemetry_tab(&mut self, ui: &mut Ui) {
        egui::Panel::top("telem_views").show(ui, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                for (view, label) in [
                    (TelemView::Live, "Live"),
                    (TelemView::File, "Log file"),
                    (TelemView::Compare, "Compare"),
                ] {
                    if theme::view_tab(ui, self.telem.view == view, label) {
                        self.telem.cursor = None;
                        self.telem.view = view;
                        if view == TelemView::Compare && self.log_comparison.is_empty() {
                            let open = self.log_data.iter().map(|l| l.path.clone()).collect();
                            self.log_comparison.load(open);
                        }
                    }
                }
            });
            ui.add_space(4.0);
        });
        self.telem.colors.count = ALL_COLORS;
        if self.telem.view == TelemView::Compare {
            let root = self.session.store_root.lock().unwrap().clone();
            if let Some(draft) = self.log_comparison.show(ui, &mut self.telem, &root) {
                self.set_ai_open(true);
                self.assist.explanation = None;
                self.chat_input = draft;
            }
            return;
        }
        egui::Panel::top("telem_tools").show(ui, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| self.telemetry_tools(ui));
            ui.add_space(2.0);
        });
        if self.telem.view == TelemView::File {
            self.file_view(ui);
        } else {
            self.live_view(ui);
        }
    }

    fn telemetry_tools(&mut self, ui: &mut Ui) {
        if self.telem.view == TelemView::Live {
            if self.telem.paused.is_some() {
                if ui.add(theme::primary_button("Back to live")).clicked() {
                    self.telem.paused = None;
                }
            } else {
                let history = self.session.history.lock().unwrap();
                let pause = ui
                    .add_enabled(!history.is_empty(), egui::Button::new("Pause"))
                    .on_hover_text("Hold the graphs still. Logging and recording continue.");
                if pause.clicked() {
                    self.telem.paused = Some(Paused {
                        history: Arc::new(history.clone()),
                        left: f64::INFINITY,
                    });
                }
            }
        } else if ui.button("Open log\u{2026}").clicked()
            && let Some(path) = rfd::FileDialog::new()
                .add_filter("Log files", &["csv", "log", "rlt"])
                .set_title("View log in telemetry")
                .pick_file()
        {
            self.start_log_load(path);
        }
        let root = self.session.store_root.lock().unwrap().clone();
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            self.telem.view_controls(ui, &root);
            if self.telem.view == TelemView::File {
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    if self.log_loading {
                        ui.spinner();
                    }
                    ui.add(egui::Label::new(&self.log_note).truncate());
                });
            }
        });
    }

    /// Enter comparison mode and asynchronously add saved recordings.
    pub fn start_log_overlay(&mut self, paths: Vec<PathBuf>) {
        self.tab = Tab::Telemetry;
        self.telem.view = TelemView::Compare;
        self.log_comparison.load(paths);
    }

    /// harvest one finished parse (what draw_frame's loop drains;
    /// exposed so tests can assert the channel wiring itself)
    pub fn poll_log_load(&mut self) -> Option<Result<LogData, String>> {
        self.log_rx.try_recv().ok()
    }

    /// spawn a background CSV parse; the result lands in log_rx and
    /// draw_frame's harvest loop clears the spinner (seam so the
    /// wiring is testable without the modal file dialog)
    pub fn start_log_load(&mut self, path: PathBuf) {
        self.log_loading = true;
        self.log_note = "Loading\u{2026}".into();
        self.telem.view = TelemView::File;
        let tx = self.log_tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(read_log_csv(&path).map_err(|e| e.to_string()));
        });
    }

    /// The channels being logged, and their column numbers. Values are the
    /// latest ones, or those held at `at` seconds.
    fn live_channels(&self, history: &History, at: Option<f64>) -> (Vec<usize>, Vec<Channel>) {
        let snapshot = self.session.worker.latest.load_full();
        let mut index = Vec::new();
        let mut channels = Vec::new();
        for (i, (name, unit)) in self.telem.live.0.iter().enumerate() {
            if snapshot.enabled.get(i) != Some(&true) {
                continue;
            }
            let value = match at {
                Some(t) => held(history, i, t).unwrap_or(f64::NAN),
                None => snapshot.values.get(i).copied().unwrap_or(f64::NAN),
            };
            let detail = match self.live_source(i, name) {
                Some(source) => (source.label().to_owned(), source.color()),
                None => (String::new(), theme::MUTED),
            };
            index.push(i);
            channels.push(Channel {
                lane: self.telem.live.1[i].clone(),
                name: name.clone(),
                unit: unit.clone(),
                detail,
                value: with_unit(value, unit),
                graph_value: with_unit(value, unit),
                flat: history
                    .column(i)
                    .is_some_and(|c| !c.is_empty() && c.is_flat()),
                apart: false,
            });
        }
        (index, channels)
    }

    fn live_view(&mut self, ui: &mut Ui) {
        let columns = self.session.column_list();
        if self.telem.live.0 != columns {
            let lanes = columns
                .iter()
                .map(|(n, u)| Lane::from_header(&tagged_header(n, u)));
            self.telem.live.1 = lanes.collect();
            self.telem.live.0 = columns;
            self.telem.paused = None; // its columns are numbered differently
        }
        let paused = self.telem.paused.clone();
        let current = self.session.history.clone();
        let guard = paused.is_none().then(|| current.lock().unwrap());
        let history: &History = match (&paused, &guard) {
            (Some(p), _) => &p.history,
            (_, Some(g)) => g,
            _ => unreachable!("either paused or following"),
        };

        let events = self.session.worker.markers.events();
        let seconds = |t: i64| t as f64 / 1e6;
        let markers: Vec<_> = events
            .iter()
            .map(|m| (seconds(m.t_micros), m.label.as_str(), theme::GOOD))
            .collect();
        let (lo, mut hi) = match history.span() {
            Some((a, b)) => (seconds(a), seconds(b)),
            None => markers.first().map_or((0.0, 0.0), |m| (m.0, m.0)),
        };
        if paused.is_none() {
            hi = markers.iter().fold(hi, |hi, m| hi.max(m.0));
        }
        let left = paused.as_ref().map_or(f64::INFINITY, |p| p.left);
        let (from, to) = window(lo, hi, left, self.telem.window_s);
        let cursor = self.telem.cursor.filter(|t| (from..=to).contains(t));
        let at = cursor.or(paused.is_some().then_some(to));

        let (index, channels) = self.live_channels(history, at);

        let telem = &mut self.telem;
        telem.refresh_overview(history, (lo, hi), &channels, &index);

        let foot = match (cursor, &paused) {
            (Some(t), _) => format!("Values at {t:.2} s"),
            (None, Some(_)) => format!("Paused at {to:.1} s. Logging continues."),
            _ => "Latest values".to_owned(),
        };
        let empty = if channels.is_empty() {
            "No graphs \u{2014} nothing is being logged. Choose channels on the Logger tab first."
        } else {
            "No graphs \u{2014} click a channel in the list to graph it. To log more channels, \
             use the Logger tab."
        };
        let view = View {
            from,
            to,
            markers: &markers,
            cursor,
        };
        let traces = |k: usize, steps: usize| {
            let i = index[k];
            let points = history.column(i).into_iter().flat_map(|c| {
                c.window((from * 1e6) as i64, (to * 1e6) as i64)
                    .map(|(t, v)| (seconds(t), v))
            });
            vec![Trace {
                style: Style::Solid,
                caption: String::new(),
                runs: decimate(points, (from, to), steps, GAP_S),
                at_cursor: cursor.and_then(|t| held(history, i, t)),
            }]
        };
        let text = (foot.as_str(), empty);
        if let Some(left) = panes(ui, telem, &channels, (lo, hi), &view, text, traces) {
            let history = match &paused {
                Some(p) => p.history.clone(),
                None => Arc::new(history.clone()),
            };
            telem.paused = Some(Paused { history, left });
        }
    }

    fn file_view(&mut self, ui: &mut Ui) {
        let telem = &mut self.telem;
        let Some(log) = &self.log_data else {
            theme::main_area(ui, |ui| {
                ui.colored_label(
                    theme::MUTED,
                    "Open a saved log to graph it. No adapter is needed.",
                );
            });
            return;
        };
        let times = &log.times_ms;
        let markers: Vec<_> = log
            .markers
            .iter()
            .map(|m| (m.time_ms / 1e3, m.label.as_str(), theme::GOOD))
            .collect();
        let ends = times
            .first()
            .zip(times.last())
            .map(|(a, b)| (a / 1e3, b / 1e3));
        let (lo, hi) = markers
            .iter()
            .map(|m| (m.0, m.0))
            .chain(ends)
            .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
            .unwrap_or_default();
        let (from, to) = window(lo, hi, telem.file_left, telem.window_s);
        let cursor = telem.cursor.filter(|t| (from..=to).contains(t));
        let at = cursor.unwrap_or(to);
        let held = |column: &FileColumn, t: f64| {
            let end = times.partition_point(|&x| x <= t * 1e3);
            let values = &log.columns[column.index];
            (0..end)
                .rev()
                .take_while(|&i| t * 1e3 - times[i] <= GAP_S * 1e3)
                .map(|i| values[i])
                .find(|v| v.is_finite())
        };
        let channels: Vec<_> = telem
            .file
            .iter()
            .map(|c| {
                let value = with_unit(held(c, at).unwrap_or(f64::NAN), &c.unit);
                let unit = if c.unit.is_empty() {
                    "no unit"
                } else {
                    &c.unit
                };
                Channel {
                    lane: c.lane.clone(),
                    name: c.name.clone(),
                    unit: c.unit.clone(),
                    detail: (unit.to_owned(), theme::MUTED),
                    value: value.clone(),
                    graph_value: value,
                    flat: c.flat,
                    apart: false,
                }
            })
            .collect();

        if telem.overview.made.is_none() || telem.overview.graphs != telem.graphs {
            let shown = telem.file.iter().filter(|c| telem.graphs.contains(&c.lane));
            let names: HashSet<_> = shown.map(|c| log.names[c.index].clone()).collect();
            telem.overview = Overview {
                cells: log_activity_overview(log, ACTIVITY_BUCKETS, Some(&names)),
                graphs: telem.graphs.clone(),
                made: Some(Instant::now()),
                span: ends.unwrap_or_default(),
            };
        }
        let columns: Vec<_> = telem
            .file
            .iter()
            .map(|c| (c.index, cursor.and_then(|t| held(c, t))))
            .collect();
        let view = View {
            from,
            to,
            markers: &markers,
            cursor,
        };
        let traces = |k: usize, steps: usize| {
            let start = times.partition_point(|&t| t < from * 1e3).saturating_sub(1);
            let end = (times.partition_point(|&t| t <= to * 1e3) + 1).min(times.len());
            let (column, at_cursor) = columns[k];
            let values = &log.columns[column];
            let points = (start.min(end)..end).map(|i| (times[i] / 1e3, values[i]));
            vec![Trace {
                style: Style::Solid,
                caption: String::new(),
                runs: decimate(points, (from, to), steps, GAP_S),
                at_cursor,
            }]
        };
        let foot = format!("Values at {at:.2} s");
        let text = (
            foot.as_str(),
            "No graphs \u{2014} click a channel in the list to graph it.",
        );
        if let Some(left) = panes(ui, telem, &channels, (lo, hi), &view, text, traces) {
            telem.file_left = left;
        }
    }
}

/// The visible part of `lo..hi`: `width` seconds from `left`, kept inside.
pub(crate) fn window(lo: f64, hi: f64, left: f64, width: f64) -> (f64, f64) {
    let width = width.min((hi - lo).max(0.001));
    let from = left.clamp(lo, (hi - width).max(lo));
    (from, from + width)
}

/// Channel list, timeline, graphs and footer. `traces` gets a channel and how
/// many steps fit on screen. Returns where the window should start after the
/// timeline was used.
fn panes(
    ui: &mut Ui,
    telem: &mut Telemetry,
    channels: &[Channel],
    (lo, hi): (f64, f64),
    view: &View,
    (foot, empty): (&str, &str),
    traces: impl Fn(usize, usize) -> Vec<Trace>,
) -> Option<f64> {
    let mut moved = None;
    footer(ui, foot);
    side_list(ui, telem, channels);
    theme::main_area(ui, |ui| {
        if hi > lo || !view.markers.is_empty() {
            let o = &telem.overview;
            moved = timeline(ui, (lo, hi), &o.cells, o.span, view);
            ui.add_space(4.0);
        }
        if !channels.iter().any(|c| telem.graphs.contains(&c.lane)) {
            ui.colored_label(theme::MUTED, empty);
            telem.cursor = None;
            return;
        }
        let steps = ui.available_width().max(100.0) as usize;
        show_graphs(ui, telem, channels, view, |k| traces(k, steps));
    });
    moved.map(|t| t - (view.to - view.from) / 2.0)
}

pub(crate) fn side_list(ui: &mut Ui, telem: &mut Telemetry, channels: &[Channel]) {
    egui::Panel::left("telem_params")
        .resizable(true)
        .default_size(300.0)
        .size_range(220.0..=560.0)
        .show(ui, |ui| {
            channel_list(ui, &mut telem.filter, &mut telem.graphs, channels);
        });
}

pub(crate) fn footer(ui: &mut Ui, text: &str) {
    egui::Panel::bottom("telem_foot").show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(text);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                for (name, color, width) in
                    [("Marker", theme::GOOD, 2.0), ("Knock", theme::BAD, 9.0)]
                {
                    ui.label(name);
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(9.0, 9.0), egui::Sense::hover());
                    let mark = egui::Rect::from_center_size(rect.center(), egui::vec2(width, 9.0));
                    ui.painter().rect_filled(mark, 0.0, color);
                }
            });
        });
    });
}

/// The graphs, and the pointer time they share.
pub(crate) fn show_graphs(
    ui: &mut Ui,
    telem: &mut Telemetry,
    channels: &[Channel],
    view: &View,
    traces: impl Fn(usize) -> Vec<Trace>,
) {
    let (graphs, colors) = (&mut telem.graphs, &mut telem.colors);
    let cursor = egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            graph_list(ui, graphs, colors, channels, view, traces)
        })
        .inner;
    if cursor != telem.cursor {
        // Values and the other graphs follow in the next frame.
        telem.cursor = cursor;
        ui.ctx().request_repaint();
    }
}
