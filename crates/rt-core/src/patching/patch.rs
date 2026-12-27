// Derived from SharpTune (GPL v3 or later). See patching/mod.rs.

//! One patch file: what it changes, and applying or removing it.

use super::Result;
use super::srec::{Blobs, write_records};
use crate::rom_hooks::{Hook, RomHooks};

/// Original ROM content is stored at its ROM address plus this.
const BASELINE: u32 = 0xFF00_0000;
const ECU_ID_CHANGE: &str = "ECU ID Patch";
const METADATA: u32 = 0x8000_1000;
const VERSION: u32 = 9;
/// Builds that ask for a VIN licence check. SharpTune refuses them too.
const VIN_VERSION: u32 = 10_000 + VERSION;

mod op {
    pub const VERSION: u32 = 0x1234_0000;
    pub const CALIBRATION_ID: u32 = 0x1234_0001;
    pub const PATCH: u32 = 0x1234_0002;
    pub const REPLACE_4: u32 = 0x1234_0003;
    pub const NEW_PATCH: u32 = 0x1234_0004;
    pub const AUTHOR: u32 = 0x1234_0008;
    pub const BUILD: u32 = 0x1234_0009;
    pub const JSR_HOOK: u32 = 0x1234_000A;
    pub const ECU_ID: u32 = 0x1234_000B;
    pub const INFO: u32 = 0x1234_000D;
    pub const MOD_ID: u32 = 0x1234_000F;
    pub const COPY_PATCH: u32 = 0x1234_0012;
    pub const REPLACE_LAST_2: u32 = 0x1234_0013;
    pub const COPY_NEW_PATCH: u32 = 0x1234_0014;
}
/// Ends the metadata, and the text fields in it.
pub(super) const END: u32 = 0x0009_0009;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    /// Replaces known content.
    Replace,
    /// Fills erased flash (0xFF).
    New,
    /// Replaces a `jsr @Rn` and the instruction after it.
    JsrHook,
}

#[derive(Debug, Clone)]
pub struct Change {
    pub name: String,
    pub start: u32,
    kind: Kind,
    payload: Vec<u8>,
    /// Expected original content. `None` when the file does not hold it.
    baseline: Option<Vec<u8>>,
}

impl Change {
    pub fn len(&self) -> usize {
        self.payload.len()
    }

    pub fn is_empty(&self) -> bool {
        self.payload.is_empty()
    }

