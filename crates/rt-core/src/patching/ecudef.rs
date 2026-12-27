// Derived from SharpTune (GPL v3 or later). See patching/mod.rs.

//! ECUFlash definitions, as far as a patched ROM's own definition needs them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::Result;
use super::xml::{Document, Element};

const DEFAULT_MEMORY: &str = "DEFAULT - SH7058";
/// The parts of `<romid>` that are kept, besides the include.
const ID_FIELDS: [&str; 14] = [
    "xmlid",
    "internalidaddress",
    "internalidstring",
    "internalidhex",
    "ecuid",
    "caseid",
    "checksummodule",
    "flashmethod",
    "year",
    "market",
    "make",
    "model",
    "submodel",
    "transmission",
];

/// `<romid>` in the order SharpTune writes it.
#[derive(Debug, Clone, Default)]
pub struct Ident(Vec<(String, String)>);

impl Ident {
    pub fn get(&self, key: &str) -> Option<&str> {
        let found = self.0.iter().find(|(k, _)| k == key);
        found.map(|(_, v)| v.as_str())
    }

    pub fn set(&mut self, key: &str, value: impl Into<String>) {
        let value = value.into();
        match self.0.iter_mut().find(|(k, _)| k == key) {
            Some((_, v)) => *v = value,
            None => self.0.push((key.into(), value)),
        }
    }

    fn set_cal_id(&mut self, id: &str) {
        self.set("internalidstring", id);
        let hex: String = id.bytes().map(|b| format!("{b:02X}")).collect();
        self.set("internalidhex", hex);
    }

    fn parse(rom: &Element) -> Option<Self> {
        let romid = rom.named("romid").next()?;
        let mut id = Self::default();
        if let Some(include) = rom.named("include").next() {
            id.set("include", include.value().trim());
        }
        let memory = romid.named("memmodel").next().map(Element::value);
        let memory = memory.unwrap_or(DEFAULT_MEMORY.into());
        let size = match memory.trim().to_ascii_uppercase().as_str() {
            "SH7055" => 524_288,
            "SH72531" => 1_572_864,
            "68HC16Y5" => 196_608,
            _ => 1_048_576,
        };
        id.set("memmodel", memory.trim());
        id.set("filesize", format!("{}kb", size / 1000));
        for field in romid.elements() {
            let key = field.name.to_ascii_lowercase();
            let value = field.value();
            let value = value.trim();
            if value.is_empty() || !ID_FIELDS.contains(&key.as_str()) {
                continue;
            }
            match key.as_str() {
                "internalidstring" => id.set_cal_id(value),
                "internalidhex" => {
                    let text = super::patch::hex_bytes(value)?;
                    id.set(&key, value);
                    id.set("internalidstring", String::from_utf8_lossy(&text));
                }
                "internalidaddress" => {
                    let address = u32::from_str_radix(value, 16).ok()?;
                    id.set(&key, format!("{address:X}"));
                }
                _ => id.set(&key, value),
            }
        }
        if id.cal_id().is_none() {
            let xmlid = id.get("xmlid")?.to_owned();
            id.set_cal_id(&xmlid);
        }
        Some(id)
    }

    pub fn cal_id(&self) -> Option<&str> {
        self.get("internalidstring")
    }

    /// The `<romid>` of a patched ROM that builds on this one.
    pub fn for_mod(&self, m: &super::patch::Mod) -> Self {
        let mut id = self.clone();
        // The include goes first, also when the stock definition has none.
        id.0.retain(|(k, _)| k != "include");
        id.0.insert(0, ("include".into(), m.initial_cal_id.clone()));
        id.set("internalidaddress", format!("{:X}", m.ident_address));
        id.set_cal_id(&m.ident);
        id.set("ecuid", m.final_ecu_id.as_str());
        id.set("xmlid", m.ident.as_str());
        id
    }

    pub fn to_xml(&self) -> Element {
        let fields = self.0.iter();
        fields.fold(Element::new("romid"), |xml, (key, value)| {
            xml.child(Element::new(key).text(value.as_str()))
        })
    }
}

#[derive(Debug, Clone)]
struct Axis {
    is_static: bool,
}

#[derive(Debug, Clone)]
struct Table {
    name: String,
    kind: Option<String>,
    category: Option<String>,
    elements: Option<i64>,
    x: Option<Axis>,
    y: Option<Axis>,
    base: Option<usize>,
}

struct Definition {
    /// Included definitions, in the order SharpTune searches them.
    inherits: Vec<usize>,
    /// All tables by lowercase name, those with an address first.
    tables: HashMap<String, usize>,
    /// Tables without one, which describe the family, by exact name.
    family: HashMap<String, usize>,
}

