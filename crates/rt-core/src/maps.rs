// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! ROM/map editor core (SPEC M3): ROM images (Intel HEX text or raw binary,
//! sniffed by content), RomRaider/MeRp-format XML definitions with `<rom
//! base=...>` inheritance + `<include>` resolution, scaling formulas, and
//! table decode/edit/encode in ROM-file-offset space (def addresses like
//! `storageaddress="0xC98F8"` are file-relative, so the image is normalized
//! to base 0; the original hex load address is kept as `origin` for
//! flash-side round trips).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::fsutil::write_atomic;
use crate::rom_identity::flashed_checksum;
use crate::{Error, Result};

// ---------------------------------------------------------------------------
// storage types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Endian {
    Big,
    Little,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ST {
    U8,
    U16,
    U32,
    I8,
    I16,
    I32,
    F32,
}

impl ST {
    pub fn parse(s: &str) -> Option<ST> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "uint8" => ST::U8,
            "int8" => ST::I8,
            "uint16" => ST::U16,
            "uint32" => ST::U32,
            "int16" => ST::I16,
            "int32" => ST::I32,
            "float" => ST::F32,
            _ => return None,
        })
    }

    pub fn size(self) -> usize {
        match self {
            ST::U8 | ST::I8 => 1,
            ST::U16 | ST::I16 => 2,
            ST::U32 | ST::I32 | ST::F32 => 4,
        }
    }

    pub fn decode(self, b: &[u8], e: Endian) -> f64 {
        let n = self.size().min(b.len());
        let b = &b[..n];
        let be = |s: &[u8]| s.iter().fold(0u64, |a, v| (a << 8) | *v as u64);
        let le = |s: &[u8]| s.iter().rev().fold(0u64, |a, v| (a << 8) | *v as u64);
        let raw = match e {
            Endian::Big => be(b),
            Endian::Little => le(b),
        };
        match self {
            ST::U8 => raw as u8 as f64,
            ST::U16 => raw as u16 as f64,
            ST::U32 => raw as u32 as f64,
            ST::I8 => raw as u8 as i8 as f64,
            ST::I16 => raw as u16 as i16 as f64,
            ST::I32 => raw as u32 as i32 as f64,
            ST::F32 => match e {
                Endian::Big => f32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f64,
                Endian::Little => f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
            },
        }
    }

    fn validate(self, raw: f64) -> Result<()> {
        if !raw.is_finite() || (self == ST::F32 && !(raw as f32).is_finite()) {
            return Err(Error::Parse(
                "value must be finite and fit in storage".into(),
            ));
        }
        Ok(())
    }

    /// Integers round to nearest and stop at the storage type's limits.
    pub fn encode(self, v: f64, e: Endian) -> Vec<u8> {
        let (lo, hi) = match self {
            ST::F32 => {
                return match e {
                    Endian::Big => (v as f32).to_be_bytes().to_vec(),
                    Endian::Little => (v as f32).to_le_bytes().to_vec(),
                };
            }
            ST::U8 => (0, u8::MAX as i64),
            ST::U16 => (0, u16::MAX as i64),
            ST::U32 => (0, u32::MAX as i64),
            ST::I8 => (i8::MIN as i64, i8::MAX as i64),
            ST::I16 => (i16::MIN as i64, i16::MAX as i64),
            ST::I32 => (i32::MIN as i64, i32::MAX as i64),
        };
        let bytes = (v.round() as i64).clamp(lo, hi).to_be_bytes();
        let mut out = bytes[bytes.len() - self.size()..].to_vec();
        if e == Endian::Little {
            out.reverse();
        }
        out
    }
}

fn parse_hex_u32(s: &str) -> Option<u32> {
    let s = s.trim().trim_start_matches("0x").trim_start_matches("0X");
    u32::from_str_radix(s, 16).ok()
}

// ---------------------------------------------------------------------------
// ROM image (Intel HEX text or raw binary, sniffed by first byte)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HexStyle {
    Segment,
    Linear,
    Binary,
}

#[derive(Debug, Clone)]
pub struct RomDoc {
    pub path: Option<PathBuf>,
    /// flash load address seen in the hex file (0 for raw binaries); all
    /// table addressing uses file offsets, so get/put index from 0
    pub origin: u32,
    pub style: HexStyle,
    pub image: Vec<u8>,
    /// pristine copy for per-table revert
    pub orig: Vec<u8>,
    /// file offsets of bytes changed this session
    pub edited: HashSet<u32>,
    /// cells and breakpoints edited here that the table's ECU RAM copy has
    /// not held: copying RAM over them would lose the edit
    rom_only: HashSet<u32>,
    /// the image as it was last read from or written to a file
    saved: Vec<u8>,
    /// ECU checksums of the revisions in files: as opened, then as saved
    revisions: Vec<u32>,
    /// another ECU checksum the user has accepted for this ROM
    accepted: Option<u32>,
}

impl RomDoc {
    pub fn load(path: &Path) -> Result<RomDoc> {
        let raw = fs::read(path)?;
        let (origin, image, style) = if raw.first() == Some(&b':') {
            let text = std::str::from_utf8(&raw).map_err(|_| {
                Error::Parse(format!(
                    "{}: starts with ':' but is not valid UTF-8",
                    path.display()
                ))
            })?;
            parse_ihex(text)?
        } else {
            (0u32, raw, HexStyle::Binary)
        };
        if image.is_empty() {
            return Err(Error::Parse("empty ROM image".into()));
        }
        // pristine copy for revert_table; load is the single choke point so
        // no caller can forget after_load() and silently break revert
        let orig = image.clone();
        let mut doc = RomDoc {
            path: Some(path.to_path_buf()),
            origin,
            style,
            saved: Vec::new(),
            image,
            orig,
            edited: HashSet::new(),
            rom_only: HashSet::new(),
            revisions: Vec::new(),
            accepted: None,
        };
        doc.mark_saved(doc.image.clone());
        Ok(doc)
    }

    /// re-snapshot the pristine baseline (call after bank-window rebasing)
    #[cfg(test)]
    pub fn after_load(&mut self) {
        self.orig = self.image.clone();
    }

    /// True while the image holds changes that are in no file.
    pub fn unsaved(&self) -> bool {
        self.image != self.saved
    }

    /// `image` is now in a file.
    pub fn mark_saved(&mut self, image: Vec<u8>) {
        if self.origin == 0
            && let Some(checksum) = flashed_checksum(&image)
        {
            self.revisions.retain(|known| *known != checksum);
            self.revisions.push(checksum);
        }
        self.saved = image;
    }

    /// The checksum an ECU holds once the latest saved revision is in it.
    pub fn checksum(&self) -> Option<u32> {
        self.revisions.last().copied()
    }

    /// Checksums of the ECUs this ROM belongs to. Empty if it has no known
    /// checksum.
    pub fn ecu_checksums(&self) -> Vec<u32> {
        self.revisions
            .iter()
            .copied()
            .chain(self.accepted)
            .collect()
    }

    /// Whether an ECU with this checksum only counts because the user said so.
    pub fn accepted_by_user(&self, checksum: u32) -> bool {
        self.accepted == Some(checksum) && !self.revisions.contains(&checksum)
    }

    /// The user wants to use this ROM with an ECU that holds another revision.
    pub fn accept_checksum(&mut self, checksum: u32) {
        self.accepted = Some(checksum);
    }

    /// The file that held these changes is gone.
    pub fn mark_unsaved(&mut self) {
        self.saved.clear();
    }

    pub fn save_as(&mut self, path: &Path) -> Result<()> {
        let ext = path
            .extension()
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if ext == "hex" && self.style != HexStyle::Binary {
            write_atomic(path, &self.to_ihex())?;
        } else {
            write_atomic(path, &self.image)?;
        }
        self.mark_saved(self.image.clone());
        Ok(())
    }

    pub fn to_ihex(&self) -> Vec<u8> {
        let mut out = String::new();
        // segment records can only address below 1 MiB; fall back to
        // extended-linear records when the image sits higher
        let use_seg =
            self.style == HexStyle::Segment && self.origin as usize + self.image.len() <= 0x10_0000;
        let rec = |out: &mut String, typ: u8, addr: u16, data: &[u8]| {
            let mut bytes = vec![data.len() as u8, (addr >> 8) as u8, addr as u8, typ];
            bytes.extend_from_slice(data);
            let ck: u8 = bytes
                .iter()
                .fold(0u8, |a, v| a.wrapping_add(*v))
                .wrapping_neg();
            bytes.push(ck);
            out.push(':');
            for b in bytes {
                out.push_str(&format!("{b:02X}"));
            }
            out.push('\n');
        };
        let mut off = 0usize;
        let mut cur_base: u32 = u32::MAX;
        while off < self.image.len() {
            let abs = self.origin + off as u32;
            let win_base = (abs >> 16) << 16;
            if win_base != cur_base {
                if use_seg {
                    let seg = (win_base >> 4) as u16;
                    rec(&mut out, 0x02, 0, &seg.to_be_bytes());
                } else {
                    let hi = (win_base >> 16) as u16;
                    rec(&mut out, 0x04, 0, &hi.to_be_bytes());
                }
                cur_base = win_base;
            }
            let mut end = (off + 16).min(self.image.len());
            // keep records inside the current addressing window
            let window = (cur_base as usize + 0x1_0000) - self.origin as usize;
            if end > window {
                end = window;
            }
            let addr = (abs - cur_base) as u16;
            rec(&mut out, 0x00, addr, &self.image[off..end]);
            off = end;
        }
        rec(&mut out, 0x01, 0, &[]);
        out.into_bytes()
    }

    pub fn get(&self, off: u32, len: usize) -> Option<&[u8]> {
        self.image.get(off as usize..off as usize + len)
    }

    fn put(&mut self, off: u32, bytes: &[u8]) -> bool {
        let i = off as usize;
        match self.image.get_mut(i..i + bytes.len()) {
            Some(slot) => {
                slot.copy_from_slice(bytes);
                true
            }
            None => false,
        }
    }
}

