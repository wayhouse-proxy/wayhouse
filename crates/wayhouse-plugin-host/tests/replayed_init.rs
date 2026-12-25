//! Every call is a fresh instance, so the host runs `init` before each entry point: what a
//! module keeps in memory must be there, and what `init` itself does must not repeat.

use wayhouse_plugin_host::{
    inspect, AcmeDnsOp, AcmeDnsRequest, Effects, Limits, PluginHost, StateSnapshot, WebhookRequest,
};

const CAPS: &str = r#"{"triggers":{"on_timer":true,"on_webhook":true,"on_acme_dns":true,"on_event":["config_revision"]},"tick_interval_secs":30,"log":true,"state":{"max_bytes":64}}"#;

/// `init` keeps its config in globals, logs `init` and writes state; each entry point logs
/// the kept config.
fn guest() -> Vec<u8> {
    let caps = CAPS.replace('"', "\\\"");
    wat::parse_str(format!(
        r#"(module
  (@custom "wayhouse.plugin-abi" "\00\00\04\00")
  (@custom "wayhouse.plugin-caps" "{caps}")
  (import "wayhouse" "log" (func $log (param i32 i32 i32)))
  (import "wayhouse" "state_put" (func $put (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "init")
  (global $bump (mut i32) (i32.const 1024))
  (global $ptr (mut i32) (i32.const 0))
  (global $len (mut i32) (i32.const 0))
  (func (export "alloc") (param i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get 0)))
    (local.get $p))
  (func (export "init") (param i32 i32)
    (global.set $ptr (local.get 0))
    (global.set $len (local.get 1))
    (call $log (i32.const 2) (i32.const 0) (i32.const 4))
    (drop (call $put (i32.const 0) (i32.const 4) (i32.const 0) (i32.const 4))))
  (func $kept (call $log (i32.const 2) (global.get $ptr) (global.get $len)))
  (func (export "on_timer") (call $kept))
  (func (export "on_webhook") (param i32 i32) (call $kept))
  (func (export "on_acme_dns") (param i32 i32) (call $kept))
  (func (export "on_event") (param i32 i32 i32 i32) (call $kept)))"#
    ))
    .unwrap()
}

#[test]
fn every_entry_point_sees_what_init_kept_and_repeats_none_of_its_effects() {
    let m = guest();
    let approved = inspect(&m).unwrap().caps;
    let host = PluginHost::new(Limits::default()).unwrap();
    let config = serde_json::json!({"a": 1});
    let p = host.load_with_config(&m, &approved, &config).unwrap();
    let state = StateSnapshot::new();
    let webhook = WebhookRequest {
        method: "POST".into(),
        suffix: String::new(),
        query: String::new(),
        headers: std::collections::BTreeMap::new(),
        body: Vec::new(),
        idempotency_key: "k".into(),
    };
    let acme = AcmeDnsRequest {
        op: AcmeDnsOp::Present,
        fqdn: "_acme-challenge.example.com".into(),
        value: "v".into(),
        zone_hint: "example.com".into(),
    };
    let calls: [(&str, Effects); 5] = [
        ("on_timer", p.on_timer(&state).unwrap()),
        ("on_timer again", p.on_timer(&state).unwrap()),
        ("on_webhook", p.on_webhook(&state, &webhook).unwrap()),
        ("on_acme_dns", p.on_acme_dns(&state, &acme).unwrap()),
        (
            "on_event",
            p.on_event(&state, "config_revision", b"{}").unwrap(),
        ),
    ];
    for (name, fx) in calls {
        let lines: Vec<&str> = fx.logs.iter().map(|l| l.msg.as_str()).collect();
        assert_eq!(lines, [r#"{"a":1}"#], "{name}");
        assert!(fx.state_puts.is_empty(), "{name}: init's write repeated");
    }
    // The call at load is the one that reports them.
    let loaded = p.init(br#"{"a":1}"#, &state).unwrap();
    assert_eq!(loaded.logs[0].msg, "init");
    assert_eq!(loaded.state_puts["init"], b"init");
}
