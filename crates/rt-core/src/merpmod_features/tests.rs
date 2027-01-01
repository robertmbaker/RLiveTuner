use super::*;
use crate::rom_hooks::Hook;
use Evidence::*;

fn put(rom: &mut [u8], at: usize, words: &[u32]) {
    for (i, w) in words.iter().enumerate() {
        rom[at + i * 4..][..4].copy_from_slice(&w.to_be_bytes());
    }
}

fn put_code(rom: &mut [u8], at: usize, code: &[u16]) {
    for (i, op) in code.iter().enumerate() {
        rom[at + i * 2..][..2].copy_from_slice(&op.to_be_bytes());
    }
}

const HOOKS: [(&str, u32, u32); 6] = [
    (RESET, 0xDC74, 0xF9B8),
    (RESET_LIMIT, 0x12CDC, 0xFFFF_BFBB),
    (AIRFLOW, 0x83B4, 0x20AC),
    (REV_LIMIT, 0x160FC, 0x3B898),
    (INJECTORS, 0x325EC, 0xC9658),
    (TIP_IN, 0x3AA18, 0x20AC),
];

fn hooks() -> RomHooks {
    let hook = |(name, address, stock): (&str, _, _)| (name.into(), Hook { address, stock });
    RomHooks {
        ecu_id: 0xD3440,
        hooks: HOOKS.map(hook).into(),
    }
}

fn stock_rom() -> Vec<u8> {
    let mut rom = vec![0xFF; 0x10_0000];
    for (_, address, stock) in HOOKS {
        put(&mut rom, address as usize, &[stock]);
    }
    rom
}

/// First of MerpMod's variables, and where a call reads its target from.
const BASE: u32 = 0xFFFF_AFB4;
const POINTERS: usize = 0xE_F000;

/// What the compiler makes of the MerpMod sources, at any address. In the
/// code here, `D1xx` loads the constant with the number `xx`.
fn patched(at: usize) -> Vec<u8> {
    let mut rom = stock_rom();
    let part = |n: usize| (at + n * 0x100) as u32;
    let now = [part(0), 0xFFFF_AFAF, part(2), part(3), BASE + 12, part(4)];
    for ((_, address, _), now) in HOOKS.iter().zip(now) {
        put(&mut rom, *address as usize, &[now]);
    }
    put(&mut rom, POINTERS, &[0xF9B8, 0x20AC, 0x2160, 0x3B8C8]);
    let pointer = |n: u32| POINTERS as u32 + n * 4;
    let mut routine = |n: usize, code: &[u16], pool: &[u32]| {
        let link = |(i, op): (usize, &u16)| match op & 0xF000 {
            0xD000 => op + 0x1F - i as u16 / 2,
            _ => *op,
        };
        let code: Vec<_> = code.iter().enumerate().map(link).collect();
        put_code(&mut rom, at + n * 0x100, &code);
        put(&mut rom, at + n * 0x100 + 0x80, pool);
    };
    // Initializer: the stock reset, then InitRamVariables
    let code = [
        0x2FE6, 0x4F22, 0x6EF3, 0xD100, 0x6112, 0x410B, 0x0009, 0xD101, 0x410B, 0x0009, 0x4F26,
        0x6EF6, 0x000B, 0x0009,
    ];
    routine(0, &code, &[pointer(0), part(1)]);
    // InitRamVariables
    let code = [
        0x2FE6, 0x4F22, 0x6EF3, 0xD100, 0x5211, 0xD101, 0x6112, 0x3210, 0x8F08, 0x0009, 0xD100,
        0x7108, 0x6110, 0x621C, 0xE101, 0x3210, 0x8F03, 0x0009, 0xD102, 0x410B, 0x0009, 0x4F26,
        0x6EF6, 0x000B,
    ];
    routine(1, &code, &[BASE, 0xD3440, part(7)]);
    // ComputeMassAirFlow: the sensor, then pressure and speed
    let code = [
        0x4F22, 0x6EF3, 0xD100, 0x6112, 0x410B, 0x0009, 0xD201, 0xD102, 0xF218, 0xD103, 0xF118,
        0xD104, 0x410B, 0x0009, 0x000B,
    ];
    let pool = [pointer(1), BASE, 0xFFFF_6A74, 0xFFFF_6E48, part(7)];
    routine(2, &code, &pool);
    // RevLimHook
    let code = [
        0x2FE6, 0x4F22, 0x6EF3, 0xD100, 0x410B, 0x0009, 0xD101, 0x410B, 0x0009, 0xD102, 0x6112,
        0x410B, 0x0009, 0x4F26, 0x6EF6, 0x000B,
    ];
    routine(3, &code, &[part(7), part(5), pointer(3)]);
    // Pull2DRamHookTipInEnrich
    let code = [
        0x4F22, 0xD100, 0x3210, 0x8D02, 0xD201, 0xD102, 0x6112, 0x410B, 0x0009, 0xD103, 0x6112,
        0x410B, 0x0009, 0x4F26, 0x000B,
    ];
    routine(4, &code, &[0xA5F28, BASE, pointer(1), pointer(2)]);
    // InputUpdate: another input first
    let code = [
        0x4F22, 0xD100, 0x410B, 0x0009, 0xD101, 0x410B, 0x0009, 0x4F26, 0x6EF6, 0x000B,
    ];
    routine(5, &code, &[part(7), part(6)]);
    // MapSwitchSiDriveCheck
    let code = [
        0x2FE6, 0xD100, 0x6110, 0xD201, 0x2210, 0x3210, 0x8D04, 0x0009, 0x3210, 0x8D04, 0x0009,
        0x3210, 0x8D04, 0x0009, 0x6EF6, 0x000B,
    ];
    routine(6, &code, &[0xFFFF_6637, BASE]);
    // Any other routine
    let code = [0x4F22, 0xD200, 0x4F26, 0x6EF6, 0x000B, 0x0009];
    routine(7, &code, &[BASE]);
    rom
}