fn parse_ihex(text: &str) -> Result<(u32, Vec<u8>, HexStyle)> {
    struct Rec {
        abs: u32,
        data: Vec<u8>,
    }
    let mut recs: Vec<Rec> = Vec::new();
    let mut base: u32 = 0;
    let mut style = HexStyle::Linear;
    for (lineno, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some(body) = line.strip_prefix(':') else {
            return Err(Error::Parse(format!(
                "hex line {}: missing ':'",
                lineno + 1
            )));
        };
        // Two digits at a time; the line may hold any text.
        let digit = |c: &u8| char::from(*c).to_digit(16);
        let Some(bytes) = body
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| Some((digit(&pair[0])? << 4 | digit(&pair[1])?) as u8))
            .collect::<Option<Vec<u8>>>()
        else {
            return Err(Error::Parse(format!(
                "hex line {}: bad hex digits",
                lineno + 1
            )));
        };
        if bytes.len() < 5 {
            return Err(Error::Parse(format!("hex line {}: too short", lineno + 1)));
        }
        let count = bytes[0] as usize;
        let addr = ((bytes[1] as u32) << 8) | bytes[2] as u32;
        let typ = bytes[3];
        if bytes.len() < 5 + count
            || bytes[..5 + count]
                .iter()
                .fold(0u8, |a, v| a.wrapping_add(*v))
                != 0
        {
            return Err(Error::Parse(format!(
                "hex line {}: bad count/checksum",
                lineno + 1
            )));
        }
        let data = &bytes[4..4 + count];
        let paragraph = || match data {
            [high, low] => Ok(u32::from(*high) << 8 | u32::from(*low)),
            _ => Err(Error::Parse(format!(
                "hex line {}: an address record needs 2 bytes",
                lineno + 1
            ))),
        };
        match typ {
            0x00 if data.is_empty() => {}
            0x00 => recs.push(Rec {
                abs: base + addr,
                data: data.to_vec(),
            }),
            0x01 => break,
            0x02 => {
                base = paragraph()? << 4;
                style = HexStyle::Segment;
            }
            0x04 => base = paragraph()? << 16,
            _ => {} // 0x03/0x05 segment/start address: ignored
        }
    }
    if recs.is_empty() {
        return Err(Error::Parse("no data records in hex file".into()));
    }
    let min = recs.iter().map(|r| r.abs).min().unwrap();
    let max = recs
        .iter()
        .map(|r| r.abs.checked_add(r.data.len() as u32 - 1))
        .collect::<Option<Vec<_>>>()
        .and_then(|ends| ends.into_iter().max())
        .ok_or_else(|| Error::Parse("hex data runs past the 32-bit address range".into()))?;
    if max - min > 8 * 1024 * 1024 {
        return Err(Error::Parse(format!(
            "hex image spans {} bytes — looks wrong",
            max - min + 1
        )));
    }
    let mut image = vec![0u8; (max - min + 1) as usize];
    for r in &recs {
        let i = (r.abs - min) as usize;
        image[i..i + r.data.len()].copy_from_slice(&r.data);
    }
    Ok((min, image, style))
}

// ---------------------------------------------------------------------------
// scaling formulas: "x*.010665792", "(x*.15469416)-14.6959452"
// ---------------------------------------------------------------------------

pub fn eval_formula(src: &str, x: f64) -> Result<f64> {
    let mut toks: Vec<Token> = Vec::new();
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        match c {
            ' ' | '\t' => i += 1,
            '+' | '-' | '*' | '/' | '(' | ')' => {
                toks.push(match c {
                    '+' => Token::Add,
                    '-' => Token::Sub,
                    '*' => Token::Mul,
                    '/' => Token::Div,
                    '(' => Token::LP,
                    _ => Token::RP,
                });
                i += 1;
            }
            c if c.is_ascii_digit() || c == '.' => {
                let s = i;
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                    i += 1;
                }
                let v: f64 = chars[s..i]
                    .iter()
                    .collect::<String>()
                    .parse()
                    .map_err(|_| Error::Parse(format!("bad number in formula '{src}'")))?;
                toks.push(Token::Num(v));
            }
            c if c.is_alphabetic() || c == '_' => {
                let s = i;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let name: String = chars[s..i].iter().collect();
                if name.eq_ignore_ascii_case("x") {
                    toks.push(Token::X);
                } else {
                    return Err(Error::Parse(format!(
                        "formula '{src}': unsupported variable '{name}'"
                    )));
                }
            }
            c => return Err(Error::Parse(format!("formula '{src}': unexpected '{c}'"))),
        }
    }
    let mut p = P { toks, i: 0, x };
    let v = p.add()?;
    if p.i != p.toks.len() {
        return Err(Error::Parse(format!("formula '{src}': trailing input")));
    }
    Ok(v)
}

#[derive(Clone, Copy, PartialEq)]
enum Token {
    Num(f64),
    X,
    Add,
    Sub,
    Mul,
    Div,
    LP,
    RP,
}

struct P {
    toks: Vec<Token>,
    i: usize,
    x: f64,
}

impl P {
    fn peek(&self) -> Option<Token> {
        self.toks.get(self.i).copied()
    }
    fn add(&mut self) -> Result<f64> {
        let mut v = self.mul()?;
        while let Some(t) = self.peek() {
            match t {
                Token::Add => {
                    self.i += 1;
                    v += self.mul()?;
                }
                Token::Sub => {
                    self.i += 1;
                    v -= self.mul()?;
                }
                _ => break,
            }
        }
        Ok(v)
    }
    fn mul(&mut self) -> Result<f64> {
        let mut v = self.unary()?;
        while let Some(t) = self.peek() {
            match t {
                Token::Mul => {
                    self.i += 1;
                    v *= self.unary()?;
                }
                Token::Div => {
                    self.i += 1;
                    v /= self.unary()?;
                }
                _ => break,
            }
        }
        Ok(v)
    }
    fn unary(&mut self) -> Result<f64> {
        match self.peek() {
            Some(Token::Sub) => {
                self.i += 1;
                Ok(-self.unary()?)
            }
            Some(Token::Add) => {
                self.i += 1;
                self.unary()
            }
            _ => self.atom(),
        }
    }
    fn atom(&mut self) -> Result<f64> {
        match self.peek() {
            Some(Token::Num(v)) => {
                self.i += 1;
                Ok(v)
            }
            Some(Token::X) => {
                self.i += 1;
                Ok(self.x)
            }
            Some(Token::LP) => {
                self.i += 1;
                let v = self.add()?;
                if self.peek() != Some(Token::RP) {
                    return Err(Error::Parse("formula: missing ')'".into()));
                }
                self.i += 1;
                Ok(v)
            }
            _ => Err(Error::Parse("formula: unexpected end".into())),
        }
    }
}

// ---------------------------------------------------------------------------
// definitions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    D2,
    D3,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scaling {
    pub name: String,
    pub units: String,
    pub expr: String, // raw -> engineering
    pub choices: Option<Vec<(String, u32)>>,
    pub to_byte: String, // engineering -> raw
}

impl Scaling {
    fn passthrough(name: &str) -> Scaling {
        Scaling {
            name: name.into(),
            units: String::new(),
            expr: "x".into(),
            choices: None,
            to_byte: "x".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxisDef {
    pub name: String,
    pub st: ST,
    pub endian: Endian,
    pub addr: Option<u32>,
    pub scaling: Scaling,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableDef {
    pub name: String,
    pub category: String,
    pub kind: Kind,
    pub st: ST,
    pub endian: Endian,
    pub sizex: usize,
    pub sizey: usize,
    pub addr: Option<u32>,
    pub scalings: Vec<Scaling>, // index 0 is the default unit system
    pub x: Option<AxisDef>,
    pub y: Option<AxisDef>,
    /// Definition-only labels occupy no ROM bytes.
    pub static_x: Vec<String>,
    pub static_y: Vec<String>,
    pub desc: String,
}

impl TableDef {
    /// MerpMod redirects axis lookups. Static labels have no ECU lookup.
    pub fn supports_ram(&self) -> bool {
        self.complete()
            && (self.x.is_some() || self.y.is_some())
            && self.scaling(0).choices.is_none()
    }

    pub fn validate_raw(&self, raw: f64) -> Result<()> {
        self.st.validate(raw)?;
        if let Some(choices) = &self.scaling(0).choices
            && !choices.iter().any(|(_, value)| raw == f64::from(*value))
        {
            return Err(Error::Parse("select a defined switch state".into()));
        }
        Ok(())
    }

    /// editable once format and all addresses are known
    pub fn complete(&self) -> bool {
        if self.scaling(0).choices.as_ref().is_some_and(Vec::is_empty) {
            return false;
        }
        if self.addr.is_none() || self.sizex == 0 || self.sizey == 0 {
            return false;
        }
        match self.kind {
            Kind::D3 => {
                self.x.as_ref().is_some_and(|a| a.addr.is_some())
                    && self.y.as_ref().is_some_and(|a| a.addr.is_some())
            }
            Kind::D2 => {
                // pure ECUFlash 1D scalar: no axis nodes at all, just one
                // value at the table address
                if self.x.is_none() && self.y.is_none() {
                    return true;
                }
                self.x.as_ref().is_some_and(|a| a.addr.is_some())
                    || self.y.as_ref().is_some_and(|a| a.addr.is_some())
            }
        }
    }

    pub fn fits(&self, rom: &RomDoc) -> bool {
        let span = |a: Option<u32>, st: Option<ST>, n: usize| -> bool {
            match (a, st) {
                (Some(a), Some(st)) => a as usize + st.size() * n <= rom.image.len(),
                _ => true,
            }
        };
        span(self.addr, Some(self.st), self.sizex * self.sizey)
            && span(
                self.x.as_ref().and_then(|a| a.addr),
                self.x.as_ref().map(|a| a.st),
                self.sizex,
            )
            && span(
                self.y.as_ref().and_then(|a| a.addr),
                self.y.as_ref().map(|a| a.st),
                self.sizey,
            )
    }

    fn require_fit(&self, rom: &RomDoc) -> Result<()> {
        if self.fits(rom) {
            return Ok(());
        }
        Err(Error::Parse(format!(
            "table '{}' (addr {:#x}) is outside this ROM image",
            self.name,
            self.addr.unwrap_or_default()
        )))
    }

    pub fn scaling(&self, idx: usize) -> &Scaling {
        self.scalings
            .get(idx)
            .unwrap_or_else(|| self.scalings.first().unwrap_or(&STANDARD))
    }
}

static STANDARD: Scaling = Scaling {
    name: String::new(),
    units: String::new(),
    expr: String::new(),
    choices: None,
    to_byte: String::new(),
};

/// one `<rom>` block as parsed: identity + raw table nodes (pre-merge)
#[derive(Debug, Default)]
struct RomBlock {
    xmlid: String,
    base_attr: Option<String>,
    include_names: Vec<String>,
    id_addr: Option<u32>,
    id_string: Option<String>,
    nodes: Vec<Node>,
    /// top-level <scaling> registry entries declared by this block
    scal_nodes: Vec<Node>,
}

#[derive(Debug, Clone)]
pub struct RomDef {
    pub xmlid: String,
    pub id_addr: Option<u32>,
    pub id_string: Option<String>,
    pub tables: Vec<TableDef>,
}

impl RomDef {
    /// The calibration id these definitions give, if the image declares it.
    /// Definitions that hold one ROM also open images they do not identify.
    pub fn confirmed_id(&self, rom: &RomDoc) -> Option<&str> {
        let id = self.id_string.as_deref()?;
        block_matches_rom(self.id_addr, Some(id), rom).then_some(id)
    }
}

#[derive(Debug, Default)]
pub struct DefStore {
    /// one per `<rom>` block across the file set, base chains resolved,
    /// sorted by xmlid
    pub roms: Vec<RomDef>,
    pub warns: Vec<String>,
}

impl DefStore {
    /// pick the ROM def matching a loaded image via internal id string;
    /// several defs can carry the same internal id (stock base + patch
    /// overlay) — prefer the one with the most usable tables
    pub fn match_rom(&self, rom: &RomDoc) -> Option<usize> {
        let mut best: Option<(usize, usize)> = None;
        for (i, rd) in self.roms.iter().enumerate() {
            if rd.confirmed_id(rom).is_some() {
                let score = rd
                    .tables
                    .iter()
                    .filter(|t| t.complete() && t.fits(rom))
                    .count();
                if best.is_none_or(|(_, b)| score > b) {
                    best = Some((i, score));
                }
            }
        }
        if let Some((i, _)) = best {
            return Some(i);
        }
        if self.roms.len() == 1 {
            return Some(0);
        }
        None
    }

    /// the internal calibration id token a ROM image declares. None when
    /// these defs cannot identify the image, even if they can open it.
    pub fn rom_id_of(&self, rom: &RomDoc) -> Option<String> {
        let def = &self.roms[self.match_rom(rom)?];
        def.confirmed_id(rom).map(str::to_owned)
    }
}

/// XML tree (sized for multi-MB MeRp packs)
#[derive(Debug, Clone, Default)]
pub(crate) struct Node {
    pub(crate) name: String,
    pub(crate) attrs: Vec<(String, String)>,
    pub(crate) text: String,
    pub(crate) children: Vec<Node>,
}

impl Node {
    pub(crate) fn attr(&self, k: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    }
}

pub(crate) fn parse_tree(xml: &[u8]) -> Result<Node> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_reader(xml);
    reader.config_mut().trim_text(true);
    let mut stack: Vec<Node> = Vec::new();
    let mut root: Option<Node> = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => stack.push(Node {
                name: e.local_name().as_ref().to_string(),
                attrs: attrs_of(&e),
                ..Default::default()
            }),
            Ok(Event::Empty(e)) => {
                let n = Node {
                    name: e.local_name().as_ref().to_string(),
                    attrs: attrs_of(&e),
                    ..Default::default()
                };
                match stack.last_mut() {
                    Some(p) => p.children.push(n),
                    None => root = Some(n),
                }
            }
            Ok(Event::End(_)) => {
                let n = stack.pop().unwrap_or_default();
                match stack.last_mut() {
                    Some(p) => p.children.push(n),
                    None => root = Some(n),
                }
            }
            Ok(Event::Text(t)) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&t.into_inner());
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(Error::Parse(format!("xml: {e}"))),
            _ => {}
        }
    }
    root.ok_or_else(|| Error::Parse("xml: empty document".into()))
}

