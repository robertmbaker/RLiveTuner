//! A small patch, ROM and set of definitions, through the whole build.
//! Real MerpMod builds were compared with SharpTune's files byte for byte.

use std::path::{Path, PathBuf};

use super::build::{self, Package};
use super::defs::{Settings, find_root, is_root};
use super::patch::{Mod, State};
use super::srec::write_records;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rt-patching-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn file(&self, path: &str, text: &str) {
        let path = self.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.0.join(path)).unwrap()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct Words(Vec<u8>);

impl Words {
    fn put(mut self, words: &[u32]) -> Self {
        words.iter().for_each(|w| self.0.extend(w.to_be_bytes()));
        self
    }

    fn text(mut self, text: &str) -> Self {
        self.0.extend(text.bytes());
        self.0.push(0);
        while !self.0.len().is_multiple_of(4) {
            self.0.push(0);
        }
        self
    }

    fn cal_id(mut self, id: &str) -> Self {
        self.0.extend(id.bytes());
        self.0.resize(self.0.len() + 16 - id.len(), 0);
        self
    }
}

const END: u32 = 0x0009_0009;

fn stock() -> Vec<u8> {
    let mut rom = vec![0xFF; 0x4000];
    rom[..0x2000].fill(0x11);
    rom[0x200..0x208].copy_from_slice(b"TESTROM1");
    rom[0x300..0x305].copy_from_slice(&[0x12, 0x34, 0x56, 0x78, 0x90]);
    rom[0x400..0x404].copy_from_slice(&[0x43, 0x0B, 0x64, 0x21]);
    rom
}

/// What the linker makes. `extra` adds changes to the usual ones.
fn mot(extra: &[u32]) -> Vec<u8> {
    let metadata = Words::default()
        .put(&[0x1234_0000, 9, 0x1234_0001, 0x200, 8])
        .cal_id("TESTROM1")
        .cal_id("TESTMOD1")
        .put(&[0x1234_000F, 0x3000])
        .text("TESTROM1.Mod.v1")
        .put(&[0x1234_000B, 0x300, 10])
        .text("1234567890")
        .put(&[0x1234_000B])
        .text("ABCDEF0123")
        .put(&[0x1234_0008])
        .text("Someone")
        .put(&[0x1234_0009])
        .text("Test.Debug")
        .put(&[0x1234_0002, 0x500, 0x503])
        .text("Replaced code")
        .put(&[0x1234_0004, 0x3000, 0x303F])
        .text("New area")
        .put(&[0x1234_0003, 0x600, 0x1111_1111, 0x2222_2222])
        .text("One word")
        .put(&[0x1234_000A, 0x400])
        .text("Hook")
        .put(extra)
        .put(&[END, 0, 0, 0]);
    let definitions = Words::default()
        .put(&[0x4321_0004, 0x3000])
        .text("Big Table")
        .put(&[END, 0x4321_0002, 0x3030])
        .text("Small Value")
        .put(&[END, 0x4321_0008, 0xFFFF_7000])
        .text("E2100")
        .put(&[END])
        .text("float")
        .put(&[END])
        .text("Known Value")
        .put(&[END, 0x4321_0010, 0xFFFF_7004])
        .text("E")
        .put(&[END, 0x08])
        .text("New Switch")
        .put(&[END, 0, 0, 0]);
    let mut area = Words::default()
        .put(&[0x0002_0003, 0x3014, 0x301C, 0x3028, 0])
        .0;
    area.resize(0x40, 7);
    let mut text = String::new();
    write_records(&mut text, 0x500, &[1, 2, 3, 4]);
    write_records(&mut text, 0x3000, &area);
    write_records(&mut text, 0x8000_1000, &metadata.0);
    write_records(&mut text, 0x00F0_0000, &definitions.0);
    text.into_bytes()
}

