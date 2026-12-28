//! Push-v2 wire compatibility. Some channel catalogs are built in, others are
//! learned from files ([`crate::push_catalogs`]). The ECU's idle beacon identifies which catalog it carries.
use crate::params::ParamDef;

// The firmware advertises this fixed protocol revision.
const KEY: [u8; 4] = 0x5FAB1BD5u32.to_be_bytes();
/// One row per firmware signal, in ID order. The first four rows also name
/// the matching `builtin_param_set` parameters. It must match the firmware.
const CATALOG: &str = include_str!("push_v2_a2tb000n.tsv");

/// The column names, in the first line of each catalog.
pub(crate) const HEADER: &str = "id\tsource\twire_scale\tname\tunit\tgain\tbias\tbuiltin\tbuiltin_unit\tbuiltin_gain\tbuiltin_bias\taddress\tdtype\tbuiltin_address\tbuiltin_dtype";

/// Per-target channel catalog. The firmware embeds its catalog key in the
/// idle beacon and requires every control frame to echo it back; A2TB000N
/// remains the default for existing builds and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub enum CatalogId {
    #[default]
    A2Tb000n,
    A2Tb000nKnock,
    A2Ui001L,
    /// A2UI001L builds with the enlarged RAM-tune window; the MerpMod
    /// variables moved, so the addresses differ from `A2Ui001L`.
    A2Ui001LLarge,
    Az1G202G,
    /// From a file on this PC.
    Learned(&'static crate::push_catalogs::Learned),
}

/// CRC-32 of the embedded A2UI001L catalog text; mirrors the firmware's
/// tools/generate_push_v2.py output (PUSH_V2_CATALOG_KEY). The in-file
/// drift test pins this constant to the include_str! bytes.
const A2UI_KEY: [u8; 4] = 0xF876749Eu32.to_be_bytes();
const A2UI_CATALOG: &str = include_str!("push_v2_a2ui001l.tsv");

const A2UI_LARGE_KEY: [u8; 4] = 0xD16AFA24u32.to_be_bytes();
const A2UI_LARGE_CATALOG: &str = include_str!("push_v2_a2ui001l_large.tsv");

const STI_KEY: [u8; 4] = 0xF583A24Bu32.to_be_bytes();
const STI_CATALOG: &str = include_str!("push_v2_az1g202g.tsv");

const KNOCK_KEY: [u8; 4] = 0x3EDD62F0u32.to_be_bytes();
const KNOCK_CATALOG: &str = concat!(
    include_str!("push_v2_a2tb000n.tsv"),
    include_str!("push_v2_a2tb000n_knock.tsv"),
);

impl CatalogId {
    /// The built-in ones.
    pub(crate) const ALL: [Self; 5] = [
        Self::A2Tb000n,
        Self::A2Tb000nKnock,
        Self::A2Ui001L,
        Self::A2Ui001LLarge,
        Self::Az1G202G,
    ];

    pub fn key(self) -> [u8; 4] {
        match self {
            Self::A2Tb000n => KEY,
            Self::A2Tb000nKnock => KNOCK_KEY,
            Self::A2Ui001L => A2UI_KEY,
            Self::A2Ui001LLarge => A2UI_LARGE_KEY,
            Self::Az1G202G => STI_KEY,
            Self::Learned(list) => list.key,
        }
    }
    pub fn capability(self) -> [u8; 8] {
        let k = self.key();
        [0xD3, b'R', b'L', 0x82, k[0], k[1], k[2], k[3]]
    }
    /// The beacon of builds that send up to [`MAX_FAST`] channels at 100 Hz.
    pub fn wide_capability(self) -> [u8; 8] {
        let mut beacon = self.capability();
        beacon[3] = 0x83;
        beacon
    }
    pub(crate) fn catalog(self) -> &'static str {
        match self {
            Self::A2Tb000n => CATALOG,
            Self::A2Tb000nKnock => KNOCK_CATALOG,
            Self::A2Ui001L => A2UI_CATALOG,
            Self::A2Ui001LLarge => A2UI_LARGE_CATALOG,
            Self::Az1G202G => STI_CATALOG,
            Self::Learned(list) => &list.tsv,
        }
    }
    fn everything() -> impl Iterator<Item = Self> {
        let learned = crate::push_catalogs::all().into_iter().map(Self::Learned);
        Self::ALL.into_iter().chain(learned)
    }
    /// The ECU idle beacon names its catalog by key; unknown keys match none.
    pub fn known(data: &[u8]) -> Option<Self> {
        Self::everything().find(|c| data == c.capability() || data == c.wide_capability())
    }
}