fn attrs_of(e: &quick_xml::events::BytesStart) -> Vec<(String, String)> {
    #[allow(deprecated)] // 0.42's normalized_value needs an XmlVersion plumb; unescape is fine
    e.attributes()
        .with_checks(false)
        .flatten()
        .map(|a| {
            (
                a.key.local_name().as_ref().to_string(),
                a.unescape_value()
                    .map(|c| c.into_owned())
                    .unwrap_or_default(),
            )
        })
        .collect()
}

#[derive(Debug, Clone)]
struct RomHeaderMeta {
    path: PathBuf,
    xmlid: String,
    base_attr: Option<String>,
    include_names: Vec<String>,
    id_addr: Option<u32>,
    id_string: Option<String>,
}

impl RomHeaderMeta {
    /// Queue the definitions this one includes or is based on, once each.
    fn queue_parents(
        &self,
        seen: &mut HashSet<String>,
        queue: &mut std::collections::VecDeque<String>,
    ) {
        for id in self.include_names.iter().chain(&self.base_attr) {
            if seen.insert(id.clone()) {
                queue.push_back(id.clone());
            }
        }
    }
}

/// Fast streaming scan of an XML definition file that reads ONLY `<rom>`
/// header metadata (`xmlid`, `base`, `<include>`, `<romid>`'s
/// `internalidaddress`/`internalidstring`) and skips `<table>`/`<scaling>`
/// bodies without building a DOM. For single-`<rom>` files (the common
/// ECUFlash layout), stops reading as soon as the first `<table>` or
/// `<scaling>` tag is encountered after `<romid>`.
fn scan_rom_headers_file(path: &Path) -> Vec<RomHeaderMeta> {
    use quick_xml::events::Event;
    let Ok(raw) = fs::read(path) else {
        return Vec::new();
    };
    let slice: &[u8] = match raw.iter().position(|&b| b == b'<') {
        Some(i) => &raw[i..],
        None => return Vec::new(),
    };
    let mut reader = quick_xml::Reader::from_reader(slice);
    reader.config_mut().trim_text(true);
    reader.config_mut().check_end_names = false;

    let mut scan = HeaderScan::new(path);
    let mut buf = Vec::with_capacity(256);
    loop {
        buf.clear();
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if scan.header_ends_at(e.local_name().as_ref()) {
                    break;
                }
                scan.start(&e);
            }
            Ok(Event::Empty(e)) => {
                if scan.header_ends_at(e.local_name().as_ref()) {
                    break;
                }
                // an empty root holds no definition
                scan.single_rom.get_or_insert(false);
            }
            Ok(Event::Text(t)) => scan.text(t.as_ref().trim()),
            Ok(Event::End(e)) => scan.end(e.local_name().as_ref()),
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    scan.finish_rom();
    scan.found
}

/// The header tag whose text is being read.
#[derive(Clone, Copy)]
enum HeaderTag {
    Include,
    XmlId,
    IdAddress,
    IdString,
}

/// Progress of [`scan_rom_headers_file`] through one file.
struct HeaderScan<'a> {
    path: &'a Path,
    found: Vec<RomHeaderMeta>,
    /// Every `<include>` read so far: they count for the whole file.
    includes: Vec<String>,
    /// The root tag is `<rom>`, so the file holds one definition. None until
    /// the root is read.
    single_rom: Option<bool>,
    /// The open `<rom>`.
    rom: Option<RomHeaderMeta>,
    in_romid: bool,
    romid_done: bool,
    tag: Option<HeaderTag>,
    /// Open tags inside a `<table>` or `<scaling>` being skipped.
    skip_depth: usize,
}

impl<'a> HeaderScan<'a> {
    fn new(path: &'a Path) -> Self {
        Self {
            path,
            found: Vec::new(),
            includes: Vec::new(),
            single_rom: None,
            rom: None,
            in_romid: false,
            romid_done: false,
            tag: None,
            skip_depth: 0,
        }
    }

    /// `<table>` and `<scaling>` hold no header data.
    fn is_body(name: &str) -> bool {
        matches!(name, "table" | "scaling")
    }

    /// Whether nothing after this opening tag can matter: in a file with one
    /// `<rom>`, the first table or scaling after `</romid>` (which any leading
    /// `<include>` tags precede too).
    fn header_ends_at(&self, name: &str) -> bool {
        self.skip_depth == 0
            && Self::is_body(name)
            && self.single_rom == Some(true)
            && self.romid_done
    }

    fn start(&mut self, e: &quick_xml::events::BytesStart) {
        if self.skip_depth > 0 {
            self.skip_depth += 1;
            return;
        }
        let local = e.local_name();
        let name: &str = local.as_ref();
        self.single_rom.get_or_insert(name == "rom");
        match name {
            _ if Self::is_body(name) => self.skip_depth = 1,
            "rom" => self.start_rom(e),
            "romid" if self.rom.is_some() => self.in_romid = true,
            "include" => self.tag = Some(HeaderTag::Include),
            "xmlid" if self.in_romid => self.tag = Some(HeaderTag::XmlId),
            "internalidaddress" if self.in_romid => self.tag = Some(HeaderTag::IdAddress),
            "internalidstring" if self.in_romid => self.tag = Some(HeaderTag::IdString),
            _ => {}
        }
    }

    /// Older files carry the id as attributes: `<rom file=... xmlid=...>`.
    fn start_rom(&mut self, e: &quick_xml::events::BytesStart) {
        let mut rom = RomHeaderMeta {
            path: self.path.to_path_buf(),
            xmlid: String::new(),
            base_attr: None,
            include_names: Vec::new(),
            id_addr: None,
            id_string: None,
        };
        #[allow(deprecated)]
        for a in e.attributes().with_checks(false).flatten() {
            let Ok(v) = a.unescape_value() else {
                continue;
            };
            match a.key.local_name().as_ref() {
                "xmlid" => rom.xmlid = v.trim().to_string(),
                "base" => rom.base_attr = Some(v.trim().to_string()),
                _ => {}
            }
        }
        self.rom = Some(rom);
        self.in_romid = false;
        self.romid_done = false;
    }

    fn text(&mut self, text: &str) {
        let Some(tag) = self
            .tag
            .filter(|_| self.skip_depth == 0 && !text.is_empty())
        else {
            return;
        };
        match (tag, &mut self.rom) {
            (HeaderTag::Include, _) => self.includes.push(text.to_string()),
            (HeaderTag::XmlId, Some(rom)) if rom.xmlid.is_empty() => rom.xmlid = text.to_string(),
            (HeaderTag::IdAddress, Some(rom)) => rom.id_addr = parse_hex_u32(text),
            (HeaderTag::IdString, Some(rom)) => rom.id_string = Some(text.to_string()),
            _ => {}
        }
    }

    fn end(&mut self, name: &str) {
        if self.skip_depth > 0 {
            self.skip_depth -= 1;
            return;
        }
        self.tag = None;
        if name == "romid" && self.in_romid {
            self.in_romid = false;
            self.romid_done = true;
        } else if name == "rom" {
            self.finish_rom();
        }
    }

    /// Keep the open `<rom>`, if it has an id.
    fn finish_rom(&mut self) {
        if let Some(rom) = self.rom.take().filter(|r| !r.xmlid.is_empty()) {
            self.found.push(RomHeaderMeta {
                include_names: self.includes.clone(),
                ..rom
            });
        }
    }
}

fn collect_xml_files(path: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut stack: Vec<PathBuf> = vec![path.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let fname = e.file_name().to_string_lossy().to_string();
            if fname.starts_with('.') || fname.starts_with('$') {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else if fname.to_lowercase().ends_with(".xml") {
                files.push(p);
            }
        }
    }
    files.sort();
    files
}

fn block_matches_rom(id_addr: Option<u32>, id_string: Option<&str>, rom: &RomDoc) -> bool {
    let (Some(a), Some(s)) = (id_addr, id_string) else {
        return false;
    };
    !s.is_empty() && rom.get(a, s.len()) == Some(s.as_bytes())
}

