//! Where a Route 53 record leads: its alias or CNAME target, the load balancer behind it, that
//! balancer's listeners and rules, the target groups they forward to and the targets in them
//! (instances, IPs, Lambda functions, or another load balancer, followed in turn). Plain A
//! records are matched to the network interface that owns the address.
//!
//! What is not in the record's own account is looked for in the accounts of every other profile
//! in the AWS config (one profile per account): a load balancer by the name in its DNS name, a
//! host name in their hosted zones, a public address in their interfaces. Profiles that cannot
//! sign in are skipped and listed.
//!
//! The trace is breadth first and streamed: each step sends the nodes and edges it found, so the
//! GUI draws the graph as it grows. A step that cannot be read (no permission) leaves a note
//! instead of failing the trace.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::time::Duration;

use aws_sdk_ec2::types::Filter;
use futures::future::join_all;
use serde::{Deserialize, Serialize};

use super::network::{GatewayRef, GroupRef, SubnetRef, VpcRef};
use super::{Aws, aws_error};
use crate::{Error, Result};

/// Stops a trace that keeps growing (a huge target group, a loop through many records).
const MAX_NODES: usize = 250;
const MAX_DEPTH: u32 = 12;
/// Targets drawn per target group; the rest are counted in a note.
pub(super) const MAX_TARGETS: usize = 40;
/// Route 53 records listed per zone; big zones are cut here.
pub(super) const MAX_RECORDS: usize = 1000;
/// How long a profile may take to sign in before it is skipped (e.g. a stuck
/// `credential_process`).
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(10);

// --- records -------------------------------------------------------------------------------

/// A Route 53 record set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DnsRecord {
    /// Without the trailing dot, with `\052` shown as `*`.
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub ttl: Option<i64>,
    /// Plain values (addresses, host names, text); empty for an alias.
    pub values: Vec<String>,
    /// Alias target's DNS name, without the trailing dot.
    pub alias: Option<String>,
    pub alias_zone: Option<String>,
    pub evaluate_health: bool,
    pub set_identifier: Option<String>,
    /// `weight 10`, `latency ap-southeast-1`, `failover PRIMARY`, `geo TH`, `multivalue`.
    pub routing: Option<String>,
    pub health_check: Option<String>,
}

/// Which record to trace: its zone, name, type and (for weighted and other routing) set ID.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordRef {
    pub zone_id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub set_identifier: Option<String>,
}

/// Route 53 escapes some characters as `\ooo` (octal), e.g. `\052` for `*`.
fn unescape(name: &str) -> String {
    let bytes = name.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let code =
                (bytes[i + 1] - b'0') * 64 + (bytes[i + 2] - b'0') * 8 + (bytes[i + 3] - b'0');
            out.push(code);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Lower case, no trailing dot, no `dualstack.` prefix (which aliases to ELBs carry).
pub(super) fn host_key(name: &str) -> String {
    let h = unescape(name).trim_end_matches('.').to_ascii_lowercase();
    h.strip_prefix("dualstack.").map(str::to_owned).unwrap_or(h)
}

impl From<&aws_sdk_route53::types::ResourceRecordSet> for DnsRecord {
    fn from(r: &aws_sdk_route53::types::ResourceRecordSet) -> Self {
        let routing = if let Some(w) = r.weight() {
            Some(format!("weight {w}"))
        } else if let Some(region) = r.region() {
            Some(format!("latency {}", region.as_str()))
        } else if let Some(f) = r.failover() {
            Some(format!("failover {}", f.as_str()))
        } else if let Some(g) = r.geo_location() {
            let place = [g.country_code(), g.subdivision_code(), g.continent_code()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ");
            Some(format!("geo {place}"))
        } else if r.multi_value_answer() == Some(true) {
            Some("multivalue".to_owned())
        } else {
            None
        };
        Self {
            name: unescape(r.name()).trim_end_matches('.').to_owned(),
            kind: r.r#type().as_str().to_owned(),
            ttl: r.ttl(),
            values: r
                .resource_records()
                .iter()
                .map(|v| v.value().to_owned())
                .collect(),
            alias: r
                .alias_target()
                .map(|a| a.dns_name().trim_end_matches('.').to_owned()),
            alias_zone: r.alias_target().map(|a| a.hosted_zone_id().to_owned()),
            evaluate_health: r.alias_target().is_some_and(|a| a.evaluate_target_health()),
            set_identifier: r.set_identifier().map(str::to_owned),
            routing,
            health_check: r.health_check_id().map(str::to_owned),
        }
    }
}

/// Every record set of a zone, up to `MAX_RECORDS`.
pub(super) async fn zone_records(
    route53: &aws_sdk_route53::Client,
    zone_id: &str,
) -> Result<Vec<aws_sdk_route53::types::ResourceRecordSet>> {
    let mut records = Vec::new();
    let mut start: Option<(String, aws_sdk_route53::types::RrType, Option<String>)> = None;
    loop {
        let mut request = route53
            .list_resource_record_sets()
            .hosted_zone_id(zone_id)
            .max_items(300);
        if let Some((name, kind, identifier)) = start.take() {
            request = request
                .start_record_name(name)
                .start_record_type(kind)
                .set_start_record_identifier(identifier);
        }
        let page = request.send().await.map_err(aws_error)?;
        records.extend(page.resource_record_sets().iter().cloned());
        if !page.is_truncated() || records.len() >= MAX_RECORDS {
            break;
        }
        match (page.next_record_name(), page.next_record_type()) {
            (Some(name), Some(kind)) => {
                start = Some((
                    name.to_owned(),
                    kind.clone(),
                    page.next_record_identifier().map(str::to_owned),
                ));
            }
            _ => break,
        }
    }
    records.truncate(MAX_RECORDS);
    Ok(records)
}

// --- the graph -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FlowKind {
    Record,
    /// A DNS name outside the accounts' zones, or an AWS endpoint not followed further.
    Host,
    LoadBalancer,
    Listener,
    TargetGroup,
    Instance,
    Ip,
    Interface,
    Lambda,
    /// CloudFront, S3 website, API Gateway, Global Accelerator, ...
    Service,
    /// A listener action that does not forward: redirect, fixed response.
    Action,
    /// Something that could not be followed, and why.
    Note,
    Vpc,
    Subnet,
    SecurityGroup,
    /// Internet or NAT gateway.
    Gateway,
    /// A subnet's route: destination → target.
    Route,
}

/// Same words as the lists use (`tone.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FlowTone {
    Ok,
    Pending,
    Off,
    Bad,
}

/// What a traffic simulation needs to know about a node: where it lives and what guards it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct NetInfo {
    /// Profile and region to read its security groups and network ACLs with.
    pub profile: String,
    pub region: String,
    pub security_groups: Vec<String>,
    pub subnets: Vec<String>,
    pub vpc: Option<String>,
    /// Load balancers: `internet-facing` or `internal`.
    pub scheme: Option<String>,
    /// `application`, `network`, `gateway` or `classic`.
    pub lb_type: Option<String>,
    /// The description AWS gives the load balancer's interfaces: `ELB app/web/123`.
    pub lb_interfaces: Option<String>,
    /// Listener or target group port; classic load balancers: their listener ports.
    pub port: Option<i32>,
    pub ports: Vec<i32>,
    pub protocol: Option<String>,
    /// Target groups: `instance`, `ip`, `lambda` or `alb`.
    pub target_type: Option<String>,
    /// Target groups of network load balancers.
    pub preserve_client_ip: Option<bool>,
    /// Instances: `running`, `stopped`, ...
    pub state: Option<String>,
    /// Private (then public) addresses of an instance or interface.
    pub addresses: Vec<String>,
}

impl NetInfo {
    pub(super) fn at(at: &At) -> Self {
        Self {
            profile: at.profile.clone(),
            region: at.region.clone(),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowNode {
    /// Stable for the same resource; a node sent again replaces the earlier one.
    pub id: String,
    pub kind: FlowKind,
    pub title: String,
    pub subtitle: Option<String>,
    pub tone: Option<FlowTone>,
    pub facts: Vec<(String, String)>,
    /// Where it was found when not in the record's own account: `profile (account ID)`.
    pub account: Option<String>,
    /// Hops from the record.
    pub depth: u32,
    /// For simulations.
    #[serde(default)]
    pub net: Option<NetInfo>,
}

/// A listener rule, for simulations: rules are tried by `order`; conditions as `(field,
/// values)`, e.g. `("host", ["api.example.com"])`; none for the default rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteInfo {
    pub order: u32,
    pub conditions: Vec<(String, Vec<String>)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowEdge {
    pub from: String,
    pub to: String,
    /// The rule, port or weight that leads here.
    pub label: Option<String>,
    /// Target health, for edges into targets.
    pub tone: Option<FlowTone>,
    /// Leads into another account.
    pub cross: bool,
    /// Port of the target it leads to.
    #[serde(default)]
    pub port: Option<i32>,
    /// From a listener: the rule that leads here.
    #[serde(default)]
    pub route: Option<RouteInfo>,
}

/// What one step of the trace found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowUpdate {
    pub nodes: Vec<FlowNode>,
    pub edges: Vec<FlowEdge>,
    /// Profiles whose accounts could not be searched, with why; sent when it changes.
    pub skipped: Option<Vec<(String, String)>>,
    /// The last update of the trace.
    pub done: bool,
}

impl FlowNode {
    pub(super) fn new(id: impl Into<String>, kind: FlowKind, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind,
            title: title.into(),
            subtitle: None,
            tone: None,
            facts: Vec::new(),
            account: None,
            depth: 0,
            net: None,
        }
    }

    pub(super) fn net(mut self, net: NetInfo) -> Self {
        self.net = Some(net);
        self
    }

    pub(super) fn sub(mut self, subtitle: impl Into<String>) -> Self {
        let s = subtitle.into();
        if !s.is_empty() {
            self.subtitle = Some(s);
        }
        self
    }

    pub(super) fn tone(mut self, tone: Option<FlowTone>) -> Self {
        self.tone = tone;
        self
    }

    pub(super) fn fact(mut self, label: &str, value: impl Into<String>) -> Self {
        let v = value.into();
        if !v.is_empty() {
            self.facts.push((label.to_owned(), v));
        }
        self
    }
}

// --- what the trace reads ------------------------------------------------------------------

/// Which credentials and region a call uses.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct At {
    pub profile: String,
    pub region: String,
}

impl At {
    pub(super) fn new(profile: &str, region: &str) -> Self {
        Self {
            profile: profile.to_owned(),
            region: region.to_owned(),
        }
    }

