use rt_core::{
    dtype::{DType, decode},
    dynamic_push_v2 as v2,
};

#[test]
#[ignore = "set PUSH_V2_A2TB000N_LOGGER_XML to the A2TB000N logger XML"]
fn exact_binding_and_quantized_conversion_for_all_additions_private_files() {
    let Some(path) = std::env::var_os("PUSH_V2_A2TB000N_LOGGER_XML") else {
        panic!("set PUSH_V2_A2TB000N_LOGGER_XML to the A2TB000N logger XML");
    };
    let defs = rt_core::loggerdef::LoggerDef::load(std::path::Path::new(&path)).unwrap();
    let set = defs.param_set_for_ecu("52125A5007", &rt_core::defs::builtin_param_set());
    let matched: Vec<_> = set
        .params
        .iter()
        .filter_map(|p| {
            v2::binding_for(v2::CatalogId::A2Tb000n, &p.def)
                .filter(|b| b.id > 8)
                .map(|b| (&p.def, b))
        })
        .collect();
    assert_eq!(matched.len(), 52);
    let catalog = include_str!("../src/push_v2_a2tb000n.tsv");
    for (d, b) in matched {
        let row: Vec<_> = catalog
            .lines()
            .nth(b.id.into())
            .unwrap()
            .split('\t')
            .collect();
        let scale: f64 = row[2].parse().unwrap();
        let samples: Vec<Vec<u8>> = match d.dtype {
            DType::F32 => vec![
                1.23456f32.to_be_bytes().into(),
                (-1.23456f32).to_be_bytes().into(),
            ],
            DType::U16 => vec![1024u16.to_be_bytes().into(), 1025u16.to_be_bytes().into()],
            DType::U8 => vec![0u8.to_be_bytes().into(), 34u8.to_be_bytes().into()],
            _ => panic!("unexpected source type"),
        };
        for raw_be in samples {
            let raw = decode(d.dtype, &raw_be).unwrap();
            let scaled = (scale * raw).round();
            assert!((-32767.0..=32767.0).contains(&scaled));
            let word = i16::from_be_bytes((scaled as i16).to_be_bytes());
            let err = (b.decode(word) - d.formula.apply(raw)).abs();
            assert!(err <= b.scale.abs() * 0.500001 + 1e-8, "{}: {err}", d.name);
        }
        assert!(b.decode(i16::MIN).is_nan());
        let mut bad = d.clone();
        bad.name.push('!');
        assert!(v2::binding(&bad).is_none());
        let mut bad = d.clone();
        bad.address ^= 1;
        assert!(v2::binding(&bad).is_none());
        let mut bad = d.clone();
        bad.dtype = DType::U32;
        assert!(v2::binding(&bad).is_none());
        let mut bad = d.clone();
        bad.unit.push('!');
        assert!(v2::binding(&bad).is_none());
        let mut bad = d.clone();
        bad.formula = rt_core::dtype::Formula::linear(1.0, 1000.0);
        assert!(v2::binding(&bad).is_none());
        let mut bad = d.clone();
        bad.virtual_src = true;
        assert!(v2::binding(&bad).is_none());
    }
}

#[test]
fn every_catalog_row_binds_to_its_own_id() {
    check_rows(
        v2::CatalogId::A2Tb000n,
        include_str!("../src/push_v2_a2tb000n.tsv"),
        60,
    );
    check_rows(
        v2::CatalogId::A2Tb000nKnock,
        concat!(
            include_str!("../src/push_v2_a2tb000n.tsv"),
            include_str!("../src/push_v2_a2tb000n_knock.tsv")
        ),
        64,
    );
    check_rows(
        v2::CatalogId::A2Ui001L,
        include_str!("../src/push_v2_a2ui001l.tsv"),
        60,
    );
    check_rows(
        v2::CatalogId::A2Ui001LLarge,
        include_str!("../src/push_v2_a2ui001l_large.tsv"),
        60,
    );
    check_rows(
        v2::CatalogId::Az1G202G,
        include_str!("../src/push_v2_az1g202g.tsv"),
        63,
    );
}

fn check_rows(catalog: v2::CatalogId, tsv: &str, count: usize) {
    let rows: Vec<Vec<_>> = tsv
        .lines()
        .skip(1)
        .map(|line| line.split('\t').collect())
        .collect();
    assert_eq!(rows.len(), count);
    for (i, row) in rows.iter().enumerate() {
        let id = i as u8 + 1;
        assert_eq!(row[0], id.to_string());
        let (gain, bias): (f64, f64) = (row[5].parse().unwrap(), row[6].parse().unwrap());
        // Engine speed and coolant arrive in standard SSM bytes when polled.
        let (gain, bias) = match id {
            1 => (0.25, 0.0),
            4 => (gain, bias - gain * 40.0),
            _ => (gain, bias),
        };
        let mut def = rt_core::defs::builtin_param_set().params[0].def.clone();
        def.name = row[3].into();
        def.unit = row[4].into();
        def.address = u32::from_str_radix(row[11], 16).unwrap();
        def.dtype = match row[12] {
            "F32" => DType::F32,
            "U16" => DType::U16,
            "U8" => DType::U8,
            other => panic!("unexpected type {other}"),
        };
        def.formula = rt_core::dtype::Formula::linear(gain, bias);
        assert_eq!(
            v2::binding_for(catalog, &def).map(|b| b.id),
            Some(id),
            "{}",
            row[3]
        );
    }
}
