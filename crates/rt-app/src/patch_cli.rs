// Derived from SharpTune (GPL v3 or later). See THIRD_PARTY.md.

//! The commands of SharpTune that build scripts use. They never open a
//! window or wait for input: a missing choice is an error.

use std::path::{Path, PathBuf};

use rt_core::patching::defs::{self, Settings};
use rt_core::patching::patch::{Mod, State};
use rt_core::patching::{build, ecumap};
use serde_json::Value;

const HELP: &str = "\
RLiveTuner patch tools

rommod test PATCH ROM             check whether PATCH fits ROM or is in it
rommod apply PATCH ROM            apply PATCH to ROM
rommod applied PATCH ROM          check whether ROM contains PATCH
rommod remove PATCH ROM           remove PATCH from ROM
rommod dump PATCH                 list the content of PATCH
rommod baseline PATCH ROM CONFIG  write the finished patch file for a build
rommod define PATCH ROM CONFIG    write definitions for a patch
rommod baselinedefine PATCH ROM CONFIG
                                  baseline and define
rommod hewbuild PATCH ROM CONFIG  baseline, apply, test removal and define
ecumaptool XML MAP HEADER SECTIONS CALID CONFIG [VERSION]
                                  write a target header and linker script

Options:
  --defs FOLDER       definitions folder with ECUFlash and RomRaider
  --logger-base FILE  logger definition in RomRaider/logger to build on
  --ecu-base FILE     ECU definition in RomRaider/ecu/standard to build on
  --force             ecumaptool: also drop lines that were added by hand

Options that are not given come from the Patching tab in RLiveTuner.
The exit code is 0 for success and 1 for failure.";

/// The remembered choices. The definitions folder may also come from the
/// table definitions of the editor.
pub fn saved_settings(config: Option<&Value>) -> Settings {
    let text = |block: &str, key: &str| {
        let value = config?.get(block)?.get(key)?.as_str()?;
        (!value.trim().is_empty()).then(|| value.to_owned())
    };
    let editor = || defs::find_root(Path::new(&text("editor", "defs_path")?));
    Settings {
        root: text("patching", "defs_root")
            .map(PathBuf::from)
            .or_else(editor),
        logger_base: text("patching", "logger_base"),
        ecu_base: text("patching", "ecu_base"),
    }
}

/// Handle a command line. `None` means it is not for this module.
pub fn run(args: impl Iterator<Item = String>) -> Option<i32> {
    let args: Vec<String> = args.collect();
    if !matches!(args.first()?.as_str(), "rommod" | "ecumaptool") {
        return None;
    }
    let result = std::env::current_dir()
        .map_err(|e| format!("cannot find the current folder: {e}"))
        .and_then(|cwd| execute(&args, rt_agent::hub::config().as_ref(), &cwd));
    Some(match result {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(text) => {
            println!("ERROR: {text}");
            1
        }
    })
}

type Outcome = Result<String, String>;

