//! The `fleet_nodes_get` import and the `fleet_nodes` declaration against a WAT guest.

use std::collections::BTreeMap;
use std::sync::Arc;

use wayhouse_plugin_host::{
    inspect, CallError, Capabilities, FleetNode, FleetNodes, Limits, ModuleError, PluginHost,
    StateSnapshot,
};

const CAPS: &str = r#"{"triggers":{"on_timer":true},"tick_interval_secs":30,"log":true,"fleet_nodes":{"networks":["203.0.113.0/24"],"max_entries":8}}"#;
const NO_CAP: &str = r#"{"triggers":{"on_timer":true},"tick_interval_secs":30,"log":true}"#;

/// Logs whatever `fleet_nodes_get` returns.
fn guest(caps: &str) -> Vec<u8> {
    let caps = caps.replace('"', "\\\"");
    wat::parse_str(format!(
        r#"(module
  (@custom "wayhouse.plugin-abi" "\00\00\04\00")
  (@custom "wayhouse.plugin-caps" "{caps}")
  (import "wayhouse" "log" (func $log (param i32 i32 i32)))
  (import "wayhouse" "fleet_nodes_get" (func $get (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "alloc") (param i32) (result i32) (i32.const 4096))
  (func (export "init") (param i32 i32))
  (func (export "on_timer")
    (local $n i32)
    (local.set $n (call $get (i32.const 8192) (i32.const 2048)))
    (if (i32.gt_s (local.get $n) (i32.const 0))
      (then (call $log (i32.const 2) (i32.const 8192) (local.get $n))))))"#
    ))
    .unwrap()
}

fn node(name: &str, addr: &str) -> FleetNode {
    FleetNode {
        instance: name.into(),
        region: Some("eu".into()),
        tags: BTreeMap::new(),
        public_addrs: vec![addr.parse().unwrap()],
        ready: true,
        draining: false,
        up: true,
        last_seen: 5,
        since: 1,
    }
}

fn load(caps: &str) -> wayhouse_plugin_host::Plugin {
    let m = guest(caps);
    let approved = inspect(&m).unwrap().caps;
    PluginHost::new(Limits::default())
        .unwrap()
        .load(&m, &approved)
        .unwrap()
}

#[test]
fn a_plugin_sees_only_nodes_inside_its_networks_and_whether_the_board_is_warm() {
    let plugin = load(CAPS);
    plugin.set_fleet_nodes(Arc::new(FleetNodes {
        warm: true,
        as_of: 9,
        nodes: vec![node("fra-1", "203.0.113.10"), node("evil", "198.51.100.7")],
    }));
    let fx = plugin.on_timer(&StateSnapshot::new()).unwrap();
    let doc = &fx.logs[0].msg;
    assert!(
        doc.contains("fra-1") && doc.contains(r#""warm":true"#),
        "{doc}"
    );
    assert!(
        !doc.contains("evil") && !doc.contains("198.51.100.7"),
        "{doc}"
    );
}

#[test]
fn before_the_controller_has_set_anything_the_answer_is_cold_and_empty() {
    let fx = load(CAPS).on_timer(&StateSnapshot::new()).unwrap();
    let doc = &fx.logs[0].msg;
    assert!(
        doc.contains(r#""warm":false"#) && doc.contains(r#""nodes":[]"#),
        "{doc}"
    );
}

#[test]
fn without_the_capability_or_when_suspended_the_import_is_denied() {
    assert!(matches!(
        load(NO_CAP).on_timer(&StateSnapshot::new()),
        Err(CallError::CapabilityDenied("fleet_nodes"))
    ));
    let plugin = load(CAPS);
    plugin.set_suspended(["fleet_nodes".to_string()]);
    assert!(matches!(
        plugin.on_timer(&StateSnapshot::new()),
        Err(CallError::CapabilityDenied("fleet_nodes"))
    ));
}

#[test]
fn a_wider_network_needs_a_new_approval_and_a_bad_declaration_is_refused() {
    let want = Capabilities::parse(CAPS.as_bytes()).unwrap();
    let wide =
        Capabilities::parse(CAPS.replace("203.0.113.0/24", "203.0.0.0/16").as_bytes()).unwrap();
    assert!(want.check_within(&want).is_ok());
    assert!(wide.check_within(&want).is_err());
    assert!(matches!(
        Capabilities::parse(CAPS.replace("203.0.113.0/24", "0.0.0.0/0").as_bytes()),
        Err(ModuleError::CapsInvalid(_))
    ));
}
