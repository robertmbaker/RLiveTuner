// Derived from SharpTune (GPL v3 or later). See patching/mod.rs.

//! RomRaider and ECUFlash definitions for a patched ROM.
//!
//! SharpTune asks for the two RomRaider base files in dialogs. Here they are
//! settings, so a build never waits for an answer.

use std::path::{Path, PathBuf};

use super::Result;
use super::ecudef::{Ident, Library, Lookup};
use super::patch::{Cursor, END, Mod};
use super::xml::{Document, Element};

const METADATA: u32 = 0x00F0_0000;
const COOKIES: std::ops::Range<u32> = 0x4321_0001..0x4321_0012;
const TABLE_1D: u32 = 0x4321_0002;
const TABLE_2D: u32 = 0x4321_0003;
const TABLE_3D: u32 = 0x4321_0004;
const RAM: u32 = 0x4321_0008;
const RAM_BIT: u32 = 0x4321_0010;
const RAM_ALL_BITS: u32 = 0x4321_0011;

const ECUFLASH: &str = "ECUFlash/subaru standard";
const LOGGER: &str = "RomRaider/logger";
const ECU: &str = "RomRaider/ecu/standard";

pub fn is_xml(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("xml"))
}

/// A value that the patched ROM keeps in RAM, for the logger.
#[derive(Debug, Clone, PartialEq)]
struct RamValue {
    name: String,
    id: String,
    address: u32,
    len: u32,
    bit: Option<u32>,
    float: bool,
}

#[derive(Debug, Default)]
struct Metadata {
    lookups: Vec<Lookup>,
    ram: Vec<RamValue>,
}

impl Metadata {
    fn read(m: &Mod) -> Result<Self> {
        let data = m.blobs.tail(METADATA).filter(|d| d.len() >= 10);
        let data = data.ok_or("this patch file does not contain table definitions")?;
        let c = &mut Cursor::new(data);
        let mut out = Self::default();
        while c.more(8) {
            let code = c.u32()?;
            match code {
                TABLE_1D | TABLE_2D | TABLE_3D => {
                    let address = c.u32()?;
                    let name = text(c)?;
                    out.lookups.push(lookup(m, code, address, name)?);
                }
                RAM => {
                    let (address, id, kind, name) = (c.u32()?, text(c)?, text(c)?, text(c)?);
                    let len = storage_len(&kind);
                    let float = kind.eq_ignore_ascii_case("float");
                    out.add_ram(name, id, address, len, None, float)?;
                }
                RAM_BIT => {
                    let (address, id, mask, name) = (c.u32()?, text(c)?, c.u32()?, text(c)?);
                    if !mask.is_power_of_two() || mask > 0x80 {
                        return Err(format!("{name}: {mask:X} is not a mask for one bit"));
                    }
                    out.add_ram(name, id, address, 1, Some(mask.trailing_zeros()), false)?;
                }
                RAM_ALL_BITS => {
                    let (address, id, kind, name) = (c.u32()?, text(c)?, text(c)?, text(c)?);
                    for n in 0..storage_len(&kind) * 8 {
                        let name = format!("{name} Bit {n}");
                        let address = address.wrapping_add(n / 8);
                        out.add_ram(name, id.clone(), address, 1, Some(n % 8), false)?;
                    }
                }
                END => break,
                _ => {}
            }
        }
        Ok(out)
    }

    fn add_ram(
        &mut self,
        name: String,
        id: String,
        address: u32,
        len: u32,
        bit: Option<u32>,
        float: bool,
    ) -> Result<()> {
        if self.ram.iter().any(|r| r.name == name) {
            return Err(format!(
                "the patch defines two RAM values with the name {name}"
            ));
        }
        self.ram.push(RamValue {
            name,
            id,
            address,
            len,
            bit,
            float,
        });
        Ok(())
    }
}

fn text(c: &mut Cursor) -> Result<String> {
    c.text_until(|word| COOKIES.contains(&word), true)
        .ok_or_else(|| "a table definition in the patch is incomplete".into())
}

fn storage_len(kind: &str) -> u32 {
    match kind.to_ascii_lowercase().as_str() {
        "uint16" => 2,
        "uint32" | "float" => 4,
        _ => 1,
    }
}

/// Read the table header that the patch code itself uses.
fn lookup(m: &Mod, code: u32, address: u32, name: String) -> Result<Lookup> {
    let mut out = Lookup {
        name,
        data: address,
        columns: None,
        rows: None,
    };
    if code == TABLE_1D {
        return Ok(out);
    }
    let header = m.blobs.tail(address);
    let header = header.ok_or_else(|| format!("{}: its table header is missing", out.name))?;
    let c = &mut Cursor::new(header);
    let sizes = c.u32()?;
    out.columns = Some((c.u32()?, (sizes >> 16) as u16));
    if code == TABLE_3D {
        out.rows = Some((c.u32()?, sizes as u16));
    }
    out.data = c.u32()?;
    Ok(out)
}