    fn in_region(&self, region: &str) -> Self {
        Self::new(&self.profile, region)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ZoneRef {
    pub id: String,
    /// Lower case, no trailing dot.
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lb {
    /// None for a classic load balancer.
    pub arn: Option<String>,
    pub name: String,
    /// `application`, `network`, `gateway` or `classic`.
    pub kind: String,
    pub scheme: Option<String>,
    pub state: Option<String>,
    pub dns: String,
    pub vpc: Option<String>,
    /// Classic only: `HTTP:80 → HTTP:8080`.
    pub classic_listeners: Vec<String>,
    pub security_groups: Vec<String>,
    pub subnets: Vec<String>,
}

impl Lb {
    /// How AWS describes its network interfaces: `ELB app/web/123`, `ELB legacy` (classic).
    fn interfaces(&self) -> String {
        match self
            .arn
            .as_deref()
            .and_then(|a| a.split_once(":loadbalancer/"))
        {
            Some((_, rest)) => format!("ELB {rest}"),
            None => format!("ELB {}", self.name),
        }
    }

    /// Classic listeners' load balancer and instance ports.
    fn classic_ports(&self) -> Vec<(i32, i32)> {
        self.classic_listeners
            .iter()
            .filter_map(|l| {
                let (front, back) = l.split_once(" → ")?;
                let port = |s: &str| s.rsplit(':').next()?.parse::<i32>().ok();
                Some((port(front)?, port(back)?))
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Listener {
    pub arn: String,
    pub protocol: String,
    pub port: Option<i32>,
    pub certificates: usize,
    /// Rules by priority, the default action last.
    pub routes: Vec<Route>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Route {
    /// `host api.example.com · path /v1/*`, or `default`.
    pub when: String,
    /// What `when` says, as `(field, values)`; empty for the default.
    pub conditions: Vec<(String, Vec<String>)>,
    pub action: Action,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    /// Target group ARNs with their weights.
    Forward(Vec<(String, Option<i32>)>),
    Redirect(String),
    Fixed(String),
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TargetGroup {
    pub arn: String,
    pub name: String,
    pub protocol: Option<String>,
    pub port: Option<i32>,
    /// `instance`, `ip`, `lambda` or `alb`.
    pub target_type: String,
    pub health_check: Option<String>,
    /// Network load balancers: whether targets see the client's address.
    pub preserve_client_ip: Option<bool>,
    pub vpc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    /// Instance ID, IP address, Lambda ARN or load balancer ARN.
    pub id: String,
    pub port: Option<i32>,
    pub zone: Option<String>,
    /// `healthy`, `unhealthy`, `initial`, `draining`, `unused`, `unavailable`; classic:
    /// `InService`, `OutOfService`.
    pub state: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Instance {
    pub id: String,
    pub name: String,
    pub state: Option<String>,
    pub kind: Option<String>,
    pub private_ip: Option<String>,
    pub public_ip: Option<String>,
    pub zone: Option<String>,
    pub security_groups: Vec<String>,
    pub subnet: Option<String>,
    pub vpc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Interface {
    pub id: String,
    pub description: String,
    pub kind: Option<String>,
    pub instance: Option<String>,
    pub private_ip: Option<String>,
    pub public_ip: Option<String>,
    pub zone: Option<String>,
    pub security_groups: Vec<String>,
    pub subnet: Option<String>,
    pub vpc: Option<String>,
}

impl Interface {
    pub(super) fn net(&self, at: &At) -> NetInfo {
        NetInfo {
            security_groups: self.security_groups.clone(),
            subnets: self.subnet.iter().cloned().collect(),
            vpc: self.vpc.clone(),
            addresses: [&self.private_ip, &self.public_ip]
                .into_iter()
                .flatten()
                .cloned()
                .collect(),
            ..NetInfo::at(at)
        }
    }
}

/// The AWS calls a trace makes; a fake one in tests.
pub(crate) trait Source: Sync {
    /// Every profile in the AWS config files.
    fn profiles(&self) -> impl Future<Output = Vec<String>> + Send;
    /// The account a profile signs in to.
    fn account(&self, profile: &str) -> impl Future<Output = Result<String>> + Send;
    fn zones(&self, profile: &str) -> impl Future<Output = Result<Vec<ZoneRef>>> + Send;
    fn records(
        &self,
        profile: &str,
        zone_id: &str,
    ) -> impl Future<Output = Result<Vec<DnsRecord>>> + Send;
    /// Application, network, gateway and classic load balancers of a region.
    fn load_balancers(&self, at: &At) -> impl Future<Output = Result<Vec<Lb>>> + Send;
    /// Load balancers called `name` (none when there is no such one).
    fn find_load_balancer(
        &self,
        at: &At,
        name: &str,
    ) -> impl Future<Output = Result<Vec<Lb>>> + Send;
    /// With their rules. ELBv2 only.
    fn listeners(
        &self,
        at: &At,
        lb_arn: &str,
    ) -> impl Future<Output = Result<Vec<Listener>>> + Send;
    fn target_groups(
        &self,
        at: &At,
        arns: &[String],
    ) -> impl Future<Output = Result<Vec<TargetGroup>>> + Send;
    fn targets(&self, at: &At, group_arn: &str)
    -> impl Future<Output = Result<Vec<Target>>> + Send;
    /// Instances behind a classic load balancer, with their health.
    fn classic_targets(
        &self,
        at: &At,
        name: &str,
    ) -> impl Future<Output = Result<Vec<Target>>> + Send;
    fn instances(
        &self,
        at: &At,
        ids: &[String],
    ) -> impl Future<Output = Result<Vec<Instance>>> + Send;
    /// Interfaces that hold this address, private or public.
    fn interfaces(&self, at: &At, ip: &str) -> impl Future<Output = Result<Vec<Interface>>> + Send;

    // For the network explorer.

    /// Interfaces matching an EC2 filter: `group-id`, `subnet-id`, `vpc-id`.
    fn interfaces_where(
        &self,
        _at: &At,
        _filter: &str,
        _value: &str,
    ) -> impl Future<Output = Result<Vec<Interface>>> + Send {
        async { Ok(Vec::new()) }
    }
    fn vpcs(&self, _at: &At, _ids: &[String]) -> impl Future<Output = Result<Vec<VpcRef>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Subnets of a VPC, or these subnets, with their routes.
    fn subnets(
        &self,
        _at: &At,
        _vpc: Option<&str>,
        _ids: &[String],
    ) -> impl Future<Output = Result<Vec<SubnetRef>>> + Send {
        async { Ok(Vec::new()) }
    }
    /// Internet and NAT gateways of a VPC, or these gateways.
    fn gateways(
        &self,
        _at: &At,
        _vpc: Option<&str>,
        _ids: &[String],
    ) -> impl Future<Output = Result<Vec<GatewayRef>>> + Send {
        async { Ok(Vec::new()) }
    }
    fn security_groups(
        &self,
        _at: &At,
        _ids: &[String],
    ) -> impl Future<Output = Result<Vec<GroupRef>>> + Send {
        async { Ok(Vec::new()) }
    }
}

// --- where a host name points --------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum HostKind {
    Elb { region: String },
    CloudFront,
    S3,
    ApiGateway,
    GlobalAccelerator,
    VpcEndpoint,
    Beanstalk,
    Other,
}

fn is_region(s: &str) -> bool {
    // e.g. us-east-1, ap-southeast-7, us-gov-west-1, eu-central-2
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() >= 3
        && parts[0].len() == 2
        && parts[0].bytes().all(|b| b.is_ascii_lowercase())
        && parts
            .last()
            .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        && parts[1..parts.len() - 1]
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase()))
}

fn region_in(host: &str) -> Option<String> {
    host.split('.').find(|l| is_region(l)).map(str::to_owned)
}

fn classify(host: &str) -> HostKind {
    let h = host_key(host);
    if (h.ends_with(".elb.amazonaws.com") || h.ends_with(".amazonaws.com") && h.contains(".elb."))
        && let Some(region) = region_in(&h)
    {
        return HostKind::Elb { region };
    }
    if h.ends_with(".cloudfront.net") {
        HostKind::CloudFront
    } else if h.ends_with(".awsglobalaccelerator.com") {
        HostKind::GlobalAccelerator
    } else if h.contains(".execute-api.") {
        HostKind::ApiGateway
    } else if h.contains(".vpce.amazonaws.com") || h.contains(".vpce-svc-") {
        HostKind::VpcEndpoint
    } else if h.ends_with(".elasticbeanstalk.com") {
        HostKind::Beanstalk
    } else if h.contains("s3-website") || h.starts_with("s3.") && h.ends_with(".amazonaws.com") {
        HostKind::S3
    } else {
        HostKind::Other
    }
}

/// The load balancer's name in its DNS name: `internal-web-123.<region>.elb.amazonaws.com` and
/// `edge-0a1b.elb.<region>.amazonaws.com` are `web` and `edge`. DNS names do not say which
/// account a load balancer is in, but its name finds it there in one call.
fn lb_name(host: &str) -> Option<String> {
    let first = host_key(host);
    let first = first.split('.').next()?;
    let first = first.strip_prefix("internal-").unwrap_or(first);
    let (name, _) = first.rsplit_once('-')?;
    (!name.is_empty()).then(|| name.to_owned())
}

/// The zone (of `zones`) that `host` belongs to: the longest matching suffix.
fn zone_of<'z>(host: &str, zones: &'z [ZoneRef]) -> Option<&'z ZoneRef> {
    zones
        .iter()
        .filter(|z| host == z.name || host.ends_with(&format!(".{}", z.name)))
        .max_by_key(|z| z.name.len())
}

fn health_tone(state: &str) -> FlowTone {
    match state {
        "healthy" | "InService" => FlowTone::Ok,
        "initial" | "draining" => FlowTone::Pending,
        "unused" | "unavailable" => FlowTone::Off,
        _ => FlowTone::Bad,
    }
}

fn instance_tone(state: &str) -> FlowTone {
    match state {
        "running" => FlowTone::Ok,
        "pending" | "stopping" | "shutting-down" => FlowTone::Pending,
        "stopped" => FlowTone::Off,
        _ => FlowTone::Bad,
    }
}

fn lb_tone(state: Option<&str>) -> Option<FlowTone> {
    state.map(|s| match s {
        "active" => FlowTone::Ok,
        "provisioning" => FlowTone::Pending,
        _ => FlowTone::Bad,
    })
}

/// RFC 1918 and other addresses only reachable inside a VPC. The same private address can be
/// in use in unrelated accounts, so only public ones are looked for in other accounts.
pub(super) fn is_private(ip: &str) -> bool {
    match ip.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.octets()[0] == 100 && (64..128).contains(&v4.octets()[1])
        }
        Ok(std::net::IpAddr::V6(v6)) => (v6.segments()[0] & 0xfe00) == 0xfc00,
        Err(_) => false,
    }
}

fn record_id(zone: &str, r: &DnsRecord) -> String {
    format!(
        "record:{zone}:{}:{}:{}",
        r.name.to_ascii_lowercase(),
        r.kind,
        r.set_identifier.as_deref().unwrap_or_default()
    )
}

fn record_node(zone: &str, r: &DnsRecord) -> FlowNode {
    let mut subtitle = r.kind.clone();
    if r.alias.is_some() {
        subtitle.push_str(" alias");
    }
    if let Some(routing) = &r.routing {
        subtitle.push_str(&format!(" · {routing}"));
    }
    FlowNode::new(record_id(zone, r), FlowKind::Record, &r.name)
        .sub(subtitle)
        .fact("Type", &r.kind)
        .fact("TTL", r.ttl.map(|t| format!("{t}s")).unwrap_or_default())
        .fact("Alias to", r.alias.clone().unwrap_or_default())
        .fact("Values", r.values.join(", "))
        .fact("Routing", r.routing.clone().unwrap_or_default())
        .fact("Set ID", r.set_identifier.clone().unwrap_or_default())
        .fact("Health check", r.health_check.clone().unwrap_or_default())
        .fact(
            "Evaluate health",
            match (&r.alias, r.evaluate_health) {
                (Some(_), true) => "yes",
                (Some(_), false) => "no",
                (None, _) => "",
            },
        )
        .fact("Zone", zone)
}

pub(super) fn lb_id(at: &At, lb: &Lb) -> String {
    match &lb.arn {
        Some(arn) => format!("lb:{arn}"),
        None => format!("lb:classic:{}:{}:{}", at.profile, at.region, lb.name),
    }
}

pub(super) fn lb_node(at: &At, lb: &Lb) -> FlowNode {
    let kind = match lb.kind.as_str() {
        "application" => "ALB",
        "network" => "NLB",
        "gateway" => "GWLB",
        "classic" => "Classic ELB",
        other => other,
    };
    FlowNode::new(lb_id(at, lb), FlowKind::LoadBalancer, &lb.name)
        .sub(format!(
            "{kind}{} · {}",
            lb.scheme
                .as_deref()
                .map(|s| format!(" · {s}"))
                .unwrap_or_default(),
            at.region
        ))
        .tone(lb_tone(lb.state.as_deref()))
        .fact("Type", kind)
        .fact("Scheme", lb.scheme.clone().unwrap_or_default())
        .fact("State", lb.state.clone().unwrap_or_default())
        .fact("DNS name", &lb.dns)
        .fact("VPC", lb.vpc.clone().unwrap_or_default())
        .fact("Region", &at.region)
        .fact("Listeners", lb.classic_listeners.join(", "))
        .fact("Security groups", lb.security_groups.join(", "))
        .fact("Subnets", lb.subnets.join(", "))
        .fact("ARN", lb.arn.clone().unwrap_or_default())
        .net(NetInfo {
            security_groups: lb.security_groups.clone(),
            subnets: lb.subnets.clone(),
            vpc: lb.vpc.clone(),
            scheme: lb.scheme.clone(),
            lb_type: Some(lb.kind.clone()),
            lb_interfaces: Some(lb.interfaces()),
            ports: lb.classic_ports().into_iter().map(|(p, _)| p).collect(),
            ..NetInfo::at(at)
        })
}

pub(super) fn instance_node(at: &At, i: &Instance) -> FlowNode {
    let title = if i.name.is_empty() {
        i.id.clone()
    } else {
        i.name.clone()
    };
    let sub = [
        (!i.name.is_empty()).then_some(i.id.as_str()),
        i.private_ip.as_deref(),
        i.kind.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    FlowNode::new(format!("i:{}", i.id), FlowKind::Instance, title)
        .sub(sub)
        .tone(i.state.as_deref().map(instance_tone))
        .fact("Instance", &i.id)
        .fact("Name", &i.name)
        .fact("State", i.state.clone().unwrap_or_default())
        .fact("Type", i.kind.clone().unwrap_or_default())
        .fact("Private IP", i.private_ip.clone().unwrap_or_default())
        .fact("Public IP", i.public_ip.clone().unwrap_or_default())
        .fact("Zone", i.zone.clone().unwrap_or_default())
        .fact("Subnet", i.subnet.clone().unwrap_or_default())
        .fact("Security groups", i.security_groups.join(", "))
        .net(NetInfo {
            security_groups: i.security_groups.clone(),
            subnets: i.subnet.iter().cloned().collect(),
            vpc: i.vpc.clone(),
            state: i.state.clone(),
            addresses: [&i.private_ip, &i.public_ip]
                .into_iter()
                .flatten()
                .cloned()
                .collect(),
            ..NetInfo::at(at)
        })
}

pub(super) fn tg_node(at: &At, group: &TargetGroup) -> FlowNode {
    FlowNode::new(
        format!("tg:{}", group.arn),
        FlowKind::TargetGroup,
        &group.name,
    )
    .sub(format!(
        "{} {} · {}",
        group.protocol.clone().unwrap_or_default(),
        group.port.map(|p| p.to_string()).unwrap_or_default(),
        group.target_type
    ))
    .fact("Protocol", group.protocol.clone().unwrap_or_default())
    .fact(
        "Port",
        group.port.map(|p| p.to_string()).unwrap_or_default(),
    )
    .fact("Target type", &group.target_type)
    .fact(
        "Health check",
        group.health_check.clone().unwrap_or_default(),
    )
    .fact(
        "Client IP preservation",
        match group.preserve_client_ip {
            Some(true) => "on",
            Some(false) => "off",
            None => "",
        },
    )
    .fact("ARN", &group.arn)
    .net(NetInfo {
        port: group.port,
        protocol: group.protocol.clone(),
        target_type: Some(group.target_type.clone()),
        preserve_client_ip: group.preserve_client_ip,
        vpc: group.vpc.clone(),
        ..NetInfo::at(at)
    })
}

/// What the ELB's description on its interfaces names: `ELB app/name/id`, `ELB net/name/id`,
/// `ELB name` (classic).
pub(super) fn elb_of_interface(description: &str) -> Option<&str> {
    let rest = description.strip_prefix("ELB ")?;
    Some(match rest.split('/').collect::<Vec<_>>()[..] {
        [_, name, _] => name,
        _ => rest,
    })
}

fn describe_conditions(parts: &[(String, Vec<String>)]) -> String {
    if parts.is_empty() {
        return "default".to_owned();
    }
    parts
        .iter()
        .map(|(field, values)| format!("{field} {}", values.join(", ")))
        .collect::<Vec<_>>()
        .join(" · ")
}

// --- the trace -----------------------------------------------------------------------------

pub(super) enum Step {
    Record {
        node: String,
        at: At,
        record: DnsRecord,
    },
    Lb {
        node: String,
        at: At,
        lb: Lb,
    },
    TargetGroup {
        node: String,
        at: At,
        group: TargetGroup,
    },
    Ip {
        node: String,
        at: At,
        ip: String,
    },
    /// `via`: add the VPC under `node` first (when starting from one of its gateways).
    Vpc {
        node: String,
        at: At,
        vpc: String,
        via: bool,
    },
    /// `full`: also what is in the subnet (when it is where the graph starts).
    Subnet {
        node: String,
        at: At,
        subnet: SubnetRef,
        full: bool,
    },
    Group {
        node: String,
        at: At,
        group: String,
    },
}

/// One profile per account, the record's own first.
#[derive(Debug, Clone)]
pub(super) struct Account {
    pub profile: String,
    pub id: String,
}

/// Signs in to every profile at once (the home one first): one profile per account, the account
/// of each profile that signed in, and the profiles that could not, with why.
pub(super) async fn sign_in_all<S: Source>(
    src: &S,
    home: &str,
) -> (Vec<Account>, HashMap<String, String>, Vec<(String, String)>) {
    let mut profiles = src.profiles().await;
    profiles.retain(|p| p != home);
    profiles.insert(0, home.to_owned());
    let signed = join_all(profiles.iter().map(|p| src.account(p))).await;
    let mut accounts: Vec<Account> = Vec::new();
    let mut account_of = HashMap::new();
    let mut skipped = Vec::new();
    for (profile, result) in profiles.into_iter().zip(signed) {
        match result {
            Ok(id) => {
                account_of.insert(profile.clone(), id.clone());
                if !accounts.iter().any(|a| a.id == id) {
                    accounts.push(Account { profile, id });
                }
            }
            Err(e) => skipped.push((profile, e.to_string())),
        }
    }
    (accounts, account_of, skipped)
}

pub(super) struct Tracer<'s, S: Source> {
    pub(super) src: &'s S,
    home: At,
    depth: HashMap<String, u32>,
    pub(super) nodes: HashMap<String, FlowNode>,
    edges: HashSet<(String, String)>,
    pub(super) queue: VecDeque<Step>,
    update: FlowUpdate,
    /// Account ID of each profile that signed in.
    account_of: HashMap<String, String>,
    /// Filled the first time something is looked for outside the record's account.
    accounts: Option<Vec<Account>>,
    skipped: Vec<(String, String)>,
    zones: HashMap<String, Vec<ZoneRef>>,
    records: HashMap<String, Vec<DnsRecord>>,
    lbs: HashMap<At, Vec<Lb>>,
    stopped: bool,
}

impl<'s, S: Source> Tracer<'s, S> {
    pub(super) fn new(src: &'s S, home: At) -> Self {
        Self {
            src,
            home,
            depth: HashMap::new(),
            nodes: HashMap::new(),
            edges: HashSet::new(),
            queue: VecDeque::new(),
            update: FlowUpdate::default(),
            account_of: HashMap::new(),
            accounts: None,
            skipped: Vec::new(),
            zones: HashMap::new(),
            records: HashMap::new(),
            lbs: HashMap::new(),
            stopped: false,
        }
    }

    /// Adds the first node, then expands `first` and what it leads to, breadth first, sending
    /// what each step finds.
    pub(super) async fn run(
        mut self,
        root: FlowNode,
        first: Option<Step>,
        mut on_update: impl FnMut(FlowUpdate),
    ) {
        let id = root.id.clone();
        let home = self.home.clone();
        self.add(&home, None, root, None, None);
        if let Some(step) = first {
            self.queue.push_back(step);
        }
        on_update(self.take());
        while let Some(step) = self.queue.pop_front() {
            if self.stopped {
                break;
            }
            self.expand(step).await;
            on_update(self.take());
        }
        if self.stopped {
            // Past the limit `add` refuses nodes, so make room for this one.
            let note = FlowNode::new("note:limit", FlowKind::Note, "Stopped")
                .sub(format!("over {MAX_NODES} resources; not all drawn"));
            self.update.nodes.push(note);
            self.update.edges.push(FlowEdge {
                from: id,
                to: "note:limit".into(),
                label: None,
                tone: None,
                cross: false,
                port: None,
                route: None,
            });
        }
        let mut last = self.take();
        last.done = true;
        on_update(last);
    }

    /// Sets the port and rule of the edge `from` → `to` sent in this update.
    pub(super) fn edge_info(
        &mut self,
        from: &str,
        to: &str,
        port: Option<i32>,
        route: Option<RouteInfo>,
    ) {
        if let Some(e) = self
            .update
            .edges
            .iter_mut()
            .rev()
            .find(|e| e.from == from && e.to == to)
        {
            e.port = port;
            e.route = route;
        }
    }
    /// `profile (account)` for nodes outside the record's account.
    fn label(&self, profile: &str) -> Option<String> {
        let id = self.account_of.get(profile);
        let same = id.is_some() && id == self.account_of.get(&self.home.profile);
        if profile == self.home.profile || same {
            return None;
        }
        Some(match id {
            Some(id) => format!("{profile} ({id})"),
            None => profile.to_owned(),
        })
    }

    /// Adds `node` (unless already there) under `parent`, with an edge; true when it is new.
    pub(super) fn add(
        &mut self,
        at: &At,
        parent: Option<&str>,
        mut node: FlowNode,
        label: Option<String>,
        tone: Option<FlowTone>,
    ) -> bool {
        let id = node.id.clone();
        let new = !self.nodes.contains_key(&id);
        if new {
            if self.nodes.len() >= MAX_NODES {
                self.stopped = true;
                return false;
            }
            node.depth = parent.and_then(|p| self.depth.get(p)).map_or(0, |d| d + 1);
            node.account = self.label(&at.profile);
            if let Some(account) = &node.account {
                node.facts.push(("Account".into(), account.clone()));
            }
            self.depth.insert(id.clone(), node.depth);
            self.nodes.insert(id.clone(), node.clone());
            self.update.nodes.push(node);
        }
        if let Some(from) = parent
            && from != id
            && self.edges.insert((from.to_owned(), id.clone()))
        {
            let cross =
                self.nodes.get(from).map(|n| &n.account) != self.nodes.get(&id).map(|n| &n.account);
            self.update.edges.push(FlowEdge {
                from: from.to_owned(),
                to: id,
                label,
                tone,
                cross,
                port: None,
                route: None,
            });
        }
        new
    }

    /// Sends a node again with changes (e.g. what an address turned out to be).
    pub(super) fn change(&mut self, id: &str, f: impl FnOnce(FlowNode) -> FlowNode) {
        if let Some(node) = self.nodes.remove(id) {
            let node = f(node);
            self.update.nodes.retain(|n| n.id != id);
            self.update.nodes.push(node.clone());
            self.nodes.insert(id.to_owned(), node);
        }
    }

    pub(super) fn note(&mut self, at: &At, parent: &str, what: &str, detail: impl Into<String>) {
        let detail = detail.into();
        let id = format!("note:{parent}:{what}");
        let node = FlowNode::new(id, FlowKind::Note, what)
            .sub(detail.clone())
            .fact("Why", detail);
        self.add(at, Some(parent), node, None, None);
    }

    /// A note where traffic stops: nothing is behind `parent`.
    pub(super) fn dead_end(&mut self, at: &At, parent: &str, what: &str, detail: &str) {
        let id = format!("note:{parent}:{what}");
        let node = FlowNode::new(id, FlowKind::Note, what)
            .sub(detail)
            .tone(Some(FlowTone::Bad))
            .fact("Why", detail);
        self.add(at, Some(parent), node, None, None);
    }

    pub(super) fn deep(&self, node: &str) -> bool {
        self.depth.get(node).copied().unwrap_or(0) >= MAX_DEPTH
    }

    fn take(&mut self) -> FlowUpdate {
        std::mem::take(&mut self.update)
    }

    /// Every account the profiles sign in to, one profile each, the record's own first. Signs
    /// in to all profiles at once, the first time it is needed.
    async fn accounts(&mut self) -> Vec<Account> {
        if let Some(a) = &self.accounts {
            return a.clone();
        }
        let (accounts, account_of, skipped) = sign_in_all(self.src, &self.home.profile).await;
        self.account_of.extend(account_of);
        self.skipped.extend(skipped);
        self.update.skipped = Some(self.skipped.clone());
        self.accounts = Some(accounts.clone());
        accounts
    }

    /// Accounts other than the one `profile` signs in to.
    async fn others(&mut self, profile: &str) -> Vec<Account> {
        let accounts = self.accounts().await;
        let mine = self.account_of.get(profile).cloned();
        accounts
            .into_iter()
            .filter(|a| Some(&a.id) != mine.as_ref() && a.profile != profile)
            .collect()
    }

    async fn zones(&mut self, profile: &str) -> Vec<ZoneRef> {
        if let Some(z) = self.zones.get(profile) {
            return z.clone();
        }
        let z = self.src.zones(profile).await.unwrap_or_default();
        self.zones.insert(profile.to_owned(), z.clone());
        z
    }

    async fn records(&mut self, profile: &str, zone: &str) -> Result<Vec<DnsRecord>> {
        if let Some(r) = self.records.get(zone) {
            return Ok(r.clone());
        }
        let r = self.src.records(profile, zone).await?;
        self.records.insert(zone.to_owned(), r.clone());
        Ok(r)
    }

    pub(super) async fn lbs(&mut self, at: &At) -> Result<Vec<Lb>> {
        if let Some(l) = self.lbs.get(at) {
            return Ok(l.clone());
        }
        let l = self.src.load_balancers(at).await?;
        self.lbs.insert(at.clone(), l.clone());
        Ok(l)
    }

    pub(super) fn push_lb(
        &mut self,
        at: &At,
        parent: &str,
        lb: Lb,
        label: Option<String>,
        tone: Option<FlowTone>,
    ) {
        let node = lb_node(at, &lb);
        let id = node.id.clone();
        if self.add(at, Some(parent), node, label, tone) {
            self.queue.push_back(Step::Lb {
                node: id,
                at: at.clone(),
                lb,
            });
        }
    }

    /// The load balancer with DNS name `h` in another account than `at`'s, asking all of them
    /// at once.
    async fn find_elsewhere(&mut self, at: &At, h: &str) -> Option<(At, Lb)> {
        let name = lb_name(h)?;
        let others = self.others(&at.profile).await;
        let src = self.src;
        let found = join_all(others.iter().map(|a| {
            let there = at.region.clone();
            let name = name.clone();
            async move {
                let at = At::new(&a.profile, &there);
                (src.find_load_balancer(&at, &name).await, at)
            }
        }))
        .await;
        let mut hit = None;
        for (result, there) in found {
            match result {
                Ok(lbs) => {
                    if hit.is_none()
                        && let Some(lb) = lbs.into_iter().find(|lb| host_key(&lb.dns) == h)
                    {
                        hit = Some((there, lb));
                    }
                }
                Err(e) => self.skip(&there.profile, e.to_string()),
            }
        }
        hit
    }

    fn skip(&mut self, profile: &str, why: String) {
        if !self.skipped.iter().any(|(p, _)| p == profile) {
            self.skipped.push((profile.to_owned(), why));
            self.update.skipped = Some(self.skipped.clone());
        }
    }

    /// Follows a DNS name (alias or CNAME target) from `parent`.
    async fn host(&mut self, at: &At, parent: &str, host: &str, label: &str) {
        let h = host_key(host);
        match classify(&h) {
            HostKind::Elb { region } => {
                let here = at.in_region(&region);
                let found = match self.lbs(&here).await {
                    Ok(lbs) => lbs.into_iter().find(|lb| host_key(&lb.dns) == h),
                    Err(e) => {
                        self.skip(&here.profile, e.to_string());
                        None
                    }
                };
                let found = match found {
                    Some(lb) => Some((here.clone(), lb)),
                    None => self.find_elsewhere(&here, &h).await,
                };
                match found {
                    Some((there, lb)) => {
                        self.push_lb(&there, parent, lb, Some(label.to_owned()), None)
                    }
                    None => {
                        let searched = self.accounts().await.len();
                        let node = FlowNode::new(format!("host:{h}"), FlowKind::Host, &h)
                            .sub(format!(
                                "load balancer not found in {searched} account{} ({region})",
                                if searched == 1 { "" } else { "s" }
                            ))
                            .tone(Some(FlowTone::Off))
                            .fact("DNS name", &h)
                            .fact("Name", lb_name(&h).unwrap_or_default());
                        self.add(at, Some(parent), node, Some(label.to_owned()), None);
                    }
                }
            }
            HostKind::Other => self.account_host(at, parent, &h, label).await,
            other => {
                let service = match other {
                    HostKind::CloudFront => "CloudFront distribution",
                    HostKind::S3 => "S3 website",
                    HostKind::ApiGateway => "API Gateway",
                    HostKind::GlobalAccelerator => "Global Accelerator",
                    HostKind::VpcEndpoint => "VPC endpoint",
                    HostKind::Beanstalk => "Elastic Beanstalk",
                    _ => "AWS service",
                };
                let node = FlowNode::new(format!("host:{h}"), FlowKind::Service, &h)
                    .sub(format!("{service} · not followed further"))
                    .fact("Service", service)
                    .fact("DNS name", &h);
                self.add(at, Some(parent), node, Some(label.to_owned()), None);
            }
        }
    }

    /// The zone `h` belongs to: in `at`'s account if there is one, else in another account.
    async fn find_zone(&mut self, at: &At, h: &str) -> Option<(String, ZoneRef)> {
        let mine = self.zones(&at.profile).await;
        if let Some(z) = zone_of(h, &mine) {
            return Some((at.profile.clone(), z.clone()));
        }
        let others = self.others(&at.profile).await;
        let src = self.src;
        let listed = join_all(others.iter().map(|a| src.zones(&a.profile))).await;
        let mut best: Option<(String, ZoneRef)> = None;
        for (a, zones) in others.iter().zip(listed) {
            match zones {
                Ok(zones) => {
                    if let Some(z) = zone_of(h, &zones)
                        && best
                            .as_ref()
                            .is_none_or(|(_, b)| z.name.len() > b.name.len())
                    {
                        best = Some((a.profile.clone(), z.clone()));
                    }
                    self.zones.insert(a.profile.clone(), zones);
                }
                Err(e) => self.skip(&a.profile, e.to_string()),
            }
        }
        best
    }

    /// A name in one of the accounts' zones: its records; otherwise an outside host.
    async fn account_host(&mut self, at: &At, parent: &str, h: &str, label: &str) {
        let Some((profile, zone)) = self.find_zone(at, h).await else {
            let node = FlowNode::new(format!("host:{h}"), FlowKind::Host, h)
                .sub("outside your hosted zones")
                .fact("DNS name", h);
            self.add(at, Some(parent), node, Some(label.to_owned()), None);
            return;
        };
        let there = At::new(&profile, &self.home.region);
        let records = match self.records(&profile, &zone.id).await {
            Ok(r) => r,
            Err(e) => {
                return self.note(
                    &there,
                    parent,
                    "Zone not readable",
                    format!("{}: {e}", zone.name),
                );
            }
        };
        let found: Vec<DnsRecord> = records
            .into_iter()
            .filter(|r| host_key(&r.name) == h && matches!(r.kind.as_str(), "A" | "AAAA" | "CNAME"))
            .collect();
        if found.is_empty() {
            let node = FlowNode::new(format!("host:{h}"), FlowKind::Host, h)
                .sub(format!("no A, AAAA or CNAME record in {}", zone.name))
                .tone(Some(FlowTone::Bad));
            self.add(&there, Some(parent), node, Some(label.to_owned()), None);
        }
        for record in found {
            let node = record_node(&zone.id, &record);
            let id = node.id.clone();
            if self.add(&there, Some(parent), node, Some(label.to_owned()), None) {
                self.queue.push_back(Step::Record {
                    node: id,
                    at: there.clone(),
                    record,
                });
            }
        }
    }

    async fn expand(&mut self, step: Step) {
        match step {
            Step::Record { node, at, record } => self.record(&at, &node, record).await,
            Step::Lb { node, at, lb } => self.lb(&at, &node, lb).await,
            Step::TargetGroup { node, at, group } => self.group(&at, &node, group).await,
            Step::Ip { node, at, ip } => self.ip(&at, &node, &ip).await,
            Step::Vpc { node, at, vpc, via } => self.vpc(&at, &node, &vpc, via).await,
            Step::Subnet {
                node,
                at,
                subnet,
                full,
            } => self.subnet(&at, &node, &subnet, full).await,
            Step::Group { node, at, group } => self.group_members(&at, &node, &group).await,
        }
    }

    async fn record(&mut self, at: &At, node: &str, r: DnsRecord) {
        if self.deep(node) {
            return self.note(at, node, "Stopped", "too many hops");
        }
        if let Some(alias) = &r.alias {
            return self.host(at, node, alias, "alias").await;
        }
        match r.kind.as_str() {
            "CNAME" => {
                for value in &r.values {
                    self.host(at, node, value, "CNAME").await;
                }
            }
            "A" | "AAAA" => {
                for ip in &r.values {
                    let id = format!("ip:{}:{}:{ip}", at.profile, at.region);
                    let n = FlowNode::new(&id, FlowKind::Ip, ip).fact("Address", ip);
                    if self.add(at, Some(node), n, None, None) {
                        self.queue.push_back(Step::Ip {
                            node: id,
                            at: at.clone(),
                            ip: ip.clone(),
                        });
                    }
                }
            }
            kind => {
                for (i, value) in r.values.iter().take(20).enumerate() {
                    let n = FlowNode::new(format!("value:{node}:{i}"), FlowKind::Host, value)
                        .sub(format!("{kind} value"));
                    self.add(at, Some(node), n, None, None);
                }
            }
        }
    }

    async fn lb(&mut self, at: &At, node: &str, lb: Lb) {
        if self.deep(node) {
            return self.note(at, node, "Stopped", "too many hops");
        }
        let Some(arn) = lb.arn.clone() else {
            return self.classic(at, node, &lb).await;
        };
        let listeners = match self.src.listeners(at, &arn).await {
            Ok(l) => l,
            Err(e) => return self.note(at, node, "Listeners not readable", e.to_string()),
        };
        if listeners.is_empty() {
            return self.dead_end(at, node, "No listeners", "nothing is received");
        }
        let arns: Vec<String> = listeners
            .iter()
            .flat_map(|l| &l.routes)
            .filter_map(|r| match &r.action {
                Action::Forward(groups) => Some(groups.iter().map(|(arn, _)| arn.clone())),
                _ => None,
            })
            .flatten()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let groups = if arns.is_empty() {
            Vec::new()
        } else {
            match self.src.target_groups(at, &arns).await {
                Ok(g) => g,
                Err(e) => {
                    self.note(at, node, "Target groups not readable", e.to_string());
                    Vec::new()
                }
            }
        };
        for l in listeners {
            let port = l.port.map(|p| format!(" :{p}")).unwrap_or_default();
            let lid = format!("listener:{}", l.arn);
            let rules = l.routes.len();
            let ln = FlowNode::new(&lid, FlowKind::Listener, format!("{}{port}", l.protocol))
                .sub(match l.certificates {
                    0 => format!("{rules} rule{}", if rules == 1 { "" } else { "s" }),
                    n => format!(
                        "{rules} rule{} · {n} certificate{}",
                        if rules == 1 { "" } else { "s" },
                        if n == 1 { "" } else { "s" }
                    ),
                })
                .fact("Protocol", &l.protocol)
                .fact("Port", l.port.map(|p| p.to_string()).unwrap_or_default())
                .fact("Certificates", l.certificates.to_string())
                .net(NetInfo {
                    port: l.port,
                    protocol: Some(l.protocol.clone()),
                    ..NetInfo::at(at)
                });
            self.add(at, Some(node), ln, None, None);
            for (i, route) in l.routes.iter().enumerate() {
                let info = Some(RouteInfo {
                    order: i as u32,
                    conditions: route.conditions.clone(),
                });
                match &route.action {
                    Action::Forward(targets) => {
                        let weighted = targets.len() > 1;
                        for (tg_arn, weight) in targets {
                            let label = match (weighted, weight) {
                                (true, Some(w)) => format!("{} · weight {w}", route.when),
                                _ => route.when.clone(),
                            };
                            let Some(group) = groups.iter().find(|g| &g.arn == tg_arn).cloned()
                            else {
                                let n = FlowNode::new(
                                    format!("tg:{tg_arn}"),
                                    FlowKind::TargetGroup,
                                    tg_arn.rsplit('/').nth(1).unwrap_or(tg_arn),
                                )
                                .sub("not readable");
                                let nid = n.id.clone();
                                self.add(at, Some(&lid), n, Some(label), None);
                                self.edge_info(&lid, &nid, None, info.clone());
                                continue;
                            };
                            let gn = tg_node(at, &group);
                            let gid = gn.id.clone();
                            let new = self.add(at, Some(&lid), gn, Some(label), None);
                            self.edge_info(&lid, &gid, None, info.clone());
                            if new {
                                self.queue.push_back(Step::TargetGroup {
                                    node: gid,
                                    at: at.clone(),
                                    group,
                                });
                            }
                        }
                    }
                    Action::Redirect(to) | Action::Fixed(to) | Action::Other(to) => {
                        let title = match &route.action {
                            Action::Redirect(_) => "redirect",
                            Action::Fixed(_) => "fixed response",
                            _ => "action",
                        };
                        let n =
                            FlowNode::new(format!("action:{}:{i}", l.arn), FlowKind::Action, title)
                                .sub(to.clone())
                                .fact("Does", to.clone());
                        let nid = n.id.clone();
                        self.add(at, Some(&lid), n, Some(route.when.clone()), None);
                        self.edge_info(&lid, &nid, None, info.clone());
                    }
                }
            }
        }
    }

    async fn classic(&mut self, at: &At, node: &str, lb: &Lb) {
        let targets = match self.src.classic_targets(at, &lb.name).await {
            Ok(t) => t,
            Err(e) => return self.note(at, node, "Instances not readable", e.to_string()),
        };
        if targets.is_empty() {
            return self.dead_end(at, node, "No instances", "none registered");
        }
        let label = (!lb.classic_listeners.is_empty()).then(|| lb.classic_listeners.join(", "));
        let port = lb.classic_ports().first().map(|(_, p)| *p);
        let targets: Vec<Target> = targets
            .into_iter()
            .map(|t| Target {
                port: t.port.or(port),
                ..t
            })
            .collect();
        self.instances(at, node, &targets, |_| label.clone()).await;
    }

    /// Instance targets, looked up together.
    async fn instances(
        &mut self,
        at: &At,
        parent: &str,
        targets: &[Target],
        label: impl Fn(&Target) -> Option<String>,
    ) {
        let ids: Vec<String> = targets.iter().map(|t| t.id.clone()).collect();
        let found = self.src.instances(at, &ids).await.unwrap_or_default();
        for t in targets {
            let node = match found.iter().find(|i| i.id == t.id) {
                Some(i) => instance_node(at, i),
                None => FlowNode::new(format!("i:{}", t.id), FlowKind::Instance, &t.id)
                    .fact("Instance", &t.id),
            };
            let edge = [label(t), t.state.clone()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
            let id = node.id.clone();
            self.add(
                at,
                Some(parent),
                node,
                Some(edge),
                t.state.as_deref().map(health_tone),
            );
            self.edge_info(parent, &id, t.port, None);
        }
    }

    async fn group(&mut self, at: &At, node: &str, group: TargetGroup) {
        if self.deep(node) {
            return self.note(at, node, "Stopped", "too many hops");
        }
        let targets = match self.src.targets(at, &group.arn).await {
            Ok(t) => t,
            Err(e) => return self.note(at, node, "Targets not readable", e.to_string()),
        };
        if targets.is_empty() {
            return self.dead_end(at, node, "No targets", "none registered");
        }
        let healthy = targets
            .iter()
            .filter(|t| t.state.as_deref() == Some("healthy"))
            .count();
        let total = targets.len();
        self.change(node, |n| {
            let tone = if healthy == total {
                FlowTone::Ok
            } else if healthy == 0 {
                FlowTone::Bad
            } else {
                FlowTone::Pending
            };
            n.tone(Some(tone))
                .fact("Healthy", format!("{healthy} of {total}"))
        });
        let shown = &targets[..total.min(MAX_TARGETS)];
        let port = |t: &Target| t.port.map(|p| format!(":{p}"));
        let edge = |t: &Target| {
            [port(t), t.state.clone()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ")
        };
        match group.target_type.as_str() {
            "instance" => self.instances(at, node, shown, port).await,
            "ip" => {
                for t in shown {
                    let id = format!("ip:{}:{}:{}", at.profile, at.region, t.id);
                    let title = match t.port {
                        Some(p) => format!("{}:{p}", t.id),
                        None => t.id.clone(),
                    };
                    let n = FlowNode::new(&id, FlowKind::Ip, title)
                        .fact("Address", &t.id)
                        .fact("Zone", t.zone.clone().unwrap_or_default())
                        .fact("Health", t.state.clone().unwrap_or_default())
                        .fact("Reason", t.reason.clone().unwrap_or_default());
                    let new = self.add(
                        at,
                        Some(node),
                        n,
                        Some(edge(t)),
                        t.state.as_deref().map(health_tone),
                    );
                    self.edge_info(node, &id, t.port, None);
                    if new {
                        self.queue.push_back(Step::Ip {
                            node: id,
                            at: at.clone(),
                            ip: t.id.clone(),
                        });
                    }
                }
            }
            "lambda" => {
                for t in shown {
                    let name = t.id.rsplit(':').next().unwrap_or(&t.id);
                    let n = FlowNode::new(format!("lambda:{}", t.id), FlowKind::Lambda, name)
                        .sub("Lambda function")
                        .fact("ARN", &t.id);
                    self.add(
                        at,
                        Some(node),
                        n,
                        t.state.clone(),
                        t.state.as_deref().map(health_tone),
                    );
                }
            }
            "alb" => {
                let lbs = self.lbs(at).await.unwrap_or_default();
                for t in shown {
                    match lbs
                        .iter()
                        .find(|lb| lb.arn.as_deref() == Some(&t.id))
                        .cloned()
                    {
                        Some(lb) => {
                            let lid = lb_id(at, &lb);
                            self.push_lb(
                                at,
                                node,
                                lb,
                                Some(edge(t)),
                                t.state.as_deref().map(health_tone),
                            );
                            self.edge_info(node, &lid, t.port, None);
                        }
                        None => {
                            let n = FlowNode::new(
                                format!("lb:{}", t.id),
                                FlowKind::LoadBalancer,
                                t.id.rsplit('/').nth(1).unwrap_or(&t.id),
                            )
                            .sub("ALB not readable");
                            self.add(at, Some(node), n, Some(edge(t)), None);
                        }
                    }
                }
            }
            other => self.note(at, node, "Not followed", format!("{other} targets")),
        }
        if total > shown.len() {
            self.note(
                at,
                node,
                "More targets",
                format!("{} more not drawn", total - shown.len()),
            );
        }
    }

    /// The interface that holds `ip`: in `at`'s account, else (public addresses only) in
    /// another account.
    async fn find_interface(&mut self, at: &At, node: &str, ip: &str) -> Option<(At, Interface)> {
        match self.src.interfaces(at, ip).await {
            Ok(found) => {
                if let Some(eni) = found.into_iter().next() {
                    return Some((at.clone(), eni));
                }
            }
            Err(e) => self.note(at, node, "Interfaces not readable", e.to_string()),
        }
        if is_private(ip) {
            return None;
        }
        let others = self.others(&at.profile).await;
        let src = self.src;
        let found = join_all(others.iter().map(|a| {
            let there = At::new(&a.profile, &at.region);
            async move { (src.interfaces(&there, ip).await, there) }
        }))
        .await;
        let mut hit = None;
        for (result, there) in found {
            match result {
                Ok(list) => {
                    if hit.is_none()
                        && let Some(eni) = list.into_iter().next()
                    {
                        hit = Some((there, eni));
                    }
                }
                Err(e) => self.skip(&there.profile, e.to_string()),
            }
        }
        hit
    }

    /// What owns an address: an instance, a load balancer, or another kind of interface.
    async fn ip(&mut self, at: &At, node: &str, ip: &str) {
        let Some((there, eni)) = self.find_interface(at, node, ip).await else {
            let region = at.region.clone();
            let scope = if is_private(ip) {
                format!("not found in {region}")
            } else {
                format!("not found in any account in {region}")
            };
            self.change(node, |n| n.sub(scope).tone(Some(FlowTone::Off)));
            return;
        };
        let account = self.label(&there.profile);
        let net = eni.net(&there);
        self.change(node, |n| {
            n.net(net)
                .sub(eni.description.clone())
                .fact("Interface", &eni.id)
                .fact("Interface type", eni.kind.clone().unwrap_or_default())
                .fact("Description", &eni.description)
                .fact("Zone", eni.zone.clone().unwrap_or_default())
                .fact(
                    "Found in",
                    if there.profile == at.profile {
                        String::new()
                    } else {
                        account.unwrap_or_else(|| there.profile.clone())
                    },
                )
        });
        if let Some(instance) = &eni.instance {
            let found = self
                .src
                .instances(&there, std::slice::from_ref(instance))
                .await
                .unwrap_or_default();
            let n = match found.first() {
                Some(i) => instance_node(&there, i),
                None => FlowNode::new(format!("i:{instance}"), FlowKind::Instance, instance),
            };
            self.add(&there, Some(node), n, Some(eni.id.clone()), None);
        } else if let Some(name) = elb_of_interface(&eni.description) {
            match self.lbs(&there).await {
                Ok(lbs) => match lbs.into_iter().find(|lb| lb.name == name) {
                    Some(lb) => self.push_lb(&there, node, lb, Some(eni.id.clone()), None),
                    None => self.note(&there, node, "Load balancer not found", name.to_owned()),
                },
                Err(e) => self.note(&there, node, "Load balancers not readable", e.to_string()),
            }
        } else {
            let n = FlowNode::new(format!("eni:{}", eni.id), FlowKind::Interface, &eni.id)
                .sub(if eni.description.is_empty() {
                    eni.kind.clone().unwrap_or_default()
                } else {
                    eni.description.clone()
                })
                .fact("Interface", &eni.id)
                .fact("Type", eni.kind.clone().unwrap_or_default())
                .fact("Description", &eni.description)
                .fact("Private IP", eni.private_ip.clone().unwrap_or_default())
                .fact("Public IP", eni.public_ip.clone().unwrap_or_default())
                .net(eni.net(&there));
            self.add(&there, Some(node), n, None, None);
        }
    }
}

/// Traces `record` (in `profile`'s account), sending what each step finds to `on_update`; the
/// last update has `done`. `region` is where plain addresses are looked up.
pub(crate) async fn trace<S: Source>(
    src: &S,
    profile: &str,
    region: &str,
    record: &RecordRef,
    on_update: impl FnMut(FlowUpdate),
) -> Result<()> {
    let records = src.records(profile, &record.zone_id).await?;
    let wanted = host_key(&record.name);
    let found = records
        .into_iter()
        .find(|r| {
            host_key(&r.name) == wanted
                && r.kind == record.kind
                && r.set_identifier == record.set_identifier
        })
        .ok_or_else(|| Error::Aws(format!("record {} {} not found", record.kind, record.name)))?;

    let home = At::new(profile, region);
    let root = record_node(&record.zone_id, &found);
    let step = Step::Record {
        node: root.id.clone(),
        at: home.clone(),
        record: found,
    };
    Tracer::new(src, home)
        .run(root, Some(step), on_update)
        .await;
    Ok(())
}

// --- the real source -----------------------------------------------------------------------

pub(super) struct AwsSource<'a> {
    pub(super) aws: &'a Aws,
    /// Route 53 and STS are global; this region signs their calls.
    pub(super) region: &'a str,
}

pub(super) fn opt(s: Option<&str>) -> Option<String> {
    s.filter(|s| !s.is_empty()).map(str::to_owned)
}

pub(super) fn v2_lb(lb: &aws_sdk_elasticloadbalancingv2::types::LoadBalancer) -> Lb {
    Lb {
        arn: opt(lb.load_balancer_arn()),
        name: lb.load_balancer_name().unwrap_or_default().to_owned(),
        kind: lb
            .r#type()
            .map(|t| t.as_str().to_owned())
            .unwrap_or_default(),
        scheme: lb.scheme().map(|s| s.as_str().to_owned()),
        state: lb
            .state()
            .and_then(|s| s.code())
            .map(|c| c.as_str().to_owned()),
        dns: lb.dns_name().unwrap_or_default().to_owned(),
        vpc: opt(lb.vpc_id()),
        classic_listeners: Vec::new(),
        security_groups: lb.security_groups().to_vec(),
        subnets: lb
            .availability_zones()
            .iter()
            .filter_map(|z| opt(z.subnet_id()))
            .collect(),
    }
}

pub(super) fn classic_lb(lb: &aws_sdk_elasticloadbalancing::types::LoadBalancerDescription) -> Lb {
    Lb {
        arn: None,
        name: lb.load_balancer_name().unwrap_or_default().to_owned(),
        kind: "classic".to_owned(),
        scheme: opt(lb.scheme()),
        state: None,
        dns: lb.dns_name().unwrap_or_default().to_owned(),
        vpc: opt(lb.vpc_id()),
        classic_listeners: lb
            .listener_descriptions()
            .iter()
            .filter_map(|d| d.listener())
            .map(|l| {
                format!(
                    "{}:{} → {}:{}",
                    l.protocol(),
                    l.load_balancer_port(),
                    l.instance_protocol().unwrap_or(l.protocol()),
                    l.instance_port()
                )
            })
            .collect(),
        security_groups: lb.security_groups().to_vec(),
        subnets: lb.subnets().to_vec(),
    }
}

impl Source for AwsSource<'_> {
    async fn profiles(&self) -> Vec<String> {
        super::list_profiles()
            .map(|p| p.into_iter().map(|p| p.name).collect())
            .unwrap_or_default()
    }

    async fn account(&self, profile: &str) -> Result<String> {
        match tokio::time::timeout(SIGN_IN_TIMEOUT, self.aws.connect(profile, self.region)).await {
            Ok(identity) => Ok(identity?.account),
            Err(_) => Err(Error::Aws("signing in took too long".into())),
        }
    }

    async fn zones(&self, profile: &str) -> Result<Vec<ZoneRef>> {
        let route53 = aws_sdk_route53::Client::new(&self.aws.config(profile, self.region).await);
        let mut zones = Vec::new();
        let mut pages = route53.list_hosted_zones().into_paginator().send();
        while let Some(page) = pages.next().await {
            let page = page.map_err(aws_error)?;
            zones.extend(page.hosted_zones().iter().map(|z| ZoneRef {
                id: z.id().trim_start_matches("/hostedzone/").to_owned(),
                name: host_key(z.name()),
            }));
        }
        Ok(zones)
    }

    async fn records(&self, profile: &str, zone_id: &str) -> Result<Vec<DnsRecord>> {
        let route53 = aws_sdk_route53::Client::new(&self.aws.config(profile, self.region).await);
        Ok(zone_records(&route53, zone_id)
            .await?
            .iter()
            .map(DnsRecord::from)
            .collect())
    }

    async fn load_balancers(&self, at: &At) -> Result<Vec<Lb>> {
        let config = self.aws.config(&at.profile, &at.region).await;
        let v2 = aws_sdk_elasticloadbalancingv2::Client::new(&config);
        let classic = aws_sdk_elasticloadbalancing::Client::new(&config);
        let mut lbs = Vec::new();
        let mut pages = v2.describe_load_balancers().into_paginator().send();
        while let Some(page) = pages.next().await {
            let page = page.map_err(aws_error)?;
            lbs.extend(page.load_balancers().iter().map(v2_lb));
        }
        // Few accounts still have classic ones; not being allowed to list them is no failure.
        let mut pages = classic.describe_load_balancers().into_paginator().send();
        while let Some(Ok(page)) = pages.next().await {
            lbs.extend(page.load_balancer_descriptions().iter().map(classic_lb));
        }
        Ok(lbs)
    }

    async fn find_load_balancer(&self, at: &At, name: &str) -> Result<Vec<Lb>> {
        let config = self.aws.config(&at.profile, &at.region).await;
        let v2 = aws_sdk_elasticloadbalancingv2::Client::new(&config);
        let classic = aws_sdk_elasticloadbalancing::Client::new(&config);
        let (v2_out, classic_out) = tokio::join!(
            v2.describe_load_balancers().names(name).send(),
            classic
                .describe_load_balancers()
                .load_balancer_names(name)
                .send(),
        );
        let mut lbs = match v2_out {
            Ok(out) => out.load_balancers().iter().map(v2_lb).collect(),
            Err(e)
                if e.as_service_error()
                    .is_some_and(|s| s.is_load_balancer_not_found_exception()) =>
            {
                Vec::new()
            }
            Err(e) => return Err(aws_error(e)),
        };
        if let Ok(out) = classic_out {
            lbs.extend(out.load_balancer_descriptions().iter().map(classic_lb));
        }
        Ok(lbs)
    }

    async fn listeners(&self, at: &At, lb_arn: &str) -> Result<Vec<Listener>> {
        use aws_sdk_elasticloadbalancingv2::types::{Action as SdkAction, RuleCondition};
        let elb = aws_sdk_elasticloadbalancingv2::Client::new(
            &self.aws.config(&at.profile, &at.region).await,
        );
        let out = elb
            .describe_listeners()
            .load_balancer_arn(lb_arn)
            .send()
            .await
            .map_err(aws_error)?;
        let action = |actions: &[SdkAction]| -> Action {
            // Authentication runs first; what follows decides where the request goes.
            let a = actions
                .iter()
                .find(|a| {
                    !a.r#type()
                        .is_some_and(|t| t.as_str().starts_with("authenticate"))
                })
                .or(actions.first());
            let Some(a) = a else {
                return Action::Other("no action".into());
            };
            if let Some(f) = a.forward_config().filter(|f| !f.target_groups().is_empty()) {
                return Action::Forward(
                    f.target_groups()
                        .iter()
                        .filter_map(|t| {
                            t.target_group_arn().map(|arn| (arn.to_owned(), t.weight()))
                        })
                        .collect(),
                );
            }
            if let Some(arn) = a.target_group_arn() {
                return Action::Forward(vec![(arn.to_owned(), None)]);
            }
            if let Some(r) = a.redirect_config() {
                return Action::Redirect(format!(
                    "{} to {}://{}:{}{}",
                    r.status_code()
                        .map(|c| c.as_str())
                        .unwrap_or_default()
                        .trim_start_matches("HTTP_"),
                    r.protocol().unwrap_or("#{protocol}"),
                    r.host().unwrap_or("#{host}"),
                    r.port().unwrap_or("#{port}"),
                    r.path().unwrap_or("/#{path}")
                ));
            }
            if let Some(f) = a.fixed_response_config() {
                return Action::Fixed(format!(
                    "{}{}",
                    f.status_code().unwrap_or_default(),
                    f.content_type()
                        .map(|c| format!(" {c}"))
                        .unwrap_or_default()
                ));
            }
            Action::Other(
                a.r#type()
                    .map(|t| t.as_str().to_owned())
                    .unwrap_or_default(),
            )
        };
        let conditions = |c: &[RuleCondition]| -> Vec<(String, Vec<String>)> {
            c.iter()
                .map(|c| {
                    let field = c.field().unwrap_or_default();
                    let values: Vec<String> = if let Some(h) = c.host_header_config() {
                        h.values().to_vec()
                    } else if let Some(p) = c.path_pattern_config() {
                        p.values().to_vec()
                    } else if let Some(h) = c.http_header_config() {
                        vec![format!(
                            "{}={}",
                            h.http_header_name().unwrap_or_default(),
                            h.values().join("|")
                        )]
                    } else if let Some(m) = c.http_request_method_config() {
                        m.values().to_vec()
                    } else if let Some(s) = c.source_ip_config() {
                        s.values().to_vec()
                    } else if let Some(q) = c.query_string_config() {
                        q.values()
                            .iter()
                            .map(|kv| {
                                format!(
                                    "{}={}",
                                    kv.key().unwrap_or("*"),
                                    kv.value().unwrap_or_default()
                                )
                            })
                            .collect()
                    } else {
                        c.values().to_vec()
                    };
                    let field = match field {
                        "host-header" => "host",
                        "path-pattern" => "path",
                        "http-header" => "header",
                        "http-request-method" => "method",
                        "source-ip" => "source",
                        "query-string" => "query",
                        other => other,
                    };
                    (field.to_owned(), values)
                })
                .collect()
        };
        let mut listeners = Vec::new();
        for l in out.listeners() {
            let arn = l.listener_arn().unwrap_or_default().to_owned();
            let mut routes = Vec::new();
            // Network listeners have no rules besides the default.
            let rules = if l
                .protocol()
                .is_some_and(|p| matches!(p.as_str(), "HTTP" | "HTTPS"))
            {
                elb.describe_rules().listener_arn(&arn).send().await.ok()
            } else {
                None
            };
            if let Some(rules) = rules {
                let mut rules: Vec<_> = rules
                    .rules()
                    .iter()
                    .filter(|r| !r.is_default().unwrap_or(false))
                    .collect();
                rules.sort_by_key(|r| {
                    r.priority()
                        .and_then(|p| p.parse::<i64>().ok())
                        .unwrap_or(i64::MAX)
                });
                for r in rules {
                    let conditions = conditions(r.conditions());
                    routes.push(Route {
                        when: describe_conditions(&conditions),
                        conditions,
                        action: action(r.actions()),
                    });
                }
            }
            routes.push(Route {
                when: "default".to_owned(),
                conditions: Vec::new(),
                action: action(l.default_actions()),
            });
            listeners.push(Listener {
                arn,
                protocol: l
                    .protocol()
                    .map(|p| p.as_str().to_owned())
                    .unwrap_or_else(|| "GENEVE".into()),
                port: l.port(),
                certificates: l.certificates().len(),
                routes,
            });
        }
        listeners.sort_by_key(|l| l.port);
        Ok(listeners)
    }

    async fn target_groups(&self, at: &At, arns: &[String]) -> Result<Vec<TargetGroup>> {
        let elb = aws_sdk_elasticloadbalancingv2::Client::new(
            &self.aws.config(&at.profile, &at.region).await,
        );
        let out = elb
            .describe_target_groups()
            .set_target_group_arns(Some(arns.to_vec()))
            .send()
            .await
            .map_err(aws_error)?;
        // Whether targets see the client's address: a target group attribute, on network ones.
        let preserve = join_all(out.target_groups().iter().map(|g| {
            let elb = &elb;
            async move {
                let arn = g.target_group_arn()?;
                let network = g.protocol().is_some_and(|p| {
                    matches!(
                        p.as_str(),
                        "TCP" | "TLS" | "UDP" | "TCP_UDP" | "QUIC" | "TCP_QUIC"
                    )
                });
                if !network {
                    return None;
                }
                let attrs = elb
                    .describe_target_group_attributes()
                    .target_group_arn(arn)
                    .send()
                    .await
                    .ok()?;
                attrs
                    .attributes()
                    .iter()
                    .find(|a| a.key() == Some("preserve_client_ip.enabled"))
                    .and_then(|a| a.value())
                    .map(|v| v == "true")
            }
        }))
        .await;
        Ok(out
            .target_groups()
            .iter()
            .zip(preserve)
            .map(|(g, preserve_client_ip)| TargetGroup {
                arn: g.target_group_arn().unwrap_or_default().to_owned(),
                name: g.target_group_name().unwrap_or_default().to_owned(),
                protocol: g.protocol().map(|p| p.as_str().to_owned()),
                port: g.port(),
                target_type: g
                    .target_type()
                    .map(|t| t.as_str().to_owned())
                    .unwrap_or_else(|| "instance".into()),
                health_check: Some(
                    format!(
                        "{} {}",
                        g.health_check_protocol()
                            .map(|p| p.as_str())
                            .unwrap_or_default(),
                        g.health_check_path().unwrap_or_default()
                    )
                    .trim()
                    .to_owned(),
                )
                .filter(|s| !s.is_empty()),
                preserve_client_ip,
                vpc: opt(g.vpc_id()),
            })
            .collect())
    }

    async fn targets(&self, at: &At, group_arn: &str) -> Result<Vec<Target>> {
        let elb = aws_sdk_elasticloadbalancingv2::Client::new(
            &self.aws.config(&at.profile, &at.region).await,
        );
        let out = elb
            .describe_target_health()
            .target_group_arn(group_arn)
            .send()
            .await
            .map_err(aws_error)?;
        Ok(out
            .target_health_descriptions()
            .iter()
            .filter_map(|d| {
                let t = d.target()?;
                let h = d.target_health();
                Some(Target {
                    id: t.id()?.to_owned(),
                    port: t.port(),
                    zone: opt(t.availability_zone()),
                    state: h.and_then(|h| h.state()).map(|s| s.as_str().to_owned()),
                    reason: h
                        .and_then(|h| h.description().or(h.reason().map(|r| r.as_str())))
                        .map(str::to_owned),
                })
            })
            .collect())
    }

    async fn classic_targets(&self, at: &At, name: &str) -> Result<Vec<Target>> {
        let elb = aws_sdk_elasticloadbalancing::Client::new(
            &self.aws.config(&at.profile, &at.region).await,
        );
        let out = elb
            .describe_instance_health()
            .load_balancer_name(name)
            .send()
            .await
            .map_err(aws_error)?;
        Ok(out
            .instance_states()
            .iter()
            .map(|s| Target {
                id: s.instance_id().unwrap_or_default().to_owned(),
                port: None,
                zone: None,
                state: opt(s.state()),
                reason: opt(s.description()),
            })
            .collect())
    }

    async fn instances(&self, at: &At, ids: &[String]) -> Result<Vec<Instance>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ec2 = aws_sdk_ec2::Client::new(&self.aws.config(&at.profile, &at.region).await);
        let out = ec2
            .describe_instances()
            .set_instance_ids(Some(ids.to_vec()))
            .send()
            .await
            .map_err(aws_error)?;
        Ok(out
            .reservations()
            .iter()
            .flat_map(|r| r.instances())
            .map(|i| Instance {
                id: i.instance_id().unwrap_or_default().to_owned(),
                name: i
                    .tags()
                    .iter()
                    .find(|t| t.key() == Some("Name"))
                    .and_then(|t| t.value())
                    .unwrap_or_default()
                    .to_owned(),
                state: i
                    .state()
                    .and_then(|s| s.name())
                    .map(|n| n.as_str().to_owned()),
                kind: i.instance_type().map(|t| t.as_str().to_owned()),
                private_ip: opt(i.private_ip_address()),
                public_ip: opt(i.public_ip_address()),
                zone: i.placement().and_then(|p| opt(p.availability_zone())),
                security_groups: i
                    .security_groups()
                    .iter()
                    .filter_map(|g| opt(g.group_id()))
                    .collect(),
                subnet: opt(i.subnet_id()),
                vpc: opt(i.vpc_id()),
            })
            .collect())
    }

    async fn interfaces(&self, at: &At, ip: &str) -> Result<Vec<Interface>> {
        let field = if is_private(ip) {
            "addresses.private-ip-address"
        } else {
            "association.public-ip"
        };
        self.interfaces_where(at, field, ip).await
    }

    async fn interfaces_where(&self, at: &At, filter: &str, value: &str) -> Result<Vec<Interface>> {
        let ec2 = aws_sdk_ec2::Client::new(&self.aws.config(&at.profile, &at.region).await);
        let mut pages = ec2
            .describe_network_interfaces()
            .filters(Filter::builder().name(filter).values(value).build())
            .max_results(1000)
            .into_paginator()
            .send();
        let mut found = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page.map_err(aws_error)?;
            found.extend(page.network_interfaces().iter().map(|n| {
                Interface {
                    id: n.network_interface_id().unwrap_or_default().to_owned(),
                    description: n.description().unwrap_or_default().to_owned(),
                    kind: n.interface_type().map(|t| t.as_str().to_owned()),
                    instance: n.attachment().and_then(|a| opt(a.instance_id())),
                    private_ip: opt(n.private_ip_address()),
                    public_ip: n.association().and_then(|a| opt(a.public_ip())),
                    zone: opt(n.availability_zone()),
                    security_groups: n
                        .groups()
                        .iter()
                        .filter_map(|g| opt(g.group_id()))
                        .collect(),
                    subnet: opt(n.subnet_id()),
                    vpc: opt(n.vpc_id()),
                }
            }));
        }
        Ok(found)
    }

    async fn vpcs(&self, at: &At, ids: &[String]) -> Result<Vec<VpcRef>> {
        let ec2 = aws_sdk_ec2::Client::new(&self.aws.config(&at.profile, &at.region).await);
        super::network::read_vpcs(&ec2, ids).await
    }

    async fn subnets(&self, at: &At, vpc: Option<&str>, ids: &[String]) -> Result<Vec<SubnetRef>> {
        let ec2 = aws_sdk_ec2::Client::new(&self.aws.config(&at.profile, &at.region).await);
        super::network::read_subnets(&ec2, vpc, ids).await
    }

    async fn gateways(
        &self,
        at: &At,
        vpc: Option<&str>,
        ids: &[String],
    ) -> Result<Vec<GatewayRef>> {
        let ec2 = aws_sdk_ec2::Client::new(&self.aws.config(&at.profile, &at.region).await);
        super::network::read_gateways(&ec2, vpc, ids).await
    }

    async fn security_groups(&self, at: &At, ids: &[String]) -> Result<Vec<GroupRef>> {
        let ec2 = aws_sdk_ec2::Client::new(&self.aws.config(&at.profile, &at.region).await);
        super::network::read_groups(&ec2, ids).await
    }
}

impl Aws {
    /// A hosted zone's record sets (up to 1000).
    pub async fn route53_records(
        &self,
        profile: &str,
        region: &str,
        zone_id: &str,
    ) -> Result<Vec<DnsRecord>> {
        let route53 = aws_sdk_route53::Client::new(&self.config(profile, region).await);
        Ok(zone_records(&route53, zone_id)
            .await?
            .iter()
            .map(DnsRecord::from)
            .collect())
    }

    /// Follows a record to what serves it, into the accounts of other profiles too; see the
    /// module docs. `region` is where plain addresses are looked for.
    pub async fn record_flow(
        &self,
        profile: &str,
        region: &str,
        record: &RecordRef,
        on_update: impl FnMut(FlowUpdate),
    ) -> Result<()> {
        let src = AwsSource { aws: self, region };
        trace(&src, profile, region, record, on_update).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescapes_names() {
        assert_eq!(unescape("\\052.example.com."), "*.example.com.");
        assert_eq!(
            host_key("dualstack.My-LB-1.ap-southeast-1.elb.amazonaws.com."),
            "my-lb-1.ap-southeast-1.elb.amazonaws.com"
        );
    }

    #[test]
    fn classifies_hosts() {
        assert_eq!(
            classify("dualstack.web-123.ap-southeast-1.elb.amazonaws.com."),
            HostKind::Elb {
                region: "ap-southeast-1".into()
            }
        );
        assert_eq!(
            classify("net-abc.elb.us-east-1.amazonaws.com"),
            HostKind::Elb {
                region: "us-east-1".into()
            }
        );
        assert_eq!(
            classify("internal-api-9.eu-central-2.elb.amazonaws.com"),
            HostKind::Elb {
                region: "eu-central-2".into()
            }
        );
        assert_eq!(classify("d111.cloudfront.net"), HostKind::CloudFront);
        assert_eq!(
            classify("abc.execute-api.us-east-1.amazonaws.com"),
            HostKind::ApiGateway
        );
        assert_eq!(classify("www.example.com"), HostKind::Other);
        assert!(is_region("us-gov-west-1") && !is_region("elb") && !is_region("web-123"));
    }

    #[test]
    fn reads_names_from_load_balancer_dns_names() {
        let name = |h: &str| lb_name(h);
        assert_eq!(
            name("dualstack.my-web-1234567890.ap-southeast-1.elb.amazonaws.com").as_deref(),
            Some("my-web")
        );
        assert_eq!(
            name("internal-api-42.us-east-1.elb.amazonaws.com").as_deref(),
            Some("api")
        );
        assert_eq!(
            name("edge-0a1b2c3d4e.elb.eu-west-1.amazonaws.com").as_deref(),
            Some("edge")
        );
        assert_eq!(name("nodash.elb.eu-west-1.amazonaws.com"), None);
    }

    #[test]
    fn finds_the_closest_zone() {
        let zones = vec![
            ZoneRef {
                id: "A".into(),
                name: "example.com".into(),
            },
            ZoneRef {
                id: "B".into(),
                name: "dev.example.com".into(),
            },
        ];
        assert_eq!(zone_of("api.dev.example.com", &zones).unwrap().id, "B");
        assert_eq!(zone_of("example.com", &zones).unwrap().id, "A");
        assert!(zone_of("example.org", &zones).is_none());
        assert!(zone_of("notexample.com", &zones).is_none());
    }

    #[test]
    fn reads_interface_descriptions() {
        assert_eq!(
            elb_of_interface("ELB app/web/50dc6c495c0c9188"),
            Some("web")
        );
        assert_eq!(elb_of_interface("ELB net/edge/abc"), Some("edge"));
        assert_eq!(elb_of_interface("ELB legacy"), Some("legacy"));
        assert_eq!(elb_of_interface("aws-K8S-i-0abc"), None);
    }

    fn record(name: &str, kind: &str, values: &[&str], alias: Option<&str>) -> DnsRecord {
        DnsRecord {
            name: name.into(),
            kind: kind.into(),
            ttl: alias.is_none().then_some(300),
            values: values.iter().map(|v| (*v).to_owned()).collect(),
            alias: alias.map(str::to_owned),
            alias_zone: None,
            evaluate_health: false,
            set_identifier: None,
            routing: None,
            health_check: None,
        }
    }

    const NLB: &str = "arn:aws:elasticloadbalancing:ap-southeast-1:222:loadbalancer/net/edge/1";
    const ALB: &str = "arn:aws:elasticloadbalancing:ap-southeast-1:222:loadbalancer/app/web/2";

    /// Profile `a` (account 111) has zone example.com:
    /// - `www` CNAME `app`, an alias to NLB `edge` in profile `b` (account 222), whose target is
    ///   ALB `web` there, with host/path rules to instance and IP target groups;
    /// - `db` A 10.0.0.9 (an interface of `a`) and 203.0.113.1 (nobody's);
    /// - `shop` CNAME `shop.partner.net`, a zone of `b`: A 198.51.100.7, an instance of `b`.
    ///
    /// `b2` signs in to account 222 too; `broken` cannot sign in.
    struct Fake;

    impl Source for Fake {
        async fn profiles(&self) -> Vec<String> {
            ["broken", "a", "b", "b2"].map(str::to_owned).to_vec()
        }
        async fn account(&self, profile: &str) -> Result<String> {
            match profile {
                "a" => Ok("111".into()),
                "b" | "b2" => Ok("222".into()),
                _ => Err(Error::Aws("token expired".into())),
            }
        }
        async fn zones(&self, profile: &str) -> Result<Vec<ZoneRef>> {
            Ok(match profile {
                "a" => vec![ZoneRef {
                    id: "Z1".into(),
                    name: "example.com".into(),
                }],
                "b" | "b2" => vec![ZoneRef {
                    id: "Z2".into(),
                    name: "partner.net".into(),
                }],
                _ => panic!("zones of {profile}"),
            })
        }
        async fn records(&self, profile: &str, zone_id: &str) -> Result<Vec<DnsRecord>> {
            Ok(match (profile, zone_id) {
                ("a", "Z1") => vec![
                    record("www.example.com", "CNAME", &["app.example.com"], None),
                    record(
                        "app.example.com",
                        "A",
                        &[],
                        Some("dualstack.edge-1.elb.ap-southeast-1.amazonaws.com."),
                    ),
                    record("db.example.com", "A", &["10.0.0.9", "203.0.113.1"], None),
                    record("shop.example.com", "CNAME", &["shop.partner.net"], None),
                ],
                ("b", "Z2") => vec![record("shop.partner.net", "A", &["198.51.100.7"], None)],
                other => panic!("records {other:?}"),
            })
        }
        async fn load_balancers(&self, at: &At) -> Result<Vec<Lb>> {
            assert_eq!(at.region, "ap-southeast-1");
            let lb = |arn: &str, name: &str, kind: &str, dns: &str| Lb {
                arn: Some(arn.into()),
                name: name.into(),
                kind: kind.into(),
                scheme: Some("internet-facing".into()),
                state: Some("active".into()),
                dns: dns.into(),
                vpc: Some("vpc-b".into()),
                classic_listeners: vec![],
                security_groups: vec![format!("sg-{name}")],
                subnets: vec!["subnet-lb".into()],
            };
            Ok(match at.profile.as_str() {
                "b" => vec![
                    lb(
                        NLB,
                        "edge",
                        "network",
                        "edge-1.elb.ap-southeast-1.amazonaws.com",
                    ),
                    lb(
                        ALB,
                        "web",
                        "application",
                        "web-2.ap-southeast-1.elb.amazonaws.com",
                    ),
                ],
                _ => vec![],
            })
        }
        async fn find_load_balancer(&self, at: &At, name: &str) -> Result<Vec<Lb>> {
            assert_ne!(at.profile, "broken", "skipped before");
            let all = self.load_balancers(at).await?;
            Ok(all.into_iter().filter(|lb| lb.name == name).collect())
        }
        async fn listeners(&self, at: &At, lb: &str) -> Result<Vec<Listener>> {
            assert_eq!(at.profile, "b");
            Ok(if lb == NLB {
                vec![Listener {
                    arn: "l-nlb".into(),
                    protocol: "TCP".into(),
                    port: Some(443),
                    certificates: 0,
                    routes: vec![Route {
                        when: "default".into(),
                        conditions: vec![],
                        action: Action::Forward(vec![("tg-alb".into(), None)]),
                    }],
                }]
            } else {
                vec![Listener {
                    arn: "l-alb".into(),
                    protocol: "HTTPS".into(),
                    port: Some(443),
                    certificates: 1,
                    routes: vec![
                        Route {
                            when: "path /api/*".into(),
                            conditions: vec![("path".into(), vec!["/api/*".into()])],
                            action: Action::Forward(vec![("tg-ip".into(), None)]),
                        },
                        Route {
                            when: "default".into(),
                            conditions: vec![],
                            action: Action::Forward(vec![("tg-web".into(), None)]),
                        },
                        Route {
                            when: "host old.example.com".into(),
                            conditions: vec![("host".into(), vec!["old.example.com".into()])],
                            action: Action::Redirect("301 to https://new".into()),
                        },
                    ],
                }]
            })
        }
        async fn target_groups(&self, _: &At, arns: &[String]) -> Result<Vec<TargetGroup>> {
            Ok(arns
                .iter()
                .map(|arn| TargetGroup {
                    arn: arn.clone(),
                    name: arn.clone(),
                    protocol: Some("HTTP".into()),
                    port: Some(80),
                    target_type: match arn.as_str() {
                        "tg-alb" => "alb",
                        "tg-ip" => "ip",
                        _ => "instance",
                    }
                    .into(),
                    health_check: None,
                    preserve_client_ip: None,
                    vpc: Some("vpc-b".into()),
                })
                .collect())
        }
        async fn targets(&self, _: &At, group: &str) -> Result<Vec<Target>> {
            let t = |id: &str, state: &str| Target {
                id: id.into(),
                port: Some(80),
                zone: None,
                state: Some(state.into()),
                reason: None,
            };
            Ok(match group {
                "tg-alb" => vec![t(ALB, "healthy")],
                "tg-ip" => vec![t("10.0.1.5", "healthy")],
                _ => vec![t("i-1", "healthy"), t("i-2", "unhealthy")],
            })
        }
        async fn classic_targets(&self, _: &At, _: &str) -> Result<Vec<Target>> {
            Ok(vec![])
        }
        async fn instances(&self, _: &At, ids: &[String]) -> Result<Vec<Instance>> {
            Ok(ids
                .iter()
                .map(|id| Instance {
                    id: id.clone(),
                    name: format!("node-{id}"),
                    state: Some("running".into()),
                    kind: None,
                    private_ip: Some(format!("10.0.2.{}", id.len())),
                    public_ip: None,
                    zone: None,
                    security_groups: vec!["sg-app".into()],
                    subnet: Some("subnet-app".into()),
                    vpc: Some("vpc-b".into()),
                })
                .collect())
        }
        async fn interfaces(&self, at: &At, ip: &str) -> Result<Vec<Interface>> {
            let eni = |id: &str, instance: &str| Interface {
                id: id.into(),
                description: format!("eni of {instance}"),
                kind: Some("interface".into()),
                instance: Some(instance.into()),
                private_ip: Some(ip.into()),
                public_ip: None,
                zone: None,
                security_groups: vec!["sg-app".into()],
                subnet: Some("subnet-app".into()),
                vpc: None,
            };
            Ok(match (at.profile.as_str(), ip) {
                ("b", "10.0.1.5") => vec![eni("eni-1", "i-3")],
                ("a", "10.0.0.9") => vec![eni("eni-2", "i-4")],
                ("b", "198.51.100.7") => vec![eni("eni-3", "i-9")],
                _ => vec![],
            })
        }
        async fn interfaces_where(
            &self,
            at: &At,
            filter: &str,
            value: &str,
        ) -> Result<Vec<Interface>> {
            assert_eq!(at.profile, "b");
            let eni = |id: &str, description: &str, instance: Option<&str>| Interface {
                id: id.into(),
                description: description.into(),
                kind: Some("interface".into()),
                instance: instance.map(str::to_owned),
                private_ip: Some("10.0.3.3".into()),
                public_ip: None,
                zone: None,
                security_groups: vec![value.to_owned()],
                subnet: Some("subnet-app".into()),
                vpc: Some("vpc-b".into()),
            };
            Ok(match (filter, value) {
                ("group-id", "sg-app") => vec![
                    eni("eni-7", "", Some("i-7")),
                    eni("eni-8", "ELB app/web/2", None),
                    eni("eni-9", "ELB app/web/2", None),
                    eni("eni-10", "VPC Endpoint Interface vpce-1", None),
                ],
                _ => vec![],
            })
        }
        async fn vpcs(&self, _: &At, ids: &[String]) -> Result<Vec<VpcRef>> {
            Ok(ids
                .iter()
                .map(|id| VpcRef {
                    id: id.clone(),
                    name: "main".into(),
                    cidrs: vec!["10.0.0.0/16".into()],
                    state: Some("available".into()),
                    is_default: false,
                })
                .collect())
        }
        async fn subnets(&self, _: &At, vpc: Option<&str>, _: &[String]) -> Result<Vec<SubnetRef>> {
            let subnet = |id: &str, public: bool| SubnetRef {
                id: id.into(),
                name: String::new(),
                cidr: Some("10.0.1.0/24".into()),
                zone: None,
                vpc: Some("vpc-b".into()),
                route_table: None,
                routes: vec![(
                    "0.0.0.0/0".into(),
                    if public { "igw-1" } else { "nat-1" }.into(),
                )],
                public,
            };
            assert_eq!(vpc, Some("vpc-b"));
            Ok(vec![
                subnet("subnet-private", false),
                subnet("subnet-lb", true),
            ])
        }
        async fn gateways(
            &self,
            _: &At,
            _: Option<&str>,
            ids: &[String],
        ) -> Result<Vec<GatewayRef>> {
            let gw = |id: &str, kind: &str| GatewayRef {
                id: id.into(),
                kind: kind.into(),
                name: String::new(),
                state: Some("available".into()),
                vpc: Some("vpc-b".into()),
                subnet: None,
                public_ips: vec![],
                private_ips: vec![],
            };
            let all = vec![gw("nat-1", "nat"), gw("igw-1", "internet")];
            Ok(all
                .into_iter()
                .filter(|g| ids.is_empty() || ids.contains(&g.id))
                .collect())
        }
        async fn security_groups(&self, _: &At, ids: &[String]) -> Result<Vec<GroupRef>> {
            Ok(ids
                .iter()
                .map(|id| GroupRef {
                    id: id.clone(),
                    name: "app".into(),
                    vpc: Some("vpc-b".into()),
                    description: String::new(),
                    inbound: 1,
                    outbound: 1,
                })
                .collect())
        }
    }

    struct Run {
        nodes: Vec<FlowNode>,
        edges: Vec<FlowEdge>,
        skipped: Vec<(String, String)>,
        updates: usize,
    }

    impl Run {
        fn node(&self, title: &str) -> &FlowNode {
            self.nodes
                .iter()
                .find(|n| n.title == title)
                .unwrap_or_else(|| panic!("no {title}"))
        }
        fn edge(&self, from: &str, to: &str) -> &FlowEdge {
            let (from, to) = (&self.node(from).id, &self.node(to).id);
            self.edges
                .iter()
                .find(|e| &e.from == from && &e.to == to)
                .unwrap()
        }
    }

    fn run(name: &str, kind: &str) -> Run {
        let mut r = Run {
            nodes: Vec::new(),
            edges: Vec::new(),
            skipped: Vec::new(),
            updates: 0,
        };
        let record = RecordRef {
            zone_id: "Z1".into(),
            name: name.into(),
            kind: kind.into(),
            set_identifier: None,
        };
        futures::executor::block_on(trace(&Fake, "a", "ap-southeast-1", &record, |u| {
            r.updates += 1;
            for n in u.nodes {
                r.nodes.retain(|m| m.id != n.id);
                r.nodes.push(n);
            }
            r.edges.extend(u.edges);
            if let Some(s) = u.skipped {
                r.skipped = s;
            }
        }))
        .unwrap();
        r
    }

    #[test]
    fn follows_a_record_into_another_account() {
        let r = run("www.example.com.", "CNAME");
        assert!(r.updates > 3, "streamed in steps");
        for want in [
            "www.example.com",
            "app.example.com",
            "edge",
            "TCP :443",
            "tg-alb",
            "web",
            "HTTPS :443",
            "tg-ip",
            "tg-web",
            "redirect",
            "node-i-1",
            "node-i-2",
            "10.0.1.5:80",
            "node-i-3",
        ] {
            r.node(want);
        }
        assert_eq!(
            (
                r.node("www.example.com").depth,
                r.node("app.example.com").depth,
                r.node("edge").depth,
                r.node("node-i-3").depth
            ),
            (0, 1, 2, 9)
        );
        // Found in b's account, which b2 shares; broken is listed as not searched.
        assert_eq!(r.node("app.example.com").account, None);
        assert_eq!(r.node("edge").account.as_deref(), Some("b (222)"));
        assert_eq!(r.node("node-i-3").account.as_deref(), Some("b (222)"));
        assert!(r.edge("app.example.com", "edge").cross);
        assert!(!r.edge("edge", "TCP :443").cross);
        assert_eq!(
            r.skipped,
            vec![("broken".to_owned(), "token expired".to_owned())]
        );

        assert_eq!(
            r.edge("HTTPS :443", "tg-ip").label.as_deref(),
            Some("path /api/*")
        );
        let bad = r.edge("tg-web", "node-i-2");
        assert_eq!(
            (bad.label.as_deref(), bad.tone),
            (Some(":80 · unhealthy"), Some(FlowTone::Bad))
        );
        let web = r.node("tg-web");
        assert_eq!(web.tone, Some(FlowTone::Pending), "1 of 2 healthy");
        assert!(web.facts.contains(&("Healthy".into(), "1 of 2".into())));
    }

    #[test]
    fn follows_a_cname_into_another_accounts_zone() {
        let r = run("shop.example.com", "CNAME");
        let there = r.node("shop.partner.net");
        assert_eq!(there.account.as_deref(), Some("b (222)"));
        assert!(r.edge("shop.example.com", "shop.partner.net").cross);
        let ip = r.node("198.51.100.7");
        assert_eq!(ip.subtitle.as_deref(), Some("eni of i-9"));
        r.edge("198.51.100.7", "node-i-9");
    }

    #[test]
    fn matches_addresses_to_interfaces() {
        let r = run("db.example.com", "A");
        let private = r.node("10.0.0.9");
        assert_eq!(private.subtitle.as_deref(), Some("eni of i-4"));
        assert!(
            r.edges
                .iter()
                .any(|e| e.from == private.id && e.to == "i:i-4")
        );
        // A public address is looked for in every account before giving up.
        let public = r.node("203.0.113.1");
        assert_eq!(
            public.subtitle.as_deref(),
            Some("not found in any account in ap-southeast-1")
        );
        assert_eq!(public.tone, Some(FlowTone::Off));
    }

    fn explore(kind: &str, id: &str) -> Run {
        let mut r = Run {
            nodes: Vec::new(),
            edges: Vec::new(),
            skipped: Vec::new(),
            updates: 0,
        };
        let start = crate::aws::NetStart {
            kind: kind.into(),
            id: id.into(),
            profile: "b".into(),
            region: "ap-southeast-1".into(),
        };
        futures::executor::block_on(super::super::network::explore(&Fake, &start, |u| {
            r.updates += 1;
            for n in u.nodes {
                r.nodes.retain(|m| m.id != n.id);
                r.nodes.push(n);
            }
            r.edges.extend(u.edges);
        }))
        .unwrap();
        r
    }

    #[test]
    fn explores_from_a_load_balancer() {
        let r = explore("alb", ALB);
        assert_eq!(r.nodes[0].title, "web");
        assert_eq!(r.node("web").depth, 0);
        assert_eq!(r.node("tg-ip").depth, 2);
        let net = r.node("web").net.clone().unwrap();
        assert_eq!(
            (
                net.security_groups,
                net.lb_interfaces,
                net.lb_type.as_deref()
            ),
            (
                vec!["sg-web".to_owned()],
                Some("ELB app/web/2".to_owned()),
                Some("application")
            )
        );
        let rule = r.edge("HTTPS :443", "tg-ip").route.clone().unwrap();
        assert_eq!(
            (rule.order, rule.conditions),
            (0, vec![("path".to_owned(), vec!["/api/*".to_owned()])])
        );
        assert_eq!(r.edge("tg-web", "node-i-1").port, Some(80));
        assert!(r.node("node-i-1").net.as_ref().unwrap().security_groups == ["sg-app"]);
        assert!(r.nodes.iter().all(|n| n.account.is_none()), "all in b");
    }

    #[test]
    fn explores_what_uses_a_security_group() {
        let r = explore("sg", "sg-app");
        assert_eq!(r.nodes[0].kind, FlowKind::SecurityGroup);
        // The instance, the load balancer (once, then followed) and the endpoint's interface.
        r.edge("app", "node-i-7");
        r.edge("app", "web");
        r.node("HTTPS :443");
        r.edge("app", "eni-10");
        assert_eq!(r.nodes.iter().filter(|n| n.title == "web").count(), 1);
    }

    #[test]
    fn explores_a_vpc_and_starts_from_its_gateway() {
        let r = explore("vpc", "vpc-b");
        let titles: Vec<&str> = r
            .edges
            .iter()
            .filter(|e| e.from == "vpc:vpc-b")
            .map(|e| {
                r.nodes
                    .iter()
                    .find(|n| n.id == e.to)
                    .unwrap()
                    .title
                    .as_str()
            })
            .collect();
        // Internet gateway, load balancers, NAT gateways, then subnets (public first).
        assert_eq!(
            titles,
            [
                "igw-1",
                "edge",
                "web",
                "nat-1",
                "subnet-lb",
                "subnet-private"
            ]
        );
        let r = explore("igw", "igw-1");
        assert_eq!(r.nodes[0].title, "igw-1");
        r.edge("igw-1", "main");
        assert!(r.edges.iter().all(|e| e.to != "gw:igw-1"), "no edge back");
    }

    #[test]
    fn a_missing_record_is_an_error() {
        let r = RecordRef {
            zone_id: "Z1".into(),
            name: "nope.example.com".into(),
            kind: "A".into(),
            set_identifier: None,
        };
        assert!(
            futures::executor::block_on(trace(&Fake, "a", "ap-southeast-1", &r, |_| {})).is_err()
        );
    }
}
