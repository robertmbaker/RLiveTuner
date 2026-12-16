//! Receive-only controller input. No ECU requests, serial commands or file replay in production.
mod columns;
mod simulation;
use arc_swap::{ArcSwap, ArcSwapOption};
pub(crate) use columns::Columns;
use serde::{Deserialize, Serialize};
use std::{
    io::{ErrorKind, Read},
    sync::Arc,
    time::{Duration, Instant},
};

pub const CHANNELS: [(&str, &str); 3] = [
    ("External Wideband Lambda", "lambda"),
    ("External Wideband AFR", "AFR"),
    ("External Wideband Age", "ms"),
];
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    AemAfr,
    AemLambda,
    AemStatus,
    Innovate,
}
impl Protocol {
    pub const ALL: [Self; 4] = [
        Self::AemAfr,
        Self::AemLambda,
        Self::AemStatus,
        Self::Innovate,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::AemAfr => "AEM UEGO AFR · 9600",
            Self::AemLambda => "AEM UEGO lambda · 9600",
            Self::AemStatus => "AEM lambda + status · 19200",
            Self::Innovate => "Innovate MTS LC-1 · 19200",
        }
    }
    fn baud(self) -> u32 {
        match self {
            Self::AemAfr | Self::AemLambda => 9600,
            _ => 19200,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub port: String,
    pub protocol: Protocol,
    pub stoich: f64,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            port: String::new(),
            protocol: Protocol::AemAfr,
            stoich: 14.7,
        }
    }
}
impl Config {
    pub fn validate(&self) -> Result<(), String> {
        if !(5.0..=22.0).contains(&self.stoich) {
            return Err("Stoichiometric AFR must be 5–22".into());
        }
        if self.port.is_empty() || self.port.len() > 128 || self.port.chars().any(char::is_control)
        {
            return Err("Choose a serial port".into());
        }
        Ok(())
    }
}
pub fn ports() -> Result<Vec<String>, String> {
    use crate::openport::{OP2_PID, OP2_VID};
    Ok(serialport::available_ports().map_err(|e|e.to_string())?.into_iter().filter(|p|!matches!(&p.port_type,serialport::SerialPortType::UsbPort(u) if u.vid==OP2_VID && u.pid==OP2_PID)).map(|p|p.port_name).collect())
}

#[derive(Default)]
struct Decoder {
    buf: Vec<u8>,
    overflow: bool,
    last: Option<Instant>,
}
impl Decoder {
    fn receive(&mut self, bytes: &[u8], c: &Config, state: &mut Status, now: Instant) -> bool {
        if self
            .last
            .is_some_and(|t| now.saturating_duration_since(t) > MAX_AGE)
        {
            *self = Self::default();
        }
        self.last = Some(now);
        let mut complete = false;
        for &b in bytes {
            if let Some(v) = self.feed(b, c) {
                state.update(now, v, c.stoich);
                complete = true;
            }
        }
        complete
    }
    // None = partial; Some(Observation::Invalid) invalidates the previous value immediately.
    fn feed(&mut self, b: u8, c: &Config) -> Option<Observation> {
        if c.protocol == Protocol::Innovate {
            return self.mts(b);
        }
        if !matches!(b, b'\r' | b'\n') {
            if self.buf.len() < 96 {
                self.buf.push(b)
            } else {
                self.overflow = true
            }
            return None;
        }
        if self.buf.is_empty() && !self.overflow {
            return None;
        }
        let value = if self.overflow { None } else { self.aem(c) };
        self.buf.clear();
        self.overflow = false;
        Some(value.unwrap_or(Observation::Invalid))
    }
    fn aem(&self, c: &Config) -> Option<Observation> {
        let mut fields = std::str::from_utf8(&self.buf).ok()?.split('\t');
        let first = fields.next()?.trim();
        if !first.bytes().all(|x| x.is_ascii_digit() || x == b'.') {
            return None;
        }
        let raw = first.parse::<f64>().ok()?;
        let value = match c.protocol {
            Protocol::AemAfr if fields.next().is_none() && (5.0..=30.).contains(&raw) => {
                raw / c.stoich
            }
            Protocol::AemLambda if fields.next().is_none() => raw,
            Protocol::AemStatus => {
                let (status, error) = (fields.next()?, fields.next()?);
                if fields.next().is_some() || status.is_empty() || error.is_empty() {
                    return None;
                }
                if error != "No-errors" {
                    return Some(Observation::Sensor("fault"));
                }
                match status {
                    "Ready" => raw,
                    "Warmup" | "Warm-up" => return Some(Observation::Sensor("warmup")),
                    "Calibration" => return Some(Observation::Sensor("calibration")),
                    _ => return None,
                }
            }
            _ => return None,
        };
        Some(Observation::lambda(Some(value)))
    }

