//! What the VMs of one bridge may reach, turned into Incus ACL rules and the site proxy's config.
//!
//! `internet`: the whole internet, and no private address but the listed ones.
//! `only`: nothing but what is listed: addresses, and sites by name (ports 80 and 443).

use std::{fmt, net::Ipv4Addr};

use anyhow::{Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    Jobs,
    Gpu,
    Sandbox,
}

impl Group {
    pub const ALL: [Self; 3] = [Self::Jobs, Self::Gpu, Self::Sandbox];
    pub fn named(name: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|g| g.name() == name)
            .ok_or_else(|| anyhow!("the groups are jobs, gpu and sandbox"))
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Jobs => "jobs",
            Self::Gpu => "gpu",
            Self::Sandbox => "sandbox",
        }
    }
    pub fn bridge(self) -> &'static str {
        match self {
            Self::Jobs => "incusbr0",
            Self::Gpu => "gpubr0",
            Self::Sandbox => "sandbr0",
        }
    }
    /// Each bridge has its own proxy address, so one can't use what another is allowed. They are from the
    /// range for benchmarks (RFC 2544): never on the internet, and not private, which the ACL would refuse.
    pub fn proxy(self) -> &'static str {
        match self {
            Self::Jobs => "198.18.0.1",
            Self::Gpu => "198.18.0.2",
            Self::Sandbox => "198.18.0.3",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Internet,
    Only,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Place {
    pub to: String,
    pub port: String,
    pub proto: String,
    pub note: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Rules {
    pub mode: Mode,
    #[serde(default)]
    pub allow: Vec<Place>,
}

/// What a bridge's Incus settings must be.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    /// The bridge uses the ACL all runner hosts have, `runner-egress`, and none of its own.
    pub shared: bool,
    pub default: &'static str,
    pub dns: String,
    pub egress: Vec<Value>,
}

// --- Addresses and ports ---

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Net {
    start: u32,
    prefix: u8,
}

impl Net {
    /// An address, or a network with its prefix or mask; host bits are dropped.
    fn parse(text: &str) -> Option<Self> {
        let (addr, mask) = text.split_once('/').unwrap_or((text, "32"));
        let prefix = match mask.parse::<u8>() {
            Ok(n) if n <= 32 && mask.bytes().all(|b| b.is_ascii_digit()) => n,
            _ => {
                let mask = u32::from(mask.parse::<Ipv4Addr>().ok()?);
                (mask.leading_ones() + mask.trailing_zeros() >= 32).then(|| mask.leading_ones())?
                    as u8
            }
        };
        let addr = u32::from(addr.parse::<Ipv4Addr>().ok()?);
        Some(Self {
            start: addr & Self { start: 0, prefix }.mask(),
            prefix,
        })
    }
    fn mask(self) -> u32 {
        u32::MAX
            .checked_shl(32 - u32::from(self.prefix))
            .unwrap_or(0)
    }
    fn holds(self, other: Self) -> bool {
        self.prefix <= other.prefix && other.start & self.mask() == self.start
    }
    fn halves(self) -> [Self; 2] {
        let prefix = self.prefix + 1;
        [
            Self { prefix, ..self },
            Self {
                start: self.start | 1 << (32 - prefix),
                prefix,
            },
        ]
    }
    /// What is left of it without `hole`.
    fn without(self, hole: Self) -> Vec<Self> {
        if hole.holds(self) {
            return Vec::new();
        }
        if !self.holds(hole) {
            return vec![self];
        }
        self.halves()
            .into_iter()
            .flat_map(|half| half.without(hole))
            .collect()
    }
}

impl fmt::Display for Net {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let start = Ipv4Addr::from(self.start);
        if self.prefix == 32 {
            write!(f, "{start}")
        } else {
            write!(f, "{start}/{}", self.prefix)
        }
    }
}

const PRIVATE: [&str; 5] = [
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "169.254.0.0/16",
    "100.64.0.0/10",
];
const NEVER: [&str; 4] = ["0.0.0.0/8", "127.0.0.0/8", "198.18.0.0/15", "224.0.0.0/3"];

