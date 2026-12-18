//! Shared readers for tool-call arguments. Optional fields read directly,
//! as in `args["name"].as_str()`.

use serde_json::Value;

fn required<T>(value: Option<T>, key: &str) -> Result<T, String> {
    value.ok_or_else(|| format!("{key} required"))
}

pub(crate) fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    required(args[key].as_str(), key)
}

pub(crate) fn req_bool(args: &Value, key: &str) -> Result<bool, String> {
    required(args[key].as_bool(), key)
}

pub(crate) fn req_f64(args: &Value, key: &str) -> Result<f64, String> {
    required(args[key].as_f64(), key)
}

pub(crate) fn req_u64(args: &Value, key: &str) -> Result<u64, String> {
    required(args[key].as_u64(), key)
}

/// The ECU and connection a flash operation was confirmed for.
pub(crate) fn flash_target(args: &Value) -> Result<(&str, u64), String> {
    Ok((
        req_str(args, "expected_ecu_id")?,
        req_u64(args, "connection_epoch")?,
    ))
}

/// Flash writes are dry runs unless the caller explicitly says otherwise.
pub(crate) fn dry_run(args: &Value) -> Result<bool, String> {
    match args.get("dry_run") {
        None => Ok(true),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| "dry_run must be a boolean when present".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_an_explicit_false_disables_dry_run() {
        assert!(dry_run(&json!({})).unwrap());
        assert!(dry_run(&json!({"dry_run": true})).unwrap());
        assert!(!dry_run(&json!({"dry_run": false})).unwrap());
        for bad in [json!(null), json!(0), json!("false")] {
            assert!(dry_run(&json!({"dry_run": bad})).is_err());
        }
    }

    #[test]
    fn missing_or_mistyped_fields_name_the_field() {
        let args = json!({"expected_ecu_id": "A", "connection_epoch": "1"});
        assert_eq!(
            flash_target(&args).unwrap_err(),
            "connection_epoch required"
        );
        assert_eq!(req_str(&json!(null), "name").unwrap_err(), "name required");
    }
}
