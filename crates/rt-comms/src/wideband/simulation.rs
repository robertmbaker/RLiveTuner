//! Mock transport. Frames go through the same byte stream as serial reads.
use super::*;

#[derive(Clone, Copy)]
enum Scenario {
    Sweep,
    Delayed,
    Fixed,
    Step,
    Warmup,
    Calibration,
    Fault,
    Dropout,
    Corrupt,
}
impl Scenario {
    fn parse(name: &str) -> Result<Self, String> {
        Ok(match name {
            "sweep" => Self::Sweep,
            "delayed" => Self::Delayed,
            "fixed" | "disagreement" => Self::Fixed,
            "step" => Self::Step,
            "warmup" => Self::Warmup,
            "calibration" => Self::Calibration,
            "fault" => Self::Fault,
            "dropout" => Self::Dropout,
            "corrupt" => Self::Corrupt,
            _ => return Err(format!("Unknown wideband simulation: {name}")),
        })
    }
    fn frame(self, c: &Config, ms: u64) -> Vec<u8> {
        use Scenario::*;
        if matches!(self, Dropout) && ms % 3000 >= 1000 {
            return Vec::new();
        }
        let lambda = match self {
            Step if ms % 4000 >= 2000 => 0.82,
            Sweep => 1. + 0.12 * (ms as f64 / 1000.).sin(),
            Delayed => 1. + 0.12 * (ms.saturating_sub(200) as f64 / 1000.).sin(),
            _ => 1.,
        };
        if c.protocol == Protocol::Innovate {
            let (tag, raw) = match self {
                Corrupt => return vec![0xb2, 0x81, 0x43, 0x13], // missing second word
                Warmup => (0x53, 50),
                Calibration => (0x4b, 0),
                Fault => (0x5b, 8),
                _ => (0x43, ((lambda - 0.5) * 1000.).round() as u16),
            };
            return vec![0xb2, 0x82, tag, 0x13, (raw >> 7) as u8, (raw & 127) as u8];
        }
        // Numeric-only controllers have no diagnostic fields. Emit a rejected
        // line rather than inventing a sensor diagnosis or a usable number.
        let line = match self {
            Corrupt => "?".into(),
            Warmup => "0.000\tWarmup\tNo-errors".into(),
            Calibration => "0.000\tCalibration\tNo-errors".into(),
            Fault => "0.000\tReady\tError".into(),
            _ if c.protocol == Protocol::AemStatus => format!("{lambda:.3}\tReady\tNo-errors"),
            _ if c.protocol == Protocol::AemAfr => {
                format!("{:.3}", (lambda * c.stoich).clamp(5., 30.))
            }
            _ => format!("{lambda:.3}"),
        };
        format!("{line}\r\n").into_bytes()
    }
}
impl Wideband {
    /// Caller must restrict this input to mock sessions. No port enumeration or I/O.
    pub fn simulate(&self, mut c: Config, scenario: &str) -> Result<(), String> {
        let scenario = Scenario::parse(scenario)?;
        if c.port.is_empty() {
            c.port = "SIM".into();
        }
        c.validate()?;
        if self.current().is_some() {
            return Err("Disconnect the current wideband first".into());
        }
        let mut decoder = Decoder::default();
        let mut state = Status::default();
        let start = Instant::now();
        decoder.receive(&scenario.frame(&c, 0), &c, &mut state, start);
        let feed = Arc::new(Feed {
            config: c.clone(),
            simulated: true,
            status: ArcSwap::from_pointee(state.clone()),
        });
        self.launch(feed, move |current| {
            loop {
                std::thread::sleep(Duration::from_millis(50));
                let Some(f) = current() else { break };
                let bytes = scenario.frame(&c, start.elapsed().as_millis() as u64);
                if !bytes.is_empty() && decoder.receive(&bytes, &c, &mut state, Instant::now()) {
                    f.status.store(Arc::new(state.clone()));
                }
            }
        })
    }
}

#[cfg(test)]
#[test]
fn mock_transport_tracks_reference_and_resumes_after_dropout() {
    let c = Config {
        protocol: Protocol::Innovate,
        ..Default::default()
    };
    let mut decoder = Decoder::default();
    let mut state = Status::default();
    let start = Instant::now();
    for (name, ms, value) in [
        ("fixed", 0, Some(1.)),
        ("disagreement", 50, Some(1.)),
        ("step", 100, Some(1.)),
        ("step", 2100, Some(0.82)),
        ("sweep", 1571, Some(1.12)),
        ("delayed", 200, Some(1.)),
        ("delayed", 1771, Some(1.12)),
        ("dropout", 0, Some(1.)),
        ("dropout", 1600, None),
        ("dropout", 3000, Some(1.)),
    ] {
        let now = start + Duration::from_millis(ms);
        let bytes = Scenario::parse(name).unwrap().frame(&c, ms);
        if !bytes.is_empty() {
            decoder.receive(&bytes, &c, &mut state, now);
        }
        assert_eq!(
            state.sample(now).map(|v| (v[0] * 1000.).round()),
            value.map(|v: f64| (v * 1000.).round()),
            "{name} at {ms}"
        );
    }
}
