// Included only by the test-only selector probe, never by the production decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct B3Page {
    setup: u8,
    rx: u8,
    pre: u8,
    post: u8,
    detail: u8,
    age: u8,
    stage: u8,
}

fn b3_page(m: &OpenportMsg) -> Option<B3Page> {
    if m.proto != proto::CAN || m.can_id != DATA_ID || m.rx_status != 0 {
        return None;
    }
    let [0xD5, 0xB3, counts, pre, post, detail, age, stage] = *m.data else {
        return None;
    };
    Some(B3Page {
        setup: counts >> 4,
        rx: counts & 15,
        pre,
        post,
        detail,
        age,
        stage,
    })
}

impl B3Page {
    fn branch(self) -> ProbeResult<&'static str> {
        match self.detail & 0x1f {
            0 if self.detail == 0 && self.age == 0 && self.post & 0x7f == 0 => Ok("none"),
            0x10 => Ok("init-invalid (MBC not read)"),
            0x08..=0x0f if self.detail & 7 != 3 => Ok("MB19 MBC mismatch"),
            _ => Err("invalid B3 setup snapshot".into()),
        }
    }

    fn validate(self, base: Self) -> ProbeResult<()> {
        self.branch()?;
        if (self.setup > base.setup) != (self.detail != 0)
            || self.post & 0x80 != 0 && self.pre & 0x80 == 0
            || self.detail != 0 && ((self.pre & 1 != 0) != (self.age != 0))
            || (self.pre & 127).count_ones() + (self.post & 127).count_ones() > u32::from(self.rx)
            || self.stage & 0x10 != 0 && (self.pre | self.post) & 1 == 0
            || (self.stage & 15) << 1 & !(self.pre | self.post) != 0
            || self.stage & 0xe0 != 0 && (self.pre | self.post) & 0x20 == 0
        {
            return Err("inconsistent B3 counts or event chronology; RX unknown".into());
        }
        Ok(())
    }
}

impl Trace {
    fn b3_baseline(&self) -> ProbeResult<B3Page> {
        let mut pages = self
            .rx
            .iter()
            .filter_map(|(p, _, m)| (*p == Phase::Baseline).then(|| b3_page(m)).flatten());
        let first = pages.next().ok_or("no D5 B3 baseline; sent nothing")?;
        if first.setup == 0
            || first.setup == 15
            || first
                != (B3Page {
                    setup: first.setup,
                    rx: 0,
                    pre: 0,
                    post: 0,
                    detail: 0,
                    age: 0,
                    stage: 0,
                })
            || pages.next() != Some(first)
            || pages.any(|x| x != first)
            || self.rx.iter().any(|(_, _, m)| diag_page(m).is_some())
        {
            return Err("B3 baseline dirty, unstable, saturated, mixed, or fewer than two pages; sent nothing".into());
        }
        Ok(first)
    }

    fn b3_delta(&self, base: B3Page) -> ProbeResult<String> {
        if self.contested || self.dropped != 0 {
            return Err("contested or incomplete B3 trace; RX unknown".into());
        }
        let mut last = base;
        let mut tail = None;
        for (phase, _, m) in &self.rx {
            if diag_page(m).is_some() {
                return Err("mixed B1/B2 and B3 trace; RX unknown".into());
            }
            let Some(page) = b3_page(m) else {
                continue;
            };
            page.validate(base)?;
            if page.setup < last.setup
                || page.rx < last.rx
                || last.pre & !page.pre != 0
                || last.post & !page.post != 0
                || last.stage & !page.stage != 0
                || last.detail != 0
                    && (last.detail != page.detail
                        || last.age != page.age
                        || (last.pre ^ page.pre) & 127 != 0)
            {
                return Err("B3 counter or snapshot regressed; possible reset, RX unknown".into());
            }
            last = page;
            if *phase == Phase::Tail {
                tail = Some(page);
            }
        }
        let page = tail.ok_or("no D5 B3 post-RELEASE page; RX unknown")?;
        let packet_names = |bits: u8| {
            [
                "BEGIN", "CHUNK0", "CHUNK1", "CHUNK2", "CHUNK3", "COMMIT", "RELEASE",
            ]
            .into_iter()
            .enumerate()
            .filter_map(|(i, n)| (bits & (1 << i) != 0).then_some(n))
            .collect::<Vec<_>>()
            .join(",")
        };
        let attempted = self.tx.iter().fold(0u8, |m, (f, _, _, _)| {
            m | match f[0] {
                v2::BEGIN => 1,
                v2::CHUNK if f[2] < 4 => 2 << f[2],
                v2::COMMIT => 32,
                v2::RELEASE => 64,
                _ => 0,
            }
        });
        let accepted = (page.pre | page.post) & 127;
        let setup_delta = page.setup - base.setup;
        let lower = |n: u8, saturated| {
            if saturated {
                format!(">={n}")
            } else {
                n.to_string()
            }
        };
        Ok(format!(
            "B3_DELTA setup={} rx={} first_setup={} mbc={:?} setup_pending={} setup_staging={} setup_v2_active={} guard={} guard_pending={} begin_to_setup_ticks={} before_or_without_setup=[{}] after_first_setup=[{}] attempted_not_gate_seen=[{}] gate_seen_not_attempted=[{}] parser_stage={:02X}",
            lower(setup_delta, page.setup == 15),
            lower(page.rx, page.rx == 15),
            page.branch()?,
            (page.detail & 8 != 0).then_some(page.detail & 7),
            page.detail & 32 != 0,
            page.detail & 64 != 0,
            page.detail & 128 != 0,
            page.pre & 128 != 0,
            page.post & 128 != 0,
            match page.age {
                0 => "n/a".into(),
                255 => ">=254".into(),
                v => (v - 1).to_string(),
            },
            packet_names(page.pre),
            packet_names(page.post),
            packet_names(attempted & !accepted),
            packet_names(accepted & !attempted),
            page.stage,
        ))
    }
}

