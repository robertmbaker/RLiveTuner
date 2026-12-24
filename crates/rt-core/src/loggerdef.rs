//! RomRaider *logger* definitions: the parameter list a connected ECU
//! actually supports, keyed by ECU id (RomRaider's `<ecu id="...">`
//! groups match the ROM id the ECU reports over the bus, e.g.
//! "52125A5007"). Same approach as RomRaider and FastECU: the ECU id
//! picked up at connect time selects which `<ecuparam>` addresses apply,
//! so the loggable-parameter list comes from the definitions, not a
//! hard-coded table.
//!
//! File format (logger_STD_EN_v290.xml):
//!   * `<parameter>`   — protocol-level (SSM base-log byte index,
//!     address < 0x100), shared by every SSM ECU
//!   * `<ecuparam>`     — per-ECU; one or more `<ecu id="csv">` children
//!     give the full RAM address (`length` attr: 1 = u8, 2 = u16 BE,
//!     4 = IEEE float, big-endian — mirrors DType U8/U16/F32)
//!   * `<switch>`       — status byte + bit in the base log
//!   * `<dtcode>`       — temp/mem status byte + bit per DTC code
//!   * `<conversion units expr>` — "x/200", "x*100/255", ...
//!
//! Parameters with `<depends>` are derived client-side by RomRaider and
//! are skipped (they have no wire address of their own).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::dtype::{DType, Formula};
use crate::error::Result;
use crate::maps::{Node, parse_tree};
use crate::params::{DtcDef, ParamDef, ParamRuntime, ParamSet, SwitchDef};

/// One `<ecu id="...">` address binding for an `<ecuparam>`.
#[derive(Debug, Clone)]
pub struct EcuAddress {
    /// ECU ids this address applies to (lower-cased)
    pub ecu_ids: Vec<String>,
    pub address: u32,
    pub len: u8,
}

/// One `<conversion units="..." expr="..." storagetype="..."/>` on a logger parameter.
#[derive(Debug, Clone)]
pub struct LoggerConversion {
    pub units: String,
    pub expr: String,
    pub storagetype: String,
}

#[derive(Debug, Clone)]
pub struct LoggerParam {
    pub id: String,
    pub name: String,
    /// address for protocol params (`<parameter>`); ecu params resolve
    /// their address from `ecu_addresses`
    pub address: u32,
    pub len: u8,
    pub unit: String,
    pub expr: Option<String>,
    /// all `<conversion>` entries declared on this parameter (used by logcfg generator)
    pub conversions: Vec<LoggerConversion>,
    /// empty => protocol param (base-log layout, all SSM ECUs)
    pub ecu_addresses: Vec<EcuAddress>,
    /// `<depends>` => derived client-side, no wire address: skipped by live logger
    pub depends: bool,
    /// referenced parameter IDs from `<depends><ref parameter="..."/></depends>`
    pub depends_refs: Vec<String>,
}

impl LoggerParam {
    /// Address and length on the ECU with this lower-case id, or `None` when
    /// the definitions give none for it.
    pub fn address_for(&self, ecu: &str) -> Option<(u32, u8)> {
        if self.ecu_addresses.is_empty() {
            return Some((self.address, self.len));
        }
        self.ecu_addresses
            .iter()
            .find(|e| e.ecu_ids.iter().any(|id| id == ecu))
            .map(|e| (e.address, e.len))
    }
}

#[derive(Debug, Clone)]
pub struct LoggerSwitch {
    pub id: String,
    pub name: String,
    pub byte_addr: u32,
    pub bit: u8,
}

#[derive(Debug, Clone)]
pub struct LoggerDtc {
    pub code: String,
    pub name: String,
    pub temp_addr: u32,
    pub mem_addr: u32,
    pub bit: u8,
}

/// A parsed logger definition file.
#[derive(Debug, Clone, Default)]
pub struct LoggerDef {
    /// version from the file name (e.g. "290")
    pub version: String,
    pub params: Vec<LoggerParam>,
    pub switches: Vec<LoggerSwitch>,
    pub dtcs: Vec<LoggerDtc>,
    /// Refuse a complete active scan if any SSM DTC mapping was malformed.
    pub invalid_active_dtc_defs: bool,
    /// where this file was loaded from (None for in-memory parses);
    /// lets the worker upgrade to a more specific per-CAL def on connect
    pub source_path: Option<std::path::PathBuf>,
}

