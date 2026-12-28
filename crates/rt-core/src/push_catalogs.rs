//! Push v2 channel lists of firmware that the app does not know.
//!
//! MerpMod builds each ROM from a `push_v2.tsv`, and the ECU's beacon has the
//! CRC-32 of that file. So a list from disk either belongs to the connected
//! ECU exactly, or is not used. RLiveTuner remembers the list that lies with
//! a patch file, like the hooks in [`crate::rom_hooks`].

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock};

use crate::dynamic_push_v2::{CatalogId, HEADER, MAX_IDS, fingerprint_binary};

/// A list in use. It stays in memory until the app ends.
#[derive(PartialEq, Eq, serde::Serialize)]
pub struct Learned {
    pub(crate) key: [u8; 4],
    #[serde(skip)]
    pub(crate) tsv: String,
}

impl std::fmt::Debug for Learned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:08X}", u32::from_be_bytes(self.key))
    }
}

static KNOWN: RwLock<Vec<&'static Learned>> = RwLock::new(Vec::new());

pub(crate) fn all() -> Vec<&'static Learned> {
    KNOWN.read().unwrap_or_else(PoisonError::into_inner).clone()
}

fn dir() -> PathBuf {
    crate::fsutil::app_dir().join("push-catalogs")
}

fn check(tsv: &str) -> Result<(), String> {
    let mut lines = tsv.lines();
    if lines.next() != Some(HEADER) {
        return Err("the first line does not have the expected column names".into());
    }
    let mut count = 0;
    for (i, line) in lines.enumerate() {
        let c: Vec<_> = line.split('\t').collect();
        let number = |i: usize| c[i].parse::<f64>().is_ok_and(f64::is_finite);
        let address = |i: usize| u32::from_str_radix(c[i], 16).is_ok();
        let good = c.len() == 15
            && c[0] == (i + 1).to_string()
            && c[2].parse::<i16>().is_ok_and(|scale| scale > 0)
            && number(5)
            && number(6)
            && address(11)
            // Many channels have no counterpart among the built-in parameters.
            && (c[7..11].iter().chain(&c[13..]).all(|c| c.is_empty())
                || number(9) && number(10) && address(13));
        if !good {
            return Err(format!("line {} is not valid", i + 2));
        }
        count += 1;
    }
    if !(1..=MAX_IDS).contains(&count) {
        return Err(format!("it has {count} channels"));
    }
    Ok(())
}

/// Use a list from now on, unless it is known already.
fn add(tsv: String) -> Result<[u8; 4], String> {
    check(&tsv)?;
    let key = fingerprint_binary(tsv.as_bytes()).to_be_bytes();
    let mut known = KNOWN.write().unwrap_or_else(PoisonError::into_inner);
    let built_in = CatalogId::ALL.iter().any(|c| c.key() == key);
    if !built_in && known.iter().all(|k| k.key != key) {
        known.push(Box::leak(Box::new(Learned { key, tsv })));
    }
    Ok(key)
}

/// Use the lists that were remembered, also by another RLiveTuner process.
/// Returns what went wrong.
pub fn load() -> Vec<String> {
    let mut problems = Vec::new();
    let files = match std::fs::read_dir(dir()) {
        Ok(files) => files,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return problems,
        Err(e) => return vec![format!("the Push channel lists cannot be read: {e}")],
    };
    for path in files.flatten().map(|f| f.path()) {
        if path.extension().is_none_or(|e| e != "tsv") {
            continue;
        }
        let added = std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(add);
        if let Err(e) = added {
            problems.push(format!("{} is not used: {e}", path.display()));
        }
    }
    problems
}

/// Remember the channel list for a patch: `push_v2.tsv` in `folder`, or the
/// one in MerpMod's `Targets` when `folder` is its `TestRom`.
pub fn learn(folder: &Path, cal_id: &str) -> Result<(), String> {
    let mut folders = vec![folder.to_path_buf()];
    if !cal_id.is_empty() && cal_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        folders.push(folder.join("../Targets").join(cal_id));
    }
    for folder in folders {
        let read = |name: &str| match std::fs::read_to_string(folder.join(name)) {
            // The firmware's key is for a file with Unix line ends.
            Ok(text) => Ok(Some(text.replace("\r\n", "\n"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("cannot read {name} in {}: {e}", folder.display())),
        };
        let Some(tsv) = read("push_v2.tsv")? else {
            continue;
        };
        // Builds with the knock recorder have more channels.
        let knock = read("push_v2_knock.tsv")?.map(|more| format!("{tsv}{more}"));
        for tsv in std::iter::once(tsv).chain(knock) {
            let key = add(tsv.clone())
                .map_err(|e| format!("push_v2.tsv in {} is not used: {e}", folder.display()))?;
            if CatalogId::ALL.iter().any(|c| c.key() == key) {
                continue;
            }
            let path = dir().join(format!("{:08X}.tsv", u32::from_be_bytes(key)));
            if std::fs::read(&path).is_ok_and(|old| old == tsv.as_bytes()) {
                continue;
            }
            std::fs::create_dir_all(dir())
                .and_then(|()| crate::fsutil::write_atomic(&path, tsv.as_bytes()))
                .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dynamic_push_v2::binding_for;

    #[test]
    fn a_channel_list_beside_a_patch_is_used_for_its_own_beacon_only() {
        let root = std::env::temp_dir().join(format!("rt-push-lists-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (test_rom, target) = (root.join("TestRom"), root.join("Targets/A2XX000X"));
        std::fs::create_dir_all(&test_rom).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        let row = "1\t*p\t1\tEngine Speed\trpm\t1\t0\tRPM\trpm\t1\t0\t00000E\tU16\t00000E\tU16";
        let tsv = format!("{HEADER}\n{row}\n");
        let key = fingerprint_binary(tsv.as_bytes()).to_be_bytes();
        let beacon = [0xD3, b'R', b'L', 0x83, key[0], key[1], key[2], key[3]];
        assert_eq!(CatalogId::known(&beacon), None);

        std::fs::write(target.join("push_v2.tsv"), tsv.replace('\n', "\r\n")).unwrap();
        learn(&test_rom, "A2XX000X").unwrap();
        let catalog = CatalogId::known(&beacon).unwrap();
        assert_eq!(catalog.key(), key);
        assert!(
            dir()
                .join(format!("{:08X}.tsv", u32::from_be_bytes(key)))
                .is_file()
        );
        let set = crate::defs::builtin_param_set();
        let rpm = set.params.iter().find(|p| p.def.name == "RPM").unwrap();
        assert_eq!(binding_for(catalog, &rpm.def).unwrap().id, 1);
        let mut other = beacon;
        other[7] ^= 1;
        assert_eq!(CatalogId::known(&other), None);

        for known in CatalogId::ALL {
            assert_eq!(check(known.catalog()), Ok(()), "{known:?}");
        }

        // Loading it again adds nothing, and a damaged list is refused.
        let count = all().len();
        assert!(load().is_empty());
        assert_eq!(all().len(), count);
        std::fs::write(test_rom.join("push_v2.tsv"), tsv.replace("1\t*p", "2\t*p")).unwrap();
        assert!(learn(&test_rom, "").unwrap_err().contains("line 2"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
