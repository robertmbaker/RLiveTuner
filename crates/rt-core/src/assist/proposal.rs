//! Only two airflow table families may be trialled. No caller-supplied
//! address, target AFR, cell, gain or cap crosses this boundary.
use super::{MAX_GAP_US, Sample, Signal::*, Stage, envelope, hazard, report::median, steady, trim};
use crate::maps::{Endian, RomDef, RomDoc, ST, TableDef};
use crate::snapshot::RamTuneSnapshot;
use serde::Serialize;
use std::{collections::BTreeMap, sync::Arc};

pub const CAL_ID: &[u8] = b"A2TB000N.A2TBAM16.250724";
pub const CAL_ADDR: u32 = 0xe1e30;
pub const APPROVAL_US: i64 = 30_000_000;
pub const TRIAL_US: i64 = 30_000_000;
pub const MIN_CELL_HITS: usize = 10;
const VE_SCALE: f64 = 0.0000457763672;

#[derive(Clone, Debug, Serialize)]
pub struct Cell {
    pub x: usize,
    pub y: usize,
    pub axis: f64,
    pub rpm: Option<f64>,
    pub samples: usize,
    pub trim_pct: f64,
    pub before: f64,
    pub after: f64,
    pub change_pct: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Review {
    #[serde(rename = "proposal_id")]
    pub id: String,
    pub table: String,
    pub unit: &'static str,
    pub cap_pct: f64,
    pub cells: Vec<Cell>,
    pub connection_epoch: u64,
    pub expires_us: i64,
    pub trial_seconds: i64,
}

/// Constructed locally, never deserialized from a tool request.
#[derive(Clone, Debug)]
pub struct Proposal {
    review: Review,
    generation: u64,
    address: u32,
    slot: u32,
    original: Vec<u8>,
    revised: Vec<u8>,
    verify_flash: Vec<(u32, Vec<u8>)>,
    sd: bool,
    blend: f64,
    ethanol: Option<f64>,
    wideband: bool,
    x: Vec<f64>,
    y: Vec<f64>,
    blend_curve: Option<(Vec<f64>, Vec<f64>)>,
}

fn bytes(doc: &RomDoc, addr: u32, n: usize) -> Result<Vec<u8>, String> {
    doc.get(addr, n)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| "Incomplete calibration image".into())
}

fn floats(data: &[u8]) -> Result<Vec<f64>, String> {
    let a: Vec<_> = data
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_be_bytes(*b) as f64)
        .collect();
    if a.len() < 2
        || !a.iter().all(|v| v.is_finite())
        || a.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err("Calibration breakpoints must be finite and strictly increasing".into());
    }
    Ok(a)
}

fn blend_at(curve: Option<&(Vec<f64>, Vec<f64>)>, v: f64) -> Option<usize> {
    let ratio = if let Some((xs, ys)) = curve {
        if v < xs[0] || v > *xs.last()? {
            return None;
        }
        let i = xs.partition_point(|x| *x < v).clamp(1, xs.len() - 1);
        ys[i - 1] + (ys[i] - ys[i - 1]) * (v - xs[i - 1]) / (xs[i] - xs[i - 1])
    } else {
        v
    };
    if ratio < 0.01 {
        Some(1)
    } else if ratio > 0.99 {
        Some(2)
    } else {
        None
    }
}

fn table<'a>(rd: &'a RomDef, name: &str, addr: u32) -> Result<&'a TableDef, String> {
    let mut items = rd.tables.iter().filter(|t| t.name.trim() == name);
    let t = items
        .next()
        .ok_or_else(|| format!("Missing table {name}"))?;
    if items.next().is_some() || t.addr != Some(addr) || t.endian != Endian::Big || !t.complete() {
        return Err(format!("Unexpected or ambiguous definition for {name}"));
    }
    Ok(t)
}

/// Require an observation near a single breakpoint. No extrapolation, and
/// do not assign a midpoint sample to either cell.
fn near(xs: &[f64], v: f64) -> Option<usize> {
    if !v.is_finite() || v < xs[0] || v > *xs.last()? {
        return None;
    }
    let i = xs.partition_point(|x| *x < v);
    if i == 0 {
        return Some(0);
    }
    let fraction = (v - xs[i - 1]) / (xs[i] - xs[i - 1]);
    if fraction <= 0.25 {
        Some(i - 1)
    } else if fraction >= 0.75 {
        Some(i)
    } else {
        None
    }
}