/// Flash that is not there reads as erased.
fn read(rom: &[u8], addresses: &[u32]) -> Option<Vec<u8>> {
    let byte = |a: &u32| rom.get(*a as usize).copied().unwrap_or(0xFF);
    Some(addresses.iter().map(byte).collect())
}

fn detect(rom: &[u8]) -> Features {
    Features::detect(&hooks(), |a| read(rom, a))
}

fn status(f: Features) -> [Evidence; 4] {
    [f.flex_fuel, f.si_drive_maps, f.speed_density, f.ram_persist].map(|f| f.0)
}

#[test]
fn found_wherever_the_linker_puts_them() {
    assert_eq!(status(detect(&stock_rom())), [NotDetected; 4]);
    for at in [0xE_9000, 0xE_D164, 0xA_0000] {
        assert_eq!(status(detect(&patched(at))), [Verified; 4], "{at:x}");
    }
}

#[test]
fn each_feature_stands_alone() {
    for ((name, address, stock), want) in HOOKS.into_iter().zip([
        [Verified, Verified, Verified, Unknown],
        [Verified, Verified, Verified, NotDetected],
        [Verified, Verified, NotDetected, Verified],
        // The blend and the switch need the input handler.
        [NotDetected, NotDetected, Verified, Verified],
        [Unknown, Verified, Verified, Verified],
        [Unknown, Verified, Verified, Verified],
    ]) {
        let mut rom = patched(0xE_9000);
        put(&mut rom, address as usize, &[stock]);
        assert_eq!(status(detect(&rom)), want, "{name}");
        for wrong in [0, u32::MAX, 0xE_F800, 0xFFFF_BFC0, 0xF_FFFE] {
            put(&mut rom, address as usize, &[wrong]);
            let changed = status(detect(&rom));
            let index = if name.starts_with("Memory") { 3 } else { 0 };
            let index = if name == AIRFLOW { 2 } else { index };
            assert_ne!(changed[index], Verified, "{name} {wrong:x}");
        }
        // Unknown hooks never count as evidence.
        let mut hooks = hooks();
        hooks.hooks.remove(name);
        let rom = patched(0xE_9000);
        let found = Features::detect(&hooks, |a| read(&rom, a));
        for (now, with_all) in status(found).into_iter().zip([Verified; 4]) {
            assert!(now == with_all || now == Unknown, "{name}");
        }
        assert_ne!(status(found), [Verified; 4], "{name}");
    }
}