fn execute(args: &[String], config: Option<&Value>, cwd: &Path) -> Outcome {
    let mut settings = saved_settings(config);
    let (mut words, mut force) = (Vec::new(), false);
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let mut value = || rest.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--defs" => {
                let folder = cwd.join(value()?);
                // Accept a folder inside the definitions too.
                settings.root = Some(defs::find_root(&folder).unwrap_or(folder));
            }
            "--logger-base" => settings.logger_base = Some(value()?.clone()),
            "--ecu-base" => settings.ecu_base = Some(value()?.clone()),
            "--force" => force = true,
            "-h" | "--help" | "help" => return Ok(HELP.into()),
            option if option.starts_with("--") => {
                return Err(format!("unknown option {option}\n\n{HELP}"));
            }
            word => words.push(word),
        }
    }
    if settings.root.is_none() {
        settings.root = defs::find_root(cwd);
    }
    let at = |file: &str| cwd.join(file);
    match words.as_slice() {
        ["rommod", "dump", patch] => Ok(Mod::load(&at(patch))?.dump()),
        [
            "rommod",
            command @ ("test" | "applied" | "apply" | "remove"),
            patch,
            rom,
        ] => on_rom(command, &at(patch), &at(rom)),
        ["rommod", "hewbuild", patch, rom, config] => {
            let (package, files) = build::hewbuild(&at(patch), &at(rom), config, cwd, &settings)?;
            Ok(report(&package.info, cwd, &files, &package.notes) + "\n\nBuild finished.")
        }
        [
            "rommod",
            command @ ("baseline" | "define" | "baselinedefine"),
            patch,
            rom,
            _config,
        ] => unfinished(command, &at(patch), &at(rom), cwd, &settings),
        [
            "ecumaptool",
            xml,
            map,
            header,
            sections,
            cal_id,
            config,
            version @ ..,
        ] if version.len() < 2 => {
            let root = settings
                .root
                .ok_or("no definitions folder is set. Use --defs FOLDER")?;
            let date = chrono::Local::now().format("%d.%m.%y.%H.%M").to_string();
            let version = version.first().copied();
            let target = ecumap::Target::new(&root, cal_id, config, version, &date)?;
            let files = [at(xml), at(map), at(header), at(sections)];
            target_files(&files, &target, force)
        }
        _ => Err(format!("wrong command or number of values\n\n{HELP}")),
    }
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    rt_core::fsutil::write_atomic(path, bytes)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// `folder` is where the patch file is, or where the build puts it.
fn report(info: &Mod, folder: &Path, files: &[PathBuf], notes: &[String]) -> String {
    let mut text = info.summary();
    // For the patch catalog, when an ECU with this ROM is connected.
    if let Err(e) = rt_core::rom_hooks::learn(info) {
        text.push_str(&format!("\nNote: {e}"));
    }
    if let Err(e) = rt_core::push_catalogs::learn(folder, &info.initial_cal_id) {
        text.push_str(&format!("\nNote: {e}"));
    }
    if info.experimental() {
        text.push_str("\nThis is an experimental build. Test it before you rely on it.");
    }
    for note in notes {
        text.push_str(&format!("\nNote: {note}"));
    }
    for file in files {
        text.push_str(&format!("\nWrote {}", file.display()));
    }
    text
}

fn on_rom(command: &str, patch: &Path, rom_path: &Path) -> Outcome {
    let info = Mod::load(patch)?;
    let rom = read(rom_path)?;
    let done = match command {
        "apply" => {
            write(rom_path, &info.apply(&rom)?)?;
            "The patch is applied."
        }
        "remove" => {
            write(rom_path, &info.remove(&rom)?)?;
            "The patch is removed."
        }
        _ => match info.state(&rom) {
            State::Applied => "The ROM contains this patch.",
            State::Applicable if command == "test" => "The patch can be applied to this ROM.",
            State::Applicable => return Err("the ROM does not contain this patch".into()),
            State::Incompatible(problems) => {
                return Err(format!(
                    "the patch does not match this ROM\n  {}",
                    problems.join("\n  ")
                ));
            }
        },
    };
    Ok(format!(
        "{}\n\n{done}",
        report(&info, patch.parent().unwrap_or(patch), &[], &[])
    ))
}

fn unfinished(command: &str, mot: &Path, rom: &Path, cwd: &Path, settings: &Settings) -> Outcome {
    let (info, patch) = if command == "define" {
        (Mod::load(mot)?, None)
    } else {
        let (info, patch) = build::baseline(&read(mot)?, &read(rom)?)?;
        (info, Some(patch))
    };
    let (mut files, mut notes) = (Vec::new(), Vec::new());
    if command != "baseline" {
        (files, notes) = build::define(&info, settings)?;
    }
    if let Some(patch) = patch {
        let path = cwd.join(format!("{}.patch", info.ident));
        write(&path, &patch)?;
        files.push(path);
    }
    Ok(report(&info, cwd, &files, &notes))
}