fn hex_u32(s: Option<&str>) -> Option<u32> {
    let s = s?.trim();
    let digits = s.strip_prefix("0x").or(s.strip_prefix("0X")).unwrap_or(s);
    u32::from_str_radix(digits, 16).ok()
}

fn u8_attr(s: &str) -> Option<u8> {
    s.trim().parse().ok()
}

fn dtype_for_len(len: u8) -> Option<DType> {
    match len {
        1 => Some(DType::U8),
        2 => Some(DType::U16),
        4 => Some(DType::F32),
        _ => None, // 3-byte / odd widths: not represented on our wire
    }
}

/// Conversion expression -> Formula. Pure-identity/linear forms take the
/// fast path; everything else defers to the map expression engine.
fn formula_from_expr(expr: Option<&str>) -> Formula {
    let Some(e) = expr.map(str::trim).filter(|e| !e.is_empty() && *e != "x") else {
        return Formula::IDENTITY;
    };
    // "x*A" / "x/A" fast paths (what the vast majority of RomRaider
    // conversions are) keep decoding allocation-free.
    if let Some(k) = e.strip_prefix("x*")
        && let Ok(k) = k.trim().parse::<f64>()
    {
        return Formula::linear(k, 0.0);
    }
    if let Some(d) = e.strip_prefix("x/")
        && let Ok(d) = d.trim().parse::<f64>()
        && d != 0.0
    {
        return Formula::linear(1.0 / d, 0.0);
    }
    Formula {
        scale: 1.0,
        offset: 0.0,
        expr: Some(e.to_string()),
    }
}

fn collect<'a>(node: &'a Node, name: &str, out: &mut Vec<&'a Node>) {
    for c in &node.children {
        if c.name == name {
            out.push(c);
        } else {
            collect(c, name, out);
        }
    }
}

fn first_address(n: &Node) -> Option<(u32, u8)> {
    let a = n.children.iter().find(|c| c.name == "address")?;
    // A read request carries 24 address bits.
    let addr = hex_u32(Some(a.text.trim()))? & 0x00FF_FFFF;
    let len = a.attr("length").and_then(u8_attr).unwrap_or(1);
    let last = addr + u32::from(len.max(1)) - 1;
    (last <= 0x00FF_FFFF).then_some((addr, len))
}