impl Proposal {
    pub fn review(&self) -> &Review {
        &self.review
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn address(&self) -> u32 {
        self.address
    }
    pub fn slot(&self) -> u32 {
        self.slot
    }
    pub fn original(&self) -> &[u8] {
        &self.original
    }
    pub fn revised(&self) -> &[u8] {
        &self.revised
    }
    pub fn verify_flash(&self) -> &[(u32, Vec<u8>)] {
        &self.verify_flash
    }
    pub fn sd(&self) -> bool {
        self.sd
    }
    pub fn wideband(&self) -> bool {
        self.wideband
    }

    fn calibration(
        doc: &RomDoc,
        rd: &RomDef,
        rt: &RamTuneSnapshot,
        sd: bool,
        r: &Sample,
    ) -> Result<Self, String> {
        if doc.origin != 0
            || rd.id_addr != Some(CAL_ADDR)
            || rd.id_string.as_deref().map(str::as_bytes) != Some(CAL_ID)
            || doc.get(CAL_ADDR, CAL_ID.len()) != Some(CAL_ID)
            || doc.get(0x2000, 8) != Some(b"A2TBAM16")
        {
            return Err("RAM trials require the reviewed A2TBAM16.250724 calibration and matching definitions".into());
        }
        if !rt.directory_verified()
            || rt.last_error.is_some()
            || rt.remaining_bytes.is_none()
            || rt.tables.iter().any(|t| t.pending())
        {
            return Err(
                "Refresh the RAM window and resolve pending changes before analysis".into(),
            );
        }
        let mut spans = vec![(CAL_ADDR, CAL_ID.to_vec()), (0x2000, b"A2TBAM16".to_vec())];
        let mut read = |addr, n| -> Result<Vec<u8>, String> {
            let b = bytes(doc, addr, n)?;
            spans.push((addr, b.clone()));
            Ok(b)
        };
        let mode = read(0xe540c, 1)?[0];
        if mode != if sd { 3 } else { 1 } || f64::from(mode) != r[AirMode] {
            return Err("ROM and live airflow modes must agree. Dual MAF and blended airflow are analysis only.".into());
        }
        let blend = r[Blend];
        let mut blend_curve = None;
        let (name, address, x, y, kind, cap) = if sd {
            let curve = read(0xe9e8c, 1)?[0];
            if curve > 4 {
                return Err("Unknown speed density blend curve".into());
            }
            if curve > 0 {
                let base = 0xe9f1c + u32::from(curve - 1) * 0x58;
                let xs = floats(&read(base, 44)?)?;
                let ys = read(base + 44, 22)?
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|v| f64::from(u16::from_be_bytes(*v)) * 0.00001525902)
                    .collect();
                blend_curve = Some((xs, ys));
            }
            let slot = blend_at(blend_curve.as_ref(), blend)
                .ok_or("VE tables are blended. Collect a stable single-table window.")?;
            let address = if slot == 1 { 0xe54fc } else { 0xe5998 };
            let x = floats(&read(0xe543c, 96)?)?
                .into_iter()
                .map(|mmhg| (mmhg - 760.) * 0.01933677)
                .collect();
            let y = floats(&read(0xe549c, 96)?)?;
            (
                format!("Volumetric Efficiency Table {slot}"),
                address,
                x,
                y,
                ST::U16,
                0.5,
            )
        } else {
            (
                "MAF Sensor Scaling".to_string(),
                0xd2600,
                vec![],
                floats(&read(0xd2528, 216)?)?,
                ST::F32,
                1.,
            )
        };
        let t = table(rd, &name, address)?;
        let check_axis = |a: &crate::maps::AxisDef, at, unit: &str, expr: &str| {
            a.addr == Some(at)
                && a.st == ST::F32
                && a.endian == Endian::Big
                && a.scaling.units == unit
                && a.scaling.expr == expr
                && a.scaling.choices.is_none()
        };
        if !t.supports_ram()
            || t.st != kind
            || t.sizex != x.len().max(1)
            || t.sizey != y.len()
            || !t.static_x.is_empty()
            || !t.static_y.is_empty()
            || if sd {
                t.kind != crate::maps::Kind::D3
                    || !t.x.as_ref().is_some_and(|a| {
                        check_axis(a, 0xe543c, "psi relative sea level", "(x-760)*.01933677")
                    })
                    || !t
                        .y
                        .as_ref()
                        .is_some_and(|a| check_axis(a, 0xe549c, "RPMSD", "x"))
                    || t.scaling(0).units != "VE(%)"
                    || t.scaling(0).expr != "x*.0000457763672"
            } else {
                t.kind != crate::maps::Kind::D2
                    || t.x.is_some()
                    || !t
                        .y
                        .as_ref()
                        .is_some_and(|a| check_axis(a, 0xd2528, "volts", "x"))
                    || t.scaling(0).units != "Mass Airflow (g/s)"
                    || t.scaling(0).expr != "x"
            }
        {
            return Err("Table shape, storage or axes do not match the reviewed firmware".into());
        }
        let slot = rt
            .tables
            .iter()
            .find(|a| a.rom_addr == address && a.name == name && a.active && a.allocated)
            .ok_or_else(|| {
                format!("Load {name} and choose Run from RAM in Editor, then collect new samples.")
            })?;
        if rt.tables.iter().filter(|t| t.active).count() != 1
            || rt.tables.iter().filter(|t| t.rom_addr == address).count() != 1
        {
            return Err("Use one active RAM table for the trial. Other active tables can change the lookup.".into());
        }
        let original = slot.live.clone().ok_or("Refresh the active RAM table")?;
        if original.len() != t.sizex * t.sizey * kind.size()
            || slot.num_bytes != original.len()
            || slot.staged.as_ref() != Some(&original)
        {
            return Err("Active RAM data are incomplete or have pending changes".into());
        }
        read(address, original.len())?;
        let p = Self {
            review: Review {
                id: String::new(),
                table: name,
                unit: if sd { "VE fraction" } else { "g/s" },
                cap_pct: cap,
                cells: vec![],
                connection_epoch: rt.connection_epoch,
                expires_us: r.t_us.saturating_add(APPROVAL_US),
                trial_seconds: TRIAL_US / 1_000_000,
            },
            address,
            slot: slot.ram_addr.ok_or("Missing RAM slot address")?,
            verify_flash: spans,
            sd,
            blend,
            x,
            y,
            blend_curve,
            generation: 0,
            ethanol: r.has(Ethanol).then_some(r[Ethanol]),
            wideband: r.has(Wb),
            revised: original.clone(),
            original,
        };
        p.validate_table()?;
        Ok(p)
    }

