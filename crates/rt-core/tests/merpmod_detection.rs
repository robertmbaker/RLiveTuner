use rt_core::patch_catalog::{Evidence, MerpModProbe, catalog};
use rt_core::snapshot::{RamTuneSnapshot, WorkerStatus};

fn status() -> WorkerStatus {
    WorkerStatus {
        connected: true,
        ecu_id: "52125A5007".into(),
        connection_epoch: 7,
        ..Default::default()
    }
}

fn results(st: &WorkerStatus) -> Vec<Evidence> {
    catalog(st, &RamTuneSnapshot::default())[2..]
        .iter()
        .map(|c| c.status)
        .collect()
}

#[test]
fn signatures_are_independent_and_connection_scoped() {
    use Evidence::*;
    let mut st = status();
    let mut calls = 0;
    st.merpmod = MerpModProbe::read(&st, Some("A2TBAM16"), |addresses| {
        calls += 1;
        assert_eq!(addresses.len(), 16);
        match addresses[0] {
            0x325ec => Some(vec![0xff; 15]),
            0xed960 => None,
            0x83b4 => Some(
                [0x000ef100u32, 0x2fe64f22, 0x000e5414, 0x000e5fa0]
                    .into_iter()
                    .flat_map(u32::to_be_bytes)
                    .collect(),
            ),
            0x12cdc => Some(
                [0xffffafafu32, 0x000ed1e8, 0x000ed240, 0x2fe64f22]
                    .into_iter()
                    .flat_map(u32::to_be_bytes)
                    .collect(),
            ),
            _ => panic!(),
        }
    });
    assert_eq!(calls, 4);
    assert_eq!(results(&st), [Unknown, Unknown, Verified, Unknown]);
    st.connected = false;
    assert_eq!(results(&st), [Unknown; 4]);
    st.connected = true;
    st.connection_epoch += 1;
    assert_eq!(results(&st), [Unknown; 4]);
}

#[test]
fn no_guesses_from_identity_or_empty_replies() {
    let mut st = status();
    for cal in [None, Some("OTHER123")] {
        st.merpmod = MerpModProbe::read(&st, cal, |_| panic!());
        assert_eq!(results(&st), [Evidence::Unknown; 4]);
    }
    for byte in [0, 255] {
        st.merpmod = MerpModProbe::read(&st, Some("A2TBAM16"), |_| Some(vec![byte; 16]));
        assert_eq!(results(&st), [Evidence::Unknown; 4]);
    }
    st.ecu_id = "0000000000".into();
    st.merpmod = MerpModProbe::read(&st, Some("A2TBAM16"), |_| panic!());
    assert_eq!(results(&st), [Evidence::Unknown; 4]);
}

// Optional local ROM regression. No images are distributed with the application.
#[test]
#[ignore = "requires local OEM and patched ROMs"]
fn local_rom_pair() {
    let dir = std::env::var_os("RT_MERPMOD_TEST_ROMS").unwrap();
    for (name, expected) in [
        ("patched-fixed-checksum.bin", Evidence::Verified),
        ("oem.bin", Evidence::NotDetected),
    ] {
        let rom = std::fs::read(std::path::Path::new(&dir).join(name)).unwrap();
        let mut st = status();
        let mut ranges = Vec::new();
        st.merpmod = MerpModProbe::read(
            &st,
            std::str::from_utf8(&rom[0x2000..0x2008]).ok(),
            |addrs| {
                ranges.push(addrs.to_vec());
                Some(addrs.iter().map(|a| rom[*a as usize]).collect())
            },
        );
        println!("{name}: {:?}", results(&st));
        assert_eq!(results(&st), [expected; 4]);
        for (index, range) in ranges.iter().enumerate() {
            for changed in range {
                let mut want = [expected; 4];
                want[index] = Evidence::Unknown;
                st.merpmod = MerpModProbe::read(&st, Some("A2TBAM16"), |addrs| {
                    Some(
                        addrs
                            .iter()
                            .map(|a| rom[*a as usize] ^ u8::from(a == changed))
                            .collect(),
                    )
                });
                assert_eq!(results(&st), want);
            }
        }
    }
}