/// Fast ROM-targeted definition loader: scans only `<romid>` headers across a
/// defs directory to find the 1–2 `<rom>` blocks whose internal ID matches
/// `rom`, then full-parses and merges ONLY those blocks and their `<include>` /
/// `base=` ancestor chains. Semantically identical to `load_defs(path)` +
/// `match_rom(rom)`, but avoids parsing and merging hundreds of unrelated ROMs.
pub fn load_defs_for_rom(path: &Path, rom: &RomDoc) -> Result<DefStore> {
    let mut blocks: Vec<RomBlock> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut warns: Vec<String> = Vec::new();

    if path.is_dir() {
        let files = collect_xml_files(path);
        let mut all_meta: Vec<RomHeaderMeta> = Vec::new();
        for f in &files {
            all_meta.extend(scan_rom_headers_file(f));
        }
        if all_meta.is_empty() {
            return Err(Error::Other(format!(
                "no <rom> definition blocks found under {}",
                path.display()
            )));
        }

        // Index xmlid -> paths so <include> and base= resolve in O(1) without bfs_find
        let mut id_to_paths: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for m in &all_meta {
            id_to_paths
                .entry(m.xmlid.clone())
                .or_default()
                .push(m.path.clone());
        }

        // Find every XML file containing a <rom> whose internal ID matches `rom`,
        // plus any sibling files sharing the same xmlid (base + overlay) and
        // their transitive <include> / base= ancestors.
        let mut needed_files: Vec<PathBuf> = Vec::new();
        let mut queued_files: HashSet<PathBuf> = HashSet::new();
        let mut id_queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
        let mut seen_ids: HashSet<String> = HashSet::new();

        for m in &all_meta {
            if block_matches_rom(m.id_addr, m.id_string.as_deref(), rom) {
                if seen_ids.insert(m.xmlid.clone()) {
                    id_queue.push_back(m.xmlid.clone());
                }
                if queued_files.insert(m.path.clone()) {
                    needed_files.push(m.path.clone());
                }
                m.queue_parents(&mut seen_ids, &mut id_queue);
            }
        }

        while let Some(id) = id_queue.pop_front() {
            if let Some(paths) = id_to_paths.get(&id) {
                for p in paths {
                    if queued_files.insert(p.clone()) {
                        needed_files.push(p.clone());
                    }
                }
            }
            for m in all_meta.iter().filter(|m| m.xmlid == id) {
                m.queue_parents(&mut seen_ids, &mut id_queue);
            }
        }

        if needed_files.is_empty() {
            return Ok(DefStore {
                roms: Vec::new(),
                warns,
            });
        }

        // Preserve the same deterministic file order as load_defs
        needed_files.sort();
        for f in &needed_files {
            if let Err(e) = load_def_file(f, &mut blocks, &mut seen, &mut warns, 0) {
                warns.push(format!("skipped {}: {e}", f.display()));
            }
        }
    } else {
        load_def_file(path, &mut blocks, &mut seen, &mut warns, 0)?;
    }

    let only_matching = blocks.len() > 1;
    let roms = merge_blocks(&blocks, &mut warns, only_matching.then_some(rom));
    Ok(DefStore { roms, warns })
}

pub fn load_defs(path: &Path) -> Result<DefStore> {
    let mut blocks: Vec<RomBlock> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut warns: Vec<String> = Vec::new();
    if path.is_dir() {
        // ECUFlash/RomRaider definition repository (the "subaru standard"
        // layout): every *.xml in the tree is a definition file (Bases/*
        // plus per-ECU folders). Parse the whole tree first; <include>
        // chains then resolve by xmlid across files, exactly like
        // PyRRhic's load_ecuflash_repository.
        let files = collect_xml_files(path);
        for f in &files {
            if let Err(e) = load_def_file(f, &mut blocks, &mut seen, &mut warns, 0) {
                warns.push(format!("skipped {}: {e}", f.display()));
            }
        }
        if blocks.is_empty() {
            return Err(Error::Other(format!(
                "no <rom> definition blocks found under {}",
                path.display()
            )));
        }
    } else {
        load_def_file(path, &mut blocks, &mut seen, &mut warns, 0)?;
    }

    let roms = merge_blocks(&blocks, &mut warns, None);
    Ok(DefStore { roms, warns })
}

fn merge_blocks(
    blocks: &[RomBlock],
    warns: &mut Vec<String>,
    filter_rom: Option<&RomDoc>,
) -> Vec<RomDef> {
    let by_id: HashMap<String, usize> = blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.xmlid.clone(), i))
        .collect();
    let mut roms: Vec<RomDef> = Vec::new();
    let mut by_ids: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, b) in blocks.iter().enumerate() {
        by_ids.entry(b.xmlid.clone()).or_default().push(i);
    }
    for bi in 0..blocks.len() {
        if let Some(rom) = filter_rom
            && !block_matches_rom(blocks[bi].id_addr, blocks[bi].id_string.as_deref(), rom)
        {
            continue;
        }
        let mut chain: Vec<usize> = Vec::new();
        let mut visiting: HashSet<usize> = HashSet::new();
        // a block loaded EARLIER with the same xmlid is a parent definition
        // (the <include>d base file re-declared by an overlay); it applies
        // first, this block overrides it
        if let Some(sibs) = by_ids.get(&blocks[bi].xmlid) {
            let sibs: Vec<usize> = sibs.iter().copied().filter(|&j| j < bi).collect();
            for j in sibs {
                extend_chain(j, blocks, &by_id, &mut chain, &mut visiting, warns);
            }
        }
        extend_chain(bi, blocks, &by_id, &mut chain, &mut visiting, warns);
        let mut merge = Merge::default();
        // named scaling registry first: tables resolve scaling="NAME"
        // against it; chain order is ancestors -> self, so nearest
        // definition wins on name collisions (insert overrides)
        for &i in &chain {
            for s in &blocks[i].scal_nodes {
                apply_registry(s, &mut merge);
            }
        }
        for &i in &chain {
            for node in &blocks[i].nodes {
                apply_table(node, &mut merge);
            }
        }
        let mut tables = merge.map;
        tables.iter_mut().for_each(finish_table);
        tables.sort_by(|a, b| (&a.category, &a.name).cmp(&(&b.category, &b.name)));
        roms.push(RomDef {
            xmlid: blocks[bi].xmlid.clone(),
            id_addr: blocks[bi].id_addr,
            id_string: blocks[bi].id_string.clone(),
            tables,
        });
    }
    let mut roms = keep_most_complete(roms);
    roms.sort_by(|a, b| a.xmlid.cmp(&b.xmlid));
    roms
}

/// The same xmlid can be defined in more than one file (base defs + overlay):
/// keep the one with the most tables, the later on a tie. The others are
/// dominated by it.
fn keep_most_complete(roms: Vec<RomDef>) -> Vec<RomDef> {
    let mut keep: Vec<RomDef> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    for r in roms {
        match at.get(&r.xmlid) {
            Some(&i) if keep[i].tables.len() > r.tables.len() => {}
            Some(&i) => keep[i] = r,
            None => {
                at.insert(r.xmlid.clone(), keep.len());
                keep.push(r);
            }
        }
    }
    keep
}

/// Fill in what the merged definitions leave out: the scaling, the dimensions
/// of scalars and lists, and the axis addresses.
fn finish_table(t: &mut TableDef) {
    if t.scaling(0).choices.is_some() {
        t.endian = Endian::Big;
    }
    if t.scalings.is_empty() {
        t.scalings.push(Scaling::passthrough("Default"));
    }
    // RomRaider 2D tables carry only sizex; treat them as one row
    if t.kind == Kind::D2 && t.sizey == 0 {
        t.sizey = 1;
    }
    if !t.static_x.is_empty() || !t.static_y.is_empty() {
        t.sizex = if t.static_x.is_empty() {
            t.sizex.max(1)
        } else {
            t.static_x.len()
        };
        t.sizey = if t.static_y.is_empty() {
            t.sizey.max(1)
        } else {
            t.static_y.len()
        };
        t.kind = Kind::D2;
    }
    let declared_axis = t.x.is_some() || t.y.is_some();
    // 1D scalar with no axis nodes and no elements: single value.
    // Some defs mislabel these type="3D"; with no axes it's a lie
    if !declared_axis && (t.sizex == 0 || t.sizey == 0) {
        t.sizex = t.sizex.max(1);
        t.sizey = 1;
        t.kind = Kind::D2;
    }
    // vertical D2 list: only a Y axis declared -> one column
    if t.kind == Kind::D2 && t.sizex == 0 && t.sizey > 0 {
        t.sizex = 1;
    }
    if let Some(addr) = t
        .addr
        .filter(|_| declared_axis && t.sizex > 0 && t.sizey > 0)
    {
        infer_axis_addresses(t, addr);
    }
}

/// Most base defs never spell out axis addresses; the table address implies
/// them. ECUFlash physical layout: [X axis][Y axis][cells], so the axis arrays
/// sit immediately BEFORE the table address and missing axis addresses anchor
/// backwards from it.
fn infer_axis_addresses(t: &mut TableDef, addr: u32) {
    if t.kind == Kind::D3 || (t.x.is_some() && t.y.is_some()) {
        let bytes = |ax: &Option<AxisDef>, n: usize| {
            (n * ax.as_ref().map_or(ST::F32, |ax| ax.st).size()) as u32
        };
        let xbytes = bytes(&t.x, t.sizex);
        let ybytes = bytes(&t.y, t.sizey);
        if let Some(y) = t.y.as_mut().filter(|ax| ax.addr.is_none())
            && addr > ybytes
        {
            y.addr = Some(addr - ybytes);
        }
        if let Some(x) = t.x.as_mut().filter(|ax| ax.addr.is_none()) {
            match t.y.as_ref().and_then(|ax| ax.addr) {
                Some(y0) if y0 >= xbytes => x.addr = Some(y0 - xbytes),
                _ if addr > xbytes + ybytes => x.addr = Some(addr - xbytes - ybytes),
                _ => {}
            }
        }
        return;
    }
    // single-row / vertical list: one axis array directly before the cells
    let n = if t.x.is_some() { t.sizex } else { t.sizey };
    if let Some(ax) = t.x.as_mut().or(t.y.as_mut()).filter(|ax| ax.addr.is_none()) {
        let bytes = (n * ax.st.size()) as u32;
        if addr > bytes {
            ax.addr = Some(addr - bytes);
        }
    }
}

#[derive(Default)]
struct Merge {
    map: Vec<TableDef>,
    by_name: HashMap<String, usize>,
    /// named scaling registry from top-level <scaling> nodes (32BITBASE
    /// style): tables/axes reference these by scaling="NAME"; the registry
    /// entry also carries the storagetype that sizes and decodes the data
    scal: ScalingRegistry,
}

type ScalingRegistry = HashMap<String, (Scaling, Option<ST>)>;

/// More elements than any ROM has bytes. A larger size in a definition is
/// cut to this: the table still does not fit, and sizes cannot overflow.
const MAX_ELEMENTS: usize = 1 << 24;

fn element_count(text: &str) -> Option<usize> {
    let n = text.trim().parse::<u64>().ok()?;
    Some(usize::try_from(n).map_or(MAX_ELEMENTS, |n| n.min(MAX_ELEMENTS)))
}

