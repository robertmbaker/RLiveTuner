//! A2TB000N wire compatibility. The expanded catalog is an optional external input.
use crate::params::ParamDef;

// The firmware advertises this fixed protocol revision. The four mock bindings
// use our own builtin_param_set labels, units and conversions.
const KEY: [u8; 4] = 0x5FAB1BD5u32.to_be_bytes();
// For a default install, match only the four signals defined by the simulator.
// No expansion of the user's XML by name alone.
fn builtin_binding(def: &ParamDef) -> Option<Binding> {
    use crate::defs::{E_MAP_REL, E_TPS, P_CLT, P_RPM};
    use crate::dtype::DType;
    let (id, gain, offset, scale) =
        match (def.name.as_str(), def.unit.as_str(), def.address, def.dtype) {
            ("RPM" | "Engine Speed", "rpm", P_RPM, DType::U16) => (1, 0.25, 0.0, 1.0),
            ("MapRel_Avg", "psi", E_MAP_REL, DType::F32) => (2, 0.0193, 0.0, 0.0193 / 10.0),
            ("TPS_E", "deg", E_TPS, DType::F32) => (3, 1.0, 0.0, 0.01),
            ("CLT", "°C", P_CLT, DType::U8) => (4, 1.0, -40.0, 0.01),
            _ => return None,
        };
    conversion_matches(def, gain, offset).then_some(Binding {
        id,
        scale,
        bias: 0.0,
    })
}

fn conversion_matches(def: &ParamDef, gain: f64, offset: f64) -> bool {
    [0.0, 1.0, 17.0, 100.0, 251.0]
        .into_iter()
        .all(|x| (def.formula.apply(x) - (x * gain + offset)).abs() < 1e-7)
}

fn validated_catalog(text: String) -> Option<String> {
    let text = text.replace("\r\n", "\n");
    crate::matches_sha256(
        text.as_bytes(),
        "4f9afaafa913ef34e052acdd833353ff23ae4889323b1897f4bedacfd92a8650",
    )
    .then_some(text)
}

#[test]
fn invalid_catalog_never_reaches_the_binding_parser() {
    assert!(validated_catalog("id\r\n1\tbogus\r\n".into()).is_none());
    assert!(validated_catalog(String::new()).is_none());
}

/// File name looked for in the app's settings folder.
pub const CATALOG_FILE: &str = "push_v2_a2tb000n.tsv";
static DEFAULT_CATALOG: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Use this file when `RLIVETUNER_PUSH_CATALOG` is unset. Only the app's
/// startup calls this, before any binding lookup, so tests never depend on
/// what is installed on the machine.
pub fn set_default_catalog(path: std::path::PathBuf) {
    let _ = DEFAULT_CATALOG.set(path);
}

fn read_catalog(path: &std::path::Path) -> Option<String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) => {
            log::warn!(
                "No expanded Push catalog: {}: {e}. Only built-in bindings available.",
                path.display()
            );
            return None;
        }
    };
    let verified = validated_catalog(text);
    if verified.is_some() {
        log::info!("expanded Push catalog: {}", path.display());
    } else {
        log::warn!(
            "{} is not the supported Push catalog. Only built-in bindings available.",
            path.display()
        );
    }
    verified
}

#[test]
fn missing_or_altered_catalog_file_is_rejected() {
    let path = std::env::temp_dir().join(format!("rt-push-catalog-{}.tsv", std::process::id()));
    assert!(read_catalog(&path).is_none());
    std::fs::write(&path, "id\n1\tbogus\n").unwrap();
    assert!(read_catalog(&path).is_none());
    std::fs::remove_file(path).unwrap();
}

fn catalog() -> Option<&'static str> {
    static EXTRA: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    EXTRA
        .get_or_init(|| {
            let path = std::env::var_os("RLIVETUNER_PUSH_CATALOG")
                .map(std::path::PathBuf::from)
                .or_else(|| DEFAULT_CATALOG.get().cloned())?;
            read_catalog(&path)
        })
        .as_deref()
}

/// False when only the few built-in bindings can match.
pub fn has_expanded_catalog() -> bool {
    catalog().is_some()
}

// v1 and v2 share the same CAN IDs; only v2 is selected by the host.
pub const DATA_ID: u32 = crate::dynamic_push::DATA_ID;
pub const REQUEST_ID: u32 = crate::dynamic_push::REQUEST_ID;
pub const CAPABILITY: [u8; 8] = [0xD3, b'R', b'L', 0x82, KEY[0], KEY[1], KEY[2], KEY[3]];
pub const LEASE_MS: u64 = 2000;

pub fn supports(data: &[u8]) -> bool {
    data == CAPABILITY
}

