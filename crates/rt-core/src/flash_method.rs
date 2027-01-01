//! How the flash of each ECU is read and written, and so which kernel it needs.
//!
//! The ECU IDs of the ROMs MerpMod is ported to are built in. Any other ROM
//! needs an ECUFlash definition, which names the flash method and the
//! processor. A new ROM therefore needs a definition and not a new RLiveTuner.
//!
//! This only decides which kernel may start in the ECU's RAM. A write also
//! compares the boot code of the ECU with the image, before it erases
//! anything.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// ECU ID and calibration ID of the ported ROMs.
pub const PORTED: [(&str, &str); 13] = [
    ("52125A5007", "A2TB000N"),
    ("4B12785207", "A2UI001L"),
    ("4B52584207", "A2UG002T"),
    ("4E52504007", "A8DK100H"),
    ("5152584007", "AZ1E400C"),
    ("5C42584007", "AZ1G101M"),
    ("5C42504007", "AZ1G101N"),
    ("5A42784207", "AZ1G202G"),
    ("5A04784207", "AZ1G301F"),
    ("6E12786007", "AZ1G701V"),
    ("7452584007", "AZ1G900C"),
    ("7442594007", "AZ1J500G"),
    ("8B32783107", "AZ1N100M"),
];

/// A processor and the link its boot code loads a flash kernel over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// SH7058, 1 MiB, ISO 15765 over CAN.
    CanSh7058,
    /// SH7058, 1 MiB, K-Line.
    KLineSh7058,
    /// SH7055, 512 KiB, K-Line.
    KLineSh7055,
}

impl Family {
    pub fn label(self) -> &'static str {
        match self {
            Self::CanSh7058 => "SH7058 over CAN",
            Self::KLineSh7058 => "SH7058 over K-Line",
            Self::KLineSh7055 => "SH7055 over K-Line",
        }
    }

    /// The processor belongs to the method: a definition that pairs them
    /// differently (three real ones do) is wrong about one of the two.
    fn of(method: &str, processor: &str) -> Option<Self> {
        let pair = (method.to_ascii_lowercase(), processor.to_ascii_uppercase());
        match (pair.0.as_str(), pair.1.as_str()) {
            ("subarucan", "SH7058") => Some(Self::CanSh7058),
            ("sti05", "SH7058") => Some(Self::KLineSh7058),
            ("sti04", "SH7055") => Some(Self::KLineSh7055),
            _ => None,
        }
    }
}

/// What is known about flashing an ECU ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detected {
    Family(Family),
    /// The definition names a method that has no kernel here.
    Unsupported {
        method: String,
        processor: String,
    },
    /// Definitions disagree about this ECU ID.
    Conflict,
    /// No definition has this ECU ID and a flash method.
    Unknown,
}

impl Detected {
    pub fn family(&self) -> Option<Family> {
        match self {
            Self::Family(family) => Some(*family),
            _ => None,
        }
    }
}

impl std::fmt::Display for Detected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Family(family) => f.write_str(family.label()),
            Self::Unsupported { method, processor } => write!(
                f,
                "The definition gives flash method {method} on a {processor} processor. RLiveTuner has no kernel for that combination."
            ),
            Self::Conflict => f.write_str(
                "The definitions disagree about the flash method of this ECU ID. Remove or correct the wrong one.",
            ),
            Self::Unknown => f.write_str(
                "No ECUFlash definition with a flash method has this ECU ID. Choose a definitions folder that covers it, then reconnect.",
            ),
        }
    }
}

/// Flash writes that started from this ECU ID have passed on real hardware.
pub fn write_tested(ecu_id: &str) -> bool {
    // A2TB000N, and A2UG002T on the same ECU (2026-12-27)
    ["52125A5007", "4B52584207"]
        .iter()
        .any(|id| id.eq_ignore_ascii_case(ecu_id))
}

/// `<romid>` stands at the top of a definition.
const HEAD: u64 = 16 * 1024;

#[derive(Default)]
struct Definitions {
    root: Option<PathBuf>,
    /// What the definitions say of each ECU ID. Empty until first needed.
    index: Option<HashMap<String, Detected>>,
}

static DEFINITIONS: Mutex<Definitions> = Mutex::new(Definitions {
    root: None,
    index: None,
});

/// The ECUFlash definitions to look in: a folder, or one file.
pub fn use_definitions(root: Option<PathBuf>) {
    let mut d = DEFINITIONS.lock().unwrap_or_else(PoisonError::into_inner);
    *d = Definitions { root, index: None };
}

/// How to flash this ECU.
pub fn detect(ecu_id: &str) -> Detected {
    if ecu_id.is_empty() {
        return Detected::Unknown;
    }
    if PORTED.iter().any(|(id, _)| id.eq_ignore_ascii_case(ecu_id)) {
        return Detected::Family(Family::CanSh7058);
    }
    let mut d = DEFINITIONS.lock().unwrap_or_else(PoisonError::into_inner);
    let Definitions { root, index } = &mut *d;
    let index = index.get_or_insert_with(|| {
        let mut index = HashMap::new();
        if let Some(root) = root {
            read(root, 0, &mut index);
        }
        index
    });
    index
        .get(&ecu_id.to_ascii_uppercase())
        .cloned()
        .unwrap_or(Detected::Unknown)
}

