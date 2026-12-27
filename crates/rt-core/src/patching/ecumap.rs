// Derived from SharpTune (GPL v3 or later). See patching/mod.rs.

//! Makes a MerpMod target header and linker script from an IDA map file.

use std::fmt::Write;
use std::path::Path;

use super::Result;
use super::xml::{Document, Element};

/// Names and hexadecimal values, in file order.
#[derive(Debug, Default)]
struct Locations(Vec<(String, String)>);

impl Locations {
    fn get(&self, names: &[String]) -> Option<&str> {
        let is_it = |found: &str| names.iter().any(|n| n.eq_ignore_ascii_case(found));
        let entry = self.0.iter().find(|(name, _)| is_it(name));
        entry.map(|(_, value)| value.as_str())
    }

    /// Another value for the same setting than the one that `get` returns.
    fn conflict(&self, names: &[String], value: &str) -> Option<&str> {
        let number = |v: &str| u32::from_str_radix(v, 16).ok();
        let mut all = self.0.iter();
        let other = all.find(|(name, v)| {
            names.iter().any(|n| n.eq_ignore_ascii_case(name)) && number(v) != number(value)
        });
        other.map(|(_, v)| v.as_str())
    }

    /// Values of an existing header win over those of the map.
    fn read_header(&mut self, text: &str) {
        for (name, value) in text.lines().filter_map(define) {
            let Some(hex) = hex_value(value) else {
                continue;
            };
            if !self.0.iter().any(|(n, _)| n == name) {
                self.0.push((name.into(), hex.into()));
            }
        }
    }

    fn read_map(&mut self, text: &str) -> Result<()> {
        let lines = text.lines().enumerate();
        let mut lines = lines.skip_while(|(_, l)| {
            let line = l.to_ascii_lowercase();
            !line.contains("publics by value")
        });
        lines
            .next()
            .ok_or("the map file has no list \"Publics by Value\"")?;
        let (mut last, mut is_ram) = (0, false);
        for (n, line) in lines.filter(|(_, l)| l.len() > 21) {
            let bad = || format!("line {} of the map file is not valid", n + 1);
            let digits = line.get(6..14).ok_or_else(bad)?;
            let offset = u32::from_str_radix(digits, 16).map_err(|_| bad())? as i32;
            // The list is sorted inside each segment. RAM comes after ROM.
            is_ram |= offset < last;
            last = offset;
            let mut name = line.get(21..).ok_or_else(bad)?;
            let value = if name.to_ascii_uppercase().contains("BITMASK") {
                let bits = line.len() - 2;
                name = line.get(21..bits.saturating_sub(3)).ok_or_else(bad)?;
                line.get(bits..).ok_or_else(bad)?.to_owned()
            } else if is_ram {
                format!("FFFF{}", &digits[4..])
            } else {
                digits.to_owned()
            };
            match self.0.iter_mut().find(|(n, _)| n == name) {
                Some(old) => old.1 = value,
                None => self.0.push((name.into(), value)),
            }
        }
        Ok(())
    }
}

/// Name and the rest of a `#define` line.
fn define(line: &str) -> Option<(&str, &str)> {
    let rest = line.trim_start().strip_prefix("#define")?.trim_start();
    let end = rest.find(|c: char| !c.is_alphanumeric() && c != '_');
    let (name, value) = rest.split_at(end.unwrap_or(rest.len()));
    (!name.is_empty()).then(|| (name, value.trim()))
}

fn hex_value(text: &str) -> Option<&str> {
    let at = text.find("0x").or_else(|| text.find("0X"))? + 2;
    let hex = &text[at..];
    let end = hex.find(|c: char| !c.is_ascii_hexdigit());
    Some(&hex[..end.unwrap_or(hex.len())]).filter(|h| !h.is_empty())
}

/// What the generated files are for.
#[derive(Debug, Clone)]
pub struct Target {
    pub cal_id: String,
    pub ecu_id: String,
    /// Build configuration such as `Switch_Debug`.
    pub config: String,
    pub version: Option<String>,
    /// Local time as `dd.MM.yy.HH.mm`.
    pub date: String,
}

