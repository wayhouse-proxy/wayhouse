//! The capability declaration a plugin embeds in its `wayhouse.plugin-caps` section.
//!
//! Only the capabilities built so far exist here; `deny_unknown_fields` makes a
//! declaration naming a capability this host does not know an install-time error rather
//! than a silently ignored (and therefore unreviewed) request.

use serde::{Deserialize, Serialize};

use crate::module::ModuleError;

/// The shortest timer interval the host accepts (spec: minimum 10 s).
pub const MIN_TICK_INTERVAL_SECS: u64 = 10;

/// The longest timer interval the host accepts (one week). A larger value would overflow
/// `Instant` arithmetic in the scheduler.
pub const MAX_TICK_INTERVAL_SECS: u64 = 7 * 24 * 60 * 60;

/// Host ceiling on a declared `state.max_bytes` (1 MiB).
pub const MAX_STATE_BYTES: usize = 1024 * 1024;

/// What a plugin asks for, and what the operator approves against its sha256.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    /// Triggers the host may deliver. An undeclared trigger is never delivered.
    #[serde(default)]
    pub triggers: Triggers,
    /// Seconds between `on_timer` calls; required (at least [`MIN_TICK_INTERVAL_SECS`])
    /// when `triggers.on_timer` is set.
    #[serde(default)]
    pub tick_interval_secs: u64,
    /// May call the `log` import.
    #[serde(default)]
    pub log: bool,
    /// May call `state_get` / `state_put`, within this cap.
    #[serde(default)]
    pub state: Option<StateCap>,
    /// May call `http_request` / `http_read` to these HTTPS hosts only.
    #[serde(default)]
    pub http: Option<HttpCap>,
    /// Secret slots the plugin reads through `${secret:NAME}` in request headers; each is
    /// bound to hosts of the `http` list and approved with them.
    #[serde(default)]
    pub secrets: Vec<SecretSlot>,
    /// May call `routes_set`: which hostnames it may claim and where they may point.
    #[serde(default)]
    pub routes: Option<crate::routes::RouteCap>,
    /// May call `port_routes_set` / `port_routes_get`: which entry ports it may be given
    /// and where they may point.
    #[serde(default)]
    pub port_routes: Option<Box<crate::port_routes::PortRouteCap>>,
    /// May call `backends_get` and receive `backend_health` events for backends in these
    /// networks (ABI 0.3).
    #[serde(default)]
    pub backends: Option<crate::backends::BackendsCap>,
    /// May call `fleet_nodes_get`: the edge nodes whose public addresses lie in these
    /// networks (ABI 0.4).
    #[serde(default)]
    pub fleet_nodes: Option<crate::fleet_nodes::FleetNodesCap>,
}

/// The capabilities an operator can switch off for an install without revoking its approval
/// (`Capabilities::suspend`). Triggers are not here: an install's `enabled` flag covers them.
pub const SUSPENDABLE: &[&str] = &[
    "log",
    "state",
    "http",
    "routes",
    "port_routes",
    "backends",
    "fleet_nodes",
];

impl Capabilities {
    /// Clears the named capabilities (names from [`SUSPENDABLE`]; others are ignored), so
    /// the imports behind them answer "not approved". The approval itself is not edited
    /// anywhere: suspending is applied to the copy a call runs with.
    pub fn suspend<'a>(&mut self, names: impl IntoIterator<Item = &'a str>) {
        for name in names {
            match name {
                "log" => self.log = false,
                "state" => self.state = None,
                "http" => self.http = None,
                "routes" => self.routes = None,
                "port_routes" => self.port_routes = None,
                "backends" => self.backends = None,
                "fleet_nodes" => self.fleet_nodes = None,
                _ => {}
            }
        }
    }
}

/// Most hosts an `http` declaration may list.
pub const MAX_HTTP_HOSTS: usize = 16;
/// Most secret slots a plugin may declare.
pub const MAX_SECRET_SLOTS: usize = 8;

/// The `http` capability: which HTTPS endpoints the plugin may call.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HttpCap {
    pub hosts: Vec<HttpHost>,
}

/// One approved HTTPS endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HttpHost {
    /// A lowercase DNS name or an IP literal; no wildcards, scheme, port or path.
    pub host: String,
    #[serde(default = "https_port")]
    pub port: u16,
    /// Whether the host may resolve to a private, loopback or link-local address. Off by
    /// default; the approval screen shows it as such.
    #[serde(default)]
    pub allow_private: bool,
}

