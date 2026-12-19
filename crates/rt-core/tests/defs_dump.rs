// scratch harness: inspect defs merge chain + editable scores for A2TB00xx (not part of the suite)
use rt_core::maps::{RomDoc, eval_formula, load_defs};

const ROM: &str =
    r"fixtures/08-USDM-LGT-LTD-5MT.hex";

#[test]
#[ignore = "needs the private fixtures/ folder"]
fn dump_merge_private_files() {
    if !std::path::Path::new(ROM).is_file() {
        panic!("needs the private fixtures/ folder");
    }
    let store = load_defs(std::path::Path::new(
        r"fixtures/SubaruDefs/ECUFlash/subaru standard",
    ))
    .unwrap();
    eprintln!("rom defs loaded: {}", store.roms.len());
    for w in store.warns.iter().take(8) {
        eprintln!("  warn: {w}");
    }
    let doc = RomDoc::load(std::path::Path::new(ROM)).unwrap();
    eprintln!("image len: {:#x}", doc.image.len());
    let m = store.match_rom(&doc);
    eprintln!("match_rom -> {:?}", m.map(|i| store.roms[i].xmlid.clone()));
    for rd in store.roms.iter().filter(|r| r.xmlid.contains("A2TB00")) {
        let with_addr = rd.tables.iter().filter(|t| t.addr.is_some()).count();
        let complete = rd.tables.iter().filter(|t| t.complete()).count();
        let score = rd
            .tables
            .iter()
            .filter(|t| t.complete() && t.fits(&doc))
            .count();
        eprintln!(
            "xmlid={} id={:?}@{} tables={} with_addr={} complete={} score={}",
            rd.xmlid,
            rd.id_string,
            rd.id_addr.map(|a| format!("{a:06x}")).unwrap_or_default(),
            rd.tables.len(),
            with_addr,
            complete,
            score
        );
        if let Some(t) = rd.tables.iter().find(|t| t.addr.is_some() && !t.complete()) {
            eprintln!(
                "   incomplete sample {:40?} sx={} sy={} x={:?} y={:?}",
                t.name,
                t.sizex,
                t.sizey,
                t.x.as_ref().map(|a| (a.addr, a.scaling.expr.clone())),
                t.y.as_ref().map(|a| (a.addr, a.scaling.expr.clone())),
            );
        }
        if rd.xmlid == "A2TB000N" {
            let named = rd
                .tables
                .iter()
                .find(|t| t.name.trim() == "Engine Load Compensation (MP)");
            if let Some(t) = named {
                eprintln!(
                    "   ENGLOAD addr={:?} kind={:?} st={:?} sx={} sy={} x={:?} y={:?} scal={}",
                    t.addr.map(|a| format!("{a:06x}")),
                    t.kind,
                    t.st,
                    t.sizex,
                    t.sizey,
                    t.x.as_ref().map(|a| (
                        a.addr.map(|a| format!("{a:06x}")),
                        a.st,
                        a.scaling.units.clone()
                    )),
                    t.y.as_ref().map(|a| (
                        a.addr.map(|a| format!("{a:06x}")),
                        a.st,
                        a.scaling.units.clone()
                    )),
                    t.scalings
                        .iter()
                        .map(|s| s.name.as_str())
                        .collect::<Vec<_>>()
                        .join("|"),
                );
            }
            let addr_no_size = rd
                .tables
                .iter()
                .filter(|t| t.addr.is_some() && (t.sizex == 0 || t.sizey == 0))
                .count();
            eprintln!("   with_addr but no size: {addr_no_size}");
            for t in rd
                .tables
                .iter()
                .filter(|t| t.addr.is_some() && !t.complete())
                .take(12)
            {
                eprintln!(
                    "   INCOMPLETE {:45?} kind={:?} sx={} sy={} st={:?} xaddr={:?}",
                    t.name.trim(),
                    t.kind,
                    t.sizex,
                    t.sizey,
                    t.st,
                    t.x.as_ref().and_then(|a| a.addr),
                );
            }
        }
    }
    if let Some(i) = m {
        let rd = &store.roms[i];
        for want in [
            "Initial/Max Wastegate Duty Compensation (Atm. Pressure)",
            "Engine Load Compensation (MP)",
            "Rev Limit (ECU)",
        ] {
            let Some(t) = rd.tables.iter().find(|x| x.name.trim() == want) else {
                eprintln!("DECODE {want}: not in def");
                continue;
            };
            match doc.decode(t) {
                Ok(d) => {
                    let sc = t.scaling(0);
                    let eng = |v: f64| {
                        eval_formula(&sc.expr, v)
                            .map(|e| format!("{e:.2}"))
                            .unwrap_or_else(|_| format!("raw{v:.2}"))
                    };
                    let ax = |v: &[f64]| -> String {
                        v.iter()
                            .map(|a| format!("{a:.1}"))
                            .collect::<Vec<_>>()
                            .join(",")
                    };
                    eprintln!(
                        "DECODE {want}\n  addr={:06x} st={:?} {}x{} scal={} units={}\n  X[{}]={}\n  Y[{}]={}\n  row0={}",
                        t.addr.unwrap(),
                        t.st,
                        t.sizex,
                        t.sizey,
                        sc.name,
                        sc.units,
                        d.x.len(),
                        ax(&d.x),
                        d.y.len(),
                        ax(&d.y),
                        d.cells
                            .iter()
                            .take(t.sizex)
                            .map(|c| eng(*c))
                            .collect::<Vec<_>>()
                            .join(","),
                    );
                }
                Err(e) => eprintln!("DECODE {want}: ERR {e}"),
            }
        }
    }
}