/// Loads definitions by calibration ID from a folder of them.
pub struct Library {
    files: Vec<(PathBuf, Vec<u8>)>,
    defs: Vec<Definition>,
    tables: Vec<Table>,
    loaded: HashMap<String, usize>,
    /// Problems that did not stop the work.
    pub notes: std::cell::RefCell<Vec<String>>,
}

/// A table address record from the patch.
#[derive(Debug, Clone)]
pub struct Lookup {
    pub name: String,
    pub data: u32,
    /// Address and length.
    pub columns: Option<(u32, u16)>,
    pub rows: Option<(u32, u16)>,
}

impl Library {
    pub fn open(folder: &Path) -> Result<Self> {
        let mut files = Vec::new();
        collect(folder, &mut files)?;
        if files.is_empty() {
            return Err(format!("no definitions in {}", folder.display()));
        }
        Ok(Self {
            files,
            defs: Vec::new(),
            tables: Vec::new(),
            loaded: HashMap::new(),
            notes: Default::default(),
        })
    }

    pub fn ident(&self, cal_id: &str) -> Result<Ident> {
        Ok(self.find(cal_id)?.1)
    }

    /// The first file, folder by folder, that defines `cal_id`.
    fn find(&self, cal_id: &str) -> Result<(Element, Ident)> {
        let hex: String = cal_id.bytes().map(|b| format!("{b:02X}")).collect();
        let holds = |data: &[u8], text: &str| {
            let text = text.as_bytes();
            data.windows(text.len())
                .any(|w| w.eq_ignore_ascii_case(text))
        };
        for (path, data) in &self.files {
            if !holds(data, cal_id) && !holds(data, &hex) {
                continue;
            }
            let root = match Document::parse(data) {
                Ok(doc) => doc.root,
                Err(e) => {
                    self.notes
                        .borrow_mut()
                        .push(format!("skipped {}: {e}", path.display()));
                    continue;
                }
            };
            let ident = Ident::parse(&root);
            if let Some(ident) = ident.filter(|i| i.cal_id() == Some(cal_id)) {
                return Ok((root, ident));
            }
        }
        Err(format!("no ECUFlash definition found for {cal_id}"))
    }

    fn load(&mut self, cal_id: &str, depth: usize) -> Result<usize> {
        if let Some(def) = self.loaded.get(cal_id) {
            return Ok(*def);
        }
        if depth > 32 {
            return Err(format!("the definition of {cal_id} includes itself"));
        }
        let (root, ident) = self.find(cal_id)?;
        let mut inherits = Vec::new();
        if let Some(include) = ident.get("include") {
            let parent = self.load(include, depth + 1)?;
            inherits = self.chain(parent);
        }
        let (mut tables, mut own) = (HashMap::new(), Vec::new());
        let mut family = HashMap::new();
        for xml in root.named("table") {
            let Some(name) = xml.attr("name") else {
                return Err(format!(
                    "the definition of {cal_id} has a table without a name"
                ));
            };
            let has_address = xml.attr("address").is_some();
            let base = self.any_table(&inherits, name).filter(|_| has_address);
            let index = self.add_table(xml, name, base);
            if base.is_none() {
                family.entry(name.to_owned()).or_insert(index);
                own.push((name.to_lowercase(), index));
            } else {
                tables.entry(name.to_lowercase()).or_insert(index);
            }
        }
        for (name, index) in own {
            tables.entry(name).or_insert(index);
        }
        self.defs.push(Definition {
            inherits,
            tables,
            family,
        });
        self.loaded.insert(cal_id.into(), self.defs.len() - 1);
        Ok(self.defs.len() - 1)
    }

    /// `parent` and everything it includes, in search order.
    fn chain(&self, parent: usize) -> Vec<usize> {
        let mut list = self.defs[parent].inherits.clone();
        list.push(parent);
        list.reverse();
        list
    }

    fn any_table(&self, inherits: &[usize], name: &str) -> Option<usize> {
        let name = name.to_lowercase();
        inherits
            .iter()
            .find_map(|d| self.defs[*d].tables.get(&name).copied())
    }

    fn family_table(&self, inherits: &[usize], name: &str) -> Option<usize> {
        inherits.iter().find_map(|d| {
            let def = &self.defs[*d];
            let all = std::iter::once(d).chain(&def.inherits);
            all.into_iter()
                .find_map(|d| self.defs[*d].family.get(name).copied())
        })
    }

    /// The first value along the chain of base tables.
    fn inherited<T>(&self, table: Option<usize>, get: impl Fn(&Table) -> Option<T>) -> Option<T> {
        let mut next = table;
        while let Some(i) = next {
            if let Some(value) = get(&self.tables[i]) {
                return Some(value);
            }
            next = self.tables[i].base;
        }
        None
    }