fn https_port() -> u16 {
    443
}

impl HttpHost {
    pub fn matches(&self, host: &str, port: u16) -> bool {
        self.host == host && self.port == port
    }
}

/// A secret slot a plugin may use, bound to the hosts that may receive it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SecretSlot {
    /// `A-Z`, `0-9` and `_`, starting with a letter.
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Hosts (names from the `http` list) a request carrying this secret may go to.
    pub hosts: Vec<String>,
}

/// Splits a secret slot's host binding into the host and the port it names, if any:
/// `host`, `host:port` or `[v6]:port`. Anything else stays whole, with no port.
pub fn split_slot_host(binding: &str) -> (&str, Option<u16>) {
    if let Some((host, port)) = binding
        .strip_prefix('[')
        .and_then(|rest| rest.split_once("]:"))
    {
        if let Ok(port) = port.parse() {
            return (host, Some(port));
        }
    }
    match binding.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => port
            .parse()
            .map_or((binding, None), |port| (host, Some(port))),
        _ => (binding, None),
    }
}

/// Whether `name` is a valid secret slot name.
pub fn valid_slot_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_uppercase())
        && name.len() <= 64
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

pub(crate) fn valid_host(host: &str) -> bool {
    if host.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with(['-', '.'])
        && !host.ends_with(['-', '.'])
        && !host.contains("..")
        && host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
}

/// The triggers a plugin declares.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Triggers {
    #[serde(default)]
    pub on_timer: bool,
    /// May be called by `POST /plugins/<id>/hook` once the operator enables the webhook.
    #[serde(default)]
    pub on_webhook: bool,
    /// Wayhouse events the plugin wants (`webhook::EVENT_KINDS`). Needs `on_timer`: an
    /// event that is missed or fails to commit is caught up by the next timer call.
    #[serde(default)]
    pub on_event: Vec<String>,
    /// May be asked by the controller's ACME runner to set or remove a DNS-01 TXT record.
    /// Needs `on_timer`, like the other triggers a plugin must still be ticked for.
    #[serde(default)]
    pub on_acme_dns: bool,
}

/// Limits of the `state` capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StateCap {
    /// Cap on the sum of key and value bytes the plugin's state may hold.
    pub max_bytes: usize,
}

impl Capabilities {
    /// Whether everything this declaration asks for is within `approved`. A module that
    /// asks for more than the operator approved (a new trigger, `log`, `state`, or a
    /// bigger state cap) needs a new approval before it can load.
    pub fn check_within(&self, approved: &Capabilities) -> Result<(), ModuleError> {
        let over = |what: &str| Err(ModuleError::CapsNotApproved(what.to_string()));
        if self.triggers.on_timer && !approved.triggers.on_timer {
            return over("trigger on_timer");
        }
        if self.triggers.on_webhook && !approved.triggers.on_webhook {
            return over("trigger on_webhook");
        }
        if self.triggers.on_acme_dns && !approved.triggers.on_acme_dns {
            return over("trigger on_acme_dns");
        }
        if let Some(kind) = self
            .triggers
            .on_event
            .iter()
            .find(|k| !approved.triggers.on_event.contains(k))
        {
            return over(&format!("trigger on_event {kind}"));
        }
        if self.log && !approved.log {
            return over("log");
        }
        if let Some(want) = &self.http {
            let Some(ok) = &approved.http else {
                return over("http");
            };
            for h in &want.hosts {
                let granted = ok
                    .hosts
                    .iter()
                    .any(|a| a.matches(&h.host, h.port) && (a.allow_private || !h.allow_private));
                if !granted {
                    return over(&format!("http access to {}:{}", h.host, h.port));
                }
            }
        }
        for slot in &self.secrets {
            let granted = approved
                .secrets
                .iter()
                .find(|a| a.name == slot.name)
                .is_some_and(|a| slot.hosts.iter().all(|h| a.hosts.contains(h)));
            if !granted {
                return over(&format!("secret slot {}", slot.name));
            }
        }
        if let Some(want) = &self.routes {
            if !approved.routes.as_ref().is_some_and(|a| want.within(a)) {
                return over("routes (a hostname, network or count beyond the approval)");
            }
        }
        if let Some(want) = &self.backends {
            if !approved.backends.as_ref().is_some_and(|a| want.within(a)) {
                return over("backends (a network or count beyond the approval)");
            }
        }
        if let Some(want) = &self.fleet_nodes {
            if !approved
                .fleet_nodes
                .as_ref()
                .is_some_and(|a| want.within(a))
            {
                return over("fleet_nodes (a network or count beyond the approval)");
            }
        }
        if let Some(want) = &self.port_routes {
            if !approved
                .port_routes
                .as_ref()
                .is_some_and(|a| want.within(a))
            {
                return over(
                    "port_routes (a port, protocol, network or count beyond the approval)",
                );
            }
        }
        match (self.state, approved.state) {
            (None, _) => {}
            (Some(_), None) => return over("state"),
            (Some(want), Some(ok)) if want.max_bytes > ok.max_bytes => {
                return over("a larger state cap");
            }
            (Some(_), Some(_)) => {}
        }
        Ok(())
    }

