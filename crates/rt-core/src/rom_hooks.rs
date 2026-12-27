//! What patch files say about the places that they change in a ROM.
//!
//! RLiveTuner remembers this from every patch that it builds, applies or
//! checks. So it can look at a connected ECU of any kind, without a list of
//! ROMs in the app.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// A four-byte value in the ROM that patches replace.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Hook {
    pub address: u32,
    /// The value in the unpatched ROM.
    pub stock: u32,
}

/// The known hooks of one ROM, by the name that MerpMod gives them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RomHooks {
    /// Where the five bytes of the ECU ID are.
    pub ecu_id: u32,
    pub hooks: BTreeMap<String, Hook>,
}

type Store = BTreeMap<String, RomHooks>;

fn store_path() -> PathBuf {
    crate::fsutil::app_dir().join("rom-hooks.json")
}

fn read(path: &Path) -> io::Result<Store> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Store::new()),
        Err(e) => Err(e),
    }
}

/// The hooks of the ROM with this ECU ID, if a patch for it was used here.
pub fn load(ecu_id: &str) -> io::Result<Option<RomHooks>> {
    Ok(read(&store_path())?.remove(ecu_id))
}

/// Remember the hooks in a patch file. Builds differ in the features they
/// have, so hooks from earlier patches stay.
pub fn learn(patch: &crate::patching::patch::Mod) -> Result<(), String> {
    let path = store_path();
    learn_at(&path, patch).map_err(|e| {
        format!(
            "cannot remember the hooks of this ROM in {}: {e}",
            path.display()
        )
    })
}

fn learn_at(path: &Path, patch: &crate::patching::patch::Mod) -> io::Result<()> {
    let mut store = read(path)?;
    let before = store.clone();
    let new = patch.hooks();
    for id in [&patch.initial_ecu_id, &patch.final_ecu_id] {
        let known = store.entry(id.clone()).or_default();
        known.ecu_id = new.ecu_id;
        known.hooks.extend(new.hooks.clone());
    }
    if store != before {
        crate::fsutil::write_json_atomic(path, &store)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patching::patch::Mod;

    #[test]
    fn hooks_of_all_patches_for_a_rom_are_kept() {
        let dir = std::env::temp_dir().join(format!("rt-rom-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rom-hooks.json");
        let patch = |id: &str, name: &str, address| {
            let mut m = Mod::for_test(name, address, 0x20AC, 0xE_F100);
            (m.initial_ecu_id, m.final_ecu_id) = (id.into(), id.into());
            m
        };
        learn_at(&path, &patch("1111111111", "A", 0x100)).unwrap();
        learn_at(&path, &patch("1111111111", "B", 0x200)).unwrap();
        learn_at(&path, &patch("2222222222", "A", 0x300)).unwrap();
        let store = read(&path).unwrap();
        assert_eq!(store.len(), 2);
        let first = &store["1111111111"].hooks;
        assert_eq!(first.len(), 2);
        let (address, stock) = (0x100, 0x20AC);
        assert_eq!(first["A"], Hook { address, stock });

        // A damaged file is reported and not replaced.
        std::fs::write(&path, "{").unwrap();
        assert!(learn_at(&path, &patch("1111111111", "A", 0x100)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