fn definitions(dir: &TempDir) {
    dir.file(
        "SubaruDefs/ECUFlash/subaru standard/base.xml",
        r#"<rom><romid><xmlid>TESTBASE</xmlid></romid>
        <table name="Big Table" category="Fuel" type="3D"><table name="X" type="X Axis"/>
        <table name="Y" type="Y Axis"/></table>
        <table name="Small Value" category="Boost" type="1D"/></rom>"#,
    );
    dir.file(
        "SubaruDefs/ECUFlash/subaru standard/sub/TESTROM1.xml",
        "<rom><romid><xmlid>TESTROM1</xmlid><internalidaddress>200</internalidaddress>\
         <internalidstring>TESTROM1</internalidstring><ecuid>1234567890</ecuid>\
         <make>Subaru</make><memmodel>SH7058</memmodel></romid><include>TESTBASE</include></rom>",
    );
    dir.file(
        "SubaruDefs/RomRaider/logger/base.xml",
        r#"<logger><protocols><protocol id="SSM"><ecuparams>
        <ecuparam id="E1" name="Old"><ecu id="0000000000,1234567890"><address>0x1</address></ecu>
        <conversions/></ecuparam><ecuparam id="E2100" name="Known Value"><conversions/></ecuparam>
        </ecuparams></protocol></protocols></logger>"#,
    );
    dir.file(
        "SubaruDefs/RomRaider/ecu/standard/base.xml",
        "<roms><rom><romid><xmlid>TESTROM1</xmlid></romid></rom></roms>",
    );
}

#[test]
fn build_apply_and_remove() {
    let stock = stock();
    let package = Package::build(&mot(&[]), stock.clone(), None).unwrap();
    let patched = &package.patched;
    assert_eq!(&patched[0x200..0x208], b"TESTMOD1");
    assert_eq!(patched[0x300..0x305], [0xAB, 0xCD, 0xEF, 0x01, 0x23]);
    assert_eq!(patched[0x400..0x404], [0xF0, 0x48, 0x00, 0x09]);
    assert_eq!(patched[0x500..0x505], [1, 2, 3, 4, 0x11]);
    assert_eq!(patched[0x600..0x605], [0x22, 0x22, 0x22, 0x22, 0x11]);
    assert_eq!(package.reverted, stock);
    assert!(package.info.experimental());

    let patch = Mod::parse(&package.patch).unwrap();
    assert_eq!(patch.state(&stock), State::Applicable);
    assert_eq!(patch.state(patched), State::Applied);
    assert_eq!(patch.apply(&stock).unwrap(), *patched);
    assert!(patch.apply(patched).is_err());
    assert!(patch.remove(&stock).is_err());
    // A tuned map in the new area does not prevent removal.
    let mut tuned = patched.clone();
    tuned[0x3030] = 99;
    assert_eq!(patch.remove(&tuned).unwrap(), stock);
    let mut other = stock.clone();
    other[0x500] = 0;
    let State::Incompatible(why) = patch.state(&other) else {
        panic!("a changed ROM must not match");
    };
    assert_eq!(why.len(), 1);
    assert!(why[0].starts_with("Replaced code at 500"), "{why:?}");
    assert!(patch.apply(&stock[..0x3010]).is_err());
}

#[test]
fn changes_that_would_get_lost_stop_the_build() {
    let named = |name: &str, start| {
        let words = Words::default().put(&[0x1234_0003, start, 0x1111_1111, 0x3333_3333]);
        let bytes = words.text(name).0;
        let words = bytes
            .chunks(4)
            .map(|w| u32::from_be_bytes(w.try_into().unwrap()));
        words.collect::<Vec<_>>()
    };
    let error = |extra: &[u32]| Package::build(&mot(extra), stock(), None).unwrap_err();
    assert!(error(&named("One word", 0x700)).contains("same name"));
    assert!(error(&named("Overlap", 0x602)).contains("overwrites"));
    assert!(Package::build(&mot(&named("Fine", 0x700)), stock(), None).is_ok());
}