#[test]
fn another_patch_may_run_first() {
    let mut rom = patched(0xE_9000);
    put(&mut rom, 0xDC74, &[0xE_FC20]);
    // mov.l r1; mov #0,r0; store; mov.l r1; jmp @r1
    let code = [0xD103, 0xE000, 0x2102, 0xD103, 0x412B, 0x0009];
    put_code(&mut rom, 0xE_FC20, &code);
    put(&mut rom, 0xE_FC30, &[0xFFFF_AFB0, 0xE_9000]);
    assert_eq!(detect(&rom).ram_persist.0, Verified);
    // It must not lead back to itself or into RAM.
    for wrong in [0xE_FC20, 0xFFFF_B000, 0xF9B8] {
        put(&mut rom, 0xE_FC34, &[wrong]);
        assert_eq!(detect(&rom).ram_persist.0, Unknown, "{wrong:x}");
    }
}

#[test]
fn ram_that_is_cleared_is_not_persistent() {
    // Part of it, because the limit is from another build.
    let mut rom = patched(0xE_9000);
    put(&mut rom, 0x12CDC, &[0xFFFF_BF00]);
    assert_eq!(detect(&rom).ram_persist.0, NotDetected);
    // All of it, at every start.
    let mut rom = patched(0xE_9000);
    put_code(&mut rom, 0xE_9100 + 14, &[0x0009, 0x0009]);
    put_code(&mut rom, 0xE_9100 + 30, &[0x0009, 0x0009]);
    assert_eq!(detect(&rom).ram_persist.0, Unknown);
}

#[test]
fn a_map_switch_without_si_drive_is_not_si_drive() {
    let mut rom = patched(0xE_9000);
    // The second input is another routine.
    put(&mut rom, 0xE_9584, &[0xE_9700]);
    assert_eq!(detect(&rom).si_drive_maps.0, NotDetected);
    assert_eq!(detect(&rom).flex_fuel.0, Verified);
}

#[test]
fn failed_reads_prove_nothing() {
    let rom = patched(0xE_9000);
    let mut reads = 0;
    let mut detect_with = |answers: usize| {
        reads = 0;
        let found = Features::detect(&hooks(), |a| {
            reads += 1;
            read(&rom, a).filter(|_| reads <= answers)
        });
        (found, reads)
    };
    let (_, all) = detect_with(usize::MAX);
    for answers in 0..all {
        let (found, _) = detect_with(answers);
        let found = status(found);
        assert!(!found.contains(&NotDetected) && found.contains(&Unknown));
    }
    assert_eq!(detect_with(0).0, Features::all(UNREADABLE));
    for fill in [0, 0xFF] {
        let found = Features::detect(&hooks(), |a| Some(vec![fill; a.len()]));
        assert_eq!(status(found), [Unknown; 4]);
    }
    let short = Features::detect(&hooks(), |_| Some(vec![0; 3]));
    assert_eq!(short, Features::all(UNREADABLE));
}

