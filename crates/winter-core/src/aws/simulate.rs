//! Simulates traffic from an address through a flow graph (a Route 53 record's or the network
//! explorer's): which way it goes and where it stops.
//!
//! Each hop is checked with what AWS would check there:
//!
//! - a load balancer: its scheme (an internal one is not reachable from a public address) and
//!   state;
//! - a listener: its port (when one is given), the load balancer's security groups and the
//!   network ACLs of its subnets, inbound from the sender;
//! - listener rules, in order: host and path patterns (when given) and source addresses; the
//!   first rule that surely matches takes the request, and the ones before it that might match
//!   (they test something not given) are drawn as possible paths;
//! - targets: health, instance state, the load balancer's security groups outbound, the target's
//!   inbound, and the network ACLs on both sides (unless they share the subnet). What the target
//!   sees as the sender depends on the load balancer: an ALB (or classic) sends from its own
//!   addresses and security groups; an NLB keeps the client's address when client IP
//!   preservation is on (and its security groups, if it has any, can be referenced).
//!
//! Security group rules are stateful, so only the way in is checked; network ACLs are checked
//! that way too (not the replies). Prefix lists are not resolved: a rule that needs one leaves the
//! hop unknown rather than blocked.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;

use aws_sdk_ec2::types::Filter;
use futures::future::join_all;
use serde::{Deserialize, Serialize};

use super::flow::{FlowEdge, FlowKind, FlowNode, FlowTone, NetInfo, is_private};
use super::{Aws, aws_error};
use crate::{Error, Result};

/// What to send.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Packet {
    /// The client's address.
    pub source: String,
    /// Destination port at the entry (a listener's); every listener when none.
    pub port: Option<i32>,
    /// Host header and path, for listener rules; rules that test them are possible paths when
    /// not given.
    pub host: Option<String>,
    pub path: Option<String>,
}

