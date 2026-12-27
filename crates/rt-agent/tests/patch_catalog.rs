use rt_agent::{hub::Session, mcp, policy::Policy, registry};
use rt_comms::worker::WorkerCommand;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

struct RomReader {
    identified: Option<Instant>,
    rom: Vec<u8>,
    reads: Arc<AtomicUsize>,
    reply: Option<rt_comms::CanFrame>,
}

impl rt_comms::Phy for RomReader {
    fn paced(&self) -> bool {
        false
    }
    fn initialize(&mut self) -> rt_core::Result<()> {
        Ok(())
    }
    fn terminate(&mut self) {}
    fn framing(&self) -> rt_comms::Framing {
        rt_comms::Framing::Reassembled
    }
    fn clear_buffers(&mut self) {
        self.reply = None;
    }
    fn read(&mut self, _: usize, _: u32) -> Vec<rt_comms::CanFrame> {
        self.reply.take().into_iter().collect()
    }
    fn write(&mut self, id: u32, q: &[u8], _: u32) -> rt_core::Result<()> {
        use rt_core::ssm::*;
        assert_eq!(id, CAN_REQ_PHYSICAL_ECU);
        let data = match q {
            [SERVICE_IDENTIFY] => {
                self.identified = Some(Instant::now());
                vec![RESP_IDENTIFY, 0, 0, 0, 0x52, 0x12, 0x5a, 0x50, 0x07]
            }
            [SERVICE_READ_ADDRESSES, 0, addresses @ ..] => {
                if self.identified.unwrap().elapsed() < Duration::from_millis(90) {
                    return Err(rt_core::Error::Timeout);
                }
                assert!(matches!(addresses.len(), 24 | 96));
                self.reads.fetch_add(1, Ordering::Relaxed);
                let mut bytes = vec![RESP_READ_ADDRESSES];
                for a in addresses.as_chunks::<3>().0 {
                    bytes.push(self.rom[u32::from_be_bytes([0, a[0], a[1], a[2]]) as usize]);
                }
                bytes.truncate(16); // response SID plus 15 data bytes
                bytes
            }
            _ => panic!("unexpected request {q:?}"),
        };
        self.reply = Some(rt_comms::CanFrame {
            id: CAN_RESP_ECU,
            data,
        });
        Ok(())
    }
}

#[test]
#[ignore = "requires local OEM and patched ROMs"]
fn local_roms_through_worker_and_registry() {
    let dir = std::path::PathBuf::from(std::env::var_os("RT_MERPMOD_TEST_ROMS").unwrap());
    let patch = dir.join("A2TB000N.A2TBAM16.250724.patch");
    rt_core::rom_hooks::learn(&rt_core::patching::patch::Mod::load(&patch).unwrap()).unwrap();
    let s = Session::start(30, None);
    s.set_policy(Policy::ReadOnly);
    let catalog = || registry::call(&s, "ecu_patch_catalog", &json!({}), "agent").unwrap();
    for (file, expected) in [
        ("patched-fixed-checksum.bin", "verified"),
        ("oem.bin", "not_detected"),
    ] {
        let reads = Arc::new(AtomicUsize::new(0));
        s.command(WorkerCommand::Connect {
            phy: Box::new(RomReader {
                identified: None,
                rom: std::fs::read(dir.join(file)).unwrap(),
                reads: reads.clone(),
                reply: None,
            }),
            label: "rom replay".into(),
        });
        wait(|| s.worker.status.load().connected);
        for feature in ["flex_fuel", "si_drive_maps", "speed_density", "ram_persist"] {
            assert_eq!(
                capability(&catalog(), feature),
                expected,
                "{file} {feature}"
            );
        }
        // The stock service answers 15 bytes at most, so reads get shorter.
        let reads = reads.load(Ordering::Relaxed);
        println!("{file}: {reads} reads");
        assert!((7..300).contains(&reads));
        s.disconnect().unwrap();
        wait(|| !s.worker.status.load().connected);
        assert_eq!(capability(&catalog(), "ram_persist"), "unknown");
    }
}