fn read(path: &Path, depth: usize, index: &mut HashMap<String, Detected>) {
    if path.is_dir() {
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            if depth < 8 {
                read(&entry.path(), depth + 1, index);
            }
        }
        return;
    }
    if !path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("xml"))
    {
        return;
    }
    let mut head = Vec::new();
    if fs::File::open(path)
        .and_then(|f| f.take(HEAD).read_to_end(&mut head))
        .is_err()
    {
        return;
    }
    if let Some((id, found)) = flash_method(&String::from_utf8_lossy(&head)) {
        index
            .entry(id)
            .and_modify(|known| {
                if *known != found {
                    *known = Detected::Conflict;
                }
            })
            .or_insert(found);
    }
}

/// The ECU ID of a definition and the flash method it names. `None` if one of
/// them is missing.
fn flash_method(xml: &str) -> Option<(String, Detected)> {
    let romid = xml.split_once("<romid>")?.1.split_once("</romid>")?.0;
    let field = |name: &str| {
        let value = romid.split_once(&format!("<{name}>"))?.1.split_once('<')?.0;
        Some(value.trim()).filter(|v| !v.is_empty())
    };
    let id = field("ecuid")?.to_ascii_uppercase();
    let method = field("flashmethod")?;
    let processor = field("memmodel").unwrap_or("unnamed");
    let found = match Family::of(method, processor) {
        Some(family) => Detected::Family(family),
        None => Detected::Unsupported {
            method: method.to_ascii_lowercase(),
            processor: processor.to_ascii_uppercase(),
        },
    };
    Some((id, found))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definition(id: &str, method: &str, memory: &str) -> String {
        format!(
            "<rom>\n<romid><xmlid>X</xmlid><ecuid> {id} </ecuid><memmodel>{memory}</memmodel>\
             <flashmethod>{method}</flashmethod></romid></rom>"
        )
    }

    #[test]
    fn definitions_tell_the_flash_method_of_an_unported_rom() {
        let dir = std::env::temp_dir().join(format!("rlt-flash-method-{}", std::process::id()));
        fs::create_dir_all(dir.join("Impreza")).unwrap();
        for (name, text) in [
            ("a.xml", definition("aa00000001", "subarucan", "SH7058")),
            ("b.xml", definition("AA00000002", "sti05", "SH7058")),
            ("c.xml", definition("AA00000003", "sti04", "sh7055")),
            ("d.xml", definition("AA00000004", "subarucan", "SH7058")),
            ("e.xml", definition("AA00000004", "subarubrz", "SH7058")),
            ("f.txt", definition("AA00000005", "subarucan", "SH7058")),
            ("g.xml", "<rom><romid><ecuid>AA00000006".into()),
            ("h.xml", definition("AA00000007", "sti05", "SH7055")),
            ("i.xml", definition("AA00000008", "wrx02", "68HC16Y5")),
            ("j.xml", definition("AA00000001", "SubaruCAN", "SH7058")),
        ] {
            fs::write(dir.join("Impreza").join(name), text).unwrap();
        }
        assert_eq!(detect("AA00000001"), Detected::Unknown);
        use_definitions(Some(dir.clone()));
        let family = |id: &str| detect(id).family();
        assert_eq!(family("AA00000001"), Some(Family::CanSh7058));
        assert_eq!(family("aa00000001"), Some(Family::CanSh7058));
        assert_eq!(family("AA00000002"), Some(Family::KLineSh7058));
        assert_eq!(family("AA00000003"), Some(Family::KLineSh7055));
        assert_eq!(detect("AA00000004"), Detected::Conflict);
        for unknown in ["AA00000005", "AA00000006", ""] {
            assert_eq!(detect(unknown), Detected::Unknown, "{unknown}");
        }
        for (id, method) in [("AA00000007", "sti05"), ("AA00000008", "wrx02")] {
            assert_eq!(family(id), None);
            assert!(detect(id).to_string().contains(method));
        }
        use_definitions(None);
        assert_eq!(detect("AA00000001"), Detected::Unknown);
        fs::remove_dir_all(dir).unwrap();
        for (id, _) in PORTED {
            assert_eq!(family(id), Some(Family::CanSh7058));
        }
    }

    #[test]
    #[ignore = "needs RLIVETUNER_TEST_DEFS, a folder of ECUFlash definitions"]
    fn real_definitions_agree_with_the_built_in_ids() {
        let root = PathBuf::from(std::env::var_os("RLIVETUNER_TEST_DEFS").unwrap());
        let mut index = HashMap::new();
        read(&root, 0, &mut index);
        for (id, cal) in PORTED {
            let family = index.get(id).and_then(Detected::family);
            assert_eq!(family, Some(Family::CanSh7058), "{cal}");
        }
        for family in [Family::CanSh7058, Family::KLineSh7058, Family::KLineSh7055] {
            let count = index.values().filter(|d| d.family() == Some(family));
            println!("{}: {} ECU IDs", family.label(), count.count());
        }
        println!("of {} ECU IDs", index.len());
    }
}