// --- rules ---------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SgRule {
    /// `-1` (all), `tcp`, `udp`, `icmp` or a number.
    pub protocol: String,
    pub from: Option<i32>,
    pub to: Option<i32>,
    pub cidrs: Vec<String>,
    pub groups: Vec<String>,
    pub prefix_lists: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct GroupRules {
    pub ingress: Vec<SgRule>,
    pub egress: Vec<SgRule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AclEntry {
    pub number: i32,
    pub protocol: String,
    pub from: Option<i32>,
    pub to: Option<i32>,
    pub cidr: String,
    pub allow: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SubnetAcl {
    pub acl: String,
    pub inbound: Vec<AclEntry>,
    pub outbound: Vec<AclEntry>,
}

/// Rules of the security groups and subnets in a graph, and load balancers' addresses.
#[derive(Debug, Clone, Default)]
pub(crate) struct Policies {
    pub groups: HashMap<String, GroupRules>,
    pub subnets: HashMap<String, SubnetAcl>,
    /// By the description of the load balancer's interfaces (`ELB app/web/123`).
    pub lb_addresses: HashMap<String, Vec<String>>,
    pub errors: Vec<String>,
}

// --- the answer ----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Reach {
    /// Gets here and on.
    Pass,
    /// Stops here.
    Blocked,
    /// Gets here; whether it goes on could not be told.
    Unknown,
    /// Answered here (redirect, fixed response) or leaves what can be followed.
    Ends,
    /// Not reached.
    Unreached,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PathState {
    Taken,
    /// Taken if a condition not given matches.
    Maybe,
    /// Not taken (another rule, another port).
    Skipped,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeVerdict {
    pub id: String,
    pub reach: Reach,
    pub reason: Option<String>,
    /// What was checked here: `(what, outcome)`.
    pub checks: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EdgeVerdict {
    pub from: String,
    pub to: String,
    pub path: PathState,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Simulation {
    pub nodes: Vec<NodeVerdict>,
    pub edges: Vec<EdgeVerdict>,
    /// One line: where it ends up, or where it stops.
    pub summary: String,
    pub reached: usize,
    pub blocked: usize,
    /// Rules that could not be read.
    pub errors: Vec<String>,
}

// --- addresses -----------------------------------------------------------------------------

fn parse_cidr(cidr: &str) -> Option<(IpAddr, u32)> {
    let (ip, len) = match cidr.split_once('/') {
        Some((ip, len)) => (ip.parse::<IpAddr>().ok()?, len.parse::<u32>().ok()?),
        None => {
            let ip = cidr.parse::<IpAddr>().ok()?;
            (ip, if ip.is_ipv4() { 32 } else { 128 })
        }
    };
    Some((ip, len))
}

/// Whether `cidr` (or a single address) contains `ip`.
pub(crate) fn contains(cidr: &str, ip: &IpAddr) -> bool {
    let Some((net, len)) = parse_cidr(cidr) else {
        return false;
    };
    match (net, ip) {
        (IpAddr::V4(n), IpAddr::V4(i)) if len <= 32 => {
            let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
            u32::from(n) & mask == u32::from(*i) & mask
        }
        (IpAddr::V6(n), IpAddr::V6(i)) if len <= 128 => {
            let mask = if len == 0 {
                0
            } else {
                u128::MAX << (128 - len)
            };
            u128::from(n) & mask == u128::from(*i) & mask
        }
        _ => false,
    }
}

/// `*` and `?` patterns, as listener rules use them.
pub(crate) fn wildcard(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    // Classic two-pointer glob match with backtracking to the last `*`.
    let (mut i, mut j) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while j < t.len() {
        if i < p.len() && (p[i] == '?' || p[i] == t[j]) {
            i += 1;
            j += 1;
        } else if i < p.len() && p[i] == '*' {
            star = Some((i, j));
            i += 1;
        } else if let Some((si, sj)) = star {
            i = si + 1;
            j = sj + 1;
            star = Some((si, sj + 1));
        } else {
            return false;
        }
    }
    while i < p.len() && p[i] == '*' {
        i += 1;
    }
    i == p.len()
}

/// `tcp` unless the protocol is UDP only.
fn transport(protocol: Option<&str>) -> &'static str {
    match protocol.map(str::to_ascii_uppercase).as_deref() {
        Some("UDP") => "udp",
        _ => "tcp",
    }
}

fn protocol_matches(rule: &str, transport: &str) -> bool {
    match rule {
        "-1" | "all" => true,
        "tcp" | "6" => transport == "tcp",
        "udp" | "17" => transport == "udp",
        _ => false,
    }
}

fn port_matches(protocol: &str, from: Option<i32>, to: Option<i32>, port: Option<i32>) -> bool {
    if matches!(protocol, "-1" | "all") {
        return true;
    }
    let Some(port) = port else { return true };
    match (from, to) {
        (Some(f), Some(t)) if f >= 0 && t >= 0 => (f..=t).contains(&port),
        _ => true,
    }
}

fn port_text(transport: &str, port: Option<i32>) -> String {
    match port {
        Some(p) => format!("{transport} {p}"),
        None => format!("{transport} (any port)"),
    }
}

// --- checks --------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Check {
    Allow(String),
    Deny(String),
    Unknown(String),
}

/// Who sends at a hop: its addresses, its security groups (which rules may reference) and the
/// subnets it sends from.
#[derive(Debug, Clone, Default)]
struct Peer {
    ips: Vec<IpAddr>,
    groups: Vec<String>,
    subnets: Vec<String>,
    what: String,
}

fn ips(addresses: &[String]) -> Vec<IpAddr> {
    addresses.iter().filter_map(|a| a.parse().ok()).collect()
}

/// Whether `groups` let `peer` in (`ingress`) or out to it, on `port`.
fn group_check(
    p: &Policies,
    groups: &[String],
    peer: &Peer,
    transport: &str,
    port: Option<i32>,
    ingress: bool,
) -> Check {
    let way = if ingress { "from" } else { "to" };
    let what = port_text(transport, port);
    let mut missing = Vec::new();
    let mut rules: Vec<(&str, &SgRule)> = Vec::new();
    for g in groups {
        match p.groups.get(g) {
            Some(r) => {
                let list = if ingress { &r.ingress } else { &r.egress };
                rules.extend(list.iter().map(|rule| (g.as_str(), rule)));
            }
            None => missing.push(g.as_str()),
        }
    }
    let usable: Vec<(&str, &SgRule)> = rules
        .into_iter()
        .filter(|(_, r)| {
            protocol_matches(&r.protocol, transport)
                && port_matches(&r.protocol, r.from, r.to, port)
        })
        .collect();
    if let Some((g, r)) = usable
        .iter()
        .find(|(_, r)| r.groups.iter().any(|x| peer.groups.contains(x)))
    {
        let by = r.groups.iter().find(|x| peer.groups.contains(x)).unwrap();
        return Check::Allow(format!("{g} allows {what} {way} {by}"));
    }
    if peer.ips.is_empty() {
        return Check::Unknown(format!("addresses of {} not known", peer.what));
    }
    let mut allowed_by = None;
    let mut refused = Vec::new();
    for ip in &peer.ips {
        match usable
            .iter()
            .find_map(|(g, r)| r.cidrs.iter().find(|c| contains(c, ip)).map(|c| (*g, c)))
        {
            Some(hit) => {
                allowed_by.get_or_insert(hit);
            }
            None => refused.push(ip.to_string()),
        }
    }
    if refused.is_empty() {
        let (g, cidr) = allowed_by.expect("some address");
        return Check::Allow(format!("{g} allows {what} {way} {cidr}"));
    }
    if let Some((g, r)) = usable.iter().find(|(_, r)| !r.prefix_lists.is_empty()) {
        return Check::Unknown(format!(
            "{g} allows {what} {way} prefix list {} (not checked)",
            r.prefix_lists.join(", ")
        ));
    }
    if !missing.is_empty() {
        return Check::Unknown(format!("rules of {} not readable", missing.join(", ")));
    }
    Check::Deny(format!(
        "{} allow{} no {what} {way} {}",
        groups.join(", "),
        if groups.len() == 1 { "s" } else { "" },
        refused.join(", ")
    ))
}

/// Whether the network ACLs of `subnets` let `remote` in (`inbound`) or out to it. Subnets in
/// `same` hold the other side too, so their ACLs are not crossed.
fn acl_check(
    p: &Policies,
    subnets: &[String],
    same: &[String],
    remote: &[IpAddr],
    transport: &str,
    port: Option<i32>,
    inbound: bool,
) -> Option<Check> {
    let crossed: Vec<&String> = subnets.iter().filter(|s| !same.contains(s)).collect();
    if crossed.is_empty() {
        return None;
    }
    if remote.is_empty() {
        return Some(Check::Unknown(
            "addresses on the other side not known".into(),
        ));
    }
    let what = port_text(transport, port);
    let mut missing = Vec::new();
    let mut denied = Vec::new();
    for s in &crossed {
        let Some(acl) = p.subnets.get(*s) else {
            missing.push(s.as_str());
            continue;
        };
        let mut entries: Vec<&AclEntry> = if inbound { &acl.inbound } else { &acl.outbound }
            .iter()
            .collect();
        entries.sort_by_key(|e| e.number);
        for ip in remote {
            let hit = entries.iter().find(|e| {
                protocol_matches(&e.protocol, transport)
                    && port_matches(&e.protocol, e.from, e.to, port)
                    && contains(&e.cidr, ip)
            });
            match hit {
                Some(e) if e.allow => {}
                Some(e) => denied.push(format!(
                    "{} of {s} denies {what} {} {ip} (rule {})",
                    acl.acl,
                    if inbound { "from" } else { "to" },
                    e.number
                )),
                None => denied.push(format!(
                    "{} of {s} has no rule for {what} {} {ip}",
                    acl.acl,
                    if inbound { "from" } else { "to" }
                )),
            }
        }
    }
    Some(if let Some(d) = denied.into_iter().next() {
        Check::Deny(d)
    } else if !missing.is_empty() {
        Check::Unknown(format!(
            "network ACL of {} not readable",
            missing.join(", ")
        ))
    } else {
        Check::Allow(format!(
            "network ACL{} allow{} {what}",
            if crossed.len() == 1 { "" } else { "s" },
            if crossed.len() == 1 { "s" } else { "" }
        ))
    })
}

/// Combines checks: blocked by the first denial, else unknown by the first doubt, else passes.
fn verdict(checks: Vec<(String, Check)>) -> (Reach, Option<String>, Vec<(String, String)>) {
    let reach = if checks.iter().any(|(_, c)| matches!(c, Check::Deny(_))) {
        Reach::Blocked
    } else if checks.iter().any(|(_, c)| matches!(c, Check::Unknown(_))) {
        Reach::Unknown
    } else {
        Reach::Pass
    };
    let reason = checks.iter().find_map(|(_, c)| match (reach, c) {
        (Reach::Blocked, Check::Deny(r)) | (Reach::Unknown, Check::Unknown(r)) => Some(r.clone()),
        _ => None,
    });
    let shown = checks
        .into_iter()
        .map(|(what, c)| {
            let text = match c {
                Check::Allow(t) => format!("✓ {t}"),
                Check::Deny(t) => format!("✗ {t}"),
                Check::Unknown(t) => format!("? {t}"),
            };
            (what, text)
        })
        .collect();
    (reach, reason, shown)
}

// --- listener rules ------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Match {
    Yes,
    No(String),
    Maybe(String),
}

fn rule_match(conditions: &[(String, Vec<String>)], packet: &Packet, sender: &[IpAddr]) -> Match {
    let mut maybe = Vec::new();
    for (field, values) in conditions {
        let given = match field.as_str() {
            "host" => packet.host.as_deref().map(|h| {
                let h = h.to_ascii_lowercase();
                values.iter().any(|v| wildcard(&v.to_ascii_lowercase(), &h))
            }),
            "path" => packet
                .path
                .as_deref()
                .map(|p| values.iter().any(|v| wildcard(v, p))),
            "source" => Some(
                values
                    .iter()
                    .any(|v| sender.iter().any(|ip| contains(v, ip))),
            ),
            _ => None,
        };
        match given {
            Some(true) => {}
            Some(false) => return Match::No(format!("{field} is not {}", values.join(", "))),
            None => maybe.push(field.clone()),
        }
    }
    if maybe.is_empty() {
        Match::Yes
    } else {
        Match::Maybe(format!("if {} matches", maybe.join(" and ")))
    }
}

// --- the walk ------------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Ctx {
    sender: Peer,
    /// The load balancer the traffic is in, once past one.
    lb: Option<String>,
}

/// How a node is reached from its parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// Straight from the client.
    Entry,
    /// From a target group or a classic load balancer.
    Target,
    /// From the address that turned out to be it.
    Same,
    /// From a load balancer or listener (listener, target group, action).
    Inside,
}