    /// Parse and validate the section payload.
    pub fn parse(bytes: &[u8]) -> Result<Self, ModuleError> {
        let caps: Self =
            serde_json::from_slice(bytes).map_err(|e| ModuleError::CapsInvalid(e.to_string()))?;
        if caps.triggers.on_timer {
            if caps.tick_interval_secs == 0 {
                return Err(ModuleError::UndeclaredTickInterval);
            }
            if caps.tick_interval_secs < MIN_TICK_INTERVAL_SECS {
                return Err(ModuleError::TickIntervalTooShort(caps.tick_interval_secs));
            }
            if caps.tick_interval_secs > MAX_TICK_INTERVAL_SECS {
                return Err(ModuleError::TickIntervalTooLong(caps.tick_interval_secs));
            }
        }
        if caps.triggers.on_acme_dns && !caps.triggers.on_timer {
            return Err(ModuleError::CapsInvalid(
                "on_acme_dns needs on_timer".into(),
            ));
        }
        if !caps.triggers.on_event.is_empty() {
            if !caps.triggers.on_timer {
                return Err(ModuleError::CapsInvalid(
                    "on_event needs on_timer, which catches up events that were missed".into(),
                ));
            }
            for (i, k) in caps.triggers.on_event.iter().enumerate() {
                if !crate::webhook::EVENT_KINDS.contains(&k.as_str()) {
                    return Err(ModuleError::CapsInvalid(format!(
                        "unknown event {k:?} (known: {})",
                        crate::webhook::EVENT_KINDS.join(", ")
                    )));
                }
                if caps.triggers.on_event[..i].contains(k) {
                    return Err(ModuleError::CapsInvalid(format!(
                        "event {k} is listed twice"
                    )));
                }
            }
        }
        if let Some(state) = caps.state {
            if state.max_bytes > MAX_STATE_BYTES {
                return Err(ModuleError::CapsInvalid(format!(
                    "state.max_bytes is {}, above the host ceiling of {MAX_STATE_BYTES}",
                    state.max_bytes
                )));
            }
        }
        caps.validate_network()?;
        if let Some(routes) = &caps.routes {
            routes.validate().map_err(ModuleError::CapsInvalid)?;
        }
        if let Some(port_routes) = &caps.port_routes {
            port_routes.validate().map_err(ModuleError::CapsInvalid)?;
        }
        if let Some(backends) = &caps.backends {
            backends.validate().map_err(ModuleError::CapsInvalid)?;
        }
        if let Some(fleet) = &caps.fleet_nodes {
            fleet.validate().map_err(ModuleError::CapsInvalid)?;
        }
        if caps.backends.is_none() && caps.triggers.on_event.iter().any(|k| k == "backend_health") {
            return Err(ModuleError::CapsInvalid(
                "the backend_health event needs the backends capability".into(),
            ));
        }
        Ok(caps)
    }