    fn value(&self, data: &[u8], i: usize) -> f64 {
        if self.sd {
            ST::U16.decode(&data[2 * i..2 * i + 2], Endian::Big) * VE_SCALE
        } else {
            ST::F32.decode(&data[4 * i..4 * i + 4], Endian::Big)
        }
    }

    fn validate_table(&self) -> Result<(), String> {
        let mut prev = None;
        for i in 0..self.x.len().max(1) * self.y.len() {
            let v = self.value(&self.revised, i);
            if !v.is_finite() || v < 0. || (!self.sd && prev.is_some_and(|p| p > v)) {
                return Err("Trial would use invalid cells or break MAF monotonicity".into());
            }
            prev = Some(v);
        }
        Ok(())
    }

    pub fn guard(&self, r: &Sample) -> Result<(), &'static str> {
        envelope(r, self.sd)?;
        self.check_context(r)
    }

    fn check_context(&self, r: &Sample) -> Result<(), &'static str> {
        if (r[Blend] - self.blend).abs() > 0.01
            || (self.sd
                && blend_at(self.blend_curve.as_ref(), self.blend)
                    != blend_at(self.blend_curve.as_ref(), r[Blend]))
        {
            return Err("Fuel blend or active table changed");
        }
        if self.wideband && !r.has(Wb) {
            return Err("Wideband became unavailable");
        }
        if self
            .ethanol
            .is_some_and(|v| !r.has(Ethanol) || (v - r[Ethanol]).abs() > 2.)
        {
            return Err("Ethanol signal changed or was lost");
        }
        Ok(())
    }

    /// A previously positive correction may have disappeared while the
    /// reviewer was reading the proposal. Reject it before touching RAM.
    pub fn preflight(&self, r: &Sample) -> Result<(), &'static str> {
        self.guard(r)?;
        if let Some(key) = self.cell(r)
            && self.review.cells.iter().any(|c| (c.x, c.y) == key)
            && !(1.0..=8.0).contains(&trim(r))
        {
            return Err("Fuel trim no longer supports the reviewed increase. Analyze again.");
        }
        Ok(())
    }

    pub fn cell(&self, r: &Sample) -> Option<(usize, usize)> {
        self.lookup(axes(r, self.sd))
    }

    fn lookup(&self, [axis, rpm]: [f64; 2]) -> Option<(usize, usize)> {
        if self.sd {
            Some((near(&self.x, axis)?, near(&self.y, rpm)?))
        } else {
            Some((0, near(&self.y, axis)?))
        }
    }

    fn candidate(&mut self, x: usize, y: usize, samples: usize, error: f64) -> Option<Cell> {
        let i = y * self.x.len().max(1) + x;
        let before = self.value(&self.original, i);
        let base = self.value(&self.verify_flash.last()?.1, i);
        let bounds = if self.sd { 0.3..=1.1 } else { 0.58..=500. };
        if !bounds.contains(&base) || !bounds.contains(&before) {
            return None;
        }
        // Positive trim only. Floor the integer change and round an f32
        // downward when necessary so quantization cannot breach the cap.
        let limit = before * (1. + self.review.cap_pct / 100.);
        let (offset, raw) = if self.sd {
            (
                i * 2,
                ST::U16.encode((limit / VE_SCALE).floor(), Endian::Big),
            )
        } else {
            let v = limit as f32;
            let v = if f64::from(v) > limit {
                v.next_down()
            } else {
                v
            };
            (i * 4, v.to_be_bytes().to_vec())
        };
        let after = if self.sd {
            ST::U16.decode(&raw, Endian::Big) * VE_SCALE
        } else {
            ST::F32.decode(&raw, Endian::Big)
        };
        if after <= before
            || after > limit
            || !bounds.contains(&after)
            || (after / base - 1.).abs() * 100. > 2. * self.review.cap_pct
        {
            return None;
        }
        self.revised[offset..offset + raw.len()].copy_from_slice(&raw);
        Some(Cell {
            x,
            y,
            axis: if self.sd { self.x[x] } else { self.y[y] },
            rpm: self.sd.then_some(self.y[y]),
            samples,
            trim_pct: error,
            before,
            after,
            change_pct: 100. * (after / before - 1.),
        })
    }
}