#[derive(Debug, Clone, Copy)]
pub struct Binding {
    pub id: u8,
    pub scale: f64,
    pub bias: f64,
}
impl Binding {
    pub fn decode(self, raw: i16) -> f64 {
        if raw == i16::MIN {
            f64::NAN
        } else {
            f64::from(raw) * self.scale + self.bias
        }
    }
}

/// Match the ordinary logger's name, unit, address and data type. A different
/// conversion/unit definition is Poll, not an alias with silently wrong units.
pub fn binding(def: &ParamDef) -> Option<Binding> {
    if def.virtual_src {
        return None;
    }
    let Some(catalog) = catalog() else {
        return builtin_binding(def);
    };
    let dtype = format!("{:?}", def.dtype);
    for line in catalog.lines().skip(1) {
        let c: Vec<_> = line.split('\t').collect();
        for (base, addr) in [(3, 11), (7, 13)] {
            if def.name == c[base]
                && def.unit == c[base + 1]
                && dtype == c[addr + 1]
                && u32::from_str_radix(c[addr], 16).ok() == Some(def.address)
            {
                let gain: f64 = c[base + 2].parse().ok()?;
                let bias: f64 = c[base + 3].parse().ok()?;
                // P2/P8 encode their physical values in standard SSM bytes;
                // E-series source values match the RAM type directly.
                let (poll_gain, poll_bias) = match c[0] {
                    "1" => (0.25, 0.0),
                    "4" => (gain, bias - gain * 40.0),
                    _ => (gain, bias),
                };
                if !conversion_matches(def, poll_gain, poll_bias) {
                    continue;
                }
                return Some(Binding {
                    id: c[0].parse().ok()?,
                    scale: gain / c[2].parse::<f64>().ok()?,
                    bias,
                });
            }
        }
    }
    None
}

pub const MAX_FAST: u32 = 12;
pub const MAX_SLOW: u32 = 48;
pub const MAX_IDS: usize = 64;
pub const MAX_GENERATIONS: u8 = 64;
pub const BEGIN: u8 = 0xD6;
pub const CHUNK: u8 = 0xD7;
pub const COMMIT: u8 = 0xD8;
pub const RENEW: u8 = 0xD9;
pub const RELEASE: u8 = 0xDA;

pub fn control(op: u8, token: u8) -> [u8; 8] {
    [op, token, 0, 0, KEY[0], KEY[1], KEY[2], KEY[3]]
}