/// Where definitions are and which files new ones build on.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    /// Folder that holds `ECUFlash` and `RomRaider`.
    pub root: Option<PathBuf>,
    /// File in `RomRaider/logger`.
    pub logger_base: Option<String>,
    /// File in `RomRaider/ecu/standard`.
    pub ecu_base: Option<String>,
}

/// ECUFlash definitions of the original ROMs.
pub fn ecuflash(root: &Path) -> PathBuf {
    root.join(ECUFLASH)
}

pub fn is_root(folder: &Path) -> bool {
    [ECUFLASH, LOGGER, ECU]
        .iter()
        .all(|f| folder.join(f).is_dir())
}

/// The nearest definitions folder at or above `from`, or in a `SubaruDefs`
/// folder next to one of those.
pub fn find_root(from: &Path) -> Option<PathBuf> {
    from.ancestors().find_map(|folder| {
        let inner = folder.join("SubaruDefs");
        [folder.to_owned(), inner].into_iter().find(|f| is_root(f))
    })
}

/// Base files to choose from, by name.
fn xml_names(folder: &Path) -> Vec<String> {
    let files = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let files = files.map(|f| f.path()).filter(|p| is_xml(p));
    let mut names: Vec<_> = files
        .filter_map(|p| Some(p.file_name()?.to_str()?.to_owned()))
        .collect();
    names.sort();
    names
}

pub fn logger_bases(root: &Path) -> Vec<String> {
    xml_names(&root.join(LOGGER))
}

pub fn ecu_bases(root: &Path) -> Vec<String> {
    xml_names(&root.join(ECU))
}

/// The settings after every choice is made and checked.
#[derive(Debug, Clone)]
pub struct Bases {
    pub root: PathBuf,
    pub logger: PathBuf,
    pub ecu: PathBuf,
}

impl Settings {
    /// Fails, with the possible choices, rather than guess a base file.
    pub fn resolve(&self) -> Result<Bases> {
        let root = self.root.clone().ok_or(
            "no definitions folder is set. Use --defs FOLDER or set it once in the Patching tab",
        )?;
        if !is_root(&root) {
            return Err(format!(
                "{} is not a definitions folder. It must contain {ECUFLASH}, {LOGGER} and {ECU}",
                root.display()
            ));
        }
        let logger = choose("logger", &root.join(LOGGER), &self.logger_base)?;
        let ecu = choose("ecu", &root.join(ECU), &self.ecu_base)?;
        Ok(Bases { root, logger, ecu })
    }
}

fn choose(what: &str, folder: &Path, chosen: &Option<String>) -> Result<PathBuf> {
    let names = xml_names(folder);
    let list = || match names.as_slice() {
        [] => format!("{} has no .xml files", folder.display()),
        names => format!("Choices:\n  {}", names.join("\n  ")),
    };
    let name = match (chosen, names.as_slice()) {
        (Some(name), _) => name,
        (None, [only]) => only,
        (None, _) => {
            return Err(format!(
                "no {what} base definition is set. Use --{what}-base FILE or set it once in the \
                 Patching tab. {}",
                list()
            ));
        }
    };
    // `join` keeps a full path as it is.
    let path = folder.join(name);
    if !is_xml(&path) {
        return Err(format!(
            "the {what} base {} does not exist. {}",
            path.display(),
            list()
        ));
    }
    Ok(path)
}

/// One finished file that is not on disk yet.
#[derive(Debug)]
pub struct Output {
    pub path: PathBuf,
    pub bytes: Vec<u8>,
}

/// All three definitions of a patched ROM, and remarks about them.
pub fn generate(m: &Mod, bases: &Bases) -> Result<(Vec<Output>, Vec<String>)> {
    let metadata = Metadata::read(m)?;
    let mut library = Library::open(&bases.root.join(ECUFLASH))?;
    let ident = library.ident(&m.initial_cal_id)?.for_mod(m);
    let ecuflash = library.define(&ident, &metadata.lookups)?;
    let file = |folder: &str, bytes| Output {
        path: bases
            .root
            .join(folder)
            .join("MerpMod")
            .join(&m.build)
            .join(format!("{}.xml", m.ident))
            // One kind of separator for messages.
            .components()
            .collect(),
        bytes,
    };
    let in_file = |path: &Path, e| format!("{}: {e}", path.display());
    let logger = logger_def(m, &metadata.ram, &super::read(&bases.logger)?)
        .map_err(|e| in_file(&bases.logger, e))?;
    let ecu = ecu_def(m, &ident, &super::read(&bases.ecu)?).map_err(|e| in_file(&bases.ecu, e))?;
    let files = vec![
        file(LOGGER, logger),
        file(ECU, ecu),
        file(ECUFLASH, ecuflash),
    ];
    Ok((files, library.notes.into_inner()))
}