fn axes(r: &Sample, sd: bool) -> [f64; 2] {
    [
        if sd {
            r[Absolute] - 760. * 0.01933677
        } else {
            r[MafV]
        },
        r[Rpm],
    ]
}

#[derive(Clone)]
struct Hit {
    from: [f64; 2],
    to: [f64; 2],
    trim: f64,
}

// Keep only steady pairs. The ROM axes are resolved later, off the bus
// thread. Shared blocks make live snapshots cheap even after a long run.
#[derive(Clone, Default)]
pub struct SessionEvidence {
    blocks: Vec<Arc<Vec<Hit>>>,
    previous: Option<Sample>,
    ethanol_range: Option<(f64, f64)>,
    overflow: bool,
}

impl SessionEvidence {
    pub fn observe(&mut self, r: &Sample) {
        let sd = r[AirMode] == 3.;
        if super::report::evidence_guard(r, sd).is_err() {
            *self = Self::default();
            return;
        }
        if self.previous.as_ref().is_some_and(|a| {
            !(1..=MAX_GAP_US).contains(&r.t_us.saturating_sub(a.t_us))
                || a[AirMode] != r[AirMode]
                || a[Blend] != r[Blend]
                || a.has(Wb) != r.has(Wb)
                || a.has(Ethanol) != r.has(Ethanol)
                || self
                    .ethanol_range
                    .is_some_and(|(lo, hi)| r[Ethanol] < hi - 2. || r[Ethanol] > lo + 2.)
        }) {
            *self = Self::default();
        }
        if r.has(Ethanol) {
            let v = r[Ethanol];
            let (lo, hi) = self.ethanol_range.get_or_insert((v, v));
            *lo = lo.min(v);
            *hi = hi.max(v);
        }
        if let Some(a) = &self.previous
            && envelope(a, sd).is_ok()
            && envelope(r, sd).is_ok()
            && steady(a, r, sd)
            && !self.overflow
        {
            const BLOCK: usize = 1024;
            if self.blocks.last().is_none_or(|b| b.len() == BLOCK) {
                // Refuse to silently drop evidence or exhaust host memory.
                if self.blocks.len() == 2048 {
                    self.overflow = true;
                    return;
                }
                self.blocks.push(Arc::new(Vec::with_capacity(BLOCK)));
            }
            Arc::make_mut(self.blocks.last_mut().unwrap()).push(Hit {
                from: axes(a, sd),
                to: axes(r, sd),
                trim: trim(r),
            });
        }
        self.previous = Some(r.clone());
    }