    // MTS length is a count of two-byte words. Only decode a first-channel O2 sensor.
    fn mts(&mut self, b: u8) -> Option<Observation> {
        if self.buf.is_empty() {
            if b & 0xb2 == 0xb2 {
                self.buf.push(b)
            }
            return None;
        }
        if self.buf.len() == 1 && b & 0x80 == 0 {
            self.buf.clear();
            return Some(Observation::Invalid);
        }
        if self.buf.len() >= 2 && b & 0x80 != 0 {
            self.buf.clear();
            if b & 0xb2 == 0xb2 {
                self.buf.push(b)
            }
            return Some(Observation::Invalid);
        }
        self.buf.push(b);
        let words = (((self.buf[0] & 1) as usize) << 7) | usize::from(self.buf[1] & 127);
        if self.buf.len() < 2 + 2 * words {
            return None;
        }
        // LC-1 function bits 4:2; the 13-bit payload is NOT lambda for
        // status functions (RomRaider MTSSensorInputFunction / InnovateRunner).
        let result = match self.buf.as_slice() {
            [_, _, a, _, h, l, ..] if a & 0x62 == 0x42 && h & 64 == 0 => {
                let raw = (u16::from(*h) << 7) | u16::from(*l);
                match (a >> 2) & 7 {
                    0 => Observation::lambda(Some(0.5 + f64::from(raw) / 1000.)),
                    1 => Observation::Sensor("oxygen"),
                    2 => Observation::Sensor("calibration"),
                    3 => Observation::Sensor("calibration_required"),
                    4 => Observation::Sensor("warmup"),
                    5 => Observation::Sensor("heater_calibration"),
                    6 => Observation::Fault(raw),
                    _ => Observation::Sensor("flash_level"),
                }
            }
            _ => Observation::Invalid,
        };
        self.buf.clear();
        Some(result)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
enum Observation {
    Lambda(f64),
    Sensor(&'static str),
    Fault(u16),
    #[default]
    Invalid,
}
impl Observation {
    fn lambda(v: Option<f64>) -> Self {
        v.filter(|x| (0.5..=2.0).contains(x))
            .map_or(Self::Invalid, Self::Lambda)
    }
}

#[derive(Serialize, Debug)]
pub struct Health {
    pub link: &'static str,
    pub sensor: &'static str,
    pub code: Option<u16>,
    pub hz: f64,
    pub age_ms: Option<f64>,
}
const MAX_AGE: Duration = Duration::from_millis(500);
#[derive(Default, Clone)]
pub struct Status {
    at: Option<Instant>,
    observation: Observation,
    rate_start: Option<Instant>,
    intervals: u32,
    hz: f64,
    reading: Option<(f64, f64)>,
    pub error: Option<String>,
    pub valid: u64,
    pub rejected: u64,
}
impl Status {
    fn update(&mut self, t: Instant, v: Observation, stoich: f64) {
        // Count batched frames too; never divide by a zero read interval.
        if self
            .at
            .is_none_or(|last| t.saturating_duration_since(last) > MAX_AGE)
        {
            self.rate_start = Some(t);
            self.intervals = 0;
            self.hz = 0.;
        } else if let Some(start) = self.rate_start {
            self.intervals += 1;
            let span = t.saturating_duration_since(start).as_secs_f64();
            if span > 0. {
                self.hz = f64::from(self.intervals) / span;
            }
            if span >= 1. {
                self.rate_start = Some(t);
                self.intervals = 0;
            }
        }
        self.at = Some(t);
        self.observation = v;
        self.reading = if let Observation::Lambda(x) = v {
            self.valid += 1;
            Some((x, x * stoich))
        } else {
            self.rejected += 1;
            None
        };
    }
    /// Age and rate refer to received frames, including non-lambda status reports.
    pub fn health(&self, now: Instant) -> Health {
        let age = self.at.and_then(|t| now.checked_duration_since(t));
        let link = if self.error.is_some() {
            "error"
        } else if self.at.is_none() {
            "waiting"
        } else if age.is_none_or(|dt| dt > MAX_AGE) {
            "stale"
        } else if self.observation == Observation::Invalid {
            "corrupt"
        } else {
            "live"
        };
        let (sensor, code) = match self.observation {
            Observation::Lambda(_) => ("ready", None),
            Observation::Sensor(s) => (s, None),
            Observation::Fault(n) => ("fault", Some(n)),
            Observation::Invalid => ("unknown", None),
        };
        Health {
            link,
            sensor,
            code,
            hz: if self.error.is_none() && age.is_some_and(|dt| dt <= MAX_AGE) {
                self.hz
            } else {
                0.
            },
            age_ms: age.map(|dt| dt.as_secs_f64() * 1000.),
        }
    }

    pub fn sample(&self, now: Instant) -> Option<[f64; 3]> {
        let age = now.checked_duration_since(self.at?)?;
        let (lambda, afr) = self.reading?;
        (self.error.is_none() && age <= MAX_AGE).then_some([lambda, afr, age.as_secs_f64() * 1000.])
    }
    pub fn state(&self, now: Instant) -> &'static str {
        if self.error.is_some() {
            "error"
        } else if self.at.is_none() {
            "waiting"
        } else if self.reading.is_none() {
            "invalid"
        } else if self.sample(now).is_none() {
            "stale"
        } else {
            "live"
        }
    }
}

#[derive(Default)]
pub struct Wideband {
    active: Arc<ArcSwapOption<Feed>>,
}
pub struct Feed {
    pub simulated: bool,
    pub config: Config,
    pub status: ArcSwap<Status>,
}
impl Wideband {
    pub fn is_simulated(&self) -> bool {
        self.active.load().as_ref().is_some_and(|f| f.simulated)
    }
    pub fn current(&self) -> Option<Arc<Feed>> {
        self.active.load_full()
    }
    pub fn stop(&self) {
        self.active.store(None)
    }
    // A UI snapshot may retain the Feed after stop. Tie reader lifetime to
    // slot identity instead, and never replace a concurrent successful start.
    fn launch(
        &self,
        feed: Arc<Feed>,
        reader: impl FnOnce(&dyn Fn() -> Option<Arc<Feed>>) + Send + 'static,
    ) -> Result<(), String> {
        if self
            .active
            .compare_and_swap(&None::<Arc<Feed>>, Some(feed.clone()))
            .is_some()
        {
            return Err("Disconnect the current wideband first".into());
        }
        let slot = Arc::downgrade(&self.active);
        let owner = Arc::downgrade(&feed);
        let current = move || {
            let f = slot.upgrade()?.load_full()?;
            Arc::ptr_eq(&f, &owner.upgrade()?).then_some(f)
        };
        let name = if feed.simulated {
            "wideband-sim"
        } else {
            "wideband"
        };
        if let Err(e) = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || reader(&current))
        {
            self.active.compare_and_swap(&Some(feed), None);
            return Err(e.to_string());
        }
        Ok(())
    }
    pub fn start(&self, c: Config) -> Result<(), String> {
        c.validate()?;
        if self.current().is_some() {
            return Err("Disconnect the current wideband first".into());
        }
        if !ports()?.contains(&c.port) {
            return Err("Port not present or reserved for OpenPort".into());
        }
        let feed = Arc::new(Feed {
            simulated: false,
            config: c.clone(),
            status: ArcSwap::from_pointee(Status::default()),
        });
        self.launch(feed, move |current| {
            let mut state = Status::default();
            let result = (|| -> Result<(), String> {
                if current().is_none() {
                    return Ok(());
                }
                let mut port = serialport::new(&c.port, c.protocol.baud())
                    .timeout(Duration::from_millis(50))
                    .open()
                    .map_err(|e| e.to_string())?;
                let mut decoder = Decoder::default();
                let mut buf = [0; 128];

                while current().is_some() {
                    let n = match port.read(&mut buf) {
                        Ok(0) => return Err("Serial input closed".into()),
                        Ok(n) => n,
                        Err(e)
                            if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::Interrupted) =>
                        {
                            continue;
                        }
                        Err(e) => return Err(e.to_string()),
                    };
                    if decoder.receive(&buf[..n], &c, &mut state, Instant::now())
                        && let Some(f) = current()
                    {
                        f.status.store(Arc::new(state.clone()));
                    }
                }
                Ok(())
            })();
            if let Err(e) = result
                && let Some(f) = current()
            {
                state.error = Some(e);
                f.status.store(Arc::new(state))
            }
        })
    }
}

#[cfg(test)]
mod tests;