impl Target {
    /// The ECU ID comes from the ECUFlash definition of the stock ROM.
    pub fn new(
        root: &Path,
        cal_id: &str,
        config: &str,
        version: Option<&str>,
        date: &str,
    ) -> Result<Self> {
        let library = super::ecudef::Library::open(&super::defs::ecuflash(root))?;
        let ident = library.ident(cal_id)?;
        let ecu_id = ident.get("ecuid");
        let ecu_id = ecu_id.ok_or_else(|| format!("the definition of {cal_id} has no ECU ID"))?;
        Ok(Self {
            cal_id: cal_id.into(),
            ecu_id: ecu_id.into(),
            config: config.into(),
            version: version.map(Into::into),
            date: date.into(),
        })
    }

    fn header_start(&self) -> String {
        let mut parts = self.config.split('_');
        let config = parts.next().unwrap_or_default();
        let build = parts.next().unwrap_or("Debug");
        let release = build.to_ascii_lowercase().contains("release");
        let mut id = format!("{}.MeRpMoD.{config}.", self.cal_id);
        if !release {
            id.push_str(&format!("{build}."));
        }
        match &self.version {
            Some(v) if release => id.push_str(&format!("v{v}.")),
            Some(v) => id.push_str(&format!("v{v}.d{}", self.date)),
            None => id.push_str(&format!("v{}", self.date)),
        }
        let hash = crate::sha256_hex(id.as_bytes())[..10].to_uppercase();
        format!(
            "#define MOD_ECUID {hash}\r\n#define MOD_DATE {}\r\n#include \"{config}.h\"\r\n\
             #define MOD_CONFIG {config}\r\n#define MOD_BUILD {build}\r\n\
             #define MOD_RELEASE {}\r\n#define ECU_CALIBRATION_ID {}\r\n\
             #define ECU_IDENTIFIER {}\r\n",
            self.date, release as u8, self.cal_id, self.ecu_id
        )
    }
}

#[derive(Debug)]
pub struct Generated {
    pub header: String,
    pub sections: String,
    /// Settings from the translation file that neither input has.
    pub missing: Vec<String>,
    /// Settings for which the map has another value than the old header.
    pub conflicts: Vec<String>,
}

fn name_of(e: &Element) -> Result<String> {
    let name = e.attr("name").map(str::to_owned);
    name.ok_or_else(|| format!("the translation file has a <{}> without a name", e.name))
}

/// `translation` is MerpMod's `idatohew.xml`.
pub fn generate(
    translation: &[u8],
    map: Option<&str>,
    old_header: Option<&str>,
    target: &Target,
) -> Result<Generated> {
    if map.is_none() && old_header.is_none() {
        return Err("there is neither a map file nor a header for this ROM".into());
    }
    let mut found = Locations::default();
    found.read_header(old_header.unwrap_or_default());
    if let Some(map) = map {
        found.read_map(map)?;
    }
    let root = Document::parse(translation)?.root;
    let mut header = target.header_start();
    let (mut missing, mut conflicts) = (Vec::new(), Vec::new());
    let line = "/////////////////////";
    let categories = root.named("defines").flat_map(|d| d.named("category"));
    for category in categories {
        let title = name_of(category)?;
        let _ = write!(header, "{line}\r\n// {title}\r\n{line}\r\n\r\n");
        for define in category.named("define") {
            let name = name_of(define)?;
            let mut names = vec![name.clone()];
            for other in define.elements() {
                names.push(name_of(other)?);
            }
            let Some(value) = found.get(&names) else {
                missing.push(name);
                continue;
            };
            if let Some(other) = found.conflict(&names, value) {
                conflicts.push(format!(
                    "{name} is 0x{value} in the header, 0x{other} in the map"
                ));
            }
            let kind = define.attr("type").map(|t| format!("({t})"));
            let kind = kind.unwrap_or_default();
            let _ = write!(header, "#define {name} ({kind}0x{value})\r\n");
        }
        header.push_str("\r\n");
    }
    let mut sections = String::from("SECTIONS\r\n{\r\n");
    for section in root.named("sections").flat_map(|s| s.named("section")) {
        let name = name_of(section)?;
        let aliases = section.named("alias").map(name_of);
        let names = std::iter::once(Ok(name.clone())).chain(aliases);
        let names = names.collect::<Result<Vec<_>>>()?;
        // The name itself goes before its aliases.
        let mut each = names.into_iter();
        let Some(value) = each.find_map(|n| found.get(&[n])) else {
            continue;
        };
        let _ = write!(sections, "\t{name} 0x{value} : AT (0x{value})\r\n\t{{\r\n");
        for part in section.named("subsection") {
            let _ = write!(sections, "\t\t*({})\r\n", name_of(part)?);
        }
        sections.push_str("\t}\r\n");
    }
    sections.push_str("}\r\n");
    Ok(Generated {
        header,
        sections,
        missing,
        conflicts,
    })
}

