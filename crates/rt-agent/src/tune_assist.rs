//! One local reviewer for UI, chat and MCP. Only an opaque proposal ID is
//! accepted from a model. No serialized report can become a write command.
use crate::{hub::Session, policy::Policy, registry::ToolDef};
use rt_comms::{
    log_compare::Lane,
    worker::{WorkerCommand, read_log_csv},
};
use rt_core::assist::{self, Layout, Proposal, Review, STAGES, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::mpsc, time::Duration};

pub const REQUEST: &str = "request_tune_trial";
pub const REVERT: &str = "revert_tune_trial";
pub const ACCEPT: &str = "accept_tune_trial";

pub(crate) struct Pending {
    plan: Proposal,
    image: String,
    path: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    stage: String,
    seconds: Option<u32>,
    path: Option<PathBuf>,
    delay_ms: Option<u64>,
}

#[derive(Serialize)]
pub struct Analysis {
    pub stage: &'static str,
    pub profile: &'static str,
    pub source: &'static str,
    pub report: assist::Report,
    pub delay_ms: Option<u64>,
    pub proposal: Option<Review>,
    pub blocked: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    proposal_id: String,
}

pub(crate) fn tools() -> Vec<ToolDef> {
    let id = json!({"type":"object","properties":{"proposal_id":{"type":"string"}},"required":["proposal_id"],"additionalProperties":false});
    vec![
        ToolDef {
            name: "analyze_tune",
            action: false,
            desc: "Analyze current logged observations or a unit-tagged CSV (read-only). Seconds selects the report and recent safety checks. Live maf/sd uses steady hits across this logging session and can return a bounded proposal for human review. Delay in ms must be measured. Boost error is target minus actual psi. Never use SIM as evidence.",
            schema: json!({"type":"object","additionalProperties":false,"properties":{
                "stage":{"type":"string","enum":STAGES.iter().map(|s|s.key).collect::<Vec<_>>()},
                "seconds":{"type":"integer","minimum":1,"maximum":120},
                "path":{"type":"string"},"delay_ms":{"type":"integer","minimum":0,"maximum":2000}
            },"required":["stage"]}),
        },
        ToolDef {
            name: "tune_assist_status",
            action: false,
            desc: "Read trial status, validation progress, rollback result and remaining time. Unverified means ECU state is unknown.",
            schema: json!({"type":"object","additionalProperties":false}),
        },
        ToolDef {
            name: REQUEST,
            action: true,
            desc: "Request a single monitored RAM-only trial of an exact live proposal. Always requires human review, expires in 30 seconds. Do not retry or bypass a refusal with map edits.",
            schema: id.clone(),
        },
        ToolDef {
            name: REVERT,
            action: true,
            desc: "Request restoration of the exact previous bytes for this active trial. Verify the resulting status.",
            schema: id.clone(),
        },
        ToolDef {
            name: ACCEPT,
            action: true,
            desc: "Request human acceptance after improved repeat observations in every trial cell. Leaves the verified change in RAM only. Never saves or flashes.",
            schema: id,
        },
    ]
}

pub fn status(s: &Session) -> Value {
    let current = s.worker.trial.load_full();
    let mut v = json!(&*current);
    v["remaining_ms"] = json!(if current.busy() {
        (current.deadline_us - s.worker.markers.now_micros()).max(0) / 1000
    } else {
        0
    });
    v
}

pub fn analyze(s: &Session, args: &Value) -> Result<Analysis, String> {
    let q: Query = serde_json::from_value(args.clone()).map_err(|e| e.to_string())?;
    let stage = Stage::by_key(&q.stage)?;
    *s.tune_review.lock().unwrap() = None;
    let seconds = q.seconds.unwrap_or(60);
    if !(1..=120).contains(&seconds) || q.delay_ms.is_some_and(|ms| ms > 2000) {
        return Err("Use 1–120 seconds and a measured delay of 0–2000 ms".into());
    }
    let (rows, delay, source, result) = if let Some(path) = q.path {
        let data = read_log_csv(&path).map_err(|e| e.to_string())?;
        let columns: Vec<_> = data
            .names
            .iter()
            .map(|name| {
                let lane = Lane::from_header(name);
                (lane.name, lane.unit.unwrap_or_default())
            })
            .collect();
        let last = data.times_ms.last().copied().ok_or("No samples")?;
        let start = last - f64::from(seconds) * 1000.;
        if data
            .times_ms
            .iter()
            .any(|t| !t.is_finite() || *t > i64::MAX as f64 / 1000.)
            || data.times_ms.windows(2).any(|p| p[0] > p[1])
        {
            return Err("CSV timestamps are invalid or out of order".into());
        }
        let begin = data.times_ms.partition_point(|t| *t < start);
        if data.times_ms.len() - begin > 120_000 {
            return Err("Reduce the CSV analysis window to 120,000 rows or fewer".into());
        }
        // RLiveTuner saves the entire logger schema, including empty
        // disabled lanes. Resolve aliases only among observed lanes.
        let layout = Layout::selected(&columns, |i| {
            data.columns[i][begin..].iter().any(|v| v.is_finite())
        });
        let rows = data
            .times_ms
            .iter()
            .enumerate()
            .skip(begin)
            .map(|(i, t)| {
                layout.sample((t * 1000.).round() as i64, |c| {
                    data.columns[c].get(i).copied()
                })
            })
            .collect();
        (
            rows,
            q.delay_ms,
            "csv",
            Err("Saved files are analysis only. A trial needs current ECU observations.".into()),
        )
    } else {
        let (reply, rx) = mpsc::channel();
        s.worker
            .send(WorkerCommand::TuneWindow { seconds, reply })
            .map_err(|e| e.to_string())?;
        let window = rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|e| format!("Live analysis unavailable: {e}"))?;
        let run = s.worker.analysis.active.load_full();
        let delay = q.delay_ms.or_else(|| {
            run.as_ref()
                .filter(|r| r.epoch == window.epoch && r.scenario.is_none())
                .map(|r| r.setup.delay_ms)
        });
        let simulated = window.simulated
            || run.as_ref().is_some_and(|r| r.scenario.is_some())
            || s.worker.wideband.current().is_some_and(|w| w.simulated);
        let proposal = if !matches!(stage.key, "maf" | "sd") {
            Err("Analysis only. Automatic changes to boost, ignition, open-loop targets and injectors are disabled.".into())
        } else if simulated {
            Err("Simulated observations cannot authorize a trial".into())
        } else if let Some(reason) = window.blocker {
            Err(reason)
        } else {
            build_review(s, stage, &window)
        };
        (
            window.rows,
            delay,
            if simulated { "simulation" } else { "live" },
            proposal,
        )
    };
    let report = assist::analyze(&rows, stage, delay);
    let (proposal, blocked) = match result {
        Ok(p) => (Some(p), None),
        Err(e) => (None, Some(e)),
    };
    Ok(Analysis {
        stage: stage.key,
        profile: stage.name,
        source,
        delay_ms: delay,
        report,
        proposal,
        blocked,
    })
}

