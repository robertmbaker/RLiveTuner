//! Which ECUs the SH7058 ISO 15765 flash kernel is for.
//!
//! The ECU IDs of the ROMs MerpMod is ported to are built in. Any other ROM
//! needs an ECUFlash definition that names the same flash method, so a new
//! ROM needs a definition and not a new RLiveTuner.
//!
//! This only decides whether the kernel may start in the ECU's RAM. A write
//! also compares the boot code of the ECU with the image, before it erases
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

/// Flash writes that started from this ECU ID have passed on the bench.
pub fn bench_tested(ecu_id: &str) -> bool {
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
    /// Whether each ECU ID can use the kernel. Empty until first needed.
    index: Option<HashMap<String, bool>>,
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

/// Whether the kernel may start on this ECU.
pub fn supported(ecu_id: &str) -> bool {
    if ecu_id.is_empty() {
        return false;
    }
    if PORTED.iter().any(|(id, _)| id.eq_ignore_ascii_case(ecu_id)) {
        return true;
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
    index.get(&ecu_id.to_ascii_uppercase()).copied() == Some(true)
}

fn read(path: &Path, depth: usize, index: &mut HashMap<String, bool>) {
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
    if let Some((id, fits)) = kernel_fits(&String::from_utf8_lossy(&head)) {
        // Definitions that disagree about an ECU ID prove nothing.
        *index.entry(id).or_insert(true) &= fits;
    }
}

/// The ECU ID of a definition, and whether it names this kernel's flash method
/// and processor. `None` if it names no ECU ID or no flash method.
fn kernel_fits(xml: &str) -> Option<(String, bool)> {
    let romid = xml.split_once("<romid>")?.1.split_once("</romid>")?.0;
    let field = |name: &str| {
        let value = romid.split_once(&format!("<{name}>"))?.1.split_once('<')?.0;
        Some(value.trim()).filter(|v| !v.is_empty())
    };
    let id = field("ecuid")?.to_ascii_uppercase();
    let method = field("flashmethod")?;
    let fits = method.eq_ignore_ascii_case("subarucan")
        && field("memmodel").is_some_and(|m| m.eq_ignore_ascii_case("SH7058"));
    Some((id, fits))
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
    fn an_unported_rom_needs_a_definition_with_the_same_flash_method() {
        let dir = std::env::temp_dir().join(format!("rlt-flash-method-{}", std::process::id()));
        fs::create_dir_all(dir.join("Impreza")).unwrap();
        for (name, text) in [
            ("a.xml", definition("aa00000001", "subarucan", "SH7058")),
            ("b.xml", definition("AA00000002", "sti05", "SH7058")),
            ("c.xml", definition("AA00000003", "subarucan", "SH7059")),
            ("d.xml", definition("AA00000004", "subarucan", "SH7058")),
            ("e.xml", definition("AA00000004", "subarubrz", "SH7058")),
            ("f.txt", definition("AA00000005", "subarucan", "SH7058")),
            ("g.xml", "<rom><romid><ecuid>AA00000006".into()),
        ] {
            fs::write(dir.join("Impreza").join(name), text).unwrap();
        }
        assert!(!supported("AA00000001"));
        use_definitions(Some(dir.clone()));
        assert!(supported("AA00000001") && supported("aa00000001"));
        for other in ["AA00000002", "AA00000003", "AA00000004", "AA00000005", ""] {
            assert!(!supported(other), "{other}");
        }
        assert!(!supported("AA00000006"));
        use_definitions(None);
        assert!(!supported("AA00000001"));
        fs::remove_dir_all(dir).unwrap();
        for (id, _) in PORTED {
            assert!(supported(id));
        }
    }

    #[test]
    #[ignore = "needs RLIVETUNER_TEST_DEFS, a folder of ECUFlash definitions"]
    fn real_definitions_agree_with_the_built_in_ids() {
        let root = PathBuf::from(std::env::var_os("RLIVETUNER_TEST_DEFS").unwrap());
        let mut index = HashMap::new();
        read(&root, 0, &mut index);
        for (id, cal) in PORTED {
            assert_eq!(index.get(id), Some(&true), "{cal}");
        }
        println!(
            "{} of {} ECU IDs fit",
            index.values().filter(|fits| **fits).count(),
            index.len()
        );
    }
}