fn role(parent: Option<&FlowNode>) -> Role {
    let Some(p) = parent else { return Role::Entry };
    match p.kind {
        FlowKind::TargetGroup => Role::Target,
        FlowKind::LoadBalancer
            if p.net.as_ref().and_then(|n| n.lb_type.as_deref()) == Some("classic") =>
        {
            Role::Target
        }
        FlowKind::LoadBalancer | FlowKind::Listener => Role::Inside,
        FlowKind::Ip | FlowKind::Interface => Role::Same,
        _ => Role::Entry,
    }
}

struct Walk<'a> {
    nodes: HashMap<&'a str, &'a FlowNode>,
    policies: &'a Policies,
    packet: &'a Packet,
    client: IpAddr,
}

fn no_net() -> NetInfo {
    NetInfo::default()
}

impl<'a> Walk<'a> {
    fn lb_peer(&self, lb: &FlowNode) -> Peer {
        let net = lb.net.clone().unwrap_or_default();
        let addresses = net
            .lb_interfaces
            .as_ref()
            .and_then(|d| self.policies.lb_addresses.get(d))
            .cloned()
            .unwrap_or_default();
        Peer {
            ips: ips(&addresses),
            groups: net.security_groups,
            subnets: net.subnets,
            what: format!("load balancer {}", lb.title),
        }
    }

    /// Who targets behind `group` see as the sender.
    fn behind(&self, group: &FlowNode, ctx: &Ctx) -> Peer {
        let Some(lb) = ctx.lb.as_deref().and_then(|id| self.nodes.get(id)) else {
            return ctx.sender.clone();
        };
        let lb_net = lb.net.clone().unwrap_or_default();
        match lb_net.lb_type.as_deref() {
            Some("network" | "gateway") => {
                let g = group.net.clone().unwrap_or_default();
                // Unset: AWS's default, on except for IP targets over TCP or TLS.
                let by_default = match g.target_type.as_deref() {
                    Some("ip") => matches!(
                        g.protocol.as_deref(),
                        Some("UDP" | "TCP_UDP" | "QUIC" | "TCP_QUIC")
                    ),
                    _ => true,
                };
                let preserve = g.preserve_client_ip.unwrap_or(by_default);
                if preserve {
                    Peer {
                        ips: ctx.sender.ips.clone(),
                        groups: lb_net.security_groups,
                        subnets: lb_net.subnets,
                        what: format!("{} via {}", ctx.sender.what, lb.title),
                    }
                } else {
                    self.lb_peer(lb)
                }
            }
            _ => self.lb_peer(lb),
        }
    }

    /// Checks to get into `node` (its security groups and subnets) from `sender`; for targets
    /// also the sender's way out.
    fn into(
        &self,
        node: &FlowNode,
        sender: &Peer,
        transport: &str,
        port: Option<i32>,
        outbound: bool,
    ) -> Vec<(String, Check)> {
        let net = node.net.clone().unwrap_or_else(no_net);
        let target = Peer {
            ips: ips(&net.addresses),
            groups: net.security_groups.clone(),
            subnets: net.subnets.clone(),
            what: node.title.clone(),
        };
        let mut checks = Vec::new();
        if outbound && !sender.groups.is_empty() {
            checks.push((
                "Sender's security groups, out".to_owned(),
                group_check(
                    self.policies,
                    &sender.groups,
                    &target,
                    transport,
                    port,
                    false,
                ),
            ));
        }
        if outbound
            && let Some(c) = acl_check(
                self.policies,
                &sender.subnets,
                &target.subnets,
                &target.ips,
                transport,
                port,
                false,
            )
        {
            checks.push(("Sender's network ACL, out".to_owned(), c));
        }
        if net.security_groups.is_empty() {
            checks.push((
                "Security groups".to_owned(),
                Check::Unknown(format!("security groups of {} not known", node.title)),
            ));
        } else {
            checks.push((
                "Security groups, in".to_owned(),
                group_check(
                    self.policies,
                    &net.security_groups,
                    sender,
                    transport,
                    port,
                    true,
                ),
            ));
        }
        if let Some(c) = acl_check(
            self.policies,
            &net.subnets,
            &sender.subnets,
            &sender.ips,
            transport,
            port,
            true,
        ) {
            checks.push(("Network ACL, in".to_owned(), c));
        }
        checks
    }