    fn slice<'a>(&self, rom: &'a [u8]) -> Result<&'a [u8]> {
        let start = self.start as usize;
        rom.get(start..start + self.len())
            .ok_or_else(|| format!("{} is outside the ROM", self.label()))
    }

    fn label(&self) -> String {
        let name = if self.name.is_empty() {
            "unnamed change"
        } else {
            &self.name
        };
        format!("{name} at {:X}", self.start)
    }

    fn check_original(&self, rom: &[u8]) -> Result<()> {
        let now = self.slice(rom)?;
        let ok = match (self.kind, &self.baseline) {
            (Kind::New, _) => now.iter().all(|b| *b == 0xFF),
            (Kind::JsrHook, _) => {
                let masked: Vec<u8> = now
                    .iter()
                    .zip([0xF0, 0xFF, 0, 0])
                    .map(|(b, m)| b & m)
                    .collect();
                masked == [0x40, 0x0B, 0, 0]
            }
            (Kind::Replace, Some(b)) => now == b,
            (Kind::Replace, None) => {
                return Err(format!(
                    "{}: the patch file has no original content for it (is this an unfinished build file?)",
                    self.label()
                ));
            }
        };
        ok.then_some(()).ok_or_else(|| {
            let why = match self.kind {
                Kind::New => "the ROM is not empty there",
                _ => "the ROM has other content",
            };
            format!("{}: {why}", self.label())
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Mod {
    /// Calibration ID that the patch is for.
    pub initial_cal_id: String,
    /// Identifier of the patched ROM.
    pub ident: String,
    pub ident_address: u32,
    pub initial_ecu_id: String,
    pub final_ecu_id: String,
    pub author: String,
    pub build: String,
    pub info: String,
    pub changes: Vec<Change>,
    /// Changes that SharpTune skips, because an earlier one has their name.
    pub skipped: Vec<String>,
    pub(super) blobs: Blobs,
}

/// How a patch relates to a ROM.
#[derive(Debug, Clone, PartialEq)]
pub enum State {
    /// The ROM is an unpatched match.
    Applicable,
    /// The ROM contains this patch.
    Applied,
    /// Neither. Holds the reasons it cannot be applied.
    Incompatible(Vec<String>),
}

impl Mod {
    pub fn load(path: &std::path::Path) -> Result<Self> {
        Self::parse(&super::read(path)?).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let text = std::str::from_utf8(bytes).map_err(|_| "this is not an S-record file")?;
        let blobs = Blobs::parse(text)?;
        let metadata = blobs
            .tail(METADATA)
            .filter(|m| m.len() >= 10)
            .ok_or("this patch file does not contain metadata")?
            .to_vec();
        let mut m = Self {
            author: "Unknown Author".into(),
            build: "Unknown Build".into(),
            blobs,
            ..Self::default()
        };
        m.read_header(&mut Cursor::new(&metadata))?;
        let ids = m.changes.len();
        m.read_changes(&mut Cursor::new(&metadata))?;
        if m.changes.len() == ids {
            return Err("this patch file contains no patches".into());
        }
        super::safe_file_name("the calibration ID", &m.initial_cal_id)?;
        super::safe_file_name("the patch identifier", &m.ident)?;
        super::safe_file_name("the build name", &m.build)?;
        Ok(m)
    }

    fn add(&mut self, change: Change) {
        if self.changes.iter().any(|c| c.name == change.name) {
            self.skipped.push(change.label());
        } else {
            self.changes.push(change);
        }
    }

    fn read_header(&mut self, c: &mut Cursor) -> Result<()> {
        if c.u32()? != op::VERSION {
            return Err("the patch metadata does not start with a version".into());
        }
        match c.u32()? {
            VERSION => {}
            VIN_VERSION => {
                return Err("this patch needs a VIN licence check, which is not supported".into());
            }
            v => {
                return Err(format!(
                    "this patch needs format version {v}, not {VERSION}"
                ));
            }
        }
        let mut cal = None;
        let mut ecu = None;
        while c.more(8) {
            match c.u32()? {
                op::CALIBRATION_ID => {
                    let (address, len) = (c.u32()?, c.u32()? as usize);
                    let (from, mut to) = (c.cal_id()?, c.cal_id()?);
                    if to.to_ascii_lowercase().contains("ffffffff") {
                        // A placeholder: mark the original ID instead.
                        let at = from.len().checked_sub(3).ok_or("bad calibration ID")?;
                        to = format!("{}MM{}", &from[..at], &from[at + 2..]);
                    }
                    if from.len() != len || to.len() != len {
                        return Err("the calibration ID has the wrong length".into());
                    }
                    self.initial_cal_id = from.clone();
                    cal = Some((address, from.into_bytes(), to.into_bytes()));
                }
                op::MOD_ID => {
                    self.ident_address = c.u32()?;
                    self.ident = c.text().ok_or("the patch identifier is incomplete")?;
                }
                op::ECU_ID => {
                    let (address, digits) = (c.u32()?, c.u32()? as usize);
                    let from = c.text().ok_or("the ECU ID is incomplete")?;
                    c.u32()?;
                    let to = c.text().ok_or("the new ECU ID is incomplete")?;
                    self.initial_ecu_id = from.to_ascii_uppercase();
                    self.final_ecu_id = to.to_ascii_uppercase();
                    ecu = Some((address, digits));
                }
                op::AUTHOR => self.author = c.text().ok_or("the author is incomplete")?,
                op::BUILD => self.build = c.text().ok_or("the build name is incomplete")?,
                op::INFO => {
                    let text = c.text().ok_or("the description is incomplete")?;
                    self.info = text.replace("__", "\n");
                }
                END => break,
                _ => {}
            }
        }
        let (address, from, to) = cal.ok_or("the patch metadata has no calibration ID")?;
        self.add(Change {
            name: "Calibration ID Patch".into(),
            start: address,
            kind: Kind::Replace,
            payload: to,
            baseline: Some(from),
        });
        let (address, digits) = ecu.ok_or("the patch metadata has no ECU ID")?;
        if self.final_ecu_id.contains("FFFFFFFF") {
            // A placeholder: use the version digits of the patch identifier.
            let version = self.ident.split(".v").nth(1).ok_or("bad ECU ID")?;
            let id = version.replace('.', "");
            self.final_ecu_id = {
                let len = self.initial_ecu_id.len();
                format!("{id:F<len$}").to_uppercase()
            };
        }
        let id = |text: &str| {
            hex_bytes(text)
                .filter(|_| text.len() == digits)
                .ok_or_else(|| format!("the ECU ID \"{text}\" is not valid"))
        };
        let (from, to) = (id(&self.initial_ecu_id)?, id(&self.final_ecu_id)?);
        self.add(Change {
            name: ECU_ID_CHANGE.into(),
            start: address,
            kind: Kind::Replace,
            payload: to,
            baseline: Some(from),
        });
        Ok(())
    }

    fn read_changes(&mut self, c: &mut Cursor) -> Result<()> {
        while c.more(8) {
            let code = c.u32()?;
            let change = match code {
                op::PATCH | op::NEW_PATCH | op::COPY_PATCH | op::COPY_NEW_PATCH => {
                    // Copy patches are linked at another address than they run at.
                    let copy = matches!(code, op::COPY_PATCH | op::COPY_NEW_PATCH);
                    let linked = copy.then(|| c.u32()).transpose()?;
                    let (start, end) = (c.u32()?, c.u32()?);
                    let name = c.name();
                    let len = end
                        .checked_sub(start)
                        .filter(|len| *len < 0x100_0000 && start < BASELINE)
                        .ok_or_else(|| format!("{name}: bad address range {start:X}-{end:X}"))?
                        as usize
                        + 1;
                    let payload = self
                        .blobs
                        .bytes(linked.unwrap_or(start), len)
                        .ok_or_else(|| format!("{name} at {start:X}: its new content is missing"))?
                        .to_vec();
                    let new = matches!(code, op::NEW_PATCH | op::COPY_NEW_PATCH);
                    Change {
                        baseline: self.stored_baseline(start, len),
                        kind: if new { Kind::New } else { Kind::Replace },
                        name,
                        start,
                        payload,
                    }
                }
                op::REPLACE_4 | op::REPLACE_LAST_2 => {
                    let skip = if code == op::REPLACE_4 { 0 } else { 2 };
                    let start = c.u32()?;
                    let (old, new) = (c.u32()?.to_be_bytes(), c.u32()?.to_be_bytes());
                    Change {
                        name: c.name(),
                        start: start.checked_add(skip).ok_or("bad patch address")?,
                        kind: Kind::Replace,
                        payload: new[skip as usize..].to_vec(),
                        baseline: Some(old[skip as usize..].to_vec()),
                    }
                }
                op::JSR_HOOK => {
                    let start = c.u32()?;
                    Change {
                        name: c.name(),
                        start,
                        kind: Kind::JsrHook,
                        payload: vec![0xF0, 0x48, 0x00, 0x09],
                        baseline: self.stored_baseline(start, 4),
                    }
                }
                END => break,
                _ => continue,
            };
            self.add(change);
        }
        Ok(())
    }

    /// The places where this patch replaces one address or value.
    pub fn hooks(&self) -> RomHooks {
        let word = |bytes: &[u8]| bytes.try_into().ok().map(u32::from_be_bytes);
        let hook = |c: &Change| {
            word(&c.payload)?;
            let stock = word(c.baseline.as_deref()?)?;
            let hook = Hook {
                address: c.start,
                stock,
            };
            (c.kind == Kind::Replace).then(|| (c.name.clone(), hook))
        };
        let ecu_id = self.changes.iter().find(|c| c.name == ECU_ID_CHANGE);
        RomHooks {
            ecu_id: ecu_id.map_or(0, |c| c.start),
            hooks: self.changes.iter().filter_map(hook).collect(),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(name: &str, start: u32, old: u32, new: u32) -> Self {
        Self {
            changes: vec![Change {
                name: name.into(),
                start,
                kind: Kind::Replace,
                payload: new.to_be_bytes().into(),
                baseline: Some(old.to_be_bytes().into()),
            }],
            ..Self::default()
        }
    }

    fn stored_baseline(&self, start: u32, len: usize) -> Option<Vec<u8>> {
        let start = start.checked_add(BASELINE)?;
        self.blobs.bytes(start, len).map(<[u8]>::to_vec)
    }

    /// Take missing original content from the stock ROM, and return the
    /// records that keep it all in the finished patch file.
    pub fn take_baselines(&mut self, rom: &[u8]) -> Result<String> {
        let mut records = String::new();
        for change in &mut self.changes {
            let now = change.slice(rom)?.to_vec();
            write_records(&mut records, change.start.wrapping_add(BASELINE), &now);
            change.baseline.get_or_insert(now);
        }
        Ok(records)
    }

    fn applicable(&self, rom: &[u8]) -> std::result::Result<(), Vec<String>> {
        let checks = self.changes.iter().map(|c| c.check_original(rom));
        let problems: Vec<_> = checks.filter_map(Result::err).collect();
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems)
        }
    }

    /// Changed tables are fine: new areas may hold edited maps by now.
    fn applied(&self, rom: &[u8]) -> bool {
        self.changes.iter().all(|c| {
            c.slice(rom)
                .is_ok_and(|now| c.kind == Kind::New || now == c.payload)
        })
    }

    pub fn state(&self, rom: &[u8]) -> State {
        match self.applicable(rom) {
            Ok(()) => State::Applicable,
            Err(_) if self.applied(rom) => State::Applied,
            Err(problems) => State::Incompatible(problems),
        }
    }

    pub fn apply(&self, rom: &[u8]) -> Result<Vec<u8>> {
        self.applicable(rom).map_err(|problems| {
            let first: Vec<_> = problems.iter().take(5).map(String::as_str).collect();
            format!(
                "the patch does not fit this ROM ({} of {} changes)\n  {}",
                problems.len(),
                self.changes.len(),
                first.join("\n  ")
            )
        })?;
        let mut out = rom.to_vec();
        for c in &self.changes {
            out[c.start as usize..][..c.len()].copy_from_slice(&c.payload);
        }
        // Two changes that overlap would leave the first one incomplete.
        for c in &self.changes {
            if c.slice(&out)? != c.payload {
                return Err(format!("{}: another change overwrites it", c.label()));
            }
        }
        Ok(out)
    }

    pub fn remove(&self, rom: &[u8]) -> Result<Vec<u8>> {
        if !self.applied(rom) {
            return Err("this ROM does not contain the patch".into());
        }
        let mut out = rom.to_vec();
        for c in &self.changes {
            let target = &mut out[c.start as usize..][..c.len()];
            match (&c.baseline, c.kind) {
                (_, Kind::New) => target.fill(0xFF),
                (Some(b), _) => target.copy_from_slice(b),
                (None, _) => {
                    return Err(format!(
                        "{}: the patch file does not hold the original content",
                        c.label()
                    ));
                }
            }
        }
        Ok(out)
    }

    /// Debug and testing builds are riskier than releases.
    pub fn experimental(&self) -> bool {
        let build = self.build.to_ascii_lowercase();
        build.contains("debug") || build.contains("testing")
    }

    /// Description for a log or a window.
    pub fn summary(&self) -> String {
        let mut text = format!(
            "For ROM:   {}\nCreates:   {}\nBuild:     {}\nAuthor:    {}\nChanges:   {}",
            self.initial_cal_id,
            self.ident,
            self.build,
            self.author,
            self.changes.len()
        );
        if !self.info.trim().is_empty() {
            text.push_str(&format!("\nInfo:      {}", self.info.trim()));
        }
        for name in &self.skipped {
            text.push_str(&format!(
                "\nWARNING: {name} is NOT applied, another change has the same name"
            ));
        }
        text
    }

    /// Every change and every block of the file.
    pub fn dump(&self) -> String {
        let mut text = self.summary();
        for c in &self.changes {
            text.push_str(&format!(
                "\n{:08X}-{:08X} {:?} {}",
                c.start,
                c.start as usize + c.len() - 1,
                c.kind,
                c.name
            ));
        }
        for b in &self.blobs.0 {
            text.push_str(&format!("\nblock {:08X}, {} bytes", b.start, b.data.len()));
        }
        text
    }
}

pub(super) fn hex_bytes(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

/// Reads the big-endian metadata that the MerpMod build emits.
pub(super) struct Cursor<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    /// More than `n` bytes are left.
    pub fn more(&self, n: usize) -> bool {
        self.data.len() > self.at + n
    }

    pub fn u32(&mut self) -> Result<u32> {
        let word = self
            .data
            .get(self.at..self.at + 4)
            .ok_or("the patch metadata ends too early")?;
        self.at += 4;
        Ok(u32::from_be_bytes(word.try_into().unwrap()))
    }

    /// Text up to the next word for which `stop` holds. That word is next,
    /// unless it is an end marker and `eat_end` is set.
    pub fn text_until(&mut self, stop: impl Fn(u32) -> bool, eat_end: bool) -> Option<String> {
        let from = self.at;
        while self.more(4) {
            let word = self.u32().ok()?;
            if stop(word) || word == END {
                let raw = &self.data[from..self.at - 4];
                if word != END || !eat_end {
                    self.at -= 4;
                }
                let len = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
                return Some(raw[..len].iter().map(|b| *b as char).collect());
            }
        }
        None
    }

    fn text(&mut self) -> Option<String> {
        let text = self.text_until(|w| w > 0x1234_0000 && w <= op::COPY_NEW_PATCH, false)?;
        Some(text.replace('"', ""))
    }

    fn name(&mut self) -> String {
        self.text().unwrap_or_else(|| "UNKNOWN PATCH".into())
    }

    /// A 16-byte field, filled up with zeros.
    fn cal_id(&mut self) -> Result<String> {
        let field = self
            .data
            .get(self.at..self.at + 16)
            .ok_or("the patch metadata ends in a calibration ID")?;
        self.at += 16;
        let len = field.iter().position(|b| *b == 0).unwrap_or(16);
        if !field[..len].is_ascii() || field[len..].iter().any(|b| *b != 0) {
            return Err("the patch metadata has a damaged calibration ID".into());
        }
        Ok(field[..len].iter().map(|b| *b as char).collect())
    }
}