fn registry_scaling(c: &Node) -> Option<((String, Scaling), Option<ST>)> {
    let name = c.attr("name")?;
    // ECUFlash defs spell the conversions toexpr (raw->eng) / frexpr
    // (eng->raw); RomRaider inline scalings use expression / to_byte
    let mut st = c.attr("storagetype").and_then(ST::parse);
    let choices = if c
        .attr("storagetype")
        .is_some_and(|v| v.eq_ignore_ascii_case("bloblist"))
    {
        // Blob values are literal byte strings, independent of numeric endianness.
        let mut choices = Vec::new();
        for data in c.children.iter().filter(|d| d.name == "data") {
            let hex = data.attr("value").unwrap_or("").trim();
            let width = match hex.len() {
                2 => Some(ST::U8),
                4 => Some(ST::U16),
                8 => Some(ST::U32),
                _ => None,
            };
            let Ok(value) = u32::from_str_radix(hex, 16) else {
                choices.clear();
                break;
            };
            if width.is_none() || (st.is_some() && st != width) {
                choices.clear();
                break;
            }
            st = width;
            choices.push((data.attr("name").unwrap_or(hex).to_owned(), value));
        }
        Some(choices)
    } else {
        None
    };
    let sc = Scaling {
        choices,
        name: name.to_string(),
        units: c.attr("units").unwrap_or("").to_string(),
        expr: c
            .attr("toexpr")
            .or(c.attr("expression"))
            .unwrap_or("x")
            .to_string(),
        to_byte: c
            .attr("frexpr")
            .or(c.attr("to_byte"))
            .unwrap_or("x")
            .to_string(),
    };
    Some(((name.to_string(), sc), st))
}

fn apply_registry(node: &Node, store: &mut Merge) {
    if let Some(((name, sc), st)) = registry_scaling(node) {
        store.scal.insert(name, (sc, st));
    }
}

/// ECUFlash/RomRaider inheritance: <include> files and the base= attribute
/// both extend a parent definition; the furthest ancestor's table fields
/// apply first, nearer blocks override field-by-field.
fn extend_chain(
    bi: usize,
    blocks: &[RomBlock],
    by_id: &HashMap<String, usize>,
    chain: &mut Vec<usize>,
    visiting: &mut HashSet<usize>,
    warns: &mut Vec<String>,
) {
    if !visiting.insert(bi) {
        return;
    }
    for inc in &blocks[bi].include_names {
        match by_id.get(inc.as_str()) {
            Some(&j) => extend_chain(j, blocks, by_id, chain, visiting, warns),
            None => warns.push(format!(
                "rom {}: include '{inc}' not loaded",
                blocks[bi].xmlid
            )),
        }
    }
    if let Some(base) = &blocks[bi].base_attr {
        match by_id.get(base.as_str()) {
            Some(&j) => extend_chain(j, blocks, by_id, chain, visiting, warns),
            None => warns.push(format!(
                "rom {}: base '{base}' not found in this file set",
                blocks[bi].xmlid
            )),
        }
    }
    chain.push(bi);
}

impl Merge {
    fn entry(&mut self, name: &str) -> usize {
        if let Some(&i) = self.by_name.get(name) {
            return i;
        }
        self.map.push(TableDef {
            name: name.to_string(),
            category: String::new(),
            kind: Kind::D3,
            st: ST::U8,
            endian: Endian::Big,
            sizex: 0,
            sizey: 0,
            addr: None,
            scalings: Vec::new(),
            x: None,
            y: None,
            static_x: Vec::new(),
            static_y: Vec::new(),
            desc: String::new(),
        });
        let i = self.map.len() - 1;
        self.by_name.insert(name.to_string(), i);
        i
    }
}

/// Resolve `<include>NAME</include>` from RomRaider/ECUFlash defs: exact
/// match next to the including file first, then a bounded breadth-first
/// search under that directory, then its parent, grandparent... (defs
/// trees keep chained includes in sibling folders; MeRp overlays live
/// outside the SubaruDefs tree; include text may lack the .xml suffix).
fn find_include(dir: &Path, name: &str) -> Option<PathBuf> {
    for cand in [format!("{name}.xml"), name.to_string()] {
        let p = dir.join(&cand);
        if p.is_file() {
            return Some(p);
        }
    }
    let target = format!("{name}.xml");
    let mut root = Some(dir.to_path_buf());
    let mut lift = 0usize;
    while let Some(r) = root {
        if let Some(found) = bfs_find(&r, name, &target, 4 + lift) {
            return Some(found);
        }
        lift += 1;
        if lift > 3 {
            break;
        }
        root = r.parent().map(|p| p.to_path_buf());
    }
    None
}

fn bfs_find(root: &Path, name: &str, target: &str, max_depth: usize) -> Option<PathBuf> {
    let mut queue: std::collections::VecDeque<(PathBuf, usize)> =
        std::collections::VecDeque::from([(root.to_path_buf(), 0usize)]);
    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::from([root
        .canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())]);
    let mut budget = 12_000usize;
    while let Some((d, depth)) = queue.pop_front() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            budget = budget.saturating_sub(1);
            if budget == 0 {
                return None;
            }
            let fname = e.file_name();
            let fname = fname.to_string_lossy();
            if fname.starts_with('.') || fname.starts_with('$') {
                continue;
            }
            let is_dir = e.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
            if is_dir {
                if depth < max_depth {
                    let key = e.path().canonicalize().unwrap_or_else(|_| e.path());
                    if seen.insert(key) {
                        queue.push_back((e.path(), depth + 1));
                    }
                }
            } else if *fname == *target || fname == name {
                return Some(e.path());
            }
        }
    }
    None
}

fn load_def_file(
    path: &Path,
    blocks: &mut Vec<RomBlock>,
    seen: &mut HashSet<PathBuf>,
    warns: &mut Vec<String>,
    depth: usize,
) -> Result<()> {
    let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if depth > 8 || !seen.insert(key) {
        return Ok(());
    }
    let raw = fs::read(path)?;
    let raw = match raw.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        Some(r) => r.to_vec(),
        None => raw,
    };
    let root = parse_tree(&raw)?;
    let dir = path.parent().unwrap_or(Path::new("."));
    // includes can nest anywhere (<romid> in older layouts); walk everything
    let mut file_includes: Vec<String> = Vec::new();
    let mut stack: Vec<&Node> = vec![&root];
    while let Some(n) = stack.pop() {
        for c in &n.children {
            if c.name == "include" {
                let name = c.text.trim();
                if !name.is_empty() {
                    file_includes.push(name.to_string());
                    match find_include(dir, name) {
                        Some(p) => load_def_file(&p, blocks, seen, warns, depth + 1)?,
                        None => warns.push(format!("include not found: {name}")),
                    }
                }
            }
            stack.push(c);
        }
    }
    let rom_iter: Vec<&Node> = if root.name == "roms" {
        root.children.iter().filter(|c| c.name == "rom").collect()
    } else if root.name == "rom" {
        vec![&root]
    } else {
        warns.push(format!(
            "{}: unexpected root <{}>, skipping",
            path.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
            root.name
        ));
        return Ok(());
    };
    for rom in rom_iter {
        let romid = rom.children.iter().find(|c| c.name == "romid");
        let text_of = |tag: &str| -> Option<String> {
            romid?
                .children
                .iter()
                .find(|c| c.name == tag)
                .map(|c| c.text.trim().to_string())
        };
        let xmlid_t = text_of("xmlid").unwrap_or_default();
        // older `<rom file=... xmlid=...>` style carries the id as attributes
        let xmlid = rom.attr("xmlid").unwrap_or(&xmlid_t).to_string();
        if xmlid.is_empty() {
            continue;
        }
        blocks.push(RomBlock {
            xmlid,
            base_attr: rom.attr("base").map(|s| s.to_string()),
            include_names: file_includes.clone(),
            id_addr: text_of("internalidaddress").and_then(|s| parse_hex_u32(&s)),
            id_string: text_of("internalidstring"),
            nodes: rom
                .children
                .iter()
                .filter(|c| c.name == "table")
                .cloned()
                .collect(),
            scal_nodes: rom
                .children
                .iter()
                .filter(|c| c.name == "scaling")
                .cloned()
                .collect(),
        });
    }
    Ok(())
}

/// Apply one `<table>` node on top of what earlier definitions said about the
/// table: only what the node carries changes.
fn apply_table(node: &Node, store: &mut Merge) {
    let Some(name) = node.attr("name") else {
        return;
    };
    let i = store.entry(name);
    let t = &mut store.map[i];
    let named_scaling = apply_table_attrs(node, t, &store.scal);
    let mut scalings: Vec<Scaling> = Vec::new();
    for c in &node.children {
        match c.name.as_str() {
            "scaling" => scalings.push(inline_scaling(c, "Default")),
            "description" => t.desc = c.text.trim().to_string(),
            "table" => apply_axis(c, t, &store.scal),
            _ => {}
        }
    }
    if !scalings.is_empty() {
        t.scalings = scalings;
    } else if let Some(sc) = named_scaling {
        // no inline <scaling> children: adopt the named registry scaling
        t.scalings = vec![sc];
    }
}

/// Apply a table's own attributes. Returns the scaling it names, if the
/// registry has it.
fn apply_table_attrs(node: &Node, t: &mut TableDef, registry: &ScalingRegistry) -> Option<Scaling> {
    if let Some(v) = node.attr("category")
        && !v.is_empty()
    {
        t.category = v.to_string();
    }
    match node.attr("type").unwrap_or("") {
        "3D" => t.kind = Kind::D3,
        "2D" | "1D" => t.kind = Kind::D2,
        _ => {}
    }
    // ECUFlash base defs reference named scalings: scaling="EngineLoad(%)"
    // resolved against the registry; the registry entry's storagetype is
    // the cell dtype unless the table tag declares its own
    let named = node
        .attr("scaling")
        .filter(|s| !s.is_empty() && *s != "ChecksumFix")
        .and_then(|s| registry.get(s));
    let own_st = node.attr("storagetype").and_then(ST::parse);
    // A byte-string switch must always use the full width of its defined states.
    if let Some((sc, Some(st))) = named
        && sc.choices.is_some()
    {
        t.st = *st;
    } else if let Some(st) = own_st.or(named.and_then(|(_, st)| *st))
        && t.scaling(0).choices.is_none()
    {
        t.st = st;
    }
    if let Some(e) = node.attr("endian") {
        t.endian = parse_endian(e);
    }
    if let Some(v) = node.attr("sizex").and_then(element_count) {
        t.sizex = v;
    }
    if let Some(v) = node.attr("sizey").and_then(element_count) {
        t.sizey = v;
    }
    // ECUFlash 1D tables: elements="10" (or "11x15" on a few defs)
    if let Some(el) = node.attr("elements") {
        if let Some((sx, sy)) = el.split_once('x') {
            if let (Some(a), Some(b)) = (element_count(sx), element_count(sy)) {
                t.sizex = a;
                t.sizey = b;
            }
        } else if let Some(n) = element_count(el) {
            t.sizex = n;
            if t.sizey == 0 {
                t.sizey = 1;
            }
        }
    }
    if let Some(a) = node_address(node) {
        t.addr = Some(a);
    }
    named.map(|(sc, _)| sc.clone())
}