fn build_review(
    s: &Session,
    stage: &Stage,
    window: &rt_comms::worker::assist::Window,
) -> Result<Review, String> {
    let rom = s.rom.lock().unwrap();
    let rs = rom
        .as_ref()
        .ok_or("Open the matching calibration in Editor")?;
    let ram = crate::registry::ram_of_open_rom(s, rs)
        .ok_or("The ECU is not known to run the open ROM. Refresh the RAM tables in the Editor")?;
    if window.epoch != ram.connection_epoch {
        return Err("ECU changed. Refresh RAM and log again.".into());
    }
    let plan = window.evidence.propose(
        &window.rows,
        stage,
        &rs.doc,
        &rs.store.roms[rs.rom_def_idx],
        &ram,
        window.generation,
    )?;
    let review = plan.review().clone();
    *s.tune_review.lock().unwrap() = Some(Pending {
        plan,
        image: rt_core::sha256_hex(&rs.doc.image),
        path: rs.doc.path.clone(),
    });
    Ok(review)
}

pub fn dismiss(s: &Session, id: &str) {
    let mut pending = s.tune_review.lock().unwrap();
    if pending.as_ref().is_some_and(|p| p.plan.review().id == id) {
        *pending = None;
    }
}

pub fn review(s: &Session, id: &str) -> Option<Review> {
    let pending = s.tune_review.lock().unwrap();
    pending
        .as_ref()
        .filter(|p| {
            p.plan.review().id == id && p.plan.review().expires_us > s.worker.markers.now_micros()
        })
        .map(|p| p.plan.review().clone())
}

fn request(args: &Value) -> Result<String, String> {
    let req: Request = serde_json::from_value(args.clone()).map_err(|e| e.to_string())?;
    if req.proposal_id.len() != 64 || !req.proposal_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Expected the exact live proposal ID".into());
    }
    Ok(req.proposal_id)
}

pub(crate) fn validate_request(s: &Session, name: &str, args: &Value) -> Result<(), String> {
    let id = request(args)?;
    if name == REQUEST {
        review(s, &id).ok_or("Proposal expired or superseded. Analyze current data again.")?;
    } else {
        let status = s.worker.trial.load();
        if status.id != id || !status.blocks_commit() {
            return Err("No matching active trial".into());
        }
        if name == ACCEPT && !status.ready {
            return Err("Wait for improved repeat observations in every cell".into());
        }
    }
    Ok(())
}

pub(crate) fn execute(s: &Session, name: &str, args: &Value) -> Result<Value, String> {
    let control = &s.worker.trial_control;
    let ticket = control.ticket();
    if s.policy() == Policy::ReadOnly && name != REVERT {
        return Err("Read-only policy blocks trial changes".into());
    }
    let id = request(args)?;
    let (reply, rx) = mpsc::channel();
    if name == REQUEST {
        let open = s.rom.lock().unwrap();
        let rs = open.as_ref().ok_or("No open ROM")?;
        let mut pending = s.tune_review.lock().unwrap();
        let p = pending
            .as_ref()
            .filter(|p| p.plan.review().id == id)
            .ok_or("No matching live proposal")?;
        if p.path != rs.doc.path
            || p.image != rt_core::sha256_hex(&rs.doc.image)
            || p.plan.review().expires_us <= s.worker.markers.now_micros()
        {
            *pending = None;
            return Err("Calibration changed or proposal expired. Analyze again.".into());
        }
        let p = pending.take().unwrap();
        s.audit("desktop", REQUEST, &json!(p.plan.review()), "reviewed");
        s.worker
            .send(WorkerCommand::BeginTrial {
                proposal: Box::new(p.plan),
                ticket,
                reply,
            })
            .map_err(|e| e.to_string())?;
    } else {
        s.worker
            .send(WorkerCommand::EndTrial {
                id,
                keep: name == ACCEPT,
                reply,
            })
            .map_err(|e| e.to_string())?;
    }
    rx.recv_timeout(Duration::from_secs(15)).map_err(|e| {
        if name == REQUEST || name == ACCEPT {
            control.cancel();
        }
        format!("Trial result unknown ({e}). Check live status before another action.")
    })??;
    Ok(status(s))
}
