//! Guardrails at the same boundary used by MCP, in-app chat and Logger.
use rt_agent::{
    hub::Session,
    policy::Policy,
    provider::Provider,
    registry::call,
    tune_assist::{ACCEPT, REQUEST, REVERT},
};
use rt_comms::worker::{
    WorkerCommand,
    assist::{Phase, TrialStatus},
};
use rt_core::assist::STAGES;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::Arc,
    time::{Duration, Instant},
};

fn temp(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("rt-assist-{name}-{}", std::process::id()))
}

#[test]
fn builtins_are_available_without_a_store_and_personal_profiles_stay_separate() {
    let s = Session::start(30, None);
    let path = temp("unavailable");
    std::fs::write(&path, "not a directory").unwrap();
    *s.store_root.lock().unwrap() = path.clone();
    let result = call(&s, "list_logging_profiles", &json!({}), "agent").unwrap();
    assert_eq!(result["profiles"].as_array().unwrap().len(), STAGES.len());
    assert!(result["root"].is_null());
    for stage in STAGES {
        let profile = &json!({"name":stage.name});
        let applied = call(&s, "apply_logging_profile", profile, "ui").unwrap();
        assert!(applied["enabled"].as_u64().unwrap() > 0);
        assert_eq!(applied["push"], 0);
        assert!(
            !applied["unknown_to_current_ecu"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
    std::fs::remove_file(&path).unwrap();
    for tool in ["save_logging_profile", "delete_logging_profile"] {
        for name in [STAGES[0].name.to_owned(), STAGES[0].push_name()] {
            let err = call(
                &s,
                tool,
                &json!({"name":name,"params":["RPM"]}),
                "ui",
            )
            .unwrap_err();
            assert!(err.contains("read-only"));
        }
    }
    // Push built-in profiles are hidden and refused when no Push ECU is connected.
    let err = call(
        &s,
        "apply_logging_profile",
        &json!({"name": STAGES[0].push_name()}),
        "ui",
    )
    .unwrap_err();
    assert!(err.contains("Push ECU"));
    call(
        &s,
        "save_logging_profile",
        &json!({"name":"My profile","params":["RPM"]}),
        "ui",
    )
    .unwrap();
    let out = call(&s, "list_logging_profiles", &json!({}), "agent").unwrap();
    assert_eq!(out["profiles"].as_array().unwrap().len(), STAGES.len() + 1);
    assert_eq!(out["profiles"][0]["name"], "My profile");

    // Once a Push-enabled ECU connects, Push counterparts appear and apply cleanly;
    // applying a Poll stage clears Push again.
    s.connect("mock").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !s.worker.status.load().push_available() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(s.worker.status.load().push_available());
    let with_push = call(&s, "list_logging_profiles", &json!({}), "agent").unwrap();
    assert_eq!(
        with_push["profiles"].as_array().unwrap().len(),
        STAGES.len() * 2 + 1
    );
    let applied_push = call(
        &s,
        "apply_logging_profile",
        &json!({"name": STAGES[0].push_name()}),
        "ui",
    )
    .unwrap();
    assert!(applied_push["push"].as_u64().unwrap() > 0);
    assert_eq!(
        applied_push["push_100_hz"].as_u64().unwrap(),
        applied_push["push"].as_u64().unwrap().min(12)
    );
    let applied_poll = call(
        &s,
        "apply_logging_profile",
        &json!({"name": STAGES[0].name}),
        "ui",
    )
    .unwrap();
    assert_eq!(applied_poll["push"], 0);
    assert!(s.worker.status.load().dynamic_push_v2.selected.is_empty());
    s.disconnect().unwrap();

    call(
        &s,
        "delete_logging_profile",
        &json!({"name":"My profile"}),
        "ui",
    )
    .unwrap();
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn tagged_csv_is_read_only_and_ignores_empty_higher_priority_lanes() {
    let s = Session::start(30, None);
    s.set_policy(Policy::ReadOnly);
    let path = temp("tagged.csv");
    std::fs::write(&path,concat!(
        "sample,time,Engine Speed [rpm],Coolant Temperature [F],Throttle Opening Angle [%],",
        "CL/OL Fueling* [status],MAF Voltage [V],Boost [psi relative],",
        "A/F Learning #1 (2-byte)** [%],LTFT [%],STFT [%],SIM WB Measured [lambda],FBKC [degrees]\n",
        "1,10,2000,185,10,8,2,-5,,1,3,1,0\n",
        "2,10.1,2000,185,10,8,2,-5,,1,3,1,0\n",
        "3,10.2,2000,185,10,8,2,-5,,1,3,1,-1.4\n"
    )).unwrap();
    let out = call(
        &s,
        "analyze_tune",
        &json!({"path":path,"stage":"maf"}),
        "agent",
    )
    .unwrap();
    assert_eq!(out["source"], "csv");
    assert_eq!(out["report"]["median_trim_pct"], 4.);
    assert_eq!(out["report"]["knock_rows"], 1);
    assert_eq!(out["report"]["wideband_lambda"]["samples"], 0);
    assert!(out["report"]["coolant_c"]["mean"].as_f64().unwrap() > 84.);
    assert!(out["proposal"].is_null());
    assert!(out["blocked"].as_str().unwrap().contains("analysis only"));
    assert!(!out.to_string().contains(&path.display().to_string()));
    std::fs::write(&path, "sample,time,RPM\n1,2,1200\n2,1,1000\n").unwrap();
    assert!(
        call(
            &s,
            "analyze_tune",
            &json!({"path":path,"stage":"sd"}),
            "agent"
        )
        .is_err()
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn simulated_live_log_is_analysis_only_and_bad_requests_never_queue() {
    let s = Session::start(30, None);
    s.connect("mock").unwrap();
    s.command(WorkerCommand::Start);
    let until = Instant::now() + Duration::from_secs(3);
    while s.worker.status.load().total_samples == 0 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    let args = json!({"stage":"maf","seconds":20});
    let out = call(&s, "analyze_tune", &args, "agent").unwrap();
    assert!(out["report"]["rows"].as_u64().unwrap() > 0);
    assert_eq!(out["source"], "simulation");
    assert!(out["proposal"].is_null());
    assert!(out["blocked"].as_str().unwrap().contains("Simulated"));
    for args in [
        json!({"stage":"maf","seconds":0}),
        json!({"stage":"sd","seconds":121}),
        json!({"stage":"open_loop","delay_ms":2001}),
        json!({"stage":"unknown"}),
        json!({"stage":"maf","cap_pct":80}),
    ] {
        assert!(call(&s, "analyze_tune", &args, "agent").is_err());
    }
    for tool in [REQUEST, ACCEPT, REVERT] {
        for args in [
            json!({"proposal_id":"0".repeat(64)}),
            json!({"proposal_id":"short"}),
            json!({"proposal_id":"0".repeat(64),"cells":[{"x":1,"value":90}]}),
        ] {
            assert!(call(&s, tool, &args, "agent").is_err());
        }
    }
    assert!(s.pending.lock().unwrap().is_empty());
    let status = call(&s, "tune_assist_status", &json!({}), "agent").unwrap();
    assert_eq!(status["phase"], "idle");
    assert_eq!(status["remaining_ms"], 0);
}

#[test]
fn unattended_never_grants_ram_writes_and_policy_is_rechecked_at_approval() {
    let s = Session::start(30, None);
    s.set_policy(Policy::Unattended);
    for name in [
        "ramtune_load_table",
        "ramtune_enable",
        "ramtune_disable",
        "ramtune_release",
        "edit_map_cells",
        "copy_ram_table_to_rom",
        "commit_live_tune_to_rom",
    ] {
        let result = call(&s, name, &json!({"target":"ram","name":"Example"}), "agent").unwrap();
        assert_eq!(result["queued"], true, "{name}");
    }
    let id = "a".repeat(64);
    s.worker.trial.store(Arc::new(TrialStatus {
        phase: Phase::Monitoring,
        id: id.clone(),
        ready: true,
        ..Default::default()
    }));
    for name in [ACCEPT, REVERT] {
        let result = call(&s, name, &json!({"proposal_id":id}), "agent").unwrap();
        assert_eq!(result["queued"], true);
    }
    let id = s.pending.lock().unwrap().first().unwrap().id;
    let card = s.take_confirmation(id, true).unwrap();
    s.set_policy(Policy::ReadOnly);
    let e = rt_agent::registry::run_approved(&s, &card.tool, &card.args).unwrap_err();
    assert!(e.contains("read-only"));
    assert!(
        call(&s, REQUEST, &json!({}), "agent")
            .unwrap_err()
            .contains("read-only")
    );
}

#[test]
fn monitoring_and_unverified_recovery_block_cached_capture_and_competing_edits() {
    let s = Session::start(30, None);
    for phase in [Phase::Checking, Phase::Monitoring, Phase::Unverified] {
        s.worker.trial.store(Arc::new(TrialStatus {
            phase,
            ..Default::default()
        }));
        for name in [
            "copy_ram_table_to_rom",
            "commit_live_tune_to_rom",
            "edit_map_cells",
            "ramtune_enable",
            "ramtune_load_table",
        ] {
            let e = call(&s, name, &json!({"target":"ram","pull":false}), "ui").unwrap_err();
            assert!(e.contains("Resolve the monitored trial"), "{name} {e}");
        }
    }
}

#[test]
fn provider_explanation_is_a_single_tool_free_request_even_if_the_response_asks_to_write() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let provider = Provider {
        base_url: format!("http://{}", listener.local_addr().unwrap()),
        model: "mock".into(),
        api_key: String::new(),
        temperature: 0.2,
        max_rounds: 6,
        max_tokens: 512,
    };
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut len = None;
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = Some(n.trim().parse::<usize>().unwrap());
            }
        }
        let mut bytes = vec![0; len.unwrap()];
        reader.read_exact(&mut bytes).unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let reply=json!({"choices":[{"message":{"content":"Do it","tool_calls":[{"function":{"name":"edit_map_cells"}}]}}]}).to_string();
        write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",reply.len()).unwrap();
        body
    });
    let response =
        provider.explain_tune("What changed?", &json!({"stage":"maf","median_trim_pct":4}));
    let body = server.join().unwrap();
    assert!(response.unwrap_err().contains("cannot call tools"));
    assert!(body.get("tools").is_none());
    assert_eq!(body["messages"].as_array().unwrap().len(), 2);
    assert!(
        body["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("median_trim_pct")
    );
}
