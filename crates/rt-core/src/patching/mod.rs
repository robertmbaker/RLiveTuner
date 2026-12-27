// Reimplementation in Rust of the SharpTune features that MerpMod builds use,
// by RLiveTuner contributors, 2026-12-26. Based on SharpTune by Merrill A.
// Myers III and contributors, commit ecabea89615132dac2de37c05f72adae16d966d1.
// SharpTune-derived portions remain under GNU GPL v3 or later. No warranty.
// See LICENSES/GPL-3.0.txt and THIRD_PARTY.md.

//! ROM patching: apply, remove and build MerpMod patches without SharpTune.
//!
//! A patch is an S-record file. Metadata at `0x80001000` lists the changes,
//! table and RAM definitions start at `0x00F00000`, and the original ROM
//! content ("baseline") is stored at its ROM address plus `0xFF000000`.

pub mod build;
pub mod defs;
mod ecudef;
pub mod ecumap;
pub mod patch;
mod srec;
#[cfg(test)]
mod tests;
mod xml;

/// Every message is meant for the person who runs the tool.
pub type Result<T> = std::result::Result<T, String>;

/// Names from a patch file become file and folder names.
fn safe_file_name(what: &str, name: &str) -> Result<()> {
    let bad = |c: char| c.is_control() || "<>:\"/\\|?*".contains(c);
    if name.is_empty() || name.contains(bad) || name.ends_with(['.', ' ']) {
        return Err(format!("{what} \"{name}\" cannot be used as a file name"));
    }
    Ok(())
}

fn read(path: &std::path::Path) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))
}

fn write(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    crate::fsutil::write_atomic(path, bytes)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}