    /// What happens at `node`, reached from `parent` over `edge` with `ctx`.
    fn visit(
        &self,
        node: &FlowNode,
        parent: Option<&FlowNode>,
        edge: Option<&FlowEdge>,
        ctx: &Ctx,
    ) -> (Reach, Option<String>, Vec<(String, String)>, Ctx) {
        let net = node.net.clone().unwrap_or_else(no_net);
        let role = role(parent);
        let same = |reach: Reach, reason: Option<String>| (reach, reason, Vec::new(), ctx.clone());
        let bad = node.tone == Some(FlowTone::Bad);
        let sub = node.subtitle.clone();
        match node.kind {
            FlowKind::Record | FlowKind::Vpc | FlowKind::SecurityGroup => same(Reach::Pass, None),
            FlowKind::Host if bad || node.tone == Some(FlowTone::Off) => same(Reach::Blocked, sub),
            FlowKind::Host => same(Reach::Pass, None),
            FlowKind::Route | FlowKind::Gateway if bad => same(Reach::Blocked, sub),
            FlowKind::Route | FlowKind::Gateway => same(Reach::Pass, None),
            FlowKind::Service => same(Reach::Ends, Some("not followed further".into())),
            FlowKind::Action => same(Reach::Ends, sub),
            FlowKind::Note if bad => same(
                Reach::Blocked,
                Some(format!("{}: {}", node.title, sub.unwrap_or_default())),
            ),
            FlowKind::Note if node.title.starts_with("More") => same(Reach::Pass, sub),
            FlowKind::Note => same(
                Reach::Unknown,
                Some(format!("{}: {}", node.title, sub.unwrap_or_default())),
            ),
            FlowKind::Subnet => {
                if parent.is_none() {
                    return same(Reach::Pass, None);
                }
                let port = self.packet.port;
                let checks = acl_check(
                    self.policies,
                    &net.subnets,
                    &[],
                    &ctx.sender.ips,
                    "tcp",
                    port,
                    true,
                )
                .map(|c| vec![("Network ACL, in".to_owned(), c)])
                .unwrap_or_default();
                let (reach, reason, checks) = verdict(checks);
                (reach, reason, checks, ctx.clone())
            }
            FlowKind::LoadBalancer => {
                let mut next = ctx.clone();
                next.lb = Some(node.id.clone());
                if role == Role::Target {
                    return (Reach::Pass, None, Vec::new(), next);
                }
                if bad {
                    return (
                        Reach::Blocked,
                        Some(format!("state: {}", sub.unwrap_or_default())),
                        Vec::new(),
                        next,
                    );
                }
                let mut checks = Vec::new();
                let internal = net.scheme.as_deref() == Some("internal");
                if internal && !is_private(&self.client.to_string()) {
                    checks.push((
                        "Scheme".to_owned(),
                        Check::Deny(format!(
                            "internal load balancer: not reachable from {}",
                            self.client
                        )),
                    ));
                } else if let Some(s) = &net.scheme {
                    checks.push(("Scheme".to_owned(), Check::Allow(s.clone())));
                }
                if net.lb_type.as_deref() == Some("classic") {
                    // No listener nodes: check the way in here, then send from the load balancer.
                    match self.packet.port {
                        Some(p) if !net.ports.is_empty() && !net.ports.contains(&p) => {
                            let ports: Vec<String> =
                                net.ports.iter().map(|p| p.to_string()).collect();
                            checks.push((
                                "Listeners".to_owned(),
                                Check::Deny(format!("listens on {}, not {p}", ports.join(", "))),
                            ));
                        }
                        port => {
                            let port = port.or(net.ports.first().copied());
                            checks.extend(self.lb_in(node, &ctx.sender, "tcp", port));
                        }
                    }
                    next.sender = self.lb_peer(node);
                }
                let (reach, reason, checks) = verdict(checks);
                (reach, reason, checks, next)
            }
            FlowKind::Listener => {
                let lb = parent.expect("listeners have a load balancer");
                if let (Some(want), Some(port)) = (self.packet.port, net.port)
                    && want != port
                {
                    return same(
                        Reach::Unreached,
                        Some(format!("listens on {port}, not {want}")),
                    );
                }
                let transport = transport(net.protocol.as_deref());
                let checks = self.lb_in(lb, &ctx.sender, transport, net.port);
                let (reach, reason, checks) = verdict(checks);
                (reach, reason, checks, ctx.clone())
            }
            FlowKind::TargetGroup => {
                let sender = self.behind(node, ctx);
                let checks = vec![("Targets see".to_owned(), sender.what.clone())];
                let next = Ctx {
                    sender,
                    lb: ctx.lb.clone(),
                };
                (Reach::Pass, None, checks, next)
            }
            FlowKind::Lambda => same(Reach::Pass, None),
            FlowKind::Instance | FlowKind::Ip | FlowKind::Interface => {
                if role == Role::Same {
                    return same(Reach::Pass, Some("checked at its address".into()));
                }
                if let Some(state) = net.state.as_deref()
                    && state != "running"
                {
                    return same(Reach::Blocked, Some(format!("instance is {state}")));
                }
                if node.net.is_none() {
                    let why = if node.tone == Some(FlowTone::Off) {
                        sub.unwrap_or_else(|| "not found".into())
                    } else {
                        "security groups not known".into()
                    };
                    return same(Reach::Unknown, Some(why));
                }
                let (port, outbound) = match role {
                    Role::Target => (
                        edge.and_then(|e| e.port)
                            .or(parent.and_then(|p| p.net.as_ref()?.port)),
                        true,
                    ),
                    _ => (self.packet.port, false),
                };
                let transport = transport(
                    parent
                        .and_then(|p| p.net.as_ref()?.protocol.clone())
                        .as_deref(),
                );
                let checks = self.into(node, &ctx.sender, transport, port, outbound);
                let (reach, reason, checks) = verdict(checks);
                (reach, reason, checks, ctx.clone())
            }
        }
    }

    /// Checks to get into load balancer `lb` from `sender` on `port`.
    fn lb_in(
        &self,
        lb: &FlowNode,
        sender: &Peer,
        transport: &str,
        port: Option<i32>,
    ) -> Vec<(String, Check)> {
        let net = lb.net.clone().unwrap_or_default();
        let mut checks = Vec::new();
        if net.security_groups.is_empty() {
            if net.lb_type.as_deref() == Some("network") {
                checks.push((
                    "Security groups".to_owned(),
                    Check::Allow("none on this NLB: targets decide".into()),
                ));
            }
        } else {
            checks.push((
                "Load balancer's security groups, in".to_owned(),
                group_check(
                    self.policies,
                    &net.security_groups,
                    sender,
                    transport,
                    port,
                    true,
                ),
            ));
        }
        if let Some(c) = acl_check(
            self.policies,
            &net.subnets,
            &sender.subnets,
            &sender.ips,
            transport,
            port,
            true,
        ) {
            checks.push(("Network ACL, in".to_owned(), c));
        }
        checks
    }
}