/// Lines of `old` that a new file would lose or change. People extend the
/// generated headers by hand.
pub fn lost_lines(old: &str, new: &str) -> Vec<String> {
    let tidy = |l: &str| l.split_whitespace().collect::<Vec<_>>().join(" ");
    let new_lines: Vec<_> = new.lines().map(tidy).collect();
    // The header includes the settings of the build that it was made for.
    let config = old.lines().filter_map(define);
    let config = config.filter(|(n, _)| *n == "MOD_CONFIG");
    let include = config.map(|(_, c)| format!("#include \"{c}.h\"")).next();
    let is_kept = |line: &String| {
        if Some(line) == include.as_ref()
            || line.is_empty()
            || line.starts_with("//")
            || new_lines.contains(line)
        {
            return true;
        }
        let Some((name, value)) = define(line) else {
            return false;
        };
        // These describe the build and change every time.
        if name.starts_with("MOD_") || name.starts_with("ECU_") {
            return true;
        }
        let same = new_lines.iter().filter_map(|l| define(l));
        let mut same = same.filter(|(n, _)| *n == name);
        same.any(|(_, v)| {
            let number = |v| u32::from_str_radix(hex_value(v)?, 16).ok();
            number(v).is_some() && number(v) == number(value)
        })
    };
    old.lines().map(tidy).filter(|l| !is_kept(l)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r#"<idatohew><defines><category name="A">
        <define name="dOne" type="char*"><ida name="ONE"/></define>
        <define name="pRam"><ida name="Ram_Value"/></define>
        <define name="Bits"><ida name="BitsBitmask"/></define><define name="gone"/></category></defines>
        <sections><section name="HOLE"><alias name="ONE"/><subsection name="X"/></section>
        <section name="gone"/></sections></idatohew>"#;
    const MAP: &str = "junk\n  Address         Publics by Value\n\n \
        0000:00002000       ONE\n 0000:000D2480       Other\n \
        0001:00000001       BitsBitmask_0x01\n 0001:00007804       Ram_Value\n";

    fn target() -> Target {
        Target {
            cal_id: "A2UJ000J".into(),
            ecu_id: "4D12784206".into(),
            config: "Switch_Testing".into(),
            version: None,
            date: "26.12.26.10.30".into(),
        }
    }

    #[test]
    fn header_and_sections() {
        let out = generate(XML.as_bytes(), Some(MAP), None, &target()).unwrap();
        assert!(out.header.contains("#define dOne ((char*)0x00002000)\r\n"));
        assert!(
            out.header.contains("#define pRam (0xFFFF7804)\r\n"),
            "{}",
            out.header
        );
        assert!(
            out.header
                .contains("#define MOD_BUILD Testing\r\n#define MOD_RELEASE 0\r\n")
        );
        assert_eq!(
            out.sections,
            "SECTIONS\r\n{\r\n\tHOLE 0x00002000 : AT (0x00002000)\r\n\t{\r\n\t\t*(X)\r\n\t}\r\n}\r\n"
        );
        assert!(out.header.contains("#define Bits (0x01)\r\n"));
        assert_eq!(out.missing, ["gone"]);
        // The result is stable, and its values win over the map.
        let old = out.header.replace("0x00002000", "0x00002222");
        let again = generate(XML.as_bytes(), Some(MAP), Some(&old), &target()).unwrap();
        assert_eq!(again.header, old);
        assert!(lost_lines(&old, &again.header).is_empty());
        assert_eq!(again.conflicts.len(), 1, "{:?}", again.conflicts);
        assert!(out.conflicts.is_empty());
        assert!(generate(XML.as_bytes(), None, None, &target()).is_err());
    }

    #[test]
    fn hand_written_lines_are_noticed() {
        let new = "#define MOD_DATE 2\n#define a (0x0010)\n";
        assert!(lost_lines("#define MOD_DATE 1\n// x\n#define  a (0x10)\n", new).is_empty());
        let other = "#include \"Flash.h\"\n#define MOD_CONFIG Flash\n";
        assert!(lost_lines(other, new).is_empty());
        let old = "#define a (0x11)\n#define b 1\n#include \"x.h\"\n";
        assert_eq!(lost_lines(old, new).len(), 3);
    }
}