/// Apply an axis node: a `<table>` inside a `<table>`.
fn apply_axis(node: &Node, t: &mut TableDef, registry: &ScalingRegistry) {
    let ty = node.attr("type").unwrap_or("");
    if ty.eq_ignore_ascii_case("Static X Axis") || ty.eq_ignore_ascii_case("Static Y Axis") {
        let (slot, labels) = if ty.eq_ignore_ascii_case("Static X Axis") {
            (&mut t.x, &mut t.static_x)
        } else {
            (&mut t.y, &mut t.static_y)
        };
        *slot = None;
        let data: Vec<_> = node
            .children
            .iter()
            .filter(|d| d.name == "data")
            .map(|d| d.text.trim().to_owned())
            .collect();
        if !data.is_empty() {
            *labels = data;
        }
        if let Some(n) = node.attr("elements").and_then(|v| v.parse::<u16>().ok()) {
            labels.resize(usize::from(n), String::new());
        }
        return;
    }
    let Some(axis) = axis_of(node, t) else {
        return;
    };
    let (slot, size, letter, labels) = match axis {
        Axis::X => (&mut t.x, &mut t.sizex, "X", &mut t.static_x),
        Axis::Y => (&mut t.y, &mut t.sizey, "Y", &mut t.static_y),
    };
    labels.clear();
    let ax = slot.get_or_insert_with(|| AxisDef {
        name: match node.attr("name") {
            Some(n) if !n.is_empty() => n.to_string(),
            _ => format!("{letter} Axis"),
        },
        st: t.st,
        endian: t.endian,
        addr: None,
        scaling: Scaling::passthrough(letter),
    });
    // axis elements are the authoritative table dimensions in
    // ECUFlash defs: X axis elements == sizex, Y == sizey
    if let Some(n) = node.attr("elements").and_then(element_count) {
        *size = n;
    }
    // named scaling reference: carries units/expr AND the axis
    // storagetype (eg axis scaling="volts" -> float)
    let named = node.attr("scaling").and_then(|s| registry.get(s));
    let own_st = node.attr("storagetype").and_then(ST::parse);
    if let Some(st) = own_st.or(named.and_then(|(_, st)| *st)) {
        ax.st = st;
    }
    if let Some(e) = node.attr("endian") {
        ax.endian = parse_endian(e);
    }
    if let Some(a) = node_address(node) {
        ax.addr = Some(a);
    }
    // an inline <scaling> wins over the named one
    if let Some(s) = node.children.iter().find(|g| g.name == "scaling") {
        ax.scaling = inline_scaling(s, "");
    } else if let Some((sc, _)) = named {
        ax.scaling = sc.clone();
    }
}

#[derive(Clone, Copy)]
enum Axis {
    X,
    Y,
}

/// Which axis of `t` a node describes: what its type says or, for the ECU-file
/// override nodes that carry no type (`<table name="Engine Speed"
/// address=.../>`), the one the base def gave that name. Most ECUFlash ECU
/// files call the axes plain X and Y instead, whatever the base named them.
fn axis_of(node: &Node, t: &TableDef) -> Option<Axis> {
    let ty = node.attr("type").unwrap_or("");
    if ty.eq_ignore_ascii_case("X Axis") {
        return Some(Axis::X);
    }
    if ty.eq_ignore_ascii_case("Y Axis") {
        return Some(Axis::Y);
    }
    let locative = ["address", "storageaddress", "elements"]
        .iter()
        .any(|a| node.attr(a).is_some());
    let name = node.attr("name").filter(|_| locative)?;
    let is_named = |ax: &Option<AxisDef>| ax.as_ref().is_some_and(|a| a.name == name);
    match (is_named(&t.x), is_named(&t.y)) {
        (true, false) => Some(Axis::X),
        (false, true) => Some(Axis::Y),
        (false, false) if name == "X" && t.x.is_some() => Some(Axis::X),
        (false, false) if name == "Y" && t.y.is_some() => Some(Axis::Y),
        _ => None,
    }
}

fn parse_endian(v: &str) -> Endian {
    if v.eq_ignore_ascii_case("little") {
        Endian::Little
    } else {
        Endian::Big
    }
}

/// ECUFlash defs spell the location `address=`, RomRaider `storageaddress=`.
fn node_address(node: &Node) -> Option<u32> {
    node.attr("storageaddress")
        .or(node.attr("address"))
        .and_then(parse_hex_u32)
}

/// A `<scaling>` written inside a table or axis, RomRaider style.
fn inline_scaling(node: &Node, default_name: &str) -> Scaling {
    Scaling {
        name: node.attr("name").unwrap_or(default_name).to_string(),
        units: node.attr("units").unwrap_or("").to_string(),
        expr: node.attr("expression").unwrap_or("x").to_string(),
        choices: None,
        to_byte: node.attr("to_byte").unwrap_or("x").to_string(),
    }
}

// ---------------------------------------------------------------------------
// table decode / edit / revert
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct TableData {
    pub cells: Vec<f64>, // raw, row-major: index = y*sizex + x
    pub x: Vec<f64>,     // raw axis values
    pub y: Vec<f64>,
}

impl RomDoc {
    pub fn decode(&self, def: &TableDef) -> Result<TableData> {
        if !def.complete() {
            return Err(Error::Parse(format!(
                "table '{}' has no address yet",
                def.name
            )));
        }
        def.require_fit(self)?;
        let addr = def.addr.unwrap();
        let n = def.sizex * def.sizey;
        let mut cells = Vec::with_capacity(n);
        for i in 0..n {
            let b = self
                .get(addr + i as u32 * def.st.size() as u32, def.st.size())
                .unwrap();
            cells.push(def.st.decode(b, def.endian));
        }
        let axis = |a: &AxisDef, count: usize| -> Vec<f64> {
            let a0 = a.addr.unwrap();
            (0..count)
                .map(|i| {
                    a.st.decode(
                        self.get(a0 + i as u32 * a.st.size() as u32, a.st.size())
                            .unwrap(),
                        a.endian,
                    )
                })
                .collect()
        };
        let x = def
            .x
            .as_ref()
            .filter(|a| a.addr.is_some())
            .map(|a| axis(a, def.sizex))
            .unwrap_or_default();
        let y = def
            .y
            .as_ref()
            .filter(|a| a.addr.is_some())
            .map(|a| axis(a, def.sizey))
            .unwrap_or_default();
        Ok(TableData { cells, x, y })
    }

    /// edit cell (row=y index, col=x index) given an engineering value
    pub fn edit_cell(
        &mut self,
        def: &TableDef,
        row: usize,
        col: usize,
        eng: f64,
        scaling_idx: usize,
    ) -> Result<()> {
        if !eng.is_finite() {
            return Err(Error::Parse("enter a finite number".into()));
        }
        let raw = eval_formula(&def.scaling(scaling_idx).to_byte, eng)?;
        self.edit_cell_raw(def, row, col, raw)
    }

    /// Raw-value variant of `edit_cell`: writes the raw number directly
    /// (for increment/decrement-by-LSB operations that skip the
    /// engineering conversion).
    pub fn edit_cell_raw(
        &mut self,
        def: &TableDef,
        row: usize,
        col: usize,
        raw: f64,
    ) -> Result<()> {
        let a = def
            .addr
            .ok_or_else(|| Error::Config("table has no address".into()))?;
        if row >= def.sizey || col >= def.sizex {
            return Err(Error::Parse(format!(
                "cell ({col},{row}) outside {}x{}",
                def.sizex, def.sizey
            )));
        }
        def.require_fit(self)?;
        let off = a + (row * def.sizex + col) as u32 * def.st.size() as u32;
        def.validate_raw(raw)?;
        self.write_raw(off, def.st, def.endian, raw)
    }

    pub fn edit_axis(&mut self, def: &TableDef, is_x: bool, idx: usize, eng: f64) -> Result<()> {
        let (ax, len) = if is_x {
            (def.x.as_ref(), def.sizex)
        } else {
            (def.y.as_ref(), def.sizey)
        };
        let ax = ax.ok_or_else(|| Error::Parse("axis not defined".into()))?;
        let a = ax
            .addr
            .ok_or_else(|| Error::Parse("axis has no address".into()))?;
        if idx >= len {
            let axis = if is_x { "x" } else { "y" };
            return Err(Error::Parse(format!(
                "{axis}-axis index {idx} outside 0..{len}"
            )));
        }
        if !eng.is_finite() {
            return Err(Error::Parse("enter a finite number".into()));
        }
        def.require_fit(self)?;
        let raw = eval_formula(&ax.scaling.to_byte, eng)?;
        self.write_raw(a + idx as u32 * ax.st.size() as u32, ax.st, ax.endian, raw)
    }

    fn write_raw(&mut self, off: u32, st: ST, endian: Endian, raw: f64) -> Result<()> {
        st.validate(raw)?;
        let bytes = st.encode(raw, endian);
        if !self.put(off, &bytes) {
            return Err(Error::Parse(format!("write at {off:#x} outside image")));
        }
        self.edited.insert(off);
        self.rom_only.insert(off);
        Ok(())
    }

    /// file offsets covered by a table (cells + axes)
    pub fn table_span(def: &TableDef) -> Vec<(u32, usize)> {
        let mut v = Vec::new();
        if let Some(a) = def.addr {
            v.push((a, def.sizex * def.sizey * def.st.size()));
        }
        if let Some(ax) = def.x.as_ref().filter(|a| a.addr.is_some()) {
            v.push((ax.addr.unwrap(), def.sizex * ax.st.size()));
        }
        if let Some(ax) = def.y.as_ref().filter(|a| a.addr.is_some()) {
            v.push((ax.addr.unwrap(), def.sizey * ax.st.size()));
        }
        v
    }

    pub fn revert_table(&mut self, def: &TableDef) {
        if !def.fits(self) {
            return;
        }
        for (a, len) in RomDoc::table_span(def) {
            let i = a as usize;
            if i + len <= self.image.len() && i + len <= self.orig.len() {
                let orig = self.orig.clone();
                self.image[i..i + len].copy_from_slice(&orig[i..i + len]);
            }
            let outside = |x: &u32| *x < a || *x >= a + len as u32;
            self.edited.retain(outside);
            self.rom_only.retain(outside);
        }
    }

    /// Restore one cell's bytes from the untouched-file snapshot.
    /// Returns false when the table has no address or the cell is out of
    /// range (silent for axis-less lookups the caller can't see).
    pub fn revert_cell(&mut self, def: &TableDef, row: usize, col: usize) -> bool {
        let Some(a) = def.addr else { return false };
        if row >= def.sizey || col >= def.sizex || !def.fits(self) {
            return false;
        }
        let off = a + (row * def.sizex + col) as u32 * def.st.size() as u32;
        let i = off as usize;
        let n = def.st.size();
        if i + n > self.image.len() || i + n > self.orig.len() {
            return false;
        }
        self.image[i..i + n].copy_from_slice(&self.orig[i..i + n]);
        self.edited.retain(|x| *x < off || *x >= off + n as u32);
        self.rom_only.remove(&off);
        true
    }