/// Simulates `packet` through the graph with the rules in `policies`.
pub(crate) fn evaluate(
    nodes: &[FlowNode],
    edges: &[FlowEdge],
    policies: &Policies,
    packet: &Packet,
) -> Result<Simulation> {
    let client: IpAddr = packet
        .source
        .trim()
        .parse()
        .map_err(|_| Error::Aws(format!("{} is not an IP address", packet.source)))?;
    let walk = Walk {
        nodes: nodes.iter().map(|n| (n.id.as_str(), n)).collect(),
        policies,
        packet,
        client,
    };
    let mut incoming: HashMap<&str, Vec<&FlowEdge>> = HashMap::new();
    let mut outgoing: HashMap<&str, Vec<&FlowEdge>> = HashMap::new();
    for e in edges {
        if walk.nodes.contains_key(e.from.as_str()) && walk.nodes.contains_key(e.to.as_str()) {
            incoming.entry(e.to.as_str()).or_default().push(e);
            outgoing.entry(e.from.as_str()).or_default().push(e);
        }
    }
    let mut order: Vec<&FlowNode> = nodes.iter().collect();
    order.sort_by_key(|n| n.depth);

    let start = Ctx {
        sender: Peer {
            ips: vec![client],
            what: client.to_string(),
            ..Peer::default()
        },
        lb: None,
    };
    let mut ctxs: HashMap<&str, Ctx> = HashMap::new();
    let mut paths: HashMap<(&str, &str), (PathState, Option<String>)> = HashMap::new();
    let mut verdicts: Vec<NodeVerdict> = Vec::new();
    let mut done: HashSet<&str> = HashSet::new();

    for node in order {
        let id = node.id.as_str();
        if !done.insert(id) {
            continue;
        }
        let ins = incoming.get(id).cloned().unwrap_or_default();
        let (reach, reason, checks, ctx) = if ins.is_empty() {
            walk.visit(node, None, None, &start)
        } else {
            let open = ins.iter().find(|e| {
                ctxs.contains_key(e.from.as_str())
                    && matches!(
                        paths.get(&(e.from.as_str(), id)),
                        Some((PathState::Taken | PathState::Maybe, _))
                    )
            });
            match open {
                Some(e) => {
                    let parent = walk.nodes[e.from.as_str()];
                    walk.visit(node, Some(parent), Some(e), &ctxs[e.from.as_str()])
                }
                None => {
                    let stopped =
                        ins.iter()
                            .find_map(|e| match paths.get(&(e.from.as_str(), id)) {
                                Some((PathState::Blocked, r)) => Some(r.clone()),
                                _ => None,
                            });
                    let (reach, reason) = match stopped {
                        Some(r) => (Reach::Blocked, r),
                        None => (
                            Reach::Unreached,
                            ins.iter().find_map(|e| {
                                paths
                                    .get(&(e.from.as_str(), id))
                                    .and_then(|(_, r)| r.clone())
                            }),
                        ),
                    };
                    verdicts.push(NodeVerdict {
                        id: id.to_owned(),
                        reach,
                        reason,
                        checks: Vec::new(),
                    });
                    continue;
                }
            }
        };
        let goes_on = matches!(reach, Reach::Pass | Reach::Unknown);
        verdicts.push(NodeVerdict {
            id: id.to_owned(),
            reach,
            reason,
            checks,
        });
        if !goes_on {
            continue;
        }
        let outs = outgoing.get(id).cloned().unwrap_or_default();
        if node.kind == FlowKind::Listener {
            let mut routed: Vec<&FlowEdge> = outs.clone();
            routed.sort_by_key(|e| e.route.as_ref().map_or(u32::MAX, |r| r.order));
            let mut taken: Option<u32> = None;
            for e in routed {
                let Some(route) = &e.route else {
                    paths.insert((id, e.to.as_str()), (PathState::Taken, None));
                    continue;
                };
                let state = match taken {
                    Some(o) if o != route.order => (
                        PathState::Skipped,
                        Some("an earlier rule takes the request".to_owned()),
                    ),
                    _ => match rule_match(&route.conditions, packet, &ctx.sender.ips) {
                        Match::Yes => {
                            taken = Some(route.order);
                            (PathState::Taken, None)
                        }
                        Match::No(r) => (PathState::Skipped, Some(r)),
                        Match::Maybe(r) => (PathState::Maybe, Some(r)),
                    },
                };
                paths.insert((id, e.to.as_str()), state);
            }
        } else {
            for e in outs {
                let state = match e.tone {
                    Some(FlowTone::Bad | FlowTone::Off) => (
                        PathState::Blocked,
                        Some(format!(
                            "target {}",
                            e.label.clone().unwrap_or_else(|| "unhealthy".into())
                        )),
                    ),
                    Some(FlowTone::Pending) => (
                        PathState::Maybe,
                        Some(format!(
                            "target {}",
                            e.label.clone().unwrap_or_else(|| "not ready".into())
                        )),
                    ),
                    _ => (PathState::Taken, None),
                };
                paths.insert((id, e.to.as_str()), state);
            }
        }
        ctxs.insert(id, ctx);
    }

    let reached = verdicts
        .iter()
        .filter(|v| {
            v.reach == Reach::Pass
                && walk.nodes.get(v.id.as_str()).is_some_and(|n| {
                    matches!(
                        n.kind,
                        FlowKind::Instance | FlowKind::Ip | FlowKind::Interface | FlowKind::Lambda
                    )
                })
        })
        .count();
    let blocked: Vec<&NodeVerdict> = verdicts
        .iter()
        .filter(|v| v.reach == Reach::Blocked)
        .collect();
    let summary = match (reached, blocked.first()) {
        (0, Some(b)) => format!(
            "Blocked at {}: {}",
            walk.nodes[b.id.as_str()].title,
            b.reason.clone().unwrap_or_default()
        ),
        (0, None) => "Reaches no target".to_owned(),
        (n, None) => format!("Reaches {n} target{}", if n == 1 { "" } else { "s" }),
        (n, Some(_)) => format!(
            "Reaches {n} target{}; blocked at {} point{}",
            if n == 1 { "" } else { "s" },
            blocked.len(),
            if blocked.len() == 1 { "" } else { "s" }
        ),
    };
    let blocked = blocked.len();
    let edges = edges
        .iter()
        .filter_map(|e| {
            let (path, reason) = paths.get(&(e.from.as_str(), e.to.as_str()))?.clone();
            Some(EdgeVerdict {
                from: e.from.clone(),
                to: e.to.clone(),
                path,
                reason,
            })
        })
        .collect();
    Ok(Simulation {
        nodes: verdicts,
        edges,
        summary,
        reached,
        blocked,
        errors: policies.errors.clone(),
    })
}

// --- reading the rules ---------------------------------------------------------------------

#[derive(Default)]
struct Wanted {
    groups: HashSet<String>,
    subnets: HashSet<String>,
    lbs: HashSet<String>,
}

fn sg_rules(permissions: &[aws_sdk_ec2::types::IpPermission]) -> Vec<SgRule> {
    permissions
        .iter()
        .map(|p| SgRule {
            protocol: p.ip_protocol().unwrap_or("-1").to_owned(),
            from: p.from_port(),
            to: p.to_port(),
            cidrs: p
                .ip_ranges()
                .iter()
                .filter_map(|r| r.cidr_ip().map(str::to_owned))
                .chain(
                    p.ipv6_ranges()
                        .iter()
                        .filter_map(|r| r.cidr_ipv6().map(str::to_owned)),
                )
                .collect(),
            groups: p
                .user_id_group_pairs()
                .iter()
                .filter_map(|g| g.group_id().map(str::to_owned))
                .collect(),
            prefix_lists: p
                .prefix_list_ids()
                .iter()
                .filter_map(|l| l.prefix_list_id().map(str::to_owned))
                .collect(),
        })
        .collect()
}