fn ecu_def(m: &Mod, ident: &Ident, base: &[u8]) -> Result<Vec<u8>> {
    let mut doc = Document::parse(base)?;
    if doc.root.name != "roms" {
        return Err("this is not a RomRaider ECU definition".into());
    }
    let is_stock = |rom: &Element| {
        let ids = rom.named("romid").flat_map(|r| r.named("xmlid"));
        ids.into_iter()
            .any(|id| id.value().eq_ignore_ascii_case(&m.initial_cal_id))
    };
    if !doc.root.named("rom").any(is_stock) {
        return Err(format!("it does not define {}", m.initial_cal_id));
    }
    let rom = Element::new("rom")
        .with("base", m.initial_cal_id.as_str())
        .child(ident.to_xml());
    doc.root = doc.root.child(rom);
    Ok(doc.to_bytes())
}

fn logger_def(m: &Mod, ram: &[RamValue], base: &[u8]) -> Result<Vec<u8>> {
    let mut doc = Document::parse(base)?;
    if doc.root.name != "logger" {
        return Err("this is not a RomRaider logger definition".into());
    }
    let mut next_id = next_ext_id(&doc.root);
    // The patched ECU supports what the original one does.
    for protocol in protocols(&mut doc.root).filter(|p| p.attr("id") == Some("SSM")) {
        for param in params(protocol) {
            for ecu in param.named_mut("ecu") {
                if let Some((_, ids)) = ecu.attrs.iter_mut().find(|(k, _)| k == "id")
                    && ids.contains(&m.initial_ecu_id)
                {
                    ids.push(',');
                    ids.push_str(&m.final_ecu_id);
                }
            }
        }
    }
    for value in ram {
        let mut address = Element::new("address");
        if let Some(bit) = value.bit {
            address = address.with("bit", bit.to_string());
        } else if value.len > 1 {
            address = address.with("length", value.len.to_string());
        }
        let address = address.text(format!("0x{:06X}", value.address & 0xFF_FFFF));
        let ecu = Element::new("ecu")
            .with("id", m.final_ecu_id.as_str())
            .child(address);

        let mut all = protocols(&mut doc.root).flat_map(params);
        if let Some(param) = all.find(|p| p.attr("name") == Some(&value.name)) {
            param
                .insert_before("conversions", ecu)
                .then_some(())
                .ok_or_else(|| format!("{} has no conversions", value.name))?;
            continue;
        }
        drop(all);
        let id = match value.id.as_str() {
            "" | "E" => format!("E{next_id}"),
            id => id.to_owned(),
        };
        next_id += 1;
        let mut conversion = Element::new("conversion")
            .with("units", "rawdata")
            .with("expr", "x")
            .with("format", "0.00");
        if value.float {
            conversion = conversion.with("storagetype", "float");
        }
        let param = Element::new("ecuparam")
            .with("id", id.as_str())
            .with("desc", id.as_str())
            .with("name", value.name.as_str())
            .with("target", "1")
            .child(ecu)
            .child(Element::new("conversions").child(conversion));
        let list = protocols(&mut doc.root)
            .flat_map(|p| p.named_mut("ecuparams"))
            .next()
            .ok_or("it has no ecuparams")?;
        list.children.push(super::xml::Node::Element(param));
    }
    Ok(doc.to_bytes())
}

fn protocols(root: &mut Element) -> impl Iterator<Item = &mut Element> {
    root.named_mut("protocols")
        .flat_map(|p| p.named_mut("protocol"))
}

fn params(protocol: &mut Element) -> impl Iterator<Item = &mut Element> {
    protocol
        .named_mut("ecuparams")
        .flat_map(|p| p.named_mut("ecuparam"))
}

/// Number for the first new parameter without an ID of its own.
fn next_ext_id(root: &Element) -> u32 {
    let all = root
        .named("protocols")
        .flat_map(|p| p.named("protocol"))
        .flat_map(|p| p.named("ecuparams"))
        .flat_map(|p| p.named("ecuparam"));
    let mods = all.filter(|p| {
        let name = p.attr("name").unwrap_or_default();
        name.to_ascii_lowercase().contains("merpmod")
    });
    mods.filter_map(|p| p.attr("id"))
        .max()
        .and_then(|id| id.replace('E', "").parse::<u32>().ok())
        .map_or(2000, |n| n.saturating_add(100) / 10 * 10)
}