#[test]
#[ignore = "authorized isolated engine-off bench, exact B3 ROM and exclusive OpenPort only"]
fn live_engine_speed_gen31_diagnostic_b3() -> ProbeResult<()> {
    if std::env::var("RLIVETUNER_SELECTOR_DIAGNOSTIC_B3")
        .as_deref()
        .ok()
        != Some("isolated-authorized")
    {
        return Err(
            "refusing hardware: requires RLIVETUNER_SELECTOR_DIAGNOSTIC_B3=isolated-authorized"
                .into(),
        );
    }
    run_live(Trial::DiagnosticB3, DIAG_BASELINE)
}

#[test]
fn b3_distinguishes_clean_b1_and_bad_envelopes() {
    let pre = [0xd5, 0xb3, 0x10, 0, 0, 0, 0, 0];
    let mk = |d: [u8; 8]| OpenportMsg {
        proto: proto::CAN,
        can_id: DATA_ID,
        rx_status: 0,
        timestamp_us: 0,
        data: d.to_vec(),
    };
    assert!(b3_page(&mk(pre)).is_some());
    assert!(diag_page(&mk(pre)).is_none());
    assert!(b3_page(&mk([0xd4, 0xb3, 0, 0, 0, 0, 0xb1, 0])).is_none());
    let mut trace = Trace::default();
    let now = Instant::now();
    trace.rx.push((Phase::Baseline, now, mk(pre)));
    assert!(trace.b3_baseline().is_err());
    trace.rx.push((Phase::Baseline, now, mk(pre)));
    let baseline = trace.b3_baseline().unwrap();
    assert!(trace.b3_delta(baseline).is_err());
    for phase in [Phase::Upload, Phase::Confirm, Phase::Tail] {
        trace.rx.push((
            phase,
            now,
            mk([0xd5, 0xb3, 0x23, 0x01, 0x60, 0x4a, 55, 0x10]),
        ));
    }
    let report = trace.b3_delta(baseline).unwrap();
    assert!(report.contains("MB19 MBC mismatch"));
    assert!(report.contains("begin_to_setup_ticks=54"));
    assert!(report.contains("after_first_setup=[COMMIT,RELEASE]"));
    trace.rx.push((
        Phase::Tail,
        now,
        mk([0xd5, 0xb3, 0x23, 0x00, 0x60, 0x4a, 55, 0x10]),
    ));
    assert!(trace.b3_delta(baseline).is_err());
    let mut bad = mk(pre);
    bad.rx_status = 0x20;
    assert!(b3_page(&bad).is_none());
    bad.rx_status = 0;
    bad.data.pop();
    assert!(b3_page(&bad).is_none());
}

#[test]
fn b3_refuses_b1_or_dirty_baseline_before_any_transmit() {
    let clean = [0xd5, 0xb3, 0x10, 0, 0, 0, 0, 0];
    let mut dirty = clean;
    dirty[3] = 0x80;
    for frames in [[DIAG_PRE, DIAG_PRE], [clean, dirty], [clean, DIAG_PRE]] {
        let mut eng = AtEngine::new(FakeCable::new());
        eng.selector_capture = true;
        for f in [v2::CAPABILITY, frames[0], frames[1]] {
            eng.transport_mut().push_record(5, 0, 5, DATA_ID, &f);
        }
        let mut trace = Trace::default();
        assert!(attempt_trial(&mut eng, &mut trace, Duration::ZERO, Trial::DiagnosticB3).is_err());
        assert!(trace.tx.is_empty());
        assert!(
            eng.transport_mut()
                .commands
                .iter()
                .all(|(c, _)| !c.starts_with("att"))
        );
    }
}

#[test]
fn b3_reports_missing_upload_and_setup_flush_separately() {
    let now = Instant::now();
    let mut trace = Trace::default();
    let clean = [0xd5, 0xb3, 0x10, 0, 0, 0, 0, 0];
    for _ in 0..2 {
        trace.rx.push((Phase::Baseline, now, diag_record(&clean)));
    }
    let base = trace.b3_baseline().unwrap();
    for step in 0..6 {
        trace.tx.push((layout().request(GEN, step), now, now, true));
    }
    trace
        .tx
        .push((v2::control(v2::RELEASE, GEN), now, now, true));
    trace.rx.push((
        Phase::Tail,
        now,
        diag_record(&[0xd5, 0xb3, 0x22, 0x81, 0xc0, 0x70, 57, 0x10]),
    ));
    let report = trace.b3_delta(base).unwrap();
    assert!(report.contains(
        "first_setup=init-invalid (MBC not read) mbc=None setup_pending=true setup_staging=true"
    ));
    assert!(report.contains("guard=true guard_pending=true begin_to_setup_ticks=56"));
    assert!(report.contains("before_or_without_setup=[BEGIN] after_first_setup=[RELEASE] attempted_not_gate_seen=[CHUNK0,CHUNK1,CHUNK2,CHUNK3,COMMIT]"));
    assert!(report.contains("gate_seen_not_attempted=[] parser_stage=10"));
}
