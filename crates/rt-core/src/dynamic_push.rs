//! MerpMod dynamic push v1. The wire carries signal IDs, never memory addresses.
pub const REQUEST_ID: u32 = 0x642;
pub const DATA_ID: u32 = 0x643;
pub const SELECT: u8 = 0xD1;
pub const DATA: u8 = 0xD2;
pub const VERSION: u8 = 1;
pub const PERIOD_MS: u8 = 10;
pub const CAPABILITY: [u8; 8] = [0xD0, b'R', b'L', b'T', VERSION, 0xFF, 2, PERIOD_MS];
pub const LEASE_MS: u64 = 2000;
pub const RENEW_MS: u64 = 500;
pub const STALE_MS: u64 = 250;

pub struct Signal {
    pub id: u8,
    pub name: &'static str,
    pub unit: &'static str,
    pub multiplier: f64,
}

pub const SIGNALS: [Signal; 8] = [
    Signal {
        id: 1,
        name: "Push RPM",
        unit: "rpm",
        multiplier: 1.0,
    },
    Signal {
        id: 2,
        name: "Push Manifold Relative Pressure",
        unit: "kPa",
        multiplier: 10.0,
    },
    Signal {
        id: 3,
        name: "Push Throttle Plate",
        unit: "%",
        multiplier: 100.0,
    },
    Signal {
        id: 4,
        name: "Push Coolant Temperature",
        unit: "°C",
        multiplier: 100.0,
    },
    Signal {
        id: 5,
        name: "Push Wideband Lambda",
        unit: "λ",
        multiplier: 1000.0,
    },
    Signal {
        id: 6,
        name: "Push Current Gear",
        unit: "",
        multiplier: 1.0,
    },
    Signal {
        id: 7,
        name: "Push CAN Ethanol",
        unit: "%",
        multiplier: 100.0,
    },
    Signal {
        id: 8,
        name: "Push Fuel Pressure Differential",
        unit: "kPa",
        multiplier: 10.0,
    },
];

pub fn signal(id: u8) -> Option<&'static Signal> {
    SIGNALS.get(usize::from(id.checked_sub(1)?))
}

pub fn by_name(name: &str) -> Option<&'static Signal> {
    SIGNALS.iter().find(|s| s.name == name)
}

#[derive(Debug, Default, Eq, PartialEq, Clone, Copy)]
pub struct Selection([u8; 2]);

impl Selection {
    pub fn new(ids: &[u8]) -> Option<Self> {
        match ids {
            [] => Some(Self::default()),
            [a] if signal(*a).is_some() => Some(Self([*a, 0])),
            [a, b] if a != b && signal(*a).is_some() && signal(*b).is_some() => {
                Some(Self([*a, *b]))
            }
            _ => None,
        }
    }

    pub fn ids(self) -> [u8; 2] {
        self.0
    }

    pub fn is_empty(self) -> bool {
        self.0[0] == 0
    }

    pub fn frame(self, token: u8) -> [u8; 8] {
        [SELECT, token, self.0[0], self.0[1], 0, 0, 0, 0]
    }

    pub fn from_frame(data: &[u8]) -> Option<(Self, u8)> {
        if let [SELECT, token, a, b, 0, 0, 0, 0] = *data {
            let selection = match (a, b) {
                (0, 0) => Self::new(&[]),
                (a, 0) => Self::new(&[a]),
                (a, b) => Self::new(&[a, b]),
            }?;
            Some((selection, token))
        } else {
            None
        }
    }
}

pub fn decode_sample(data: &[u8], selection: Selection, token: u8) -> Option<[Option<f64>; 2]> {
    let [DATA, t, a, ah, al, b, bh, bl] = *data else {
        return None;
    };
    if t != token
        || selection.is_empty()
        || [a, b] != selection.ids()
        || (b == 0 && [bh, bl] != [0, 0])
    {
        return None;
    }
    let decode = |id, hi, lo| {
        let raw = i16::from_be_bytes([hi, lo]);
        (raw != i16::MIN).then_some(f64::from(raw) / signal(id)?.multiplier)
    };
    Some([decode(a, ah, al), decode(b, bh, bl)])
}