impl Aws {
    async fn read_policies(&self, profile: &str, region: &str, wanted: &Wanted) -> Policies {
        let ec2 = aws_sdk_ec2::Client::new(&self.config(profile, region).await);
        let mut p = Policies::default();
        let filter = |name: &str, values: &HashSet<String>| {
            Filter::builder()
                .name(name)
                .set_values(Some(values.iter().cloned().collect()))
                .build()
        };
        let groups = async {
            if wanted.groups.is_empty() {
                return Ok(Vec::new());
            }
            let mut pages = ec2
                .describe_security_groups()
                .filters(filter("group-id", &wanted.groups))
                .into_paginator()
                .send();
            let mut all = Vec::new();
            while let Some(page) = pages.next().await {
                all.extend(page.map_err(aws_error)?.security_groups().iter().cloned());
            }
            Ok::<_, Error>(all)
        };
        let acls = async {
            if wanted.subnets.is_empty() {
                return Ok(Vec::new());
            }
            let mut pages = ec2
                .describe_network_acls()
                .filters(filter("association.subnet-id", &wanted.subnets))
                .into_paginator()
                .send();
            let mut all = Vec::new();
            while let Some(page) = pages.next().await {
                all.extend(page.map_err(aws_error)?.network_acls().iter().cloned());
            }
            Ok::<_, Error>(all)
        };
        let addresses = async {
            if wanted.lbs.is_empty() {
                return Ok(Vec::new());
            }
            let mut pages = ec2
                .describe_network_interfaces()
                .filters(filter("description", &wanted.lbs))
                .into_paginator()
                .send();
            let mut all = Vec::new();
            while let Some(page) = pages.next().await {
                all.extend(
                    page.map_err(aws_error)?
                        .network_interfaces()
                        .iter()
                        .cloned(),
                );
            }
            Ok::<_, Error>(all)
        };
        let (groups, acls, addresses) = tokio::join!(groups, acls, addresses);
        let at = format!("{profile} {region}");
        match groups {
            Ok(groups) => {
                for g in groups {
                    if let Some(id) = g.group_id() {
                        p.groups.insert(
                            id.to_owned(),
                            GroupRules {
                                ingress: sg_rules(g.ip_permissions()),
                                egress: sg_rules(g.ip_permissions_egress()),
                            },
                        );
                    }
                }
            }
            Err(e) => p.errors.push(format!("security groups ({at}): {e}")),
        }
        match acls {
            Ok(acls) => {
                for acl in acls {
                    let entries = |egress: bool| -> Vec<AclEntry> {
                        acl.entries()
                            .iter()
                            .filter(|e| e.egress() == Some(egress))
                            .filter_map(|e| {
                                Some(AclEntry {
                                    number: e.rule_number()?,
                                    protocol: e.protocol().unwrap_or("-1").to_owned(),
                                    from: e.port_range().and_then(|r| r.from()),
                                    to: e.port_range().and_then(|r| r.to()),
                                    cidr: e
                                        .cidr_block()
                                        .or(e.ipv6_cidr_block())
                                        .unwrap_or_default()
                                        .to_owned(),
                                    allow: e.rule_action().is_some_and(|a| a.as_str() == "allow"),
                                })
                            })
                            .collect()
                    };
                    let rules = SubnetAcl {
                        acl: acl.network_acl_id().unwrap_or_default().to_owned(),
                        inbound: entries(false),
                        outbound: entries(true),
                    };
                    for a in acl.associations() {
                        if let Some(s) = a.subnet_id() {
                            p.subnets.insert(s.to_owned(), rules.clone());
                        }
                    }
                }
            }
            Err(e) => p.errors.push(format!("network ACLs ({at}): {e}")),
        }
        match addresses {
            Ok(enis) => {
                for eni in enis {
                    let (Some(d), Some(ip)) = (eni.description(), eni.private_ip_address()) else {
                        continue;
                    };
                    p.lb_addresses
                        .entry(d.to_owned())
                        .or_default()
                        .push(ip.to_owned());
                }
            }
            Err(e) => p
                .errors
                .push(format!("load balancer addresses ({at}): {e}")),
        }
        p
    }