    /// Offsets of edited cells the RAM copy has not held, split by whether
    /// `ram` (the table's cell bytes in ECU RAM) holds the same value now.
    fn rom_only_cells(&self, def: &TableDef, ram: &[u8], same: bool) -> Vec<u32> {
        let (Some(a), n) = (def.addr, def.st.size()) else {
            return Vec::new();
        };
        ram.chunks_exact(n)
            .enumerate()
            .map(|(i, bytes)| (a + (i * n) as u32, bytes))
            .filter(|(off, bytes)| {
                self.rom_only.contains(off) && (self.get(*off, n) == Some(*bytes)) == same
            })
            .map(|(off, _)| off)
            .collect()
    }

    /// The table's RAM copy holds `ram`: edits it already carries are safe
    /// to overwrite with later RAM values.
    pub fn note_ram_copy(&mut self, def: &TableDef, ram: &[u8]) {
        for off in self.rom_only_cells(def, ram, true) {
            self.rom_only.remove(&off);
        }
    }

    /// How many cells edited in the ROM would be lost by copying `ram` over
    /// the table. Cells edited back to their original value do not count.
    pub fn edits_lost_to_ram(&self, def: &TableDef, ram: &[u8]) -> usize {
        let n = def.st.size();
        self.rom_only_cells(def, ram, false)
            .into_iter()
            .filter(|off| {
                let i = *off as usize;
                self.orig.get(i..i + n) != self.get(*off, n)
            })
            .count()
    }

    /// Overwrite a raw byte range in the image (offsets are
    /// ROM-file-relative). Used by commit_live_tune_to_rom to bake the
    /// ECU's RAM table bytes back into the ROM model; returns the count
    /// of bytes that actually changed. Each changed byte is marked in
    /// `edited` so the editor highlights and save_rom persists it.
    pub fn set_bytes(&mut self, off: u32, bytes: &[u8]) -> Result<usize> {
        let start = off as usize;
        let end = start + bytes.len();
        if end > self.image.len() {
            return Err(Error::Config(format!(
                "range {off:#x}..{end:#x} exceeds ROM image ({} bytes)",
                self.image.len()
            )));
        }
        self.rom_only
            .retain(|x| !(start..end).contains(&(*x as usize)));
        let mut changed = 0usize;
        for (i, b) in bytes.iter().enumerate() {
            let p = start + i;
            if self.image[p] != *b {
                self.image[p] = *b;
                self.edited.insert(p as u32);
                changed += 1;
            }
        }
        Ok(changed)
    }

    pub fn cell_edited(&self, def: &TableDef, row: usize, col: usize) -> bool {
        match def.addr {
            Some(a) => {
                let width = def.st.size() as u32;
                let start = a + (row * def.sizex + col) as u32 * width;
                (0..width).any(|i| self.edited.contains(&(start + i)))
            }
            None => false,
        }
    }
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_hex_files_are_errors_not_crashes() {
        for text in [
            ":00000002FE",   // segment address without its 2 bytes
            ":0100000401FA", // linear address with 1 byte
            ":0é00000",      // not ASCII
            ":é",
            ":0000000000\n:00000001FF", // no data
            ":+1000000FF",
            ":02000004FFFFFC\n:02FFFF000000FE\n:02FFFF000102FB\n", // past 4 GiB
        ] {
            assert!(parse_ihex(text).is_err(), "{text}");
        }
        // an empty data record among real ones carries nothing
        let (origin, image, _) =
            parse_ihex(":0000000000\n:0100100055 9A\n".replace(' ', "").as_str()).unwrap();
        assert_eq!((origin, image), (0x10, vec![0x55]));
    }

    #[test]
    fn st_roundtrip() {
        for (st, v) in [
            (ST::U8, 200.0),
            (ST::U16, 40_000.0),
            (ST::I16, -12_345.0),
            (ST::F32, 1.25),
        ] {
            for e in [Endian::Big, Endian::Little] {
                let b = st.encode(v, e);
                assert!((st.decode(&b, e) - v).abs() < 1e-3, "{st:?} {e:?} {v}");
            }
        }
    }

    #[test]
    fn declared_storage_types_keep_their_sign() {
        for (name, negative) in [
            ("uint8", 255.0),
            ("int8", -1.0),
            ("uint16", 65535.0),
            ("int16", -1.0),
            ("uint32", u32::MAX as f64),
            ("int32", -1.0),
        ] {
            let st = ST::parse(name).unwrap();
            assert_eq!(st.decode(&[0xFF; 4], Endian::Big), negative, "{name}");
        }
        assert_eq!(
            ST::parse("int8").unwrap().encode(-10.0, Endian::Big),
            [0xF6]
        );
    }

    #[test]
    fn integer_encoding_saturates_at_the_storage_limits() {
        for (st, lo, hi) in [
            (ST::U8, 0.0, 255.0),
            (ST::I8, -128.0, 127.0),
            (ST::U16, 0.0, 65535.0),
            (ST::I16, -32768.0, 32767.0),
            (ST::U32, 0.0, u32::MAX as f64),
            (ST::I32, i32::MIN as f64, i32::MAX as f64),
        ] {
            for e in [Endian::Big, Endian::Little] {
                let store = |v: f64| st.decode(&st.encode(v, e), e);
                assert_eq!(store(lo), lo, "{st:?}");
                assert_eq!(store(hi), hi, "{st:?}");
                assert_eq!(store(lo - 1.0), lo, "{st:?}");
                assert_eq!(store(hi * 1.2), hi, "{st:?}");
                assert_eq!(store(99.6), 100.0, "{st:?}");
            }
        }
    }

    #[test]
    fn ihex_records() {
        // extended linear + data + EOF (checksums cover count+addr+type+data)
        let text = ":02000004000FEB\n\
                    :04001000DEADBEEFB4\n\
                    :00000001FF\n";
        let (origin, img, style) = parse_ihex(text).unwrap();
        assert_eq!(origin, 0x000F_0010);
        assert_eq!(style, HexStyle::Linear);
        assert_eq!(img.as_slice(), &[0xDE, 0xAD, 0xBE, 0xEF]);

        // segment-style: segment FF00 -> load address 0xFF000
        let text = ":02000002FF00FD\n\
                    :0400000001020304F2\n\
                    :00000001FF\n";
        let (origin, img, style) = parse_ihex(text).unwrap();
        assert_eq!(origin, 0x000F_F000);
        assert_eq!(style, HexStyle::Segment);
        assert_eq!(img.as_slice(), &[1, 2, 3, 4]);
    }

    #[test]
    fn ihex_save_roundtrip() {
        let doc = RomDoc {
            path: None,
            origin: 0x000F_F000,
            style: HexStyle::Segment,
            image: vec![7u8; 40],
            orig: vec![],
            edited: HashSet::new(),
            rom_only: HashSet::new(),
            saved: Vec::new(),
            revisions: Vec::new(),
            accepted: None,
        };
        let text = String::from_utf8(doc.to_ihex()).unwrap();
        let (origin, img, style) = parse_ihex(&text).unwrap();
        assert_eq!(origin, doc.origin);
        assert_eq!(style, HexStyle::Segment);
        assert_eq!(img, doc.image);
    }

    #[test]
    fn formulas() {
        assert!((eval_formula("x*.010665792", 128.0).unwrap() - 1.3652).abs() < 1e-4);
        assert!((eval_formula("(x*.15469416)-14.6959452", 190.0).unwrap() - 14.695).abs() < 0.01);
        assert!((eval_formula("x/.00229800533137237", 70.0).unwrap() - 30461.2).abs() < 1.0);
        assert!((eval_formula("-x+255", 100.0).unwrap() - 155.0).abs() < 1e-9);
        assert!(eval_formula("x*.01)+", 1.0).is_err());
        assert!(eval_formula("sin(x)", 1.0).is_err());
    }