fn layout_crc(bytes: &[u8; 16]) -> [u8; 4] {
    fingerprint_binary(bytes).to_be_bytes()
}
fn fingerprint_binary(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb88320 * (crc & 1));
        }
    }
    !crc
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    fast: u64,
    slow: u64,
}
impl Layout {
    /// Transport validation only. Production selects IDs via verified Bindings.
    pub fn new(fast: u64, slow: u64) -> Option<Self> {
        (fast & slow == 0 && fast.count_ones() <= MAX_FAST && slow.count_ones() <= MAX_SLOW)
            .then_some(Self { fast, slow })
    }
    pub fn is_empty(self) -> bool {
        self.fast | self.slow == 0
    }
    pub fn within_production_catalog(self) -> bool {
        (64 - (self.fast | self.slow).leading_zeros()) as usize <= 60
    }
    pub fn request(self, token: u8, step: u8) -> [u8; 8] {
        assert!(token < MAX_GENERATIONS && step < 6 && !self.is_empty());
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&self.fast.to_le_bytes());
        bytes[8..].copy_from_slice(&self.slow.to_le_bytes());
        match step {
            0 => control(BEGIN, token),
            5 => {
                let [a, b, c, d] = layout_crc(&bytes);
                [COMMIT, token, 0, 0, a, b, c, d]
            }
            _ => {
                let chunk = step - 1;
                let i = usize::from(chunk) * 4;
                [
                    CHUNK,
                    token,
                    chunk,
                    0,
                    bytes[i],
                    bytes[i + 1],
                    bytes[i + 2],
                    bytes[i + 3],
                ]
            }
        }
    }
    pub fn fragment_ids(self, index: u8) -> Option<[u8; 3]> {
        let (mut mask, offset) = match index {
            0..=3 => (self.fast, index),
            4..=19 => (self.slow, index - 4),
            _ => return None,
        };
        if mask.count_ones() <= u32::from(offset) * 3 {
            return None;
        }
        for _ in 0..offset * 3 {
            mask &= mask - 1;
        }
        Some(std::array::from_fn(|_| {
            if mask == 0 {
                return 0;
            }
            let id = mask.trailing_zeros() as u8 + 1;
            mask &= mask - 1;
            id
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SampleMetadata {
    pub generation: u8,
    pub fragment_index: u8,
    pub sequence: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SharedDataKind {
    V1Idle,
    V1Sample,
    V2Idle { catalog_matches: bool },
    V2Candidate(SampleMetadata),
    InvalidLength,
    OutsideV2Index,
}

/// Classify records already filtered to standard 0x643. These are wire shapes,
/// not acceptance decisions. v1 D0/D2 and v2 idle D3 imply index 26,
/// outside the entire v2 fragment space; never demux on a tag alone.
pub fn classify_shared_data(data: &[u8]) -> SharedDataKind {
    use crate::dynamic_push as v1;
    if data == v1::CAPABILITY {
        return SharedDataKind::V1Idle;
    }
    // Preserve detection of the unsupported compact capability and mismatched catalogs.
    if data.starts_with(&[0xD3, b'R', b'L', 0x82]) || data.starts_with(&[0xD3, b'R', b'L', 2]) {
        return SharedDataKind::V2Idle {
            catalog_matches: supports(data),
        };
    }
    let [hi, lo, a, _, _, b, _, _] = *data else {
        return SharedDataKind::InvalidLength;
    };
    if hi == v1::DATA {
        let selection = if b == 0 {
            v1::Selection::new(&[a])
        } else {
            v1::Selection::new(&[a, b])
        };
        if selection.is_some_and(|s| v1::decode_sample(data, s, lo).is_some()) {
            return SharedDataKind::V1Sample;
        }
    }
    let fragment_index = hi >> 3;
    if fragment_index > 19 {
        return SharedDataKind::OutsideV2Index;
    }
    SharedDataKind::V2Candidate(SampleMetadata {
        generation: ((hi & 7) << 3) | (lo >> 5),
        fragment_index,
        sequence: lo & 31,
    })
}

/// Standard data frame, already filtered to 0x643. Bits 15..11 index,
/// bits 10..5 generation, bits 4..0 the 100 Hz acquisition sequence.
pub fn sample(token: u8, seq: u8, index: u8, values: [i16; 3]) -> [u8; 8] {
    let [a, b] = values[0].to_be_bytes();
    let [c, d] = values[1].to_be_bytes();
    let [e, f] = values[2].to_be_bytes();
    [
        (index << 3) | (token >> 3),
        (token << 5) | (seq & 31),
        a,
        b,
        c,
        d,
        e,
        f,
    ]
}

#[derive(Default)]
pub struct Receiver {
    sequence: Option<u8>,
    fragments: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleReject {
    Length,
    Generation,
    Fragment,
    Padding,
    Sequence,
    Duplicate,
}

impl SampleReject {
    pub fn label(self) -> &'static str {
        match self {
            Self::Length => "length",
            Self::Generation => "generation",
            Self::Fragment => "fragment",
            Self::Padding => "padding",
            Self::Sequence => "sequence",
            Self::Duplicate => "duplicate",
        }
    }
}

impl Receiver {
    /// Same-mailbox FIFO, no generation reuse within a qualified transport.
    /// Caller must disarm before decoding after >=150 ms without a good frame.
    pub fn receive(
        &mut self,
        layout: Layout,
        token: u8,
        data: &[u8],
    ) -> Option<[Option<(u8, i16)>; 3]> {
        self.receive_result(layout, token, data).ok()
    }

    pub fn receive_result(
        &mut self,
        layout: Layout,
        token: u8,
        data: &[u8],
    ) -> Result<[Option<(u8, i16)>; 3], SampleReject> {
        let [hi, lo, a, b, c, d, e, f] = *data else {
            return Err(SampleReject::Length);
        };
        let got = ((hi & 7) << 3) | (lo >> 5);
        if got != token {
            return Err(SampleReject::Generation);
        }
        let index = hi >> 3;
        let seq = lo & 31;
        let ids = layout.fragment_ids(index).ok_or(SampleReject::Fragment)?;
        let raw = [[a, b], [c, d], [e, f]].map(i16::from_be_bytes);
        if ids
            .iter()
            .zip(raw)
            .any(|(&id, value)| id == 0 && value != i16::MIN)
        {
            return Err(SampleReject::Padding);
        }
        if self
            .sequence
            .is_some_and(|prev| (seq.wrapping_sub(prev) & 31) >= 16)
        {
            return Err(SampleReject::Sequence);
        }
        if self.sequence != Some(seq) {
            self.sequence = Some(seq);
            self.fragments = 0;
        }
        let bit = 1 << index;
        if self.fragments & bit != 0 {
            return Err(SampleReject::Duplicate);
        }
        self.fragments |= bit;
        Ok(std::array::from_fn(|i| {
            (ids[i] != 0).then_some((ids[i], raw[i]))
        }))
    }
}
