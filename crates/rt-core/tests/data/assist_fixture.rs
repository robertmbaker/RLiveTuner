//! Synthetic calibration for Tune Assist tests. Never reads a user's ROM.
use super::core_lib::{
    assist::{CAL_ADDR, CAL_ID},
    maps::{AxisDef, Endian, Kind, RomDef, RomDoc, ST, Scaling, TableDef},
};
use std::sync::atomic::{AtomicU64, Ordering};

pub fn calibration(sd: bool) -> (RomDoc, RomDef) {
    let mut data = vec![0u8; 1 << 20];
    data[0x2000..0x2008].copy_from_slice(b"A2TBAM16");
    data[CAL_ADDR as usize..][..CAL_ID.len()].copy_from_slice(CAL_ID);
    data[0xe540c] = if sd { 3 } else { 1 };
    let mut floats = |address: usize, n: usize, start: f32, step: f32| {
        for i in 0..n {
            data[address + 4 * i..][..4].copy_from_slice(&(start + i as f32 * step).to_be_bytes());
        }
    };
    floats(0xd2528, 54, 0., 0.1);
    floats(0xd2600, 54, 1., 2.);
    floats(0xe543c, 24, 100., 50.);
    floats(0xe549c, 24, 500., 250.);
    floats(0xe9f1c, 11, 0., 0.1);
    for address in [0xe54fc, 0xe5998] {
        for cell in data[address..][..1152].as_chunks_mut::<2>().0 {
            cell.copy_from_slice(&16384u16.to_be_bytes());
        }
    }
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "assist-{}-{}.bin",
        std::process::id(),
        COUNT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, data).unwrap();
    let doc = RomDoc::load(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let scale = |units: &str, expr: &str| Scaling {
        name: units.into(),
        units: units.into(),
        expr: expr.into(),
        to_byte: "x".into(),
        choices: None,
    };
    let axis = |addr, units: &str, expr: &str| AxisDef {
        name: units.into(),
        addr: Some(addr),
        st: ST::F32,
        endian: Endian::Big,
        scaling: scale(units, expr),
    };
    let maf = TableDef {
        name: "MAF Sensor Scaling".into(),
        category: String::new(),
        desc: String::new(),
        kind: Kind::D2,
        st: ST::F32,
        endian: Endian::Big,
        addr: Some(0xd2600),
        sizex: 1,
        sizey: 54,
        x: None,
        y: Some(axis(0xd2528, "volts", "x")),
        scalings: vec![scale("Mass Airflow (g/s)", "x")],
        static_x: vec![],
        static_y: vec![],
    };
    let ve = |n, addr| TableDef {
        name: format!("Volumetric Efficiency Table {n}"),
        kind: Kind::D3,
        st: ST::U16,
        addr: Some(addr),
        sizex: 24,
        sizey: 24,
        x: Some(axis(0xe543c, "psi relative sea level", "(x-760)*.01933677")),
        y: Some(axis(0xe549c, "RPMSD", "x")),
        scalings: vec![scale("VE(%)", "x*.0000457763672")],
        ..maf.clone()
    };
    let tables = vec![ve(1, 0xe54fc), ve(2, 0xe5998), maf];
    let id = String::from_utf8(CAL_ID.to_vec()).unwrap();
    (
        doc,
        RomDef {
            xmlid: id.clone(),
            id_addr: Some(CAL_ADDR),
            id_string: Some(id),
            tables,
        },
    )
}