fn target_files(files: &[PathBuf; 4], target: &ecumap::Target, force: bool) -> Outcome {
    let [xml, map, header, sections] = files;
    let text = |path: &Path| -> Result<Option<String>, String> {
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(&read(path)?).into_owned()))
    };
    let (old_header, old_sections) = (text(header)?, text(sections)?);
    let new = ecumap::generate(
        &read(xml)?,
        text(map)?.as_deref(),
        old_header.as_deref(),
        target,
    )?;
    let olds = [
        (header, old_header, &new.header),
        (sections, old_sections, &new.sections),
    ];
    if !force {
        for (path, old, new) in &olds {
            let lost = ecumap::lost_lines(old.as_deref().unwrap_or_default(), new);
            if !lost.is_empty() {
                return Err(format!(
                    "{} has lines that the new file would not have. Nothing was changed. \
                     Use --force to drop them:\n  {}",
                    path.display(),
                    lost.join("\n  ")
                ));
            }
        }
    }
    let mut out = String::new();
    for (path, _, new) in &olds {
        write(path, new.as_bytes())?;
        out.push_str(&format!("Wrote {}\n", path.display()));
    }
    if !new.missing.is_empty() {
        out.push_str(&format!("Not found: {}\n", new.missing.join(", ")));
    }
    for conflict in &new.conflicts {
        out.push_str(&format!("Kept the header value: {conflict}\n"));
    }
    out.push_str("Target files are up to date.");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_in(dir: &Path, line: &str) -> Outcome {
        let args: Vec<_> = line.split(' ').map(str::to_owned).collect();
        execute(&args, None, dir)
    }

    #[test]
    fn other_command_lines_open_the_app() {
        assert_eq!(run(std::iter::empty()), None);
        assert_eq!(run(["--tab".into(), "rommod".into()].into_iter()), None);
    }

    #[test]
    fn mistakes_are_errors_and_never_questions() {
        let dir = std::env::temp_dir();
        let error = |line: &str| run_in(&dir, line).unwrap_err();
        assert!(error("rommod hewbuild a b").contains("number of values"));
        assert!(error("rommod hewbuild a b c --defs").contains("needs a value"));
        assert!(error("rommod test a b --yes").contains("unknown option"));
        assert!(error("rommod test no.patch no.bin").contains("no.patch"));
        assert!(run_in(&dir, "rommod --help").unwrap().contains("hewbuild"));
    }

    #[test]
    fn a_header_with_own_lines_is_only_replaced_by_force() {
        let dir = std::env::temp_dir().join(format!("rt-patch-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ecuflash = dir.join("SubaruDefs/ECUFlash/subaru standard");
        for folder in ["RomRaider/logger", "RomRaider/ecu/standard"] {
            std::fs::create_dir_all(dir.join("SubaruDefs").join(folder)).unwrap();
        }
        std::fs::create_dir_all(&ecuflash).unwrap();
        let rom = "<rom><romid><xmlid>ROM1</xmlid><ecuid>1234567890</ecuid></romid></rom>";
        std::fs::write(ecuflash.join("ROM1.xml"), rom).unwrap();
        let xml = "<idatohew><defines><category name='A'><define name='x'/></category></defines>\
                   </idatohew>";
        std::fs::write(dir.join("in.xml"), xml).unwrap();
        let old = "#define x (0x00001000)\n#define MINE 1\n";
        std::fs::write(dir.join("t.h"), old).unwrap();

        // The definitions folder is found next to the build.
        let line = "ecumaptool in.xml none.map t.h t.txt ROM1 Switch_Debug";
        assert!(run_in(&dir, line).unwrap_err().contains("#define MINE 1"));
        assert_eq!(std::fs::read_to_string(dir.join("t.h")).unwrap(), old);
        assert!(!dir.join("t.txt").exists());

        run_in(&dir, &format!("{line} --force")).unwrap();
        let new = std::fs::read_to_string(dir.join("t.h")).unwrap();
        assert!(new.contains("#define ECU_IDENTIFIER 1234567890\r\n"));
        assert!(new.contains("#define x (0x00001000)\r\n") && !new.contains("MINE"));
        run_in(&dir, line).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