    fn validate_network(&self) -> Result<(), ModuleError> {
        let bad = |why: String| Err(ModuleError::CapsInvalid(why));
        if let Some(http) = &self.http {
            if http.hosts.is_empty() || http.hosts.len() > MAX_HTTP_HOSTS {
                return bad(format!("http.hosts needs 1 to {MAX_HTTP_HOSTS} entries"));
            }
            for h in &http.hosts {
                if !valid_host(&h.host) || h.port == 0 {
                    return bad(format!(
                        "http host {:?}: use a lowercase DNS name or IP address and a port",
                        h.host
                    ));
                }
            }
        }
        if self.secrets.len() > MAX_SECRET_SLOTS {
            return bad(format!("more than {MAX_SECRET_SLOTS} secret slots"));
        }
        for (i, slot) in self.secrets.iter().enumerate() {
            if !valid_slot_name(&slot.name) {
                return bad(format!(
                    "secret slot {:?}: use A-Z, 0-9 and _, starting with a letter",
                    slot.name
                ));
            }
            if self.secrets[..i].iter().any(|s| s.name == slot.name) {
                return bad(format!("secret slot {} is declared twice", slot.name));
            }
            if slot.description.chars().count() > 200 {
                return bad(format!(
                    "secret slot {}: description over 200 characters",
                    slot.name
                ));
            }
            let Some(http) = &self.http else {
                return bad(format!(
                    "secret slot {} needs the http capability",
                    slot.name
                ));
            };
            if slot.hosts.is_empty() {
                return bad(format!(
                    "secret slot {}: hosts must be a non-empty subset of the http hosts",
                    slot.name
                ));
            }
            for binding in &slot.hosts {
                let (host, port) = split_slot_host(binding);
                let ports: Vec<u16> = http
                    .hosts
                    .iter()
                    .filter(|a| a.host == host && port.is_none_or(|p| a.port == p))
                    .map(|a| a.port)
                    .collect();
                match (ports.len(), port) {
                    (0, _) => {
                        return bad(format!(
                            "secret slot {}: {binding} is not one of the http hosts",
                            slot.name
                        ))
                    }
                    (1, _) | (_, Some(_)) => {}
                    (_, None) => {
                        return bad(format!(
                            "secret slot {}: {binding} is approved on several ports; name one \
                             as {binding}:PORT",
                            slot.name
                        ))
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HTTP: &str = r#"{"http":{"hosts":[{"host":"panel.example","port":8443},{"host":"10.0.0.5","allow_private":true}]},
        "secrets":[{"name":"PANEL_TOKEN","hosts":["panel.example"]}]}"#;

    fn parse(json: &str) -> Result<Capabilities, ModuleError> {
        Capabilities::parse(json.as_bytes())
    }

    #[test]
    fn on_acme_dns_needs_on_timer() {
        let ok = r#"{"triggers":{"on_timer":true,"on_acme_dns":true},"tick_interval_secs":30}"#;
        assert!(parse(ok).unwrap().triggers.on_acme_dns);
        let bad = r#"{"triggers":{"on_acme_dns":true}}"#;
        assert!(matches!(parse(bad), Err(ModuleError::CapsInvalid(_))));
    }

    #[test]
    fn a_tick_interval_above_the_ceiling_is_refused() {
        let json =
            |n: u64| format!(r#"{{"triggers":{{"on_timer":true}},"tick_interval_secs":{n}}}"#);
        assert!(parse(&json(MAX_TICK_INTERVAL_SECS)).is_ok());
        for n in [MAX_TICK_INTERVAL_SECS + 1, u64::MAX] {
            assert!(
                matches!(parse(&json(n)), Err(ModuleError::TickIntervalTooLong(_))),
                "{n}"
            );
        }
    }

    #[test]
    fn http_hosts_and_secret_slots_parse_with_their_defaults() {
        let c = parse(HTTP).unwrap();
        let hosts = &c.http.as_ref().unwrap().hosts;
        assert_eq!((hosts[0].port, hosts[0].allow_private), (8443, false));
        assert_eq!((hosts[1].port, hosts[1].allow_private), (443, true));
        assert_eq!(c.secrets[0].name, "PANEL_TOKEN");
    }

    #[test]
    fn malformed_network_declarations_are_refused() {
        for bad in [
            r#"{"http":{"hosts":[]}}"#,
            r#"{"http":{"hosts":[{"host":"Panel.Example"}]}}"#,
            r#"{"http":{"hosts":[{"host":"https://panel.example"}]}}"#,
            r#"{"http":{"hosts":[{"host":"*.example"}]}}"#,
            r#"{"http":{"hosts":[{"host":"a.example","port":0}]}}"#,
            r#"{"secrets":[{"name":"T","hosts":["a.example"]}]}"#,
            r#"{"http":{"hosts":[{"host":"a.example"}]},"secrets":[{"name":"lower","hosts":["a.example"]}]}"#,
            r#"{"http":{"hosts":[{"host":"a.example"}]},"secrets":[{"name":"T","hosts":["b.example"]}]}"#,
            r#"{"http":{"hosts":[{"host":"a.example"}]},"secrets":[{"name":"T","hosts":[]}]}"#,
            r#"{"http":{"hosts":[{"host":"a.example"}]},"secrets":[{"name":"T","hosts":["a.example"]},{"name":"T","hosts":["a.example"]}]}"#,
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_module_cannot_ask_for_more_network_than_was_approved() {
        let approved = parse(HTTP).unwrap();
        assert!(approved.check_within(&approved).is_ok());
        let no_http = parse(r#"{"log":true}"#).unwrap();
        let want = |json: &str| parse(json).unwrap();
        assert!(want(HTTP).check_within(&no_http).is_err());
        // A host that was not approved, the same host on another port, and private access
        // where only public was approved.
        for json in [
            r#"{"http":{"hosts":[{"host":"other.example"}]}}"#,
            r#"{"http":{"hosts":[{"host":"panel.example","port":443}]}}"#,
            r#"{"http":{"hosts":[{"host":"panel.example","port":8443,"allow_private":true}]}}"#,
        ] {
            assert!(want(json).check_within(&approved).is_err(), "{json}");
        }
        // A new secret slot, and a slot bound to more hosts than approved.
        let narrow = parse(
            r#"{"http":{"hosts":[{"host":"panel.example","port":8443},{"host":"10.0.0.5","allow_private":true}]},
                "secrets":[{"name":"PANEL_TOKEN","hosts":["panel.example"]}]}"#,
        )
        .unwrap();
        for json in [
            r#"{"http":{"hosts":[{"host":"panel.example","port":8443}]},"secrets":[{"name":"OTHER","hosts":["panel.example"]}]}"#,
            r#"{"http":{"hosts":[{"host":"panel.example","port":8443},{"host":"10.0.0.5","allow_private":true}]},
                "secrets":[{"name":"PANEL_TOKEN","hosts":["panel.example","10.0.0.5"]}]}"#,
        ] {
            assert!(want(json).check_within(&narrow).is_err(), "{json}");
        }
        assert!(
            want(r#"{"http":{"hosts":[{"host":"panel.example","port":8443}]}}"#)
                .check_within(&narrow)
                .is_ok()
        );
    }

    #[test]
    fn a_slot_host_names_a_port_when_the_host_is_approved_on_several() {
        let two = |slot: &str| {
            format!(
                r#"{{"http":{{"hosts":[{{"host":"a.example","port":443}},{{"host":"a.example","port":8443}},{{"host":"b.example"}}]}},
                    "secrets":[{{"name":"T","hosts":[{slot}]}}]}}"#
            )
        };
        // A bare host that is approved on two ports is ambiguous.
        assert!(parse(&two(r#""a.example""#)).is_err());
        assert!(parse(&two(r#""a.example:8443""#)).is_ok());
        assert!(parse(&two(r#""a.example:443","b.example""#)).is_ok());
        // The port must be one the host is approved on, and the host must be listed.
        assert!(parse(&two(r#""a.example:444""#)).is_err());
        assert!(parse(&two(r#""b.example:8443""#)).is_err());
        // Approval is by the exact binding: a wider binding than approved is refused.
        let narrow = parse(&two(r#""a.example:443""#)).unwrap();
        let wide = parse(&two(r#""a.example:443","a.example:8443""#)).unwrap();
        assert!(wide.check_within(&narrow).is_err());
        assert!(narrow.check_within(&wide).is_ok());
    }

    #[test]
    fn slot_hosts_split_into_a_name_and_an_optional_port() {
        assert_eq!(split_slot_host("a.example"), ("a.example", None));
        assert_eq!(split_slot_host("a.example:8443"), ("a.example", Some(8443)));
        assert_eq!(split_slot_host("::1"), ("::1", None));
        assert_eq!(split_slot_host("[::1]:8443"), ("::1", Some(8443)));
        assert_eq!(split_slot_host("a.example:x"), ("a.example:x", None));
    }

    #[test]
    fn slot_names_are_upper_snake() {
        assert!(valid_slot_name("PANEL_TOKEN_2"));
        for bad in ["", "panel", "2FA", "A-B", "A B"] {
            assert!(!valid_slot_name(bad), "{bad}");
        }
    }
}
