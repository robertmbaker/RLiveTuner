//! Private logger data is never checked into the repository.
use rt_core::{defs::builtin_param_set, dtype::DType, dynamic_push_v2, loggerdef::LoggerDef};

#[test]
#[ignore = "set A2TB_KNOCK_SLOTS_XML to the generated recorder logger definition"]
fn a2tb_knock_slots_follow_the_advertised_catalog() {
    let file = std::env::var_os("A2TB_KNOCK_SLOTS_XML").unwrap();
    let logger = LoggerDef::load(std::path::Path::new(&file)).unwrap();
    let params = logger.param_set_for_ecu("52125A5007", &builtin_param_set());
    for (name, address) in [
        ("Edge Slot 0", 0xffafb0),
        ("Edge Slot 1", 0xffafb1),
        ("Edge Slot 2", 0xffafb2),
        ("Edge Slot 3", 0xffafb3),
        ("Decision Tag", 0xffb121),
        ("Qualified Tag", 0xffb122),
        ("Edge Unknown", 0xffb123),
    ] {
        let expected = format!("A2TB Knock {name}");
        let mut matches = params.params.iter().filter(|p| p.def.name == expected);
        let def = &matches.next().expect("missing slot parameter").def;
        assert!(matches.next().is_none());
        assert_eq!(def.address, address);
        assert_eq!(def.dtype, DType::U8);
        assert_eq!(
            def.unit,
            if name.ends_with("Tag") {
                "tag"
            } else {
                "count"
            }
        );
        assert_eq!(def.formula.apply(255.0), 255.0);
        assert!(!def.virtual_src);
        use dynamic_push_v2::{CatalogId, binding_for};
        for other in [
            CatalogId::A2Tb000n,
            CatalogId::A2Ui001L,
            CatalogId::A2Ui001LLarge,
            CatalogId::Az1G202G,
        ] {
            assert!(binding_for(other, def).is_none());
        }
        let binding = binding_for(CatalogId::A2Tb000nKnock, def);
        if address <= 0xffafb3 {
            let b = binding.unwrap();
            assert_eq!(b.id, 61 + (address - 0xffafb0) as u8);
            assert_eq!(b.decode(255), 255.0);
        } else {
            assert!(binding.is_none());
        }
    }
    assert!(params.params.iter().any(|p| {
        p.def.address == 0xff7fec && dynamic_push_v2::binding(&p.def).is_some_and(|b| b.id == 31)
    }));
    for other in ["4B12785207", "5A42784207"] {
        let set = logger.param_set_for_ecu(other, &builtin_param_set());
        assert!(
            !set.params
                .iter()
                .any(|p| p.def.name.starts_with("A2TB Knock "))
        );
    }
}