    fn add_table(&mut self, xml: &Element, name: &str, base: Option<usize>) -> usize {
        let text = |key: &str| xml.attr(key).map(str::to_owned);
        let mut table = Table {
            name: name.into(),
            kind: text("type"),
            category: text("category"),
            elements: xml.attr("elements").and_then(|e| e.trim().parse().ok()),
            x: None,
            y: None,
            base,
        };
        for axis in xml.named("table") {
            let label = axis.attr("name").unwrap_or_default().to_lowercase();
            let kind = axis.attr("type").unwrap_or_default().to_lowercase();
            let (is_x, is_y) = if base.is_some() {
                let is = |c: &str| label == c || label.contains(&format!("{c} axis"));
                (is("x"), is("y"))
            } else {
                (!kind.is_empty() && !kind.contains('y'), kind.contains('y'))
            };
            let made = Axis {
                is_static: kind.contains("static"),
            };
            if is_x {
                table.x = Some(made);
            } else if is_y {
                table.y = Some(made);
            }
        }
        self.tables.push(table);
        self.tables.len() - 1
    }

    /// The ECUFlash definition of a patched ROM.
    pub fn define(&mut self, ident: &Ident, lookups: &[Lookup]) -> Result<Vec<u8>> {
        let include = ident.get("include").unwrap_or_default().to_owned();
        let parent = self.load(&include, 0)?;
        let inherits = self.chain(parent);
        let mut out: Vec<(String, Element)> = Vec::new();
        for lookup in lookups {
            let Some(family) = self.family_table(&inherits, &lookup.name) else {
                self.notes
                    .borrow_mut()
                    .push(format!("no ECUFlash base table for {}", lookup.name));
                continue;
            };
            // RAM tables have no place in an ECUFlash definition.
            if lookup.data >= 0x40_0000 {
                continue;
            }
            let (category, xml) = self.expose(&inherits, family, lookup)?;
            let same = |e: &(String, Element)| e.1.attr("name") == xml.attr("name");
            match out.iter_mut().find(|e| same(e)) {
                Some(old) => *old = (category, xml),
                None => out.push((category, xml)),
            }
        }
        // Word order: case and hyphens do not count.
        let key = |c: &str| c.to_lowercase().replace(['-', '\''], "");
        out.sort_by_key(|(category, _)| key(category));
        let mut rom = Element::new("rom").child(ident.to_xml());
        rom = rom.child(Element::new("include").text(include));
        rom = out
            .into_iter()
            .fold(rom, |rom, (_, table)| rom.child(table));
        Ok(Document::new(rom).to_bytes())
    }

    fn expose(
        &self,
        inherits: &[usize],
        family: usize,
        lookup: &Lookup,
    ) -> Result<(String, Element)> {
        let family = &self.tables[family];
        let base = self.any_table(inherits, &family.name);
        let mut axes = Vec::new();
        match (family.kind.as_deref(), lookup.columns, lookup.rows) {
            (Some("3D"), Some(x), Some(y)) => axes.extend([("X", x), ("Y", y)]),
            (Some("3D"), ..) => {
                return Err(format!(
                    "the patch describes {} without two axes, but its definition is 3D",
                    lookup.name
                ));
            }
            (Some("2D"), Some(columns), None) => {
                axes.push((if family.x.is_some() { "X" } else { "Y" }, columns));
            }
            _ => {}
        }
        let has_x = self.inherited(base, |t| t.x.clone());
        let has_y = self.inherited(base, |t| t.y.clone());
        let elements = self.inherited(base, |t| t.elements);
        let mut xml = Element::new("table")
            .with("name", family.name.as_str())
            .with("address", format!("{:X}", lookup.data));
        for (name, (address, len)) in axes {
            let like = if name == "X" {
                has_x.as_ref().or(has_y.as_ref())
            } else {
                has_y.as_ref().or(has_x.as_ref())
            };
            let Some(like) = like else { continue };
            let mut axis = Element::new("table")
                .with("name", name)
                .with("address", format!("{address:X}"));
            let differs = elements.is_some_and(|e| e != len as i64);
            if differs || (like.is_static && elements.is_none()) {
                axis = axis.with("elements", len.to_string());
            }
            xml = xml.child(axis);
        }
        let category = self.inherited(base, |t| t.category.clone());
        Ok((category.unwrap_or("unknown category".into()), xml))
    }
}

fn collect(folder: &Path, files: &mut Vec<(PathBuf, Vec<u8>)>) -> Result<()> {
    let list =
        std::fs::read_dir(folder).map_err(|e| format!("cannot read {}: {e}", folder.display()))?;
    let mut paths: Vec<_> = list.flatten().map(|e| e.path()).collect();
    paths.sort_by_key(|p| p.to_string_lossy().to_uppercase());
    for path in paths.iter().filter(|p| super::defs::is_xml(p)) {
        files.push((path.clone(), super::read(path)?));
    }
    for path in paths.iter().filter(|p| p.is_dir()) {
        collect(path, files)?;
    }
    Ok(())
}
