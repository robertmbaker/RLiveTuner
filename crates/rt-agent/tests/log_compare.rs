use rt_agent::{hub::Session, mcp, policy::Policy, registry};
use serde_json::json;

#[test]
fn comparison_is_read_only_and_mcp_exposes_signed_samples() {
    let dir = std::env::temp_dir().join(format!("rlt-compare-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let a = dir.join("a.csv");
    let b = dir.join("b.csv");
    let c = dir.join("c.csv");
    std::fs::write(&a, "sample,time,Boost(psi)\n1,4,10\n2,4.1,12\n").unwrap();
    std::fs::write(&b, "sample,time,Boost [psi]\n1,8,8\n2,8.1,16\n").unwrap();
    std::fs::write(&c, "sample,time,Boost(bar)\n1,1,1\n2,1.1,2\n").unwrap();
    let s = Session::start(20, None);
    let tools = mcp::dispatch(
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
        &s,
    )
    .unwrap();
    assert!(
        tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "compare_csv_logs")
    );
    let args =
        json!({"path_a": a, "path_b": b, "overlays":[{"path":c,"offset_s":0.1}], "max_points": 10});
    for policy in [Policy::ReadOnly, Policy::Unattended] {
        s.set_policy(policy);
        let out = registry::call(&s, "compare_csv_logs", &args, "agent").unwrap();
        assert_eq!(out["deltas"][0]["points"][0][1], 2.0);
        assert_eq!(out["deltas"][0]["points"][1][1], -4.0);
        assert_eq!(out["session"]["peak_boost_delta"], -4.0);
        assert_eq!(out["overlays"][2]["traces"][0]["lane"]["unit"], "bar");
        assert_eq!(out["overlays"][2]["traces"][0]["points"][0][0], 0.1);
    }
    std::fs::remove_dir_all(dir).unwrap();
}
