use rt_core::patch_catalog::{Evidence, MerpModProbe, catalog};
use rt_core::rom_hooks::{Hook, RomHooks};
use rt_core::snapshot::{RamTuneSnapshot, WorkerStatus};

fn results(st: &WorkerStatus) -> Vec<Evidence> {
    catalog(st, &RamTuneSnapshot::default())[2..]
        .iter()
        .map(|c| c.status)
        .collect()
}

// What counts as evidence is tested in `merpmod_features`.
#[test]
fn evidence_belongs_to_one_connection_and_needs_a_patch_file() {
    use Evidence::*;
    let mut st = WorkerStatus {
        connected: true,
        // Not a ROM that the app knows.
        ecu_id: "0123456789".into(),
        connection_epoch: 7,
        ..Default::default()
    };
    let (address, stock) = (0x1000, 0x20AC);
    let hooks = RomHooks {
        ecu_id: 0x2000,
        hooks: [(
            "Speed Density Maf Subroutine Hook".into(),
            Hook { address, stock },
        )]
        .into(),
    };
    let read = |a: &[u32]| {
        assert_eq!(a[0], address);
        let mut block = stock.to_be_bytes().to_vec();
        block.resize(a.len(), 0xFF);
        Some(block)
    };
    st.merpmod = MerpModProbe::read(&st, Some(&hooks), read);
    assert_eq!(results(&st), [Unknown, Unknown, NotDetected, Unknown]);
    st.connected = false;
    assert_eq!(results(&st), [Unknown; 4]);
    assert_eq!(
        MerpModProbe::read(&st, Some(&hooks), |_| panic!()),
        Default::default()
    );
    st.connected = true;
    st.connection_epoch += 1;
    assert_eq!(results(&st), [Unknown; 4]);

    // Without a patch file there is nothing to read, and the way out is shown.
    st.merpmod = MerpModProbe::read(&st, None, |_| panic!());
    assert_eq!(results(&st), [Unknown; 4]);
    for row in &catalog(&st, &RamTuneSnapshot::default())[2..] {
        assert!(row.evidence.contains(".patch file"), "{}", row.evidence);
    }
}