    fn fixture_dir() -> PathBuf {
        let d = std::env::temp_dir().join("rt_maps_fixture");
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// A definition file is input: a wrong size is a table that does not
    /// open, never a crash or a write somewhere else.
    #[test]
    fn impossible_table_sizes_and_addresses_do_not_fit() {
        let dir = fixture_dir();
        let huge = u64::MAX;
        let path = dir.join("HUGE.xml");
        fs::write(
            &path,
            format!(
                r#"<roms><rom><romid><xmlid>HUGE</xmlid><internalidaddress>10</internalidaddress>
  <internalidstring>HUGE</internalidstring></romid>
  <table type="3D" name="A" storagetype="float" address="100">
    <table type="X Axis" name="X" storagetype="float" elements="{huge}" />
    <table type="Y Axis" name="Y" storagetype="float" elements="4294967296" />
  </table>
  <table type="2D" name="B" storagetype="uint8" address="100" elements="{huge}" />
  <table type="2D" name="C" storagetype="uint8" address="100" sizex="4294967297" sizey="{huge}" />
  <table type="2D" name="D" storagetype="float" address="fffffffc" elements="2" />
</rom></roms>"#
            ),
        )
        .unwrap();
        let store = load_defs(&path).unwrap();
        let bin = dir.join("HUGE.bin");
        fs::write(&bin, vec![7u8; 0x2000]).unwrap();
        let mut doc = RomDoc::load(&bin).unwrap();
        assert_eq!(store.roms[0].tables.len(), 4);
        for t in &store.roms[0].tables {
            assert!(!t.fits(&doc), "{}", t.name);
            assert!(doc.decode(t).is_err(), "{}", t.name);
            assert!(doc.edit_cell_raw(t, 0, 1, 1.0).is_err(), "{}", t.name);
            doc.revert_table(t);
            assert!(!doc.revert_cell(t, 0, 1), "{}", t.name);
        }
        assert!(doc.edited.is_empty() && doc.image == [7u8; 0x2000]);
        // One definition opens any image, but proves nothing about this one.
        assert_eq!(store.match_rom(&doc), Some(0));
        assert_eq!(store.rom_id_of(&doc), None);
        doc.image[0x10..0x14].copy_from_slice(b"HUGE");
        assert_eq!(store.rom_id_of(&doc).as_deref(), Some("HUGE"));
    }

    #[test]
    fn axis_overrides_named_x_and_y() {
        let dir = fixture_dir();
        // ECUFlash style: the base names the axes, the ECU files call them X and Y
        fs::write(
            dir.join("AXISNAMES.xml"),
            r##"<roms>
<rom>
  <romid><xmlid>AXISBASE</xmlid></romid>
  <table type="3D" name="Timing" category="Ignition" storagetype="uint8" endian="big" sizex="2" sizey="2">
    <table type="X Axis" name="Engine Load" storagetype="float" endian="big" />
    <table type="Y Axis" name="Engine Speed" storagetype="float" endian="big" />
  </table>
  <table type="2D" name="Idle" category="Idle" storagetype="uint8" endian="big" sizey="2">
    <table type="Y Axis" name="Coolant" storagetype="float" endian="big" />
  </table>
</rom>
<rom base="AXISBASE">
  <romid><xmlid>AXISMID</xmlid></romid>
  <table name="Timing" address="100">
    <table name="Engine Load" address="200" elements="3" />
    <table name="Engine Speed" address="300" elements="4" />
  </table>
  <table name="Idle" address="400"><table name="Coolant" address="500" /></table>
</rom>
<rom base="AXISMID">
  <romid><xmlid>AXISECU</xmlid></romid>
  <table name="Timing" address="1100">
    <table name="X" address="1200" elements="5" />
    <table name="Y" address="1300" elements="6" />
  </table>
  <table name="Idle" address="1400">
    <table name="X" address="1600" elements="9" />
    <table name="Y" address="1500" elements="7" />
  </table>
</rom>
</roms>"##,
        )
        .unwrap();
        let store = load_defs(&dir.join("AXISNAMES.xml")).unwrap();
        let table = |id: &str, name: &str| {
            let rom = store.roms.iter().find(|r| r.xmlid == id).unwrap();
            rom.tables.iter().find(|t| t.name == name).unwrap()
        };
        let addr = |ax: &Option<AxisDef>| ax.as_ref().and_then(|a| a.addr);

        // by the name the base gave them
        let t = table("AXISMID", "Timing");
        assert_eq!((addr(&t.x), addr(&t.y)), (Some(0x200), Some(0x300)));
        assert_eq!((t.sizex, t.sizey), (3, 4));

        // as X and Y: these replace the ones inherited from the middle ROM
        let t = table("AXISECU", "Timing");
        assert_eq!((addr(&t.x), addr(&t.y)), (Some(0x1200), Some(0x1300)));
        assert_eq!((t.sizex, t.sizey), (5, 6));

        // an axis the table does not have is not made up
        let t = table("AXISECU", "Idle");
        assert!(t.x.is_none());
        assert_eq!(addr(&t.y), Some(0x1500));
        assert_eq!(t.sizey, 7);
    }

    #[test]
    fn defs_base_chain_and_edit() {
        let dir = fixture_dir();
        // one file: base ROM has the FORMAT, child ROM inherits via base=
        fs::write(
            dir.join("MAINX.xml"),
            r##"<roms>
<rom>
  <romid><xmlid>BASEX</xmlid></romid>
  <table type="3D" name="Boost Target" category="Boost" storagetype="uint8" endian="big" sizex="2" sizey="2">
    <scaling name="Metric" units="bar" expression="x*0.01" to_byte="x/0.01" format="#0.00" />
    <table type="X Axis" storagetype="uint16" endian="big"><scaling units="%" expression="x*0.01" to_byte="x/0.01" /></table>
    <table type="Y Axis" storagetype="uint16" endian="big"><scaling units="RPM" expression="x*0.1" to_byte="x/0.1" /></table>
  </table>
</rom>
<rom base="BASEX">
  <romid>
    <xmlid>MAINX</xmlid>
    <internalidaddress>2000</internalidaddress>
    <internalidstring>MAINXBIN</internalidstring>
  </romid>
  <table name="Boost Target" storageaddress="0x10">
    <table type="X Axis" storageaddress="0x20" />
    <table type="Y Axis" storageaddress="0x24" />
  </table>
</rom>
</roms>"##,
        )
        .unwrap();

        let store = load_defs(&dir.join("MAINX.xml")).unwrap();
        assert_eq!(store.roms.len(), 2);
        let main = store.roms.iter().find(|r| r.xmlid == "MAINX").unwrap();
        let t = main
            .tables
            .iter()
            .find(|t| t.name == "Boost Target")
            .unwrap();
        assert!(t.complete());
        assert_eq!(t.addr, Some(0x10));
        assert_eq!(t.scalings[0].name, "Metric");

        // ROM image whose internal id at 0x2000 says MAINXBIN
        let mut doc = RomDoc {
            path: None,
            origin: 0,
            style: HexStyle::Binary,
            image: vec![0u8; 0x2100],
            orig: vec![],
            edited: HashSet::new(),
            rom_only: HashSet::new(),
            saved: Vec::new(),
            revisions: Vec::new(),
            accepted: None,
        };
        doc.image[0x2000..0x2008].copy_from_slice(b"MAINXBIN");
        for (i, v) in [100u8, 110, 120, 130].iter().enumerate() {
            doc.image[0x10 + i] = *v;
        }
        for (i, v) in [500u16, 5000, 8000, 6400].iter().enumerate() {
            doc.image[0x20 + i * 2..0x22 + i * 2].copy_from_slice(&v.to_be_bytes());
        }
        doc.after_load();
        assert_eq!(
            store.match_rom(&doc),
            store.roms.iter().position(|r| r.xmlid == "MAINX")
        );

        let d = doc.decode(t).unwrap();
        assert_eq!(d.cells, vec![100.0, 110.0, 120.0, 130.0]);
        let eng = eval_formula(&t.scaling(0).expr, d.cells[3]).unwrap();
        assert!((eng - 1.30).abs() < 1e-9);

        doc.edit_cell(t, 1, 0, 1.50, 0).unwrap();
        assert_eq!(doc.image[0x12], 150);
        assert!(doc.cell_edited(t, 1, 0));
        doc.edit_axis(t, false, 0, 900.0).unwrap(); // raw = 900/0.1 = 9000
        assert_eq!(&doc.image[0x24..0x26], &9000u16.to_be_bytes());
        let before = doc.image.clone();
        assert!(doc.edit_axis(t, false, t.sizey, 900.0).is_err());
        assert_eq!(doc.image, before);

        doc.revert_table(t);
        assert_eq!(doc.image[0x12], 120);
        assert_eq!(&doc.image[0x24..0x26], &8000u16.to_be_bytes());
        assert!(doc.edited.is_empty());

        // Fast ROM-targeted directory load must produce the exact same matched
        // RomDef while skipping unrelated ROM definitions in the directory.
        fs::write(
            dir.join("UNRELATED.xml"),
            r#"<rom>
                <romid><xmlid>UNRELATED</xmlid><internalidaddress>2000</internalidaddress><internalidstring>OTHERROM</internalidstring></romid>
                <table name="Noise" address="10" storagetype="uint8"/>
            </rom>"#,
        )
        .unwrap();
        let fast = load_defs_for_rom(&dir, &doc).unwrap();
        let fi = fast.match_rom(&doc).expect("fast load must match MAINX");
        assert_eq!(fast.roms.len(), 1, "only the matching ROM should be merged");
        assert_eq!(fast.roms[fi].xmlid, main.xmlid);
        assert_eq!(fast.roms[fi].tables.len(), main.tables.len());
        let ft = fast.roms[fi]
            .tables
            .iter()
            .find(|x| x.name == "Boost Target")
            .unwrap();
        assert_eq!(ft.addr, t.addr);
        assert_eq!(
            doc.decode(ft).unwrap().cells,
            vec![100.0, 110.0, 120.0, 130.0]
        );
    }

    /// real A2TB000N ROM (raw bin despite .hex) + MeRp definitions
    /// (local machine; run with `cargo test -p rt-core -- --ignored`)
    #[test]
    #[ignore = "needs the private fixtures/ folder"]
    fn real_a2tb000n_private_files() {
        let bin = Path::new(r"fixtures/08-USDM-LGT-LTD-5MT.hex");
        let xml = Path::new(r"fixtures/A2TB000N.MeRpMoD.Switch.Testing.v00.60.d16.11.17.1514.xml");
        if !bin.exists() || !xml.exists() {
            panic!("needs the private fixtures/ folder");
        }
        let mut doc = RomDoc::load(bin).unwrap();
        doc.after_load();
        println!("rom: len {} style {:?}", doc.image.len(), doc.style);
        let id: String = doc.image[0x2000..0x2008]
            .iter()
            .map(|&b| b as char)
            .collect();
        println!("internal id at 0x2000: {id:?}");

        let store = load_defs(xml).unwrap();
        println!(
            "defs: {} rom blocks; {} warns",
            store.roms.len(),
            store.warns.len()
        );
        for w in store.warns.iter().take(5) {
            println!("  warn: {w}");
        }
        let mi = store
            .match_rom(&doc)
            .expect("internal id must match a rom block");
        let rd = &store.roms[mi];
        println!("matched xmlid {}", rd.xmlid);
        let complete: Vec<&TableDef> = rd.tables.iter().filter(|t| t.complete()).collect();
        let in_range: Vec<&&TableDef> = complete.iter().filter(|t| t.fits(&doc)).collect();
        println!(
            "tables: {} total, {} complete, {} in ROM range",
            rd.tables.len(),
            complete.len(),
            in_range.len()
        );
        let t = complete
            .iter()
            .find(|t| t.name.contains("Boost"))
            .expect("a complete Boost table");
        println!(
            "found: {:?} addr {:#x} {}x{} scales {:?}",
            t.name,
            t.addr.unwrap(),
            t.sizex,
            t.sizey,
            t.scalings
                .iter()
                .map(|s| s.name.clone())
                .collect::<Vec<_>>()
        );
        let d = doc.decode(t).unwrap();
        let boost: Vec<f64> = d
            .cells
            .iter()
            .map(|r| eval_formula(&t.scaling(0).expr, *r).unwrap())
            .collect();
        println!(
            "boost eng: min {:.2} max {:.2} {}",
            boost.iter().cloned().fold(f64::INFINITY, f64::min),
            boost.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
            t.scaling(0).units
        );
        // bar absolute: 0.2..3 covers vacuum (0.23) through full boost
        assert!(boost.iter().all(|v| *v > 0.1 && *v < 3.0));
        // NOTE: MeRp declares these float axes endian="little", but the ROM
        // stores them big-endian (bytes 44 48 00 00 = 800.0f). Decode in big
        // to prove it; the def's declared endian yields denormals.
        let ya = t.y.as_ref().unwrap();
        let yb = doc.get(ya.addr.unwrap(), ya.st.size() * t.sizey).unwrap();
        let rpm: Vec<f64> = (0..t.sizey)
            .map(|i| {
                let v = ya
                    .st
                    .decode(&yb[i * ya.st.size()..(i + 1) * ya.st.size()], Endian::Big);
                eval_formula(&ya.scaling.expr, v).unwrap()
            })
            .collect();
        println!("y axis BE ({}): {rpm:?}", ya.scaling.units);
        assert!(rpm.windows(2).all(|w| w[0] < w[1]));
        assert!((rpm[0] - 800.0).abs() < 1.0 && (rpm[14] - 6400.0).abs() < 1.0);
        doc.edit_cell(t, 0, 0, 1.0, 0).unwrap();
        let d2 = doc.decode(t).unwrap();
        let eng00 = eval_formula(&t.scaling(0).expr, d2.cells[0]).unwrap();
        println!("edited cell eng back as {eng00:.4}");
        assert!((eng00 - 1.0).abs() < 0.02);
    }
}
