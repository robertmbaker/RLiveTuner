// Derived from SharpTune (GPL v3 or later). See patching/mod.rs.

//! Turns the output of a MerpMod build into a patched ROM, a patch file that
//! can be removed again, and definitions.

use std::path::{Path, PathBuf};

use super::defs::{self, Bases, Output, Settings};
use super::patch::{Mod, State};
use super::{Result, read, write};

/// A build that is finished in memory. Nothing is on disk before `save`.
#[derive(Debug)]
pub struct Package {
    pub info: Mod,
    pub patch: Vec<u8>,
    pub stock: Vec<u8>,
    pub patched: Vec<u8>,
    pub reverted: Vec<u8>,
    pub definitions: Vec<Output>,
    pub notes: Vec<String>,
}

/// The patch file with the original content of `rom` added.
fn finish_patch(bytes: &[u8], rom: &[u8]) -> Result<(Mod, Vec<u8>)> {
    let mut info = Mod::parse(bytes)?;
    if let Some(name) = info.skipped.first() {
        return Err(format!(
            "{name} has the same name as an earlier change and would be left out. \
             Give every change its own name"
        ));
    }
    let records = info.take_baselines(rom)?;
    let mut patch = bytes.to_vec();
    if !patch.ends_with(b"\n") {
        patch.extend(b"\r\n");
    }
    patch.extend(records.bytes());
    Ok((info, patch))
}

impl Package {
    /// `mot` is the linker output, `stock` the ROM it was built for.
    pub fn build(mot: &[u8], stock: Vec<u8>, bases: Option<&Bases>) -> Result<Self> {
        let (info, patch) = finish_patch(mot, &stock)?;
        let patched = info.apply(&stock)?;
        // Check the finished file, not what is still in memory.
        let finished = Mod::parse(&patch)?;
        if finished.state(&patched) != State::Applied {
            return Err("the finished patch does not recognize its own ROM".into());
        }
        let reverted = finished.remove(&patched)?;
        if reverted != stock {
            return Err("removing the patch does not give back the original ROM".into());
        }
        let (definitions, notes) = match bases {
            Some(bases) => defs::generate(&info, bases)?,
            None => Default::default(),
        };
        Ok(Self {
            info,
            patch,
            stock,
            patched,
            reverted,
            definitions,
            notes,
        })
    }

    /// Write the patch, `oem.bin`, `reverted.bin`, the definitions and at
    /// last the ROM. Returns the files in that order.
    pub fn save(&self, folder: &Path, rom: &Path, config: &str) -> Result<Vec<PathBuf>> {
        super::safe_file_name("the build configuration", config)?;
        let patch_name = format!("{}.patch", self.info.ident);
        let copy = folder.join(config).join(&self.info.initial_cal_id);
        let mut files = vec![
            (folder.join(&patch_name), &self.patch),
            (copy.join(&patch_name), &self.patch),
            (folder.join("oem.bin"), &self.stock),
            (folder.join("reverted.bin"), &self.reverted),
        ];
        files.extend(self.definitions.iter().map(|d| (d.path.clone(), &d.bytes)));
        files.push((rom.to_owned(), &self.patched));
        for (path, bytes) in &files {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
            }
            write(path, bytes)?;
        }
        Ok(files.into_iter().map(|(path, _)| path).collect())
    }
}

/// SharpTune's `hewbuild`: `rom` holds the stock ROM and gets patched.
pub fn hewbuild(
    mot: &Path,
    rom: &Path,
    config: &str,
    folder: &Path,
    settings: &Settings,
) -> Result<(Package, Vec<PathBuf>)> {
    let bases = settings.resolve()?;
    let package = Package::build(&read(mot)?, read(rom)?, Some(&bases))
        .map_err(|e| format!("{}: {e}", mot.display()))?;
    let files = package.save(folder, rom, config)?;
    Ok((package, files))
}

/// SharpTune's `baseline`: finish a patch file without building a ROM.
pub fn baseline(mot: &[u8], rom: &[u8]) -> Result<(Mod, Vec<u8>)> {
    finish_patch(mot, rom)
}

/// SharpTune's `define`: only write the definitions.
pub fn define(info: &Mod, settings: &Settings) -> Result<(Vec<PathBuf>, Vec<String>)> {
    let (files, notes) = defs::generate(info, &settings.resolve()?)?;
    for Output { path, bytes } in &files {
        let parent = path.parent().unwrap();
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        write(path, bytes)?;
    }
    Ok((files.into_iter().map(|f| f.path).collect(), notes))
}