fn conversion_matches(def: &ParamDef, gain: f64, offset: f64) -> bool {
    [0.0, 1.0, 17.0, 100.0, 251.0]
        .into_iter()
        .all(|x| (def.formula.apply(x) - (x * gain + offset)).abs() < 1e-7)
}

// v1 and v2 share the same CAN IDs; only v2 is selected by the host.
pub const DATA_ID: u32 = crate::dynamic_push::DATA_ID;
pub const REQUEST_ID: u32 = crate::dynamic_push::REQUEST_ID;
pub const CAPABILITY: [u8; 8] = [0xD3, b'R', b'L', 0x82, KEY[0], KEY[1], KEY[2], KEY[3]];
pub const LEASE_MS: u64 = 2000;

pub fn supports(data: &[u8]) -> bool {
    CatalogId::known(data).is_some()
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
/// For discovery before receiving a beacon. Live sessions use binding_for.
pub fn binding(def: &ParamDef) -> Option<Binding> {
    CatalogId::everything().find_map(|c| binding_for(c, def))
}

/// Match against one target's catalog only.
pub fn binding_for(catalog: CatalogId, def: &ParamDef) -> Option<Binding> {
    binding_in(catalog.catalog(), def)
}

fn binding_in(tsv: &str, def: &ParamDef) -> Option<Binding> {
    if def.virtual_src {
        return None;
    }
    let dtype = format!("{:?}", def.dtype);
    for line in tsv.lines().skip(1) {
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

/// Most 100 Hz channels any build sends. Builds with the 0x82 beacon stop
/// at [`MAX_FAST_OLD`]; the connected ECU's own limit is in its status.
pub const MAX_FAST: u32 = 18;
pub const MAX_FAST_OLD: u32 = 12;
pub const MAX_SLOW: u32 = 48;
pub const MAX_IDS: usize = 64;
/// Channels in each known catalog.
pub const MAX_CHANNELS: usize = 60;
pub const MAX_GENERATIONS: u8 = 64;
pub const BEGIN: u8 = 0xD6;
pub const CHUNK: u8 = 0xD7;
pub const COMMIT: u8 = 0xD8;
pub const RENEW: u8 = 0xD9;
pub const RELEASE: u8 = 0xDA;

pub fn control(op: u8, token: u8) -> [u8; 8] {
    control_in(CatalogId::default(), op, token)
}

/// Control frames must echo the catalog key of the ECU they came from.
pub fn control_in(catalog: CatalogId, op: u8, token: u8) -> [u8; 8] {
    let k = catalog.key();
    [op, token, 0, 0, k[0], k[1], k[2], k[3]]
}

fn layout_crc(bytes: &[u8; 16]) -> [u8; 4] {
    fingerprint_binary(bytes).to_be_bytes()
}
pub(crate) fn fingerprint_binary(bytes: &[u8]) -> u32 {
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
    /// Frame indices this build uses for 100 Hz; 20 Hz ones follow.
    fast_frames: u8,
}
impl Layout {
    /// Transport validation only. Production selects IDs via verified Bindings.
    pub fn new(fast: u64, slow: u64) -> Option<Self> {
        Self::with_max_fast(fast, slow, MAX_FAST_OLD)
    }
    /// `max_fast` is the ECU's limit, from its beacon.
    pub fn with_max_fast(fast: u64, slow: u64, max_fast: u32) -> Option<Self> {
        (fast & slow == 0 && fast.count_ones() <= max_fast && slow.count_ones() <= MAX_SLOW)
            .then_some(Self {
                fast,
                slow,
                fast_frames: max_fast.div_ceil(3) as u8,
            })
    }
    pub fn is_empty(self) -> bool {
        self.fast | self.slow == 0
    }
    pub fn within_production_catalog(self) -> bool {
        (64 - (self.fast | self.slow).leading_zeros()) as usize <= 60
    }
    pub fn request(self, token: u8, step: u8) -> [u8; 8] {
        self.request_in(CatalogId::default(), token, step)
    }
    /// BEGIN/CHUNK/COMMIT frames echo the active catalog's key (BEGIN only;
    /// CHUNK carries layout bytes, COMMIT a layout CRC — neither embeds it).
    pub fn request_in(self, catalog: CatalogId, token: u8, step: u8) -> [u8; 8] {
        assert!(token < MAX_GENERATIONS && step < 6 && !self.is_empty());
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&self.fast.to_le_bytes());
        bytes[8..].copy_from_slice(&self.slow.to_le_bytes());
        match step {
            0 => control_in(catalog, BEGIN, token),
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
        let (mut mask, offset) = match index.checked_sub(self.fast_frames) {
            None => (self.fast, index),
            Some(slow) => (self.slow, slow),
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
    /// The ECU announced push v2; `None` means its catalog key is unknown.
    V2Idle {
        catalog: Option<CatalogId>,
        max_fast: u32,
    },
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
    if let [0xD3, b'R', b'L', tag @ (2 | 0x82 | 0x83), ..] = data {
        return SharedDataKind::V2Idle {
            catalog: CatalogId::known(data),
            max_fast: if *tag == 0x83 { MAX_FAST } else { MAX_FAST_OLD },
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
    if u32::from(fragment_index) >= (MAX_FAST + MAX_SLOW) / 3 {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The embedded catalog text must hash to the pinned wire key, or the
    /// firmware and host would silently disagree about which ECU this is.
    #[test]
    fn catalog_keys_match_embedded_tsv_crc32() {
        assert_eq!(
            fingerprint_binary(KNOCK_CATALOG.as_bytes()),
            u32::from_be_bytes(KNOCK_KEY)
        );
        assert_eq!(
            fingerprint_binary(CATALOG.as_bytes()),
            u32::from_be_bytes(KEY)
        );
        assert_eq!(
            fingerprint_binary(A2UI_CATALOG.as_bytes()),
            u32::from_be_bytes(A2UI_KEY)
        );
        assert_eq!(
            fingerprint_binary(A2UI_LARGE_CATALOG.as_bytes()),
            u32::from_be_bytes(A2UI_LARGE_KEY)
        );
    }

    #[test]
    fn known_capability_identifies_each_target() {
        assert_eq!(CatalogId::known(&CAPABILITY), Some(CatalogId::A2Tb000n));
        let sti = CatalogId::Az1G202G;
        assert_eq!(
            fingerprint_binary(STI_CATALOG.as_bytes()),
            u32::from_be_bytes(STI_KEY)
        );
        assert_eq!(CatalogId::known(&sti.capability()), Some(sti));
        let layout = Layout::new(1 << 62, 0).unwrap();
        assert_eq!(layout.request_in(sti, 1, 0)[4..], STI_KEY);
        assert_eq!(layout.request_in(sti, 1, 2)[7], 0x40);
        let a2ui = CatalogId::A2Ui001L.capability();
        assert_eq!(CatalogId::known(&a2ui), Some(CatalogId::A2Ui001L));
        assert_eq!(a2ui, [0xD3, b'R', b'L', 0x82, 0xF8, 0x76, 0x74, 0x9E]);
        let large = CatalogId::A2Ui001LLarge;
        assert_eq!(CatalogId::known(&large.capability()), Some(large));
        let mut wrong = a2ui;
        wrong[7] ^= 1;
        assert_eq!(CatalogId::known(&wrong), None);
    }

    #[test]
    fn control_frames_echo_the_active_catalog_key() {
        assert_eq!(
            control(BEGIN, 41),
            control_in(CatalogId::A2Tb000n, BEGIN, 41)
        );
        assert_eq!(
            control_in(CatalogId::A2Ui001L, BEGIN, 41),
            [0xD6, 41, 0, 0, 0xF8, 0x76, 0x74, 0x9E]
        );
        let l = Layout::new(0x07, 0x98).unwrap();
        // COMMIT carries the layout CRC only; identical across catalogs.
        assert_eq!(
            l.request_in(CatalogId::A2Ui001L, 41, 5),
            l.request_in(CatalogId::A2Tb000n, 41, 5)
        );
        assert_eq!(
            l.request_in(CatalogId::A2Ui001L, 41, 0),
            [0xD6, 41, 0, 0, 0xF8, 0x76, 0x74, 0x9E]
        );
    }

    #[test]
    fn classify_v2_idle_beacons_carry_the_catalog() {
        assert_eq!(
            classify_shared_data(&CAPABILITY),
            SharedDataKind::V2Idle {
                catalog: Some(CatalogId::A2Tb000n),
                max_fast: MAX_FAST_OLD,
            }
        );
        assert_eq!(
            classify_shared_data(&CatalogId::A2Ui001L.capability()),
            SharedDataKind::V2Idle {
                catalog: Some(CatalogId::A2Ui001L),
                max_fast: MAX_FAST_OLD,
            }
        );
        assert_eq!(
            classify_shared_data(&CatalogId::A2Ui001LLarge.wide_capability()),
            SharedDataKind::V2Idle {
                catalog: Some(CatalogId::A2Ui001LLarge),
                max_fast: MAX_FAST,
            }
        );
        // Unsupported compact capability: recognized shape, unknown catalog.
        assert_eq!(
            classify_shared_data(&[0xD3, b'R', b'L', 2]),
            SharedDataKind::V2Idle {
                catalog: None,
                max_fast: MAX_FAST_OLD,
            }
        );
    }
}