    pub fn propose(
        &self,
        rows: &[Sample],
        stage: &Stage,
        doc: &RomDoc,
        rd: &RomDef,
        rt: &RamTuneSnapshot,
        generation: u64,
    ) -> Result<Proposal, String> {
        let sd = match stage.key {
            "maf" => false,
            "sd" => true,
            _ => return Err("Analysis only for this stage".into()),
        };
        let last = rows.last().ok_or("Collect a fresh live log first")?;
        if let Some(why) = rows.iter().find_map(hazard) {
            return Err(why.into());
        }
        envelope(last, sd)?;
        let mut p = Proposal::calibration(doc, rd, rt, sd, last)?;
        p.generation = generation;
        if self.overflow {
            return Err(
                "Session evidence storage full. Restart logging before another trial.".into(),
            );
        }
        if self.previous.as_ref().is_none_or(|r| r.t_us != last.t_us) {
            return Err("Session evidence unavailable. Collect fresh steady hits.".into());
        }
        let mut bins: BTreeMap<(usize, usize), Vec<f64>> = BTreeMap::new();
        // Never let a single valid final row silence missing guard data.
        for r in rows {
            super::report::evidence_guard(r, sd)?;
            p.check_context(r)?;
            if p.wideband != r.has(Wb) || p.ethanol.is_some() != r.has(Ethanol) {
                return Err(
                    "Incomplete wideband or ethanol coverage. Collect a fresh continuous window."
                        .into(),
                );
            }
        }
        for pair in rows.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            if !(1..=MAX_GAP_US).contains(&b.t_us.saturating_sub(a.t_us)) {
                return Err("Log has timing gaps. Collect a continuous window.".into());
            }
        }
        for hit in self.blocks.iter().flat_map(|block| block.iter()) {
            if let Some(key) = p.lookup(hit.to)
                && p.lookup(hit.from) == Some(key)
            {
                bins.entry(key).or_default().push(hit.trim);
            }
        }
        for ((x, y), mut trims) in bins {
            if trims.len() < MIN_CELL_HITS {
                continue;
            }
            let error = median(&mut trims).unwrap();
            if !(2.0..=8.).contains(&error)
                || trims[trims.len() / 10] < 1.
                || trims[9 * trims.len() / 10] - trims[trims.len() / 10] > 3.
            {
                continue;
            }
            if let Some(cell) = p.candidate(x, y, trims.len(), error) {
                p.review.cells.push(cell);
            }
        }
        if p.review.cells.is_empty() {
            return Err(format!(
                "No eligible cells. Each needs at least {MIN_CELL_HITS} steady hits near its breakpoint in this logging session, consistent +2 to +8% trim and room under the cumulative cap."
            ));
        }
        p.validate_table()?;
        let material = serde_json::to_vec(&(
            &p.review,
            generation,
            p.slot,
            p.blend,
            p.ethanol,
            p.wideband,
            &p.original,
            &p.verify_flash,
            &p.revised,
        ))
        .map_err(|e| e.to_string())?;
        p.review.id = crate::sha256_hex(&material);
        Ok(p)
    }
}