    /// Simulates `packet` through a graph sent by [`Aws::record_flow`] or
    /// [`Aws::network_flow`], reading the security groups and network ACLs it needs from the
    /// accounts the nodes are in.
    pub async fn simulate(
        &self,
        nodes: &[FlowNode],
        edges: &[FlowEdge],
        packet: &Packet,
    ) -> Result<Simulation> {
        packet
            .source
            .trim()
            .parse::<IpAddr>()
            .map_err(|_| Error::Aws(format!("{} is not an IP address", packet.source)))?;
        let mut wanted: HashMap<(String, String), Wanted> = HashMap::new();
        for n in nodes {
            let Some(net) = &n.net else { continue };
            if net.profile.is_empty() {
                continue;
            }
            let w = wanted
                .entry((net.profile.clone(), net.region.clone()))
                .or_default();
            w.groups.extend(net.security_groups.iter().cloned());
            w.subnets.extend(net.subnets.iter().cloned());
            w.lbs.extend(net.lb_interfaces.iter().cloned());
        }
        let read = join_all(
            wanted
                .iter()
                .map(|((profile, region), w)| self.read_policies(profile, region, w)),
        )
        .await;
        let mut policies = Policies::default();
        for p in read {
            policies.groups.extend(p.groups);
            policies.subnets.extend(p.subnets);
            for (k, v) in p.lb_addresses {
                policies.lb_addresses.entry(k).or_default().extend(v);
            }
            policies.errors.extend(p.errors);
        }
        evaluate(nodes, edges, &policies, packet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aws::RouteInfo;

    fn net(f: impl FnOnce(&mut NetInfo)) -> Option<NetInfo> {
        let mut n = NetInfo {
            profile: "a".into(),
            region: "ap-southeast-1".into(),
            ..NetInfo::default()
        };
        f(&mut n);
        Some(n)
    }

    fn node(id: &str, kind: FlowKind, depth: u32, net: Option<NetInfo>) -> FlowNode {
        FlowNode {
            id: id.into(),
            kind,
            title: id.into(),
            subtitle: None,
            tone: None,
            facts: vec![],
            account: None,
            depth,
            net,
        }
    }

    fn edge(from: &str, to: &str) -> FlowEdge {
        FlowEdge {
            from: from.into(),
            to: to.into(),
            label: None,
            tone: None,
            cross: false,
            port: None,
            route: None,
        }
    }

    fn rule(protocol: &str, port: i32, cidr: &str, group: &str) -> SgRule {
        SgRule {
            protocol: protocol.into(),
            from: Some(port),
            to: Some(port),
            cidrs: (!cidr.is_empty())
                .then(|| cidr.to_owned())
                .into_iter()
                .collect(),
            groups: (!group.is_empty())
                .then(|| group.to_owned())
                .into_iter()
                .collect(),
            prefix_lists: vec![],
        }
    }

    fn all_out() -> Vec<SgRule> {
        vec![SgRule {
            protocol: "-1".into(),
            cidrs: vec!["0.0.0.0/0".into()],
            ..SgRule::default()
        }]
    }

    fn open_acl() -> SubnetAcl {
        let all = |allow| {
            vec![
                AclEntry {
                    number: 100,
                    protocol: "-1".into(),
                    from: None,
                    to: None,
                    cidr: "0.0.0.0/0".into(),
                    allow,
                },
                AclEntry {
                    number: 32767,
                    protocol: "-1".into(),
                    from: None,
                    to: None,
                    cidr: "0.0.0.0/0".into(),
                    allow: false,
                },
            ]
        };
        SubnetAcl {
            acl: "acl-1".into(),
            inbound: all(true),
            outbound: all(true),
        }
    }

    /// ALB `lb` (sg-lb, subnet-lb) → listener HTTPS 443 → rules: path /api/* → `api`,
    /// default → `web`; `web` (instance, port 80) → i-1 (healthy) and i-2 (unhealthy); `api`
    /// (ip) → 10.0.2.9.
    fn graph(scheme: &str) -> (Vec<FlowNode>, Vec<FlowEdge>) {
        let nodes = vec![
            node(
                "lb",
                FlowKind::LoadBalancer,
                0,
                net(|n| {
                    n.scheme = Some(scheme.into());
                    n.lb_type = Some("application".into());
                    n.security_groups = vec!["sg-lb".into()];
                    n.subnets = vec!["subnet-lb".into()];
                    n.lb_interfaces = Some("ELB app/lb/1".into());
                }),
            ),
            node(
                "l443",
                FlowKind::Listener,
                1,
                net(|n| {
                    n.port = Some(443);
                    n.protocol = Some("HTTPS".into());
                }),
            ),
            node(
                "api",
                FlowKind::TargetGroup,
                2,
                net(|n| n.port = Some(8080)),
            ),
            node("web", FlowKind::TargetGroup, 2, net(|n| n.port = Some(80))),
            node(
                "i-1",
                FlowKind::Instance,
                3,
                net(|n| {
                    n.state = Some("running".into());
                    n.security_groups = vec!["sg-app".into()];
                    n.subnets = vec!["subnet-app".into()];
                    n.addresses = vec!["10.0.2.5".into()];
                }),
            ),
            node(
                "i-2",
                FlowKind::Instance,
                3,
                net(|n| {
                    n.state = Some("running".into());
                    n.security_groups = vec!["sg-app".into()];
                    n.subnets = vec!["subnet-app".into()];
                    n.addresses = vec!["10.0.2.6".into()];
                }),
            ),
            node(
                "10.0.2.9",
                FlowKind::Ip,
                3,
                net(|n| {
                    n.security_groups = vec!["sg-api".into()];
                    n.subnets = vec!["subnet-app".into()];
                    n.addresses = vec!["10.0.2.9".into()];
                }),
            ),
        ];
        let routed = |to: &str, order: u32, conditions: Vec<(String, Vec<String>)>| FlowEdge {
            route: Some(RouteInfo { order, conditions }),
            ..edge("l443", to)
        };
        let target = |from: &str, to: &str, port: i32, tone: FlowTone| FlowEdge {
            port: Some(port),
            tone: Some(tone),
            label: Some(format!(":{port} · {tone:?}")),
            ..edge(from, to)
        };
        let edges = vec![
            edge("lb", "l443"),
            routed("api", 0, vec![("path".into(), vec!["/api/*".into()])]),
            routed("web", 1, vec![]),
            target("web", "i-1", 80, FlowTone::Ok),
            target("web", "i-2", 80, FlowTone::Bad),
            target("api", "10.0.2.9", 8080, FlowTone::Ok),
        ];
        (nodes, edges)
    }

    fn policies() -> Policies {
        let mut p = Policies::default();
        p.groups.insert(
            "sg-lb".into(),
            GroupRules {
                ingress: vec![rule("tcp", 443, "0.0.0.0/0", "")],
                egress: all_out(),
            },
        );
        p.groups.insert(
            "sg-app".into(),
            GroupRules {
                ingress: vec![rule("tcp", 80, "", "sg-lb")],
                egress: all_out(),
            },
        );
        // Lets the VPC in, but on the wrong port.
        p.groups.insert(
            "sg-api".into(),
            GroupRules {
                ingress: vec![rule("tcp", 9090, "10.0.0.0/16", "")],
                egress: all_out(),
            },
        );
        p.subnets.insert("subnet-lb".into(), open_acl());
        p.subnets.insert("subnet-app".into(), open_acl());
        p.lb_addresses.insert(
            "ELB app/lb/1".into(),
            vec!["10.0.1.10".into(), "10.0.1.11".into()],
        );
        p
    }

    fn sim(nodes: &[FlowNode], edges: &[FlowEdge], p: &Policies, packet: Packet) -> Simulation {
        evaluate(nodes, edges, p, &packet).unwrap()
    }

    fn packet(source: &str) -> Packet {
        Packet {
            source: source.into(),
            ..Packet::default()
        }
    }

    fn reach(s: &Simulation, id: &str) -> (Reach, Option<String>) {
        let v = s.nodes.iter().find(|v| v.id == id).unwrap();
        (v.reach, v.reason.clone())
    }

    fn path(s: &Simulation, from: &str, to: &str) -> PathState {
        s.edges
            .iter()
            .find(|e| e.from == from && e.to == to)
            .unwrap()
            .path
    }

    #[test]
    fn matches_addresses_and_patterns() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(contains("10.0.0.0/8", &ip("10.200.1.1")));
        assert!(!contains("10.0.0.0/16", &ip("10.1.0.1")));
        assert!(contains("0.0.0.0/0", &ip("8.8.8.8")));
        assert!(contains("203.0.113.5/32", &ip("203.0.113.5")));
        assert!(contains("2001:db8::/32", &ip("2001:db8::1")));
        assert!(!contains("2001:db8::/32", &ip("10.0.0.1")));
        assert!(wildcard("/api/*", "/api/v1/users"));
        assert!(wildcard("*.example.com", "a.b.example.com"));
        assert!(!wildcard("/api/*", "/web"));
        assert!(wildcard("/v?/x", "/v1/x"));
    }

    #[test]
    fn follows_the_default_rule_to_healthy_targets() {
        let (nodes, edges) = graph("internet-facing");
        let s = sim(
            &nodes,
            &edges,
            &policies(),
            Packet {
                path: Some("/home".into()),
                ..packet("203.0.113.5")
            },
        );
        assert_eq!(reach(&s, "l443").0, Reach::Pass);
        assert_eq!(path(&s, "l443", "api"), PathState::Skipped);
        assert_eq!(path(&s, "l443", "web"), PathState::Taken);
        // i-1 lets the load balancer's group in; i-2 is unhealthy.
        assert_eq!(reach(&s, "i-1").0, Reach::Pass);
        assert_eq!(path(&s, "web", "i-2"), PathState::Blocked);
        assert_eq!(reach(&s, "i-2").0, Reach::Blocked);
        assert_eq!(reach(&s, "api").0, Reach::Unreached);
        assert_eq!(s.reached, 1);
    }

    #[test]
    fn a_path_rule_takes_the_request_and_the_target_refuses_it() {
        let (nodes, edges) = graph("internet-facing");
        let s = sim(
            &nodes,
            &edges,
            &policies(),
            Packet {
                path: Some("/api/users".into()),
                ..packet("203.0.113.5")
            },
        );
        assert_eq!(path(&s, "l443", "api"), PathState::Taken);
        assert_eq!(path(&s, "l443", "web"), PathState::Skipped);
        // sg-api allows 9090 only: the ALB's addresses are refused on 8080.
        let (r, why) = reach(&s, "10.0.2.9");
        assert_eq!(r, Reach::Blocked);
        assert!(why.unwrap().contains("allows no tcp 8080 from 10.0.1.10"));
        assert!(
            s.summary.starts_with("Blocked at 10.0.2.9"),
            "{}",
            s.summary
        );
    }

    #[test]
    fn without_a_path_rules_that_test_one_are_possible() {
        let (nodes, edges) = graph("internet-facing");
        let s = sim(&nodes, &edges, &policies(), packet("203.0.113.5"));
        assert_eq!(path(&s, "l443", "api"), PathState::Maybe);
        assert_eq!(path(&s, "l443", "web"), PathState::Taken);
    }

    #[test]
    fn the_load_balancer_group_refuses_the_source() {
        let (nodes, edges) = graph("internet-facing");
        let mut p = policies();
        p.groups.get_mut("sg-lb").unwrap().ingress = vec![rule("tcp", 443, "10.0.0.0/8", "")];
        let s = sim(&nodes, &edges, &p, packet("203.0.113.5"));
        let (r, why) = reach(&s, "l443");
        assert_eq!(r, Reach::Blocked);
        assert_eq!(
            why.as_deref(),
            Some("sg-lb allows no tcp 443 from 203.0.113.5")
        );
        assert_eq!(reach(&s, "web").0, Reach::Unreached);
        // From inside the VPC it gets through.
        let s = sim(&nodes, &edges, &p, packet("10.9.9.9"));
        assert_eq!(reach(&s, "l443").0, Reach::Pass);
    }

    #[test]
    fn an_internal_load_balancer_is_not_reachable_from_outside() {
        let (nodes, edges) = graph("internal");
        let s = sim(&nodes, &edges, &policies(), packet("8.8.8.8"));
        assert_eq!(reach(&s, "lb").0, Reach::Blocked);
        assert_eq!(reach(&s, "l443").0, Reach::Unreached);
        let s = sim(&nodes, &edges, &policies(), packet("10.1.2.3"));
        assert_eq!(reach(&s, "lb").0, Reach::Pass);
    }

    #[test]
    fn another_port_skips_the_listener() {
        let (nodes, edges) = graph("internet-facing");
        let s = sim(
            &nodes,
            &edges,
            &policies(),
            Packet {
                port: Some(80),
                ..packet("203.0.113.5")
            },
        );
        let (r, why) = reach(&s, "l443");
        assert_eq!(
            (r, why.as_deref()),
            (Reach::Unreached, Some("listens on 443, not 80"))
        );
        assert_eq!(s.reached, 0);
    }

    #[test]
    fn a_network_acl_denies_the_load_balancer() {
        let (nodes, edges) = graph("internet-facing");
        let mut p = policies();
        let acl = p.subnets.get_mut("subnet-app").unwrap();
        acl.inbound.insert(
            0,
            AclEntry {
                number: 50,
                protocol: "6".into(),
                from: Some(80),
                to: Some(80),
                cidr: "10.0.1.0/24".into(),
                allow: false,
            },
        );
        let s = sim(&nodes, &edges, &p, packet("203.0.113.5"));
        let (r, why) = reach(&s, "i-1");
        assert_eq!(r, Reach::Blocked);
        assert!(
            why.unwrap()
                .contains("acl-1 of subnet-app denies tcp 80 from 10.0.1.10 (rule 50)")
        );
    }

    #[test]
    fn an_nlb_passes_the_client_on() {
        let nodes = vec![
            node(
                "nlb",
                FlowKind::LoadBalancer,
                0,
                net(|n| {
                    n.scheme = Some("internet-facing".into());
                    n.lb_type = Some("network".into());
                    n.subnets = vec!["subnet-lb".into()];
                }),
            ),
            node("tcp", FlowKind::Listener, 1, net(|n| n.port = Some(443))),
            node(
                "tg",
                FlowKind::TargetGroup,
                2,
                net(|n| {
                    n.port = Some(443);
                    n.target_type = Some("instance".into());
                }),
            ),
            node(
                "i-1",
                FlowKind::Instance,
                3,
                net(|n| {
                    n.state = Some("running".into());
                    n.security_groups = vec!["sg-app".into()];
                    n.subnets = vec!["subnet-app".into()];
                    n.addresses = vec!["10.0.2.5".into()];
                }),
            ),
        ];
        let edges = vec![
            edge("nlb", "tcp"),
            FlowEdge {
                route: Some(RouteInfo {
                    order: 0,
                    conditions: vec![],
                }),
                ..edge("tcp", "tg")
            },
            FlowEdge {
                port: Some(443),
                tone: Some(FlowTone::Ok),
                ..edge("tg", "i-1")
            },
        ];
        let mut p = policies();
        p.groups.get_mut("sg-app").unwrap().ingress = vec![rule("tcp", 443, "198.51.100.0/24", "")];
        let s = sim(&nodes, &edges, &p, packet("198.51.100.7"));
        assert_eq!(reach(&s, "i-1").0, Reach::Pass, "{:?}", reach(&s, "i-1"));
        let s = sim(&nodes, &edges, &p, packet("203.0.113.5"));
        assert_eq!(
            reach(&s, "i-1"),
            (
                Reach::Blocked,
                Some("sg-app allows no tcp 443 from 203.0.113.5".into())
            )
        );
    }

    #[test]
    fn not_an_address_is_an_error() {
        let (nodes, edges) = graph("internal");
        assert!(evaluate(&nodes, &edges, &policies(), &packet("nope")).is_err());
    }
}