fn parse_param(n: &Node, ecu_param: bool) -> Option<LoggerParam> {
    let id = n.attr("id")?.to_string();
    let name = n
        .attr("name")
        .map(str::to_string)
        .or_else(|| n.attr("desc").map(str::to_string))
        .unwrap_or_else(|| id.clone());
    let conversions: Vec<LoggerConversion> = n
        .children
        .iter()
        .find(|c| c.name == "conversions")
        .map(|c| {
            c.children
                .iter()
                .filter(|g| g.name == "conversion")
                .map(|g| LoggerConversion {
                    units: g.attr("units").unwrap_or("").to_string(),
                    expr: g
                        .attr("expr")
                        .map(|e| e.split_whitespace().collect::<Vec<_>>().join(""))
                        .unwrap_or_default(),
                    storagetype: g.attr("storagetype").unwrap_or("").to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    let unit = conversions
        .first()
        .map(|c| c.units.clone())
        .unwrap_or_default();
    let expr = conversions
        .first()
        .map(|c| c.expr.clone())
        .filter(|e| !e.is_empty());
    let mut depends_refs: Vec<String> = Vec::new();
    if let Some(dep) = n.children.iter().find(|c| c.name == "depends") {
        for r in dep.children.iter().filter(|c| c.name == "ref") {
            if let Some(p) = r.attr("parameter") {
                depends_refs.push(p.trim().to_string());
            }
        }
    }
    let depends = !depends_refs.is_empty()
        || n.children.iter().any(|c| c.name == "depends")
        || n.attr("ref").is_some();

    let (address, len, ecu_addresses) = if ecu_param {
        let mut binds = Vec::new();
        for ecu in n.children.iter().filter(|c| c.name == "ecu") {
            let ids: Vec<String> = ecu
                .attr("id")
                .unwrap_or("")
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if let Some((addr, l)) = first_address(ecu) {
                binds.push(EcuAddress {
                    ecu_ids: ids,
                    address: addr,
                    len: l,
                });
            }
        }
        (0, 1, binds)
    } else if depends {
        let (addr, l) = first_address(n).unwrap_or((0, 1));
        (addr, l, Vec::new())
    } else {
        let (addr, l) = first_address(n)?;
        (addr, l, Vec::new())
    };

    Some(LoggerParam {
        id,
        name,
        address,
        len,
        unit,
        expr,
        conversions,
        ecu_addresses,
        depends,
        depends_refs,
    })
}

impl LoggerDef {
    /// Parse one `logger_*.xml` file.
    pub fn load(path: &Path) -> Result<LoggerDef> {
        let xml = fs::read(path)?;
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let mut def = Self::load_from_bytes(name, &xml)?;
        def.source_path = Some(path.to_path_buf());
        Ok(def)
    }

    /// Parse from memory; `name_hint` supplies the version (file name).
    pub fn load_from_bytes(name_hint: &str, xml: &[u8]) -> Result<LoggerDef> {
        let root = parse_tree(xml)?;
        let version = name_hint
            .rsplit_once("_v")
            .map(|(_, v)| v.trim_end_matches(".xml").to_string())
            .unwrap_or_default();

        let mut nodes = Vec::new();
        let mut def = LoggerDef {
            version,
            ..Default::default()
        };

        collect(&root, "parameter", &mut nodes);
        for n in &nodes {
            if let Some(p) = parse_param(n, false) {
                def.params.push(p);
            }
        }
        nodes.clear();
        collect(&root, "ecuparam", &mut nodes);
        for n in &nodes {
            if let Some(p) = parse_param(n, true) {
                def.params.push(p);
            }
        }
        nodes.clear();
        collect(&root, "switch", &mut nodes);
        for n in &nodes {
            if let (Some(id), Some(byte), Some(bit)) = (
                n.attr("id"),
                hex_u32(n.attr("byte")).filter(|&byte| byte <= 0xff_ffff),
                n.attr("bit").and_then(u8_attr).filter(|&bit| bit < 8),
            ) {
                def.switches.push(LoggerSwitch {
                    id: id.to_string(),
                    name: n.attr("name").unwrap_or(id).to_string(),
                    byte_addr: byte,
                    bit,
                });
            }
        }
        nodes.clear();
        let mut protocols = Vec::new();
        collect(&root, "protocol", &mut protocols);
        for protocol in protocols
            .into_iter()
            .filter(|p| p.attr("id") == Some("SSM"))
        {
            collect(protocol, "dtcode", &mut nodes);
        }
        for n in &nodes {
            let name = n.attr("name").unwrap_or("").to_string();
            // RomRaider DTC names start with the code: "P0335 CRANKSHAFT..."
            let code = name.split_whitespace().next().unwrap_or("").to_string();
            let temp_addr = hex_u32(n.attr("tmpaddr")).filter(|&a| (1..=0xff_ffff).contains(&a));
            let bit = n.attr("bit").and_then(u8_attr).filter(|&bit| bit < 8);
            let (Some(temp_addr), Some(bit), false) = (temp_addr, bit, code.is_empty()) else {
                def.invalid_active_dtc_defs = true;
                continue;
            };
            def.dtcs.push(LoggerDtc {
                code,
                name,
                temp_addr,
                mem_addr: hex_u32(n.attr("memaddr")).unwrap_or(0),
                bit,
            });
        }
        Ok(def)
    }

    /// All distinct ECU IDs declared across `<ecuparam>` bindings,
    /// sorted ascending in uppercase (e.g. `"52125A5007"`).
    pub fn ecu_ids(&self) -> Vec<String> {
        let mut set: HashSet<String> = HashSet::new();
        for p in &self.params {
            for b in &p.ecu_addresses {
                for id in &b.ecu_ids {
                    if !id.is_empty() {
                        set.insert(id.to_ascii_uppercase());
                    }
                }
            }
        }
        let mut out: Vec<String> = set.into_iter().collect();
        out.sort();
        out
    }

    /// does any `<ecuparam>` binding name this ECU id? (false => this
    /// defs file knows nothing about the ECU; don't clobber the built-in
    /// set with protocol-only params)
    pub fn matches_ecu(&self, ecu_id: &str) -> bool {
        let ecu = ecu_id.trim().to_ascii_lowercase();
        self.params.iter().any(|p| {
            p.ecu_addresses
                .iter()
                .any(|e| e.ecu_ids.iter().any(|i| i == &ecu))
        })
    }

    /// Resolve the full parameter set for one ECU id (as reported on the
    /// bus, e.g. "52125A5007"). Protocol params apply to every SSM ECU;
    /// ecu params only when one of their `<ecu id>` groups matches.
    /// Enablement is seeded from `seed` — normally the built-in set, so
    /// the params that were logging before keep logging; everything else
    /// from the definitions is listed but off, ready to tick on.
    pub fn param_set_for_ecu(&self, ecu_id: &str, seed: &ParamSet) -> ParamSet {
        let ecu = ecu_id.trim().to_ascii_lowercase();
        let seed_switch_bytes: HashSet<u32> =
            seed.switches.iter().map(|(s, _)| s.address).collect();
        let seed_dtcs: HashSet<String> = seed
            .dtcs
            .iter()
            .map(|(d, _)| d.identifier.to_ascii_uppercase())
            .collect();

        let mut set = ParamSet::default();
        let mut seen: HashSet<String> = HashSet::new();
        for p in &self.params {
            if p.depends {
                continue;
            }
            let Some((address, len)) = p.address_for(&ecu) else {
                continue; // not on this ECU
            };
            let Some(dtype) = dtype_for_len(len) else {
                continue;
            };
            let mut name = if p.name.is_empty() {
                p.id.clone()
            } else {
                p.name.clone()
            };
            if !seen.insert(name.clone()) {
                name = format!("{name} ({})", p.id);
            }
            let def = ParamDef {
                name,
                address,
                dtype,
                unit: p.unit.clone(),
                formula: formula_from_expr(p.expr.as_deref()),
                virtual_src: false,
            };
            // enablement carries over from the seed only where the
            // user actually had it on (a dark seed stays dark: no
            // params are selected by default, SPEC advanced logging)
            let on = seed
                .params
                .iter()
                .any(|sp| sp.def.address == address && sp.enabled);
            set.params.push(ParamRuntime::new(def, on));
        }

        for s in &self.switches {
            set.switches.push((
                SwitchDef {
                    name: if s.name.is_empty() {
                        s.id.clone()
                    } else {
                        s.name.clone()
                    },
                    address: s.byte_addr,
                    bit: s.bit,
                },
                seed_switch_bytes.contains(&s.byte_addr),
            ));
        }
        for d in &self.dtcs {
            set.dtcs.push((
                DtcDef {
                    identifier: d.code.clone(),
                    name: d.name.clone(),
                    temp_addr: d.temp_addr,
                    mem_addr: d.mem_addr,
                    bit: d.bit,
                },
                seed_dtcs.contains(&d.code.to_ascii_uppercase()),
            ));
        }
        set
    }
}

/// N from `..._vN.xml`, or 0.
fn file_version(path: &Path) -> u32 {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.rsplit_once("_v"))
        .and_then(|(_, v)| v.trim_end_matches(".xml").parse().ok())
        .unwrap_or(0)
}

/// Locate a RomRaider logger definition file near an ECUFlash-style
/// definitions checkout. Given any path inside the defs repo (e.g.
/// `.../SubaruDefs/ECUFlash/subaru standard`), walks ancestors for a
/// `RomRaider/logger` (or bare `logger`) folder and returns the newest
/// `logger_*.xml` found. Mirrors RomRaider's own defs-repo layout.
pub fn find_logger_defs(from: &Path) -> Option<PathBuf> {
    let start = if from.is_dir() {
        from.to_path_buf()
    } else {
        from.parent()?.to_path_buf()
    };
    for ancestor in start.ancestors() {
        for dir in [
            ancestor.join("RomRaider").join("logger"),
            ancestor.join("logger"),
        ] {
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            let mut hits: Vec<(u32, PathBuf)> = rd
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.extension().and_then(|e| e.to_str()) == Some("xml")
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("logger_"))
                })
                .map(|p| {
                    let v = file_version(&p);
                    (v, p)
                })
                .collect();
            if !hits.is_empty() {
                hits.sort_by_key(|(v, _)| *v);
                return Some(hits.pop().unwrap().1);
            }
        }
    }
    None
}