fn wait(mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn capability(catalog: &Value, id: &str) -> Value {
    catalog["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap()["status"]
        .clone()
}

#[test]
fn patch_catalog_and_window_are_connection_scoped_and_read_only() {
    let s = Session::start(30, None);
    s.set_policy(Policy::ReadOnly);
    let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"ecu_patch_catalog","arguments":{}}});
    let catalog = || -> Value {
        let response = mcp::dispatch(&request, &s).unwrap();
        assert_eq!(response["result"]["isError"], false, "{response}");
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    let tune =
        || registry::call(&s, "tune_state", &json!({}), "agent").unwrap()["ram_tune"].clone();
    let list = mcp::dispatch(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}), &s).unwrap();
    assert!(
        list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "ecu_patch_catalog")
    );
    assert_eq!(capability(&catalog(), "dynamic_ram_tuning"), "unknown");
    assert_eq!(capability(&catalog(), "dynamic_push_v2"), "unknown");
    assert!(tune()["remaining_bytes"].is_null());

    s.connect("mock").unwrap();
    wait(|| s.worker.status.load().connected);
    assert_eq!(capability(&catalog(), "dynamic_ram_tuning"), "unknown");
    assert_eq!(capability(&catalog(), "flex_fuel"), "unknown");
    assert!(
        registry::call(&s, "ramtune_pull", &json!({}), "agent")
            .unwrap_err()
            .contains("read-only")
    );
    wait(|| capability(&catalog(), "dynamic_push_v2") == "advertised");
    s.set_policy(Policy::Unattended);
    registry::call(
        &s,
        "set_dynamic_push_v2",
        &json!({"channels":[{"name":"RPM","hz":100}]}),
        "agent",
    )
    .unwrap();
    s.command(WorkerCommand::Start);
    wait(|| capability(&catalog(), "dynamic_push_v2") == "verified");
    s.command(WorkerCommand::Stop);
    wait(|| capability(&catalog(), "dynamic_push_v2") == "advertised");
    registry::call(&s, "ramtune_pull", &json!({}), "agent").unwrap();
    wait(|| tune()["pull_seq"].as_u64().unwrap_or(0) > 0);
    let empty = tune();
    let initial_epoch = catalog()["connection_epoch"].as_u64().unwrap();
    assert_eq!(capability(&catalog(), "dynamic_ram_tuning"), "verified");
    let total = empty["window_bytes"].as_u64().unwrap();
    assert_eq!(empty["remaining_bytes"], total - 8);

    s.command(WorkerCommand::RamTuneRegister {
        name: "Mock VE".into(),
        rom_addr: 0x3000,
        rom_bytes: vec![1; 4],
    });
    s.command(WorkerCommand::RamTuneAllocate {
        rom_addr: 0x3000,
        on: true,
    });
    s.command(WorkerCommand::RamTuneActivate {
        rom_addr: 0x3000,
        on: true,
    });
    wait(|| tune()["active_count"] == 1);
    let running = tune();
    assert_eq!(running["allocated_count"], 1);
    assert_eq!(running["pending_count"], 0);
    assert_eq!(running["remaining_bytes"], total - 8 - 8 - 4);
    assert_eq!(running["tables"][0]["num_bytes"], 4);
    assert_eq!(running["tables"][0]["pending_alloc"], false);
    assert_eq!(running["tables"][0]["pending_activate"], false);
    assert_eq!(capability(&catalog(), "ram_persist"), "unknown");

    s.disconnect().unwrap();
    wait(|| !s.worker.status.load().connected);
    assert_eq!(capability(&catalog(), "dynamic_ram_tuning"), "unknown");
    assert!(tune()["remaining_bytes"].is_null());
    s.connect("mock").unwrap();
    wait(|| s.worker.status.load().connected);
    assert!(catalog()["connection_epoch"].as_u64().unwrap() > initial_epoch);
    assert_eq!(capability(&catalog(), "dynamic_ram_tuning"), "unknown");
    assert!(tune()["remaining_bytes"].is_null());

    // A queued adoption compiled from definitions on the previous link
    // must not register them into this connection (or probe it implicitly).
    let (reply, recv) = std::sync::mpsc::channel();
    s.command(WorkerCommand::RamTuneAdopt {
        connection_epoch: initial_epoch,
        pull_seq: empty["pull_seq"].as_u64().unwrap(),
        tables: vec![("Stale table".into(), 0x3000, vec![1; 4])],
        reply,
    });
    assert!(recv.recv_timeout(Duration::from_secs(5)).unwrap().is_err());
    assert_eq!(capability(&catalog(), "dynamic_ram_tuning"), "unknown");
    assert!(tune()["tables"].as_array().unwrap().is_empty());
}