fn nets(list: &[&str]) -> Vec<Net> {
    list.iter().filter_map(|n| Net::parse(n)).collect()
}

fn without(nets: Vec<Net>, holes: &[Net]) -> Vec<Net> {
    holes.iter().fold(nets, |nets, hole| {
        nets.into_iter().flat_map(|n| n.without(*hole)).collect()
    })
}

/// In order, neighbours joined.
fn listed(mut nets: Vec<Net>) -> String {
    nets.sort();
    let mut out: Vec<Net> = Vec::new();
    for mut net in nets {
        if out.last().is_some_and(|last| last.holds(net)) {
            continue;
        }
        while let Some(last) = out.last().copied()
            && last.prefix == net.prefix
            && net.prefix > 0
            && (Net {
                prefix: net.prefix - 1,
                ..last
            })
            .halves()
                == [last, net]
        {
            out.pop();
            net = Net {
                prefix: net.prefix - 1,
                ..last
            };
        }
        out.push(net);
    }
    out.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

type Ranges = Vec<(u32, u32)>;

/// "80,8000-8010": merged, in order. Nothing is every port.
fn ports(text: &str) -> Result<Ranges> {
    let mut out = Ranges::new();
    for part in text
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|p| !p.is_empty())
    {
        let number = |t: &str| {
            t.parse::<u32>().ok().filter(|n| {
                t.len() <= 5 && t.bytes().all(|b| b.is_ascii_digit()) && (1..=65535).contains(n)
            })
        };
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        match (number(a), number(b)) {
            (Some(a), Some(b)) if a <= b => out.push((a, b)),
            _ => bail!("{part:?} is not a port or a range of ports"),
        }
    }
    out.sort_unstable();
    let mut merged = Ranges::new();
    for (a, b) in out {
        match merged.last_mut() {
            Some(last) if a <= last.1 + 1 => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    Ok(merged)
}

fn show(ranges: &[(u32, u32)]) -> String {
    ranges
        .iter()
        .map(|(a, b)| {
            if a == b {
                a.to_string()
            } else {
                format!("{a}-{b}")
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Every port that is not in these.
fn others(ranges: &[(u32, u32)]) -> Ranges {
    let (mut out, mut at) = (Ranges::new(), 1);
    for &(a, b) in ranges {
        if a > at {
            out.push((at, a - 1));
        }
        at = b + 1;
    }
    if at <= 65535 {
        out.push((at, 65535));
    }
    out
}

fn is_site(to: &str) -> bool {
    to.contains(|c: char| c.is_ascii_lowercase())
}

/// github.com or *.github.com
fn site_name(text: &str) -> bool {
    let labels: Vec<_> = text.strip_prefix("*.").unwrap_or(text).split('.').collect();
    let label = |l: &&str| {
        (1..=63).contains(&l.len())
            && l.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    };
    let top = labels
        .last()
        .is_some_and(|l| l.len() >= 2 && l.starts_with(|c: char| c.is_ascii_lowercase()));
    text.len() <= 253 && labels.len() >= 2 && top && labels.iter().all(label)
}

// --- The rules ---

impl Rules {
    /// What holds for a group nobody has set rules for.
    pub fn default_for(group: Group) -> Self {
        let mode = if group == Group::Sandbox {
            Mode::Only
        } else {
            Mode::Internet
        };
        Self {
            mode,
            allow: Vec::new(),
        }
    }

    /// The same rules, tidied; or what is wrong with them.
    pub fn parse(text: &str) -> Result<Self> {
        let given: Value =
            serde_json::from_str(text).map_err(|_| anyhow!("the rules are not readable"))?;
        ensure!(
            matches!(given["mode"].as_str(), Some("internet" | "only")),
            "the mode is internet or only"
        );
        let given: Self = serde_json::from_value(given)
            .map_err(|_| anyhow!("each place is described in text"))?;
        ensure!(given.allow.len() <= 100, "at most 100 places can be listed");
        let mut allow: Vec<Place> = Vec::new();
        for place in &given.allow {
            let new = place.tidy(given.mode)?;
            if !allow.iter().any(|old| old.what() == new.what()) {
                allow.push(new);
            }
        }
        Ok(Self {
            mode: given.mode,
            allow,
        })
    }

    /// Whether these take nothing away that `old` allowed.
    pub fn only_add_to(&self, old: &Self) -> bool {
        let has = |place: &Place| self.allow.iter().any(|p| p.what() == place.what());
        self.mode == old.mode && old.allow.iter().all(has)
    }

    fn hosts(&self) -> Vec<(Net, &Place)> {
        self.allow
            .iter()
            .filter(|p| !is_site(&p.to))
            .filter_map(|p| Some((Net::parse(&p.to)?, p)))
            .collect()
    }

    /// Incus sorts ACL rules by action, reject before allow, whatever their order. So `internet` consists
    /// of rejects only, with holes cut in them, and `only` of allows only.
    pub fn plan(&self, group: Group) -> Plan {
        let hosts = self.hosts();
        let rule = |action: &str, mut rule: Value| {
            rule["action"] = json!(action);
            rule["state"] = json!("enabled");
            rule
        };
        if self.mode == Mode::Only {
            let proxy = group.proxy();
            let mut egress = vec![rule(
                "allow",
                json!({ "destination": format!("{proxy}/32"), "protocol": "tcp", "destination_port": "80,443" }),
            )];
            for (net, place) in hosts {
                let to = format!("{}/{}", Ipv4Addr::from(net.start), net.prefix);
                egress.push(rule("allow", if place.port.is_empty() {
                    json!({ "destination": to })
                } else {
                    json!({ "destination": to, "protocol": place.proto, "destination_port": place.port })
                }));
            }
            // Every name leads to the proxy, which sees what is asked for; no query leaves the host.
            return Plan {
                shared: false,
                default: "reject",
                dns: format!("no-resolv\naddress=/#/{proxy}"),
                egress,
            };
        }
        if hosts.is_empty() {
            return Plan {
                shared: true,
                default: "allow",
                dns: String::new(),
                egress: Vec::new(),
            };
        }
        let mut places: Vec<Net> = Vec::new();
        for (net, _) in &hosts {
            if !places.contains(net) {
                places.push(*net);
            }
        }
        places.sort_by_key(|n| (std::cmp::Reverse(n.prefix), n.start));
        let mut egress = vec![rule(
            "reject",
            json!({ "destination": listed(without(nets(&PRIVATE), &places)) }),
        )];
        for place in &places {
            let inside: Vec<_> = places
                .iter()
                .copied()
                .filter(|p| p != place && place.holds(*p))
                .collect();
            let region = listed(without(vec![*place], &inside));
            let here: Vec<_> = hosts
                .iter()
                .filter(|(net, _)| net.holds(*place))
                .map(|(_, p)| *p)
                .collect();
            if region.is_empty() || here.iter().any(|p| p.port.is_empty()) {
                continue;
            }
            for proto in ["tcp", "udp"] {
                let open: Vec<_> = here
                    .iter()
                    .filter(|p| p.proto == proto)
                    .map(|p| p.port.as_str())
                    .collect();
                let shut = others(&ports(&open.join(",")).unwrap_or_default());
                if !shut.is_empty() {
                    egress.push(rule("reject", json!({ "destination": region, "protocol": proto, "destination_port": show(&shut) })));
                }
            }
            egress.push(rule(
                "reject",
                json!({ "destination": region, "protocol": "icmp4" }),
            ));
        }
        Plan {
            shared: false,
            default: "allow",
            dns: String::new(),
            egress,
        }
    }
}

impl Place {
    fn what(&self) -> (&str, &str, &str) {
        (&self.to, &self.port, &self.proto)
    }

    fn tidy(&self, mode: Mode) -> Result<Self> {
        let to = self.to.trim().to_lowercase();
        let to = to.trim_end_matches('.');
        let start: String = to.chars().take(80).collect();
        let note: String = self
            .note
            .chars()
            .map(|c| if c.is_ascii_control() { ' ' } else { c })
            .collect();
        let note = note.trim().chars().take(60).collect();
        if is_site(to) {
            ensure!(
                mode == Mode::Only,
                "{start}: sites are already allowed; list addresses on your network"
            );
            ensure!(
                site_name(to),
                "{start:?} is not a site name, such as github.com or *.github.com"
            );
            ensure!(
                self.port.trim().is_empty(),
                "{to}: sites are allowed on ports 80 and 443; for another port, list an address"
            );
            return Ok(Self {
                to: to.into(),
                note,
                ..Self::default()
            });
        }
        ensure!(!to.contains(':'), "{start}: the VMs only use IPv4");
        let net =
            Net::parse(to).ok_or_else(|| anyhow!("{start:?} is not an address or a site name"))?;
        let never = nets(&NEVER)
            .into_iter()
            .any(|n| n.holds(net) || net.holds(n));
        ensure!(net.prefix >= 8 && !never, "{to} can't be listed");
        let private = nets(&PRIVATE).into_iter().any(|n| n.holds(net));
        ensure!(
            mode == Mode::Only || private,
            "{to} is on the internet, which is already allowed"
        );
        let ranges = ports(&self.port)?;
        let proto = match self.proto.as_str() {
            "" if !ranges.is_empty() => "tcp",
            proto => proto,
        };
        let proper = if ranges.is_empty() {
            proto.is_empty()
        } else {
            matches!(proto, "tcp" | "udp")
        };
        ensure!(
            proper,
            "{to}: give ports with tcp or udp, or neither for everything"
        );
        Ok(Self {
            to: net.to_string(),
            port: show(&ranges),
            proto: proto.into(),
            note,
        })
    }
}

// --- The proxy ---

const HEAD: &str = "# Written by runner-helper; changes here are lost.
global
    maxconn 2000
    hard-stop-after 12h
    stats socket /run/gh-console-proxy/stats.sock mode 600 level operator
defaults
    timeout connect 10s
    timeout client 1h
    timeout server 1h
    timeout tunnel 12h
    timeout http-request 15s
    timeout http-keep-alive 15s
    maxconn 600
resolvers host
    parse-resolv-conf
    resolve_retries 3
    timeout resolve 1s
    timeout retry 1s
    accepted_payload_size 4096
    hold valid 30s
";
const BACK: &str = "
backend out_tls
    mode tcp
    server site 0.0.0.0:443
backend out_http
    mode http
    server site 0.0.0.0:80
";

/// HAProxy's config for the bridges in `only` mode; nothing if there are none.
pub fn proxy(groups: &[(Group, Rules)]) -> String {
    let fronts: String = groups
        .iter()
        .filter(|(_, r)| r.mode == Mode::Only)
        .map(|(g, r)| front(*g, r))
        .collect();
    if fronts.is_empty() {
        fronts
    } else {
        format!("{HEAD}{fronts}{BACK}")
    }
}

fn front(group: Group, rules: &Rules) -> String {
    let sites: Vec<_> = rules
        .allow
        .iter()
        .map(|p| p.to.as_str())
        .filter(|to| is_site(to))
        .collect();
    let acl = |fetch: &str| {
        let exact = sites
            .iter()
            .filter(|s| !s.starts_with("*."))
            .map(|s| format!("    acl ok {fetch} -m str {s}\n"));
        let under = sites
            .iter()
            .filter_map(|s| s.strip_prefix('*'))
            .map(|s| format!("    acl ok {fetch} -m end {s}\n"));
        let all: String = exact.chain(under).collect();
        if all.is_empty() {
            "    acl ok always_false\n".to_owned()
        } else {
            all
        }
    };
    let (g, ip, private) = (
        group.name(),
        group.proxy(),
        [&PRIVATE[..], &NEVER[..]].concat().join(" "),
    );
    let (tls, http) = (acl("req.ssl_sni,lower"), acl("var(txn.name)"));
    format!(
        "
# Connections are passed on as they are: nothing is decrypted. The proxy looks the name up itself, so
# a VM can't name an allowed site and have another address contacted.
backend {g}_refused
    stick-table type string len 100 size 200 expire 12h store gpc0
frontend {g}_tls
    mode tcp
    bind {ip}:443
    tcp-request inspect-delay 5s
{tls}    tcp-request content set-var(txn.name) req.ssl_sni,lower
    tcp-request content track-sc0 var(txn.name) table {g}_refused if {{ req.ssl_sni -m found }} !ok
    tcp-request content reject if {{ req.ssl_hello_type 1 }} !ok
    tcp-request content do-resolve(txn.ip,host,ipv4) var(txn.name) if ok
    tcp-request content reject if ok !{{ var(txn.ip) -m found }}
    tcp-request content reject if ok {{ var(txn.ip) -m ip {private} }}
    tcp-request content set-dst var(txn.ip) if ok
    tcp-request content accept if ok
    tcp-request content reject
    default_backend out_tls
frontend {g}_http
    mode http
    bind {ip}:80
    http-request set-var(txn.name) req.hdr(host),host_only,lower
{http}    http-request track-sc0 var(txn.name) table {g}_refused if !ok
    http-request deny unless ok
    http-request do-resolve(txn.ip,host,ipv4) var(txn.name)
    http-request deny deny_status 502 if !{{ var(txn.ip) -m found }}
    http-request deny if {{ var(txn.ip) -m ip {private} }}
    http-request set-dst var(txn.ip)
    default_backend out_http
"
    )
}

/// The names the proxy turned away lately, the newest first, from its answer to `show table`.
pub fn refused(table: &str) -> Vec<String> {
    let after = |line: &str, key: &str| {
        line.split_whitespace()
            .find_map(|w| w.strip_prefix(key))
            .map(str::to_owned)
    };
    let entry = |line: &str| {
        Some((
            after(line, "exp=")?.parse::<u64>().ok()?,
            after(line, "key=")?,
        ))
    };
    let mut names: Vec<_> = table
        .lines()
        .filter_map(entry)
        .filter(|(_, name)| site_name(name))
        .collect();
    names.sort_by(|a, b| b.cmp(a));
    names.into_iter().take(20).map(|(_, name)| name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(mode: &str, allow: Value) -> Result<Rules> {
        Rules::parse(&json!({ "mode": mode, "allow": allow }).to_string())
    }
    fn wrong(mode: &str, place: Value) -> String {
        rules(mode, json!([place]))
            .expect_err("refused")
            .to_string()
    }

    #[test]
    fn places_are_tidied_and_listed_once() {
        let r = rules("only", json!([
            { "to": " GitHub.com. ", "note": "code\nhosting" }, { "to": "github.com" }, { "to": "*.crates.io" },
            { "to": "192.168.7.9/24", "port": "8010, 80 8000-8009" }, { "to": "8.8.8.8/32", "port": "53", "proto": "udp" },
        ])).expect("fine");
        let all: Vec<_> = r.allow.iter().map(Place::what).collect();
        assert_eq!(
            all,
            [
                ("github.com", "", ""),
                ("*.crates.io", "", ""),
                ("192.168.7.0/24", "80,8000-8010", "tcp"),
                ("8.8.8.8", "53", "udp")
            ]
        );
        assert_eq!(r.allow[0].note, "code hosting");
        assert_eq!(
            Rules::parse(&serde_json::to_string(&r).expect("json")).expect("fine"),
            r
        );
    }

    #[test]
    fn what_makes_no_sense_is_refused() {
        for (mode, place, why) in [
            ("internet", json!({ "to": "github.com" }), "already allowed"),
            ("internet", json!({ "to": "8.8.8.8" }), "already allowed"),
            ("only", json!({ "to": "-bad.com" }), "not a site name"),
            (
                "only",
                json!({ "to": "a b.com\nacl ok always_true" }),
                "not a site name",
            ),
            ("only", json!({ "to": "localhost" }), "not a site name"),
            (
                "only",
                json!({ "to": "github.com", "port": "22" }),
                "ports 80 and 443",
            ),
            ("only", json!({ "to": "1.2.3" }), "not an address"),
            ("only", json!({ "to": "::1" }), "IPv4"),
            ("only", json!({ "to": "127.0.0.1" }), "can't be listed"),
            ("only", json!({ "to": "10.0.0.0/7" }), "can't be listed"),
            ("only", json!({ "to": "198.18.0.1" }), "can't be listed"),
            (
                "only",
                json!({ "to": "10.0.0.1", "port": "0" }),
                "not a port",
            ),
            (
                "only",
                json!({ "to": "10.0.0.1", "port": "9-8" }),
                "not a port",
            ),
            (
                "only",
                json!({ "to": "10.0.0.1", "proto": "udp" }),
                "tcp or udp",
            ),
            (
                "only",
                json!({ "to": "10.0.0.1", "port": "1", "proto": "icmp" }),
                "tcp or udp",
            ),
            ("only", json!({ "to": 5 }), "described in text"),
        ] {
            let said = wrong(mode, place.clone());
            assert!(said.contains(why), "{place}: {said}");
        }
        assert!(Rules::parse("{").is_err() && Rules::parse("{\"mode\":\"all\"}").is_err());
        assert!(rules("only", json!(vec![json!({ "to": "10.0.0.1" }); 101])).is_err());
    }

    #[test]
    fn the_internet_without_the_lan_but_for_one_port() {
        assert!(
            rules("internet", json!([]))
                .expect("fine")
                .plan(Group::Jobs)
                .shared
        );
        let plan = rules(
            "internet",
            json!([{ "to": "192.168.7.8", "port": "80" }, { "to": "10.0.0.0/8" }]),
        )
        .expect("fine")
        .plan(Group::Jobs);
        let lan = plan.egress[0]["destination"].as_str().expect("text");
        assert!(
            lan.starts_with("100.64.0.0/10,169.254.0.0/16,172.16.0.0/12,192.168.0.0/22,"),
            "{lan}"
        );
        assert!(!lan.contains("192.168.7.8,") && !lan.contains("10.0.0.0/8"));
        assert_eq!(plan.egress[1]["destination_port"], "1-79,81-65535");
        assert_eq!(
            plan.egress[2],
            json!({ "action": "reject", "destination": "192.168.7.8", "protocol": "udp", "destination_port": "1-65535", "state": "enabled" })
        );
        assert_eq!(
            (
                plan.egress[3]["protocol"].as_str(),
                plan.egress.len(),
                plan.default
            ),
            (Some("icmp4"), 4, "allow")
        );
    }

    #[test]
    fn only_what_is_listed_goes_through_the_groups_own_proxy() {
        let r = rules("only", json!([{ "to": "github.com" }, { "to": "*.github.com" }, { "to": "10.1.1.1", "port": "22" }])).expect("fine");
        let plan = r.plan(Group::Gpu);
        assert_eq!(
            (plan.default, plan.dns.as_str(), plan.shared),
            ("reject", "no-resolv\naddress=/#/198.18.0.2", false)
        );
        assert_eq!(
            plan.egress[1],
            json!({ "action": "allow", "destination": "10.1.1.1/32", "protocol": "tcp", "destination_port": "22", "state": "enabled" })
        );
        let config = proxy(&[(Group::Jobs, Rules::default()), (Group::Gpu, r)]);
        assert!(config.contains("bind 198.18.0.2:443") && !config.contains("198.18.0.1:"));
        assert!(config.contains("acl ok req.ssl_sni,lower -m str github.com\n    acl ok req.ssl_sni,lower -m end .github.com\n"));
        assert_eq!(proxy(&[(Group::Jobs, Rules::default())]), "");
        assert!(
            proxy(&[(Group::Sandbox, Rules::default_for(Group::Sandbox))])
                .contains("acl ok always_false")
        );
    }

    #[test]
    fn adding_is_told_from_taking_away() {
        let one = rules("only", json!([{ "to": "a.com" }])).expect("fine");
        let two = rules(
            "only",
            json!([{ "to": "b.com" }, { "to": "a.com", "note": "x" }]),
        )
        .expect("fine");
        assert!(
            two.only_add_to(&one) && !one.only_add_to(&two) && !Rules::default().only_add_to(&one)
        );
    }

    #[test]
    fn refused_names_come_newest_first() {
        let table = "# table: jobs_refused\n0x1: key=old.com use=0 exp=100 shard=0 gpc0=0\n0x2: key=new.com use=0 exp=900 gpc0=0\n0x3: key=<b> use=0 exp=5 gpc0=0\n";
        assert_eq!(refused(table), ["new.com", "old.com"]);
    }
}