/// case-insensitive byte substring test, fast path on the first byte
/// (a plain windows() scan over tens of MB of defs is too slow to run
/// inline with connect)
fn byte_contains_ci(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || hay.len() < needle.len() {
        return needle.is_empty();
    }
    let n0 = needle[0];
    let mut off = 0usize;
    while let Some(i) = hay[off..].iter().position(|&b| b.eq_ignore_ascii_case(&n0)) {
        let i = off + i;
        if hay.len() - i >= needle.len() && hay[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            return true;
        }
        off = i + 1;
    }
    false
}

/// Multi-MB logger defs cost ~1 s to parse; reuse the parsed file within
/// the process until it changes on disk (mtime key).
fn load_cached(path: &Path) -> Option<LoggerDef> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (std::time::SystemTime, LoggerDef)>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let mtime = fs::metadata(path).ok()?.modified().ok()?;
    let mut guard = cache.lock().ok()?;
    if let Some((t, def)) = guard.get(path)
        && *t == mtime
    {
        return Some(def.clone());
    }
    let def = LoggerDef::load(path).ok()?;
    guard.insert(path.to_path_buf(), (mtime, def.clone()));
    Some(def)
}

/// Most specific logger definition for one connected ECU id. Prefers
/// per-CAL files that live in subfolders of the logger dir (e.g. a
/// MerpMod `<ECU>.<CAL>.<date>/` folder, which extends the generic set
/// with the mod's live RAM-window params) over the generic top-level
/// `logger_*.xml`. When `cal_id` is known (read from the ECU), the
/// subfolder whose name contains that cal wins WITHOUT reading any
/// file contents (binding is verified once, on the winner). Otherwise
/// pre-filtering falls back to a byte search for the ECU id. Folders
/// named `metric` are skipped unless `prefer_metric`.
pub fn find_logger_defs_for_ecu(
    from: &Path,
    ecu_id: &str,
    cal_id: Option<&str>,
    prefer_metric: bool,
) -> Option<LoggerDef> {
    let start = if from.is_dir() {
        from.to_path_buf()
    } else {
        from.parent()?.to_path_buf()
    };
    let needle = ecu_id.trim().to_ascii_uppercase();
    let cal = cal_id
        .map(|c| c.trim().to_ascii_uppercase())
        .filter(|c| !c.is_empty());
    for ancestor in start.ancestors() {
        for dir in [
            ancestor.join("RomRaider").join("logger"),
            ancestor.join("logger"),
        ] {
            if !dir.is_dir() {
                continue;
            }
            let mut stack = vec![dir.clone()];
            // (score, byte-scan-verified, path)
            let mut best: Option<(u32, PathBuf)> = None;
            while let Some(d) = stack.pop() {
                let Ok(rd) = fs::read_dir(&d) else { continue };
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        stack.push(p);
                        continue;
                    }
                    if p.extension().and_then(|x| x.to_str()) != Some("xml") {
                        continue;
                    }
                    let rel = p
                        .strip_prefix(&dir)
                        .ok()
                        .map(|r| r.to_path_buf())
                        .unwrap_or_default();
                    let in_metric = rel.components().any(|c| {
                        c.as_os_str()
                            .to_string_lossy()
                            .eq_ignore_ascii_case("metric")
                    });
                    if in_metric != prefer_metric {
                        continue;
                    }
                    let v = file_version(&p);
                    let nested = rel
                        .parent()
                        .map(|r| !r.as_os_str().is_empty())
                        .unwrap_or(false);
                    // a `<code>.<CAL>.<date>` folder naming the connected
                    // cal is the most specific match possible, and costs
                    // no file I/O at all
                    let cal_hit = cal
                        .as_deref()
                        .map(|c| {
                            rel.components().any(|first| {
                                first
                                    .as_os_str()
                                    .to_string_lossy()
                                    .to_ascii_uppercase()
                                    .contains(c)
                            })
                        })
                        .unwrap_or(false);
                    if cal_hit {
                        let score = 1_000_000_000 + v;
                        if best.as_ref().is_none_or(|(s, _)| score > *s) {
                            best = Some((score, p));
                        }
                        continue;
                    }
                    // cheap pre-filter: ECU id must appear in the file
                    let Ok(txt) = fs::read(&p) else { continue };
                    if !needle.is_empty() && !byte_contains_ci(&txt, needle.as_bytes()) {
                        continue;
                    }
                    let score = (nested as u32) * 500_000_000 + v;
                    if best.as_ref().is_none_or(|(s, _)| score > *s) {
                        best = Some((score, p));
                    }
                }
            }
            let (_, p) = best?;
            let def = load_cached(&p)?;
            // the winner must really bind this ECU; a cal folder whose
            // file knows a different ECU must not clobber the startup set
            if !needle.is_empty() && !def.matches_ecu(&needle) {
                return None;
            }
            return Some(def);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINI: &str = r#"<?xml version="1.0"?>
<logger_definitions>
 <protocol id="SSM">
  <definitions>
   <parameter id="P14" name="Front O2 Sensor Voltage" ecubyteindex="22">
    <address length="2">0x000016</address>
    <conversions><conversion units="V" expr="x/200" format="0.000"/></conversions>
   </parameter>
   <parameter id="P99" name="Derived Thing">
    <depends target="P14"/>
   </parameter>
  </definitions>
  <ecuparams>
   <ecuparam id="E31" name="IAM (4-byte)">
    <ecu id="5B125A6007"><address length="4">0xFF2F34</address></ecu>
    <ecu id="5212525107,52125A5007"><address length="4">0xFF2F50</address></ecu>
   </ecuparam>
   <ecuparam id="E49" name="Idle Speed Map Selection">
    <ecu id="9999999907"><address>0xFF6000</address></ecu>
   </ecuparam>
  </ecuparams>
  <switches>
   <switch id="S1" name="AT Vehicle ID" byte="0x000061" bit="6"/>
  </switches>
  <dtcodes>
   <dtcode id="D1" name="P0335 CRANKSHAFT POS. SENSOR A MALFUNCTION" tmpaddr="0x00008E" memaddr="0x0000AE" bit="0"/>
  </dtcodes>
 </protocol>
</logger_definitions>"#;

    #[test]
    fn addresses_must_fit_a_read_request() {
        let address = |text: &str, len: u8| {
            let xml = format!(r#"<ecu><address length="{len}">{text}</address></ecu>"#);
            let root = crate::maps::parse_tree(xml.as_bytes()).unwrap();
            let node = root.children.iter().find(|n| n.name == "ecu");
            first_address(node.unwrap_or(&root))
        };
        assert_eq!(address("0xFF2F54", 4), Some((0xFF2F54, 4)));
        // the 32-bit form of the same RAM address
        assert_eq!(address("0xFFFF2F54", 4), Some((0xFF2F54, 4)));
        assert_eq!(address("0xFFFFFF", 1), Some((0xFFFFFF, 1)));
        assert_eq!(address("0xFFFFFE", 4), None);
        assert_eq!(address("0xFFFFFFFF", 2), None);
    }

    #[test]
    fn parse_and_resolve_for_ecu() {
        let def = LoggerDef::load_from_bytes("logger_STD_EN_v1.xml", MINI.as_bytes()).unwrap();
        assert_eq!(def.version, "1");
        assert_eq!(def.switches.len(), 1);
        assert_eq!(def.dtcs.len(), 1);
        assert_eq!(def.dtcs[0].code, "P0335");

        let seed = crate::defs::builtin_param_set();
        let set = def.param_set_for_ecu("52125A5007", &seed);
        // P14 present (protocol), P99 (depends) skipped, E31 resolved to
        // the matching ecu group's address, E49 excluded (other ECU).
        let iam = set
            .params
            .iter()
            .find(|p| p.def.name.starts_with("IAM"))
            .unwrap();
        assert_eq!(iam.def.address, 0xFF2F50);
        assert_eq!(iam.def.dtype, DType::F32);
        assert!(!set.params.iter().any(|p| p.def.name == "Derived Thing"));
        assert!(
            !set.params
                .iter()
                .any(|p| p.def.name == "Idle Speed Map Selection")
        );

        let o2 = set
            .params
            .iter()
            .find(|p| p.def.name == "Front O2 Sensor Voltage")
            .unwrap();
        assert_eq!(o2.def.address, 0x16);
        assert_eq!(o2.def.dtype, DType::U16);
        assert_eq!(o2.def.unit, "V");
        // expr "x/200" -> linear fast path
        assert!((o2.def.formula.apply(400.0) - 2.0).abs() < 1e-9);
    }

    #[test]
    #[ignore = "needs the private fixtures/ folder"]
    fn real_defs_repo_private_files() {
        let root = std::path::Path::new(r"fixtures/SubaruDefs");
        let Some(f) = find_logger_defs(root) else {
            panic!("needs the private fixtures/ folder");
        };
        let def = LoggerDef::load(&f).expect("parse logger defs");
        assert!(def.params.len() > 300, "params {}", def.params.len());
        assert!(def.switches.len() > 100);
        assert!(def.dtcs.len() > 500);
        // enablement carries over from the seed: light the seed up to
        // check the carry (a dark seed -> dark set is covered in
        // seed_enablement_keeps_builtin_live; that is the product default)
        let mut seed = crate::defs::builtin_param_set();
        seed.params.iter_mut().for_each(|p| p.enabled = true);
        let set = def.param_set_for_ecu("52125A5007", &seed);
        // 343 protocol params (ids are not all "P<number>") - 10
        // `<depends>` derived + 59 ECU-bound ecuparams
        assert_eq!(set.params.len(), 392, "resolved param count");
        // the def's E31 IAM binding for this ECU is exactly the built-in
        // address -> seeded enablement keeps it logging
        let iam = set
            .params
            .iter()
            .find(|p| p.def.address == 0xFF2F54 && p.def.dtype == DType::F32)
            .expect("E31 IAM binding at built-in address");
        assert!(iam.enabled, "built-in IAM must stay enabled");
        // built-in params that exist at the same address/dtype in the
        // defs must stay enabled (seeding)
        for sp in seed.params.iter() {
            if let Some(p) = set
                .params
                .iter()
                .find(|q| q.def.address == sp.def.address && q.def.dtype == sp.def.dtype)
            {
                assert!(p.enabled, "{} lost enablement", sp.def.name);
            }
        }
    }

    #[test]
    fn seed_enablement_keeps_builtin_live() {
        let def = LoggerDef::load_from_bytes("l_v9.xml", MINI.as_bytes()).unwrap();
        let seed = crate::defs::builtin_param_set();
        let set = def.param_set_for_ecu("52125A5007", &seed);
        let iam = set
            .params
            .iter()
            .find(|p| p.def.name.starts_with("IAM"))
            .unwrap();
        // built-in IAM lives at a different address than the def's E31
        // binding here; unseeded params list but start disabled
        assert!(!iam.enabled);
        let o2 = set
            .params
            .iter()
            .find(|p| p.def.name == "Front O2 Sensor Voltage")
            .unwrap();
        assert!(!o2.enabled); // address 0x16 not in the built-in seed
    }

    /// the connected ECU gets the most specific def file: the MerpMod
    /// per-CAL logger file (standard units) beats the generic top-level
    /// v290 file, and adds the mod's RAM-window live params
    #[test]
    #[ignore = "needs the private fixtures/ folder"]
    fn per_cal_defs_upgrade_for_connected_ecu_private_files() {
        let root = std::path::Path::new(r"fixtures/SubaruDefs");
        let Some(top) = find_logger_defs(root) else {
            panic!("needs the private fixtures/ folder");
        };
        let base = LoggerDef::load(&top).unwrap();
        let up = find_logger_defs_for_ecu(&top, "52125A5007", Some("A2TBAM16"), false)
            .expect("per-CAL def for 52125A5007");
        let src = up.source_path.clone().expect("source path set by load");
        assert_ne!(src, top);
        assert!(
            src.to_string_lossy().contains("MerpMod"),
            "{}",
            src.display()
        );
        let seed = crate::defs::builtin_param_set();
        let a = base.param_set_for_ecu("52125A5007", &seed).params.len();
        let b = up.param_set_for_ecu("52125A5007", &seed).params.len();
        assert!(
            b >= a + 90,
            "MerpMod additions missing: base={a} upgraded={b}"
        );
        // the metric sibling (built alongside the standard file) is used
        // only when metric units are preferred
        let m = find_logger_defs_for_ecu(root, "52125A5007", Some("A2TBAM16"), true)
            .expect("metric per-CAL def");
        assert!(m.source_path.unwrap().to_string_lossy().contains("metric"));
    }
}