/// Every ROM below a folder, with the hooks from every patch file in it. No
/// images are distributed with the app.
#[test]
#[ignore = "requires local ROMs and patch files in RT_FEATURE_TEST_ROMS"]
fn local_roms() {
    fn collect(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for path in std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()) {
            if path.is_dir() {
                collect(&path, out);
            } else {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    let root = std::env::var_os("RT_FEATURE_TEST_ROMS").unwrap();
    collect(std::path::Path::new(&root), &mut files);
    let mut seen = std::collections::HashSet::new();
    let mut fresh = |ends: &[&str]| -> Vec<_> {
        let named = |p: &&std::path::PathBuf| {
            let name = p.to_string_lossy();
            ends.iter().any(|e| name.ends_with(e))
        };
        let load = |p: &std::path::PathBuf| (p.clone(), std::fs::read(p).unwrap());
        let mut files: Vec<_> = files.iter().filter(named).map(load).collect();
        files.retain(|(_, bytes)| seen.insert(crate::sha256_hex(bytes)));
        files
    };
    let mut known: HashMap<String, RomHooks> = HashMap::new();
    for (_, bytes) in fresh(&[".patch", ".mot"]) {
        let Ok(patch) = crate::patching::patch::Mod::parse(&bytes) else {
            continue;
        };
        let new = patch.hooks();
        let rom = known.entry(patch.final_ecu_id.clone()).or_default();
        rom.ecu_id = new.ecu_id;
        rom.hooks.extend(new.hooks);
    }
    for (path, rom) in fresh(&[".bin"]) {
        if rom.len() < 0x10_0000 {
            continue;
        }
        let holds_id = |(id, hooks): &(&String, &RomHooks)| {
            let bytes = &rom[hooks.ecu_id as usize..][..5];
            crate::hex_lower(bytes).eq_ignore_ascii_case(id)
        };
        let Some((id, hooks)) = known.iter().find(holds_id) else {
            println!("no-patch-file {}", path.display());
            continue;
        };
        let mut reads = 0;
        let f = Features::detect(hooks, |a| {
            reads += 1;
            read(&rom, a)
        });
        println!("{id} {:?} {reads} {}", status(f), path.display());
        for (name, (status, why)) in [
            ("flex", f.flex_fuel),
            ("si-drive", f.si_drive_maps),
            ("sd", f.speed_density),
            ("ram", f.ram_persist),
        ] {
            println!("  {id} {name} {status:?} {why}");
        }
    }
}

#[test]
#[ignore = "set RT_A2TB_PERSIST_ROM to a local A2TB000N RAM_SETTINGS_CHECK image"]
fn local_checksum_persistence() {
    let rom = std::fs::read(std::env::var_os("RT_A2TB_PERSIST_ROM").unwrap()).unwrap();
    let hooks = hooks();
    let found = Features::detect(&hooks, |a| read(&rom, a));
    println!("{found:?}");
    assert_eq!(found.ram_persist.0, Verified);
}

#[test]
fn checksum_persistence_requires_both_guards_and_conditional_reset() {
    let mut rom = patched(0xE_9000);
    let init = 0xE_9100;
    // Relocated InitRamVariables, with the literals just after the return.
    put_code(
        &mut rom,
        init,
        &[
            0x2f86, 0x2fe6, 0x4f22, 0x6ef3, 0xd111, 0x5211, 0xd111, 0x6112, 0x3210, 0x8f13, 0x0009,
            0xd10e, 0x7108, 0x6110, 0x611c, 0x6013, 0x8801, 0x8d0b, 0x0009, 0xd20a, 0x9111, 0x312c,
            0x5815, 0xd10a, 0x410b, 0x0009, 0x6103, 0x3810, 0x8d03, 0x0009, 0xd107, 0x410b, 0x0009,
            0x6fe3, 0x4f26, 0x6ef6, 0x68f6, 0x000b, 0x0009, 0x00fc,
        ],
    );
    put(&mut rom, init + 80, &[BASE, 0xF_FB88, 0xE_9800, 0xE_9900]);
    put(&mut rom, 0xF_FB80, &[0x2000, 0xF_FAF7, 0x1234_5678]);
    // Clear the variable block then populate defaults.
    put_code(
        &mut rom,
        0xE_9900,
        &[0xd403, 0xd104, 0x410b, 9, 0xd103, 0x410b, 9, 9],
    );
    put(&mut rom, 0xE_9910, &[BASE, 0xE_A000, 0xE_A100]);
    assert_eq!(detect(&rom).ram_persist.0, Verified);
    for at in [
        init + 16,
        init + 18,
        init + 34,
        init + 54,
        init + 56,
        init + 62,
        0xF_FB84,
        0xE_9910,
    ] {
        let mut changed = rom.clone();
        put_code(&mut changed, at, &[0x0009]);
        assert_eq!(detect(&changed).ram_persist.0, Unknown, "{at:x}");
    }
    let incomplete = Features::detect(&hooks(), |a| {
        read(&rom, a).filter(|_| !a.contains(&0xE_9900))
    });
    assert_eq!(incomplete.ram_persist, UNREADABLE);
    put(&mut rom, 0x12cdc, &[0xFFFF_BFBB]);
    assert_eq!(detect(&rom).ram_persist.0, NotDetected);
}
