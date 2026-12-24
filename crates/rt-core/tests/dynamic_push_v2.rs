use rt_core::dynamic_push_v2::{self as v2, Layout, Receiver};

#[test]
#[ignore = "set PUSH_V2_A2TB000N_LOGGER_XML to the A2TB000N logger XML"]
fn installed_a2tb000n_standard_logger_catalog_coverage_private_files() {
    let Some(path) = std::env::var_os("PUSH_V2_A2TB000N_LOGGER_XML") else {
        panic!("set PUSH_V2_A2TB000N_LOGGER_XML to the A2TB000N logger XML");
    };
    let defs = rt_core::loggerdef::LoggerDef::load(std::path::Path::new(&path)).unwrap();
    let set = defs.param_set_for_ecu("52125A5007", &rt_core::defs::builtin_param_set());
    let mut matched: Vec<_> = set
        .params
        .iter()
        .filter_map(|p| {
            v2::binding_for(v2::CatalogId::A2Tb000n, &p.def)
                .map(|b| (b.id, p.def.name.as_str(), p.def.unit.as_str()))
        })
        .collect();
    matched.sort_unstable();
    let recorder_fields = set
        .params
        .iter()
        .filter(|p| p.def.name.starts_with("A2TB Knock "))
        .count();
    assert!(matches!(recorder_fields, 0 | 7));
    assert_eq!(set.params.len(), 484 + recorder_fields);
    if recorder_fields == 7 {
        let mut ids: Vec<_> = set
            .params
            .iter()
            .filter_map(|p| v2::binding_for(v2::CatalogId::A2Tb000nKnock, &p.def))
            .map(|b| b.id)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, (1..=64).collect::<Vec<_>>());
    }
    eprintln!(
        "{}/{} ordinary parameters match: {matched:?}",
        matched.len(),
        set.params.len()
    );
    assert_eq!(
        matched.iter().map(|x| x.0).collect::<Vec<_>>(),
        (1..=60).collect::<Vec<_>>()
    );
}

#[test]
fn exact_catalog_and_known_cross_language_frames() {
    let l = Layout::new(0x07, 0x98).unwrap();
    assert_eq!(l.request(41, 0), [0xD6, 41, 0, 0, 0x5F, 0xAB, 0x1B, 0xD5]);
    assert_eq!(l.request(41, 1), [0xD7, 41, 0, 0, 7, 0, 0, 0]);
    assert_eq!(l.request(41, 3), [0xD7, 41, 2, 0, 0x98, 0, 0, 0]);
    assert_eq!(l.request(41, 5), [0xD8, 41, 0, 0, 0xED, 0x27, 0x1C, 0x64]);
    assert!(Layout::new(7, 1).is_none());
    let mut wrong = v2::CAPABILITY;
    wrong[7] ^= 1;
    assert!(!v2::supports(&wrong));
    wrong = v2::CAPABILITY;
    wrong[3] = 2;
    assert!(!v2::supports(&wrong));
    assert!(v2::supports(&v2::CAPABILITY));
    let mut rx = Receiver::default();
    let slow = v2::sample(41, 1, 4, [400, 500, 800]);
    assert_eq!(
        rx.receive(l, 41, &slow).unwrap(),
        [Some((4, 400)), Some((5, 500)), Some((8, 800))]
    );
    assert!(rx.receive(l, 41, &slow).is_none());
    assert!(rx.receive(l, 42, &slow).is_none());
    assert!(
        rx.receive(l, 41, &v2::sample(41, 2, 0, [100, 200, 300]))
            .is_some()
    );
    assert!(
        rx.receive(l, 41, &v2::sample(41, 1, 0, [100, 200, 300]))
            .is_none()
    );
    let odd = Layout::new(1, 0).unwrap();
    assert!(
        rx.receive(odd, 41, &v2::sample(41, 3, 0, [100, i16::MIN, 1]))
            .is_none()
    );
    assert_eq!(
        rx.receive(odd, 41, &v2::sample(41, 3, 0, [100, i16::MIN, i16::MIN])),
        Some([Some((1, 100)), None, None])
    );
}

#[test]
#[ignore = "set PUSH_V2_A2UI001L_LOGGER_XML to the MerpMod A2UI001L logger XML"]
fn installed_a2ui001l_merpmod_logger_catalog_coverage_private_files() {
    let Some(path) = std::env::var_os("PUSH_V2_A2UI001L_LOGGER_XML") else {
        panic!("set PUSH_V2_A2UI001L_LOGGER_XML to the MerpMod A2UI001L logger XML");
    };
    let defs = rt_core::loggerdef::LoggerDef::load(std::path::Path::new(&path)).unwrap();
    let set = defs.param_set_for_ecu("4B12785207", &rt_core::defs::builtin_param_set());
    let mut matched: Vec<_> = set
        .params
        .iter()
        .filter_map(|p| {
            v2::binding(&p.def).map(|b| (b.id, p.def.name.as_str(), p.def.unit.as_str()))
        })
        .collect();
    matched.sort_unstable();
    eprintln!(
        "{}/{} ordinary parameters match: {matched:?}",
        matched.len(),
        set.params.len()
    );
    assert_eq!(
        matched.iter().map(|x| x.0).collect::<Vec<_>>(),
        (1..=60).collect::<Vec<_>>()
    );
}

#[test]
#[ignore = "set PUSH_V2_AZ1G202G_LOGGER_XML to the STI MerpMod logger XML"]
fn installed_sti_logger_coverage() {
    let path = std::env::var_os("PUSH_V2_AZ1G202G_LOGGER_XML").unwrap();
    let defs = rt_core::loggerdef::LoggerDef::load(std::path::Path::new(&path)).unwrap();
    let set = defs.param_set_for_ecu("5A42784207", &rt_core::defs::builtin_param_set());
    let mut ids: Vec<_> = set
        .params
        .iter()
        .filter_map(|p| v2::binding_for(v2::CatalogId::Az1G202G, &p.def).map(|b| b.id))
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, (1..=63).collect::<Vec<_>>());
}