#[test]
fn hewbuild_writes_everything_without_questions() {
    let dir = TempDir::new("hewbuild");
    definitions(&dir);
    std::fs::write(dir.0.join("in.mot"), mot(&[])).unwrap();
    std::fs::write(dir.0.join("rom.bin"), stock()).unwrap();
    let run = |settings: &Settings| {
        let at = |f: &str| dir.0.join(f);
        build::hewbuild(
            &at("in.mot"),
            &at("rom.bin"),
            "Switch_Debug",
            &dir.0,
            settings,
        )
    };
    let settings = Settings {
        root: find_root(&dir.0.join("SubaruDefs/ECUFlash/subaru standard")),
        ..Settings::default()
    };
    assert!(is_root(settings.root.as_ref().unwrap()));

    // Two possible bases: name them, and change nothing.
    let logger = dir.read("SubaruDefs/RomRaider/logger/base.xml");
    dir.file("SubaruDefs/RomRaider/logger/other.xml", &logger);
    let error = run(&settings).unwrap_err();
    assert!(
        error.contains("--logger-base") && error.contains("other.xml"),
        "{error}"
    );
    assert_eq!(std::fs::read(dir.0.join("rom.bin")).unwrap(), stock());
    assert!(!dir.0.join("oem.bin").exists());

    let settings = Settings {
        logger_base: Some("base.xml".into()),
        ..settings
    };
    let (package, files) = run(&settings).unwrap();
    assert!(package.notes.is_empty(), "{:?}", package.notes);
    assert!(files.iter().all(|f| f.is_file()));
    let same = |f: &str, bytes: &[u8]| std::fs::read(dir.0.join(f)).unwrap() == bytes;
    assert!(same("oem.bin", &stock()) && same("reverted.bin", &stock()));
    assert!(same("rom.bin", &package.patched));
    assert!(same("TESTROM1.Mod.v1.patch", &package.patch));
    assert!(same(
        "Switch_Debug/TESTROM1/TESTROM1.Mod.v1.patch",
        &package.patch
    ));

    let name = "MerpMod/Test.Debug/TESTROM1.Mod.v1.xml";
    let ecuflash = dir.read(&format!("SubaruDefs/ECUFlash/subaru standard/{name}"));
    let tables = "  <include>TESTROM1</include>\r\n  \
        <table name=\"Small Value\" address=\"3030\" />\r\n  \
        <table name=\"Big Table\" address=\"3028\">\r\n    \
        <table name=\"X\" address=\"3014\" />\r\n    \
        <table name=\"Y\" address=\"301C\" />\r\n  </table>\r\n</rom>";
    assert!(ecuflash.ends_with(tables), "{ecuflash}");
    assert!(ecuflash.contains("<internalidaddress>3000</internalidaddress>"));
    let logger = dir.read(&format!("SubaruDefs/RomRaider/logger/{name}"));
    for part in [
        "id=\"0000000000,1234567890,ABCDEF0123\"",
        "<address length=\"4\">0xFF7000</address>",
        "<ecuparam id=\"E2000\" desc=\"E2000\" name=\"New Switch\" target=\"1\">",
        "<address bit=\"3\">0xFF7004</address>",
    ] {
        assert!(logger.contains(part), "{part} is not in {logger}");
    }
    let ecu = dir.read(&format!("SubaruDefs/RomRaider/ecu/standard/{name}"));
    assert!(ecu.contains("<rom base=\"TESTROM1\">"), "{ecu}");
}

#[test]
fn names_from_a_patch_stay_inside_the_folder() {
    for bad in ["../x", "a\\b", "", "C:", "x."] {
        assert!(super::safe_file_name("name", bad).is_err(), "{bad}");
    }
    let text = String::from_utf8(mot(&[])).unwrap();
    assert!(Mod::parse(text.replace("S3", "S2").as_bytes()).is_err());
    assert!(Mod::parse(b"").is_err());
    assert!(Mod::load(Path::new("does-not-exist")).is_err());
}
