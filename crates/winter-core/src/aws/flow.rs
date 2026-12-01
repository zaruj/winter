//! Where a Route 53 record leads: its alias or CNAME target, the load balancer behind it, that
//! balancer's listeners and rules, the target groups they forward to and the targets in them
//! (instances, IPs, Lambda functions, or another load balancer, followed in turn). Plain A
//! records are matched to the network interface that owns the address.
//!
//! The trace is breadth first and streamed: each step sends the nodes and edges it found, so the
//! GUI draws the graph as it grows. A step that cannot be read (no permission, another account)
//! leaves a note instead of failing the trace.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;

use aws_sdk_ec2::types::Filter;
use serde::{Deserialize, Serialize};

use super::{Aws, aws_error};
use crate::{Error, Result};

/// Stops a trace that keeps growing (a huge target group, a loop through many records).
const MAX_NODES: usize = 250;
const MAX_DEPTH: u32 = 12;
/// Targets drawn per target group; the rest are counted in a note.
const MAX_TARGETS: usize = 40;
/// Route 53 records listed per zone; big zones are cut here.
pub(super) const MAX_RECORDS: usize = 1000;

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
fn host_key(name: &str) -> String {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FlowKind {
    Record,
    /// A DNS name outside the account's zones, or an AWS endpoint not followed further.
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
}

/// Same words as the lists use (`tone.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FlowTone {
    Ok,
    Pending,
    Off,
    Bad,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowNode {
    /// Stable for the same resource; a node sent again replaces the earlier one.
    pub id: String,
    pub kind: FlowKind,
    pub title: String,
    pub subtitle: Option<String>,
    pub tone: Option<FlowTone>,
    pub facts: Vec<(String, String)>,
    /// Hops from the record.
    pub depth: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowEdge {
    pub from: String,
    pub to: String,
    /// The rule, port or weight that leads here.
    pub label: Option<String>,
    /// Target health, for edges into targets.
    pub tone: Option<FlowTone>,
}

/// What one step of the trace found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowUpdate {
    pub nodes: Vec<FlowNode>,
    pub edges: Vec<FlowEdge>,
    /// The last update of the trace.
    pub done: bool,
}

impl FlowNode {
    fn new(id: impl Into<String>, kind: FlowKind, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind,
            title: title.into(),
            subtitle: None,
            tone: None,
            facts: Vec::new(),
            depth: 0,
        }
    }

    fn sub(mut self, subtitle: impl Into<String>) -> Self {
        let s = subtitle.into();
        if !s.is_empty() {
            self.subtitle = Some(s);
        }
        self
    }

    fn tone(mut self, tone: Option<FlowTone>) -> Self {
        self.tone = tone;
        self
    }

    fn fact(mut self, label: &str, value: impl Into<String>) -> Self {
        let v = value.into();
        if !v.is_empty() {
            self.facts.push((label.to_owned(), v));
        }
        self
    }
}

// --- what the trace reads ------------------------------------------------------------------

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
}

/// The AWS calls a trace makes; a fake one in tests.
pub(crate) trait Source: Sync {
    fn zones(&self) -> impl Future<Output = Result<Vec<ZoneRef>>> + Send;
    fn records(&self, zone_id: &str) -> impl Future<Output = Result<Vec<DnsRecord>>> + Send;
    /// Application, network, gateway and classic load balancers of a region.
    fn load_balancers(&self, region: &str) -> impl Future<Output = Result<Vec<Lb>>> + Send;
    /// With their rules. ELBv2 only.
    fn listeners(
        &self,
        region: &str,
        lb_arn: &str,
    ) -> impl Future<Output = Result<Vec<Listener>>> + Send;
    fn target_groups(
        &self,
        region: &str,
        arns: &[String],
    ) -> impl Future<Output = Result<Vec<TargetGroup>>> + Send;
    fn targets(
        &self,
        region: &str,
        group_arn: &str,
    ) -> impl Future<Output = Result<Vec<Target>>> + Send;
    /// Instances behind a classic load balancer, with their health.
    fn classic_targets(
        &self,
        region: &str,
        name: &str,
    ) -> impl Future<Output = Result<Vec<Target>>> + Send;
    fn instances(
        &self,
        region: &str,
        ids: &[String],
    ) -> impl Future<Output = Result<Vec<Instance>>> + Send;
    /// Interfaces that hold this address, private or public.
    fn interfaces(
        &self,
        region: &str,
        ip: &str,
    ) -> impl Future<Output = Result<Vec<Interface>>> + Send;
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
            if r.alias.is_some() {
                if r.evaluate_health { "yes" } else { "no" }
            } else {
                ""
            },
        )
}

fn lb_id(region: &str, lb: &Lb) -> String {
    match &lb.arn {
        Some(arn) => format!("lb:{arn}"),
        None => format!("lb:classic:{region}:{}", lb.name),
    }
}

fn lb_node(region: &str, lb: &Lb) -> FlowNode {
    let kind = match lb.kind.as_str() {
        "application" => "ALB",
        "network" => "NLB",
        "gateway" => "GWLB",
        "classic" => "Classic ELB",
        other => other,
    };
    FlowNode::new(lb_id(region, lb), FlowKind::LoadBalancer, &lb.name)
        .sub(format!(
            "{kind}{} · {region}",
            lb.scheme
                .as_deref()
                .map(|s| format!(" · {s}"))
                .unwrap_or_default()
        ))
        .tone(lb_tone(lb.state.as_deref()))
        .fact("Type", kind)
        .fact("Scheme", lb.scheme.clone().unwrap_or_default())
        .fact("State", lb.state.clone().unwrap_or_default())
        .fact("DNS name", &lb.dns)
        .fact("VPC", lb.vpc.clone().unwrap_or_default())
        .fact("Region", region)
        .fact("Listeners", lb.classic_listeners.join(", "))
        .fact("ARN", lb.arn.clone().unwrap_or_default())
}

fn instance_node(i: &Instance) -> FlowNode {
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
}

/// What the ELB's description on its interfaces names: `ELB app/name/id`, `ELB net/name/id`,
/// `ELB name` (classic).
fn elb_of_interface(description: &str) -> Option<&str> {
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

enum Step {
    Record {
        node: String,
        record: DnsRecord,
    },
    Lb {
        node: String,
        region: String,
        lb: Lb,
    },
    TargetGroup {
        node: String,
        region: String,
        group: TargetGroup,
    },
    Ip {
        node: String,
        region: String,
        ip: String,
        port: Option<i32>,
    },
}

struct Tracer<'s, S: Source> {
    src: &'s S,
    /// Where plain A records and IP targets are looked for.
    home_region: String,
    depth: HashMap<String, u32>,
    nodes: HashMap<String, FlowNode>,
    edges: HashSet<(String, String)>,
    queue: VecDeque<Step>,
    update: FlowUpdate,
    zones: Option<Vec<ZoneRef>>,
    records: HashMap<String, Vec<DnsRecord>>,
    lbs: HashMap<String, Vec<Lb>>,
    stopped: bool,
}

impl<'s, S: Source> Tracer<'s, S> {
    /// Adds `node` (unless already there) under `parent`, with an edge; true when it is new.
    fn add(
        &mut self,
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
            self.depth.insert(id.clone(), node.depth);
            self.nodes.insert(id.clone(), node.clone());
            self.update.nodes.push(node);
        }
        if let Some(from) = parent
            && from != id
            && self.edges.insert((from.to_owned(), id.clone()))
        {
            self.update.edges.push(FlowEdge {
                from: from.to_owned(),
                to: id,
                label,
                tone,
            });
        }
        new
    }

    /// Sends a node again with changes (e.g. what an address turned out to be).
    fn change(&mut self, id: &str, f: impl FnOnce(FlowNode) -> FlowNode) {
        if let Some(node) = self.nodes.remove(id) {
            let node = f(node);
            self.update.nodes.retain(|n| n.id != id);
            self.update.nodes.push(node.clone());
            self.nodes.insert(id.to_owned(), node);
        }
    }

    fn note(&mut self, parent: &str, what: &str, detail: impl Into<String>) {
        let detail = detail.into();
        let id = format!("note:{parent}:{what}");
        let node = FlowNode::new(id, FlowKind::Note, what)
            .sub(detail.clone())
            .fact("Why", detail);
        self.add(Some(parent), node, None, None);
    }

    fn deep(&self, node: &str) -> bool {
        self.depth.get(node).copied().unwrap_or(0) >= MAX_DEPTH
    }

    fn take(&mut self) -> FlowUpdate {
        std::mem::take(&mut self.update)
    }

    async fn zones(&mut self) -> Vec<ZoneRef> {
        if self.zones.is_none() {
            self.zones = Some(self.src.zones().await.unwrap_or_default());
        }
        self.zones.clone().unwrap_or_default()
    }

    async fn records(&mut self, zone: &str) -> Result<Vec<DnsRecord>> {
        if let Some(r) = self.records.get(zone) {
            return Ok(r.clone());
        }
        let r = self.src.records(zone).await?;
        self.records.insert(zone.to_owned(), r.clone());
        Ok(r)
    }

    async fn lbs(&mut self, region: &str) -> Result<Vec<Lb>> {
        if let Some(l) = self.lbs.get(region) {
            return Ok(l.clone());
        }
        let l = self.src.load_balancers(region).await?;
        self.lbs.insert(region.to_owned(), l.clone());
        Ok(l)
    }

    fn push_lb(
        &mut self,
        parent: &str,
        region: &str,
        lb: Lb,
        label: Option<String>,
        tone: Option<FlowTone>,
    ) {
        let node = lb_node(region, &lb);
        let id = node.id.clone();
        if self.add(Some(parent), node, label, tone) {
            self.queue.push_back(Step::Lb {
                node: id,
                region: region.to_owned(),
                lb,
            });
        }
    }

    /// Follows a DNS name (alias or CNAME target) from `parent`.
    async fn host(&mut self, parent: &str, host: &str, label: &str) {
        let h = host_key(host);
        match classify(&h) {
            HostKind::Elb { region } => match self.lbs(&region).await {
                Ok(lbs) => match lbs.into_iter().find(|lb| host_key(&lb.dns) == h) {
                    Some(lb) => self.push_lb(parent, &region, lb, Some(label.to_owned()), None),
                    None => {
                        let node = FlowNode::new(format!("host:{h}"), FlowKind::Host, &h)
                            .sub(format!("load balancer not found in {region}"))
                            .tone(Some(FlowTone::Off));
                        self.add(Some(parent), node, Some(label.to_owned()), None);
                    }
                },
                Err(e) => self.note(parent, "Load balancers not readable", e.to_string()),
            },
            HostKind::Other => self.account_host(parent, &h, label).await,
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
                self.add(Some(parent), node, Some(label.to_owned()), None);
            }
        }
    }

    /// A name in one of the account's zones: its records; otherwise an outside host.
    async fn account_host(&mut self, parent: &str, h: &str, label: &str) {
        let zones = self.zones().await;
        let Some(zone) = zone_of(h, &zones).cloned() else {
            let node = FlowNode::new(format!("host:{h}"), FlowKind::Host, h)
                .sub("outside your hosted zones")
                .fact("DNS name", h);
            self.add(Some(parent), node, Some(label.to_owned()), None);
            return;
        };
        let records = match self.records(&zone.id).await {
            Ok(r) => r,
            Err(e) => return self.note(parent, "Zone not readable", format!("{}: {e}", zone.name)),
        };
        let found: Vec<DnsRecord> = records
            .into_iter()
            .filter(|r| host_key(&r.name) == h && matches!(r.kind.as_str(), "A" | "AAAA" | "CNAME"))
            .collect();
        if found.is_empty() {
            let node = FlowNode::new(format!("host:{h}"), FlowKind::Host, h)
                .sub(format!("no A, AAAA or CNAME record in {}", zone.name))
                .tone(Some(FlowTone::Bad));
            self.add(Some(parent), node, Some(label.to_owned()), None);
        }
        for record in found {
            let node = record_node(&zone.id, &record);
            let id = node.id.clone();
            if self.add(Some(parent), node, Some(label.to_owned()), None) {
                self.queue.push_back(Step::Record { node: id, record });
            }
        }
    }

    async fn expand(&mut self, step: Step) {
        match step {
            Step::Record { node, record } => self.record(&node, record).await,
            Step::Lb { node, region, lb } => self.lb(&node, &region, lb).await,
            Step::TargetGroup {
                node,
                region,
                group,
            } => self.group(&node, &region, group).await,
            Step::Ip {
                node,
                region,
                ip,
                port,
            } => self.ip(&node, &region, &ip, port).await,
        }
    }

    async fn record(&mut self, node: &str, r: DnsRecord) {
        if self.deep(node) {
            return self.note(node, "Stopped", "too many hops");
        }
        if let Some(alias) = &r.alias {
            return self.host(node, alias, "alias").await;
        }
        match r.kind.as_str() {
            "CNAME" => {
                for value in &r.values {
                    self.host(node, value, "CNAME").await;
                }
            }
            "A" | "AAAA" => {
                let region = self.home_region.clone();
                for ip in &r.values {
                    let id = format!("ip:{region}:{ip}");
                    let n = FlowNode::new(&id, FlowKind::Ip, ip).fact("Address", ip);
                    if self.add(Some(node), n, None, None) {
                        self.queue.push_back(Step::Ip {
                            node: id,
                            region: region.clone(),
                            ip: ip.clone(),
                            port: None,
                        });
                    }
                }
            }
            kind => {
                for (i, value) in r.values.iter().take(20).enumerate() {
                    let n = FlowNode::new(format!("value:{node}:{i}"), FlowKind::Host, value)
                        .sub(format!("{kind} value"));
                    self.add(Some(node), n, None, None);
                }
            }
        }
    }

    async fn lb(&mut self, node: &str, region: &str, lb: Lb) {
        if self.deep(node) {
            return self.note(node, "Stopped", "too many hops");
        }
        let Some(arn) = lb.arn.clone() else {
            return self.classic(node, region, &lb).await;
        };
        let listeners = match self.src.listeners(region, &arn).await {
            Ok(l) => l,
            Err(e) => return self.note(node, "Listeners not readable", e.to_string()),
        };
        if listeners.is_empty() {
            return self.note(node, "No listeners", "nothing is received");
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
            match self.src.target_groups(region, &arns).await {
                Ok(g) => g,
                Err(e) => {
                    self.note(node, "Target groups not readable", e.to_string());
                    Vec::new()
                }
            }
        };
        for l in listeners {
            let port = l.port.map(|p| format!(" :{p}")).unwrap_or_default();
            let lid = format!("listener:{}", l.arn);
            let ln = FlowNode::new(&lid, FlowKind::Listener, format!("{}{port}", l.protocol))
                .sub(match l.certificates {
                    0 => format!(
                        "{} rule{}",
                        l.routes.len(),
                        if l.routes.len() == 1 { "" } else { "s" }
                    ),
                    n => format!(
                        "{} rules · {n} certificate{}",
                        l.routes.len(),
                        if n == 1 { "" } else { "s" }
                    ),
                })
                .fact("Protocol", &l.protocol)
                .fact("Port", l.port.map(|p| p.to_string()).unwrap_or_default())
                .fact("Certificates", l.certificates.to_string());
            self.add(Some(node), ln, None, None);
            for (i, route) in l.routes.iter().enumerate() {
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
                                self.add(Some(&lid), n, Some(label), None);
                                continue;
                            };
                            let gid = format!("tg:{}", group.arn);
                            let gn = FlowNode::new(&gid, FlowKind::TargetGroup, &group.name)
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
                                .fact("ARN", &group.arn);
                            if self.add(Some(&lid), gn, Some(label), None) {
                                self.queue.push_back(Step::TargetGroup {
                                    node: gid,
                                    region: region.to_owned(),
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
                        self.add(Some(&lid), n, Some(route.when.clone()), None);
                    }
                }
            }
        }
    }

    async fn classic(&mut self, node: &str, region: &str, lb: &Lb) {
        let targets = match self.src.classic_targets(region, &lb.name).await {
            Ok(t) => t,
            Err(e) => return self.note(node, "Instances not readable", e.to_string()),
        };
        if targets.is_empty() {
            return self.note(node, "No instances", "none registered");
        }
        let label = (!lb.classic_listeners.is_empty()).then(|| lb.classic_listeners.join(", "));
        self.instances(node, region, &targets, |_| label.clone())
            .await;
    }

    /// Instance targets, looked up together.
    async fn instances(
        &mut self,
        parent: &str,
        region: &str,
        targets: &[Target],
        label: impl Fn(&Target) -> Option<String>,
    ) {
        let ids: Vec<String> = targets.iter().map(|t| t.id.clone()).collect();
        let found = self.src.instances(region, &ids).await.unwrap_or_default();
        for t in targets {
            let node = match found.iter().find(|i| i.id == t.id) {
                Some(i) => instance_node(i),
                None => FlowNode::new(format!("i:{}", t.id), FlowKind::Instance, &t.id)
                    .fact("Instance", &t.id),
            };
            let edge = [label(t), t.state.clone()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
            self.add(
                Some(parent),
                node,
                Some(edge),
                t.state.as_deref().map(health_tone),
            );
        }
    }

    async fn group(&mut self, node: &str, region: &str, group: TargetGroup) {
        if self.deep(node) {
            return self.note(node, "Stopped", "too many hops");
        }
        let targets = match self.src.targets(region, &group.arn).await {
            Ok(t) => t,
            Err(e) => return self.note(node, "Targets not readable", e.to_string()),
        };
        if targets.is_empty() {
            return self.note(node, "No targets", "none registered");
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
        match group.target_type.as_str() {
            "instance" => self.instances(node, region, shown, port).await,
            "ip" => {
                for t in shown {
                    let id = format!("ip:{region}:{}", t.id);
                    let title = match t.port {
                        Some(p) => format!("{}:{p}", t.id),
                        None => t.id.clone(),
                    };
                    let n = FlowNode::new(&id, FlowKind::Ip, title)
                        .fact("Address", &t.id)
                        .fact("Zone", t.zone.clone().unwrap_or_default())
                        .fact("Health", t.state.clone().unwrap_or_default())
                        .fact("Reason", t.reason.clone().unwrap_or_default());
                    let edge = [port(t), t.state.clone()]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" · ");
                    if self.add(
                        Some(node),
                        n,
                        Some(edge),
                        t.state.as_deref().map(health_tone),
                    ) {
                        self.queue.push_back(Step::Ip {
                            node: id,
                            region: region.to_owned(),
                            ip: t.id.clone(),
                            port: t.port,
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
                        Some(node),
                        n,
                        t.state.clone(),
                        t.state.as_deref().map(health_tone),
                    );
                }
            }
            "alb" => {
                let lbs = self.lbs(region).await.unwrap_or_default();
                for t in shown {
                    let edge = [port(t), t.state.clone()]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" · ");
                    match lbs
                        .iter()
                        .find(|lb| lb.arn.as_deref() == Some(&t.id))
                        .cloned()
                    {
                        Some(lb) => self.push_lb(
                            node,
                            region,
                            lb,
                            Some(edge),
                            t.state.as_deref().map(health_tone),
                        ),
                        None => {
                            let n = FlowNode::new(
                                format!("lb:{}", t.id),
                                FlowKind::LoadBalancer,
                                t.id.rsplit('/').nth(1).unwrap_or(&t.id),
                            )
                            .sub("ALB not readable");
                            self.add(Some(node), n, Some(edge), None);
                        }
                    }
                }
            }
            other => self.note(node, "Not followed", format!("{other} targets")),
        }
        if total > shown.len() {
            self.note(
                node,
                "More targets",
                format!("{} more not drawn", total - shown.len()),
            );
        }
    }

    /// What owns an address: an instance, a load balancer, or another kind of interface.
    async fn ip(&mut self, node: &str, region: &str, ip: &str, _port: Option<i32>) {
        let interfaces = match self.src.interfaces(region, ip).await {
            Ok(i) => i,
            Err(e) => return self.note(node, "Interfaces not readable", e.to_string()),
        };
        let Some(eni) = interfaces.into_iter().next() else {
            self.change(node, |n| {
                n.sub(format!("not found in {region}"))
                    .tone(Some(FlowTone::Off))
            });
            return;
        };
        self.change(node, |n| {
            n.sub(eni.description.clone())
                .fact("Interface", &eni.id)
                .fact("Interface type", eni.kind.clone().unwrap_or_default())
                .fact("Description", &eni.description)
                .fact("Zone", eni.zone.clone().unwrap_or_default())
        });
        if let Some(instance) = &eni.instance {
            let found = self
                .src
                .instances(region, std::slice::from_ref(instance))
                .await
                .unwrap_or_default();
            let n = match found.first() {
                Some(i) => instance_node(i),
                None => FlowNode::new(format!("i:{instance}"), FlowKind::Instance, instance),
            };
            self.add(Some(node), n, Some(eni.id.clone()), None);
        } else if let Some(name) = elb_of_interface(&eni.description) {
            match self.lbs(region).await {
                Ok(lbs) => match lbs.into_iter().find(|lb| lb.name == name) {
                    Some(lb) => self.push_lb(node, region, lb, Some(eni.id.clone()), None),
                    None => self.note(node, "Load balancer not found", name.to_owned()),
                },
                Err(e) => self.note(node, "Load balancers not readable", e.to_string()),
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
                .fact("Public IP", eni.public_ip.clone().unwrap_or_default());
            self.add(Some(node), n, None, None);
        }
    }
}

/// Traces `record`, sending what each step finds to `on_update`; the last update has `done`.
/// `region` is where plain addresses are looked up.
pub(crate) async fn trace<S: Source>(
    src: &S,
    region: &str,
    record: &RecordRef,
    mut on_update: impl FnMut(FlowUpdate),
) -> Result<()> {
    let records = src.records(&record.zone_id).await?;
    let wanted = host_key(&record.name);
    let found = records
        .into_iter()
        .find(|r| {
            host_key(&r.name) == wanted
                && r.kind == record.kind
                && r.set_identifier == record.set_identifier
        })
        .ok_or_else(|| Error::Aws(format!("record {} {} not found", record.kind, record.name)))?;

    let mut t = Tracer {
        src,
        home_region: region.to_owned(),
        depth: HashMap::new(),
        nodes: HashMap::new(),
        edges: HashSet::new(),
        queue: VecDeque::new(),
        update: FlowUpdate::default(),
        zones: None,
        records: HashMap::new(),
        lbs: HashMap::new(),
        stopped: false,
    };
    let root = record_node(&record.zone_id, &found);
    let id = root.id.clone();
    t.add(None, root, None, None);
    t.queue.push_back(Step::Record {
        node: id.clone(),
        record: found,
    });
    on_update(t.take());
    while let Some(step) = t.queue.pop_front() {
        if t.stopped {
            break;
        }
        t.expand(step).await;
        on_update(t.take());
    }
    if t.stopped {
        // Past the limit `add` refuses nodes, so make room for this one.
        let note = FlowNode::new("note:limit", FlowKind::Note, "Stopped")
            .sub(format!("over {MAX_NODES} resources; not all drawn"));
        t.update.nodes.push(note);
        t.update.edges.push(FlowEdge {
            from: id,
            to: "note:limit".into(),
            label: None,
            tone: None,
        });
    }
    let mut last = t.take();
    last.done = true;
    on_update(last);
    Ok(())
}

// --- the real source -----------------------------------------------------------------------

struct AwsSource<'a> {
    aws: &'a Aws,
    profile: &'a str,
    /// Route 53 is global; any region signs its calls.
    region: &'a str,
}

fn opt(s: Option<&str>) -> Option<String> {
    s.filter(|s| !s.is_empty()).map(str::to_owned)
}

impl Source for AwsSource<'_> {
    async fn zones(&self) -> Result<Vec<ZoneRef>> {
        let route53 =
            aws_sdk_route53::Client::new(&self.aws.config(self.profile, self.region).await);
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

    async fn records(&self, zone_id: &str) -> Result<Vec<DnsRecord>> {
        let route53 =
            aws_sdk_route53::Client::new(&self.aws.config(self.profile, self.region).await);
        Ok(zone_records(&route53, zone_id)
            .await?
            .iter()
            .map(DnsRecord::from)
            .collect())
    }

    async fn load_balancers(&self, region: &str) -> Result<Vec<Lb>> {
        let config = self.aws.config(self.profile, region).await;
        let v2 = aws_sdk_elasticloadbalancingv2::Client::new(&config);
        let classic = aws_sdk_elasticloadbalancing::Client::new(&config);
        let mut lbs = Vec::new();
        let mut pages = v2.describe_load_balancers().into_paginator().send();
        while let Some(page) = pages.next().await {
            let page = page.map_err(aws_error)?;
            lbs.extend(page.load_balancers().iter().map(|lb| {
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
                }
            }));
        }
        // Few accounts still have classic ones; not being allowed to list them is no failure.
        let mut pages = classic.describe_load_balancers().into_paginator().send();
        while let Some(Ok(page)) = pages.next().await {
            lbs.extend(page.load_balancer_descriptions().iter().map(|lb| {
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
                }
            }));
        }
        Ok(lbs)
    }

    async fn listeners(&self, region: &str, lb_arn: &str) -> Result<Vec<Listener>> {
        use aws_sdk_elasticloadbalancingv2::types::{Action as SdkAction, RuleCondition};
        let elb = aws_sdk_elasticloadbalancingv2::Client::new(
            &self.aws.config(self.profile, region).await,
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
        let conditions = |c: &[RuleCondition]| -> String {
            let parts: Vec<(String, Vec<String>)> = c
                .iter()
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
                .collect();
            describe_conditions(&parts)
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
                    routes.push(Route {
                        when: conditions(r.conditions()),
                        action: action(r.actions()),
                    });
                }
            }
            routes.push(Route {
                when: "default".to_owned(),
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

    async fn target_groups(&self, region: &str, arns: &[String]) -> Result<Vec<TargetGroup>> {
        let elb = aws_sdk_elasticloadbalancingv2::Client::new(
            &self.aws.config(self.profile, region).await,
        );
        let out = elb
            .describe_target_groups()
            .set_target_group_arns(Some(arns.to_vec()))
            .send()
            .await
            .map_err(aws_error)?;
        Ok(out
            .target_groups()
            .iter()
            .map(|g| TargetGroup {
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
            })
            .collect())
    }

    async fn targets(&self, region: &str, group_arn: &str) -> Result<Vec<Target>> {
        let elb = aws_sdk_elasticloadbalancingv2::Client::new(
            &self.aws.config(self.profile, region).await,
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

    async fn classic_targets(&self, region: &str, name: &str) -> Result<Vec<Target>> {
        let elb =
            aws_sdk_elasticloadbalancing::Client::new(&self.aws.config(self.profile, region).await);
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

    async fn instances(&self, region: &str, ids: &[String]) -> Result<Vec<Instance>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ec2 = aws_sdk_ec2::Client::new(&self.aws.config(self.profile, region).await);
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
            })
            .collect())
    }

    async fn interfaces(&self, region: &str, ip: &str) -> Result<Vec<Interface>> {
        let ec2 = aws_sdk_ec2::Client::new(&self.aws.config(self.profile, region).await);
        let field = if is_private(ip) {
            "addresses.private-ip-address"
        } else {
            "association.public-ip"
        };
        let out = ec2
            .describe_network_interfaces()
            .filters(Filter::builder().name(field).values(ip).build())
            .send()
            .await
            .map_err(aws_error)?;
        Ok(out
            .network_interfaces()
            .iter()
            .map(|n| Interface {
                id: n.network_interface_id().unwrap_or_default().to_owned(),
                description: n.description().unwrap_or_default().to_owned(),
                kind: n.interface_type().map(|t| t.as_str().to_owned()),
                instance: n.attachment().and_then(|a| opt(a.instance_id())),
                private_ip: opt(n.private_ip_address()),
                public_ip: n.association().and_then(|a| opt(a.public_ip())),
                zone: opt(n.availability_zone()),
            })
            .collect())
    }
}

/// RFC 1918 and other addresses only reachable inside a VPC.
fn is_private(ip: &str) -> bool {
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

    /// Follows a record to what serves it; see the module docs. `region` is where plain
    /// addresses are looked for.
    pub async fn record_flow(
        &self,
        profile: &str,
        region: &str,
        record: &RecordRef,
        on_update: impl FnMut(FlowUpdate),
    ) -> Result<()> {
        let src = AwsSource {
            aws: self,
            profile,
            region,
        };
        trace(&src, region, record, on_update).await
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

    /// One zone: `www` (CNAME) → `app` (alias) → NLB → ALB target → host/path rules → instance
    /// and IP target groups; the IP belongs to an instance.
    struct Fake;

    const NLB: &str = "arn:aws:elasticloadbalancing:ap-southeast-1:1:loadbalancer/net/edge/1";
    const ALB: &str = "arn:aws:elasticloadbalancing:ap-southeast-1:1:loadbalancer/app/web/2";

    impl Source for Fake {
        async fn zones(&self) -> Result<Vec<ZoneRef>> {
            Ok(vec![ZoneRef {
                id: "Z1".into(),
                name: "example.com".into(),
            }])
        }
        async fn records(&self, zone_id: &str) -> Result<Vec<DnsRecord>> {
            assert_eq!(zone_id, "Z1");
            Ok(vec![
                record("www.example.com", "CNAME", &["app.example.com"], None),
                record(
                    "app.example.com",
                    "A",
                    &[],
                    Some("dualstack.edge-1.elb.ap-southeast-1.amazonaws.com."),
                ),
                record("db.example.com", "A", &["10.0.0.9", "203.0.113.1"], None),
            ])
        }
        async fn load_balancers(&self, region: &str) -> Result<Vec<Lb>> {
            assert_eq!(region, "ap-southeast-1");
            let lb = |arn: &str, name: &str, kind: &str, dns: &str| Lb {
                arn: Some(arn.into()),
                name: name.into(),
                kind: kind.into(),
                scheme: Some("internet-facing".into()),
                state: Some("active".into()),
                dns: dns.into(),
                vpc: None,
                classic_listeners: vec![],
            };
            Ok(vec![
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
            ])
        }
        async fn listeners(&self, _: &str, lb: &str) -> Result<Vec<Listener>> {
            Ok(if lb == NLB {
                vec![Listener {
                    arn: "l-nlb".into(),
                    protocol: "TCP".into(),
                    port: Some(443),
                    certificates: 0,
                    routes: vec![Route {
                        when: "default".into(),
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
                            action: Action::Forward(vec![("tg-ip".into(), None)]),
                        },
                        Route {
                            when: "default".into(),
                            action: Action::Forward(vec![("tg-web".into(), None)]),
                        },
                        Route {
                            when: "host old.example.com".into(),
                            action: Action::Redirect("301 to https://new".into()),
                        },
                    ],
                }]
            })
        }
        async fn target_groups(&self, _: &str, arns: &[String]) -> Result<Vec<TargetGroup>> {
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
                })
                .collect())
        }
        async fn targets(&self, _: &str, group: &str) -> Result<Vec<Target>> {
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
        async fn classic_targets(&self, _: &str, _: &str) -> Result<Vec<Target>> {
            Ok(vec![])
        }
        async fn instances(&self, _: &str, ids: &[String]) -> Result<Vec<Instance>> {
            Ok(ids
                .iter()
                .map(|id| Instance {
                    id: id.clone(),
                    name: format!("node-{id}"),
                    state: Some("running".into()),
                    kind: None,
                    private_ip: None,
                    public_ip: None,
                    zone: None,
                })
                .collect())
        }
        async fn interfaces(&self, _: &str, ip: &str) -> Result<Vec<Interface>> {
            Ok(match ip {
                "10.0.1.5" | "10.0.0.9" => vec![Interface {
                    id: "eni-1".into(),
                    description: "aws-K8S-i-3".into(),
                    kind: Some("interface".into()),
                    instance: Some("i-3".into()),
                    private_ip: Some(ip.into()),
                    public_ip: None,
                    zone: None,
                }],
                _ => vec![],
            })
        }
    }

    fn run(name: &str, kind: &str) -> (Vec<FlowNode>, Vec<FlowEdge>, usize) {
        let mut nodes: Vec<FlowNode> = Vec::new();
        let mut edges = Vec::new();
        let mut updates = 0;
        let r = RecordRef {
            zone_id: "Z1".into(),
            name: name.into(),
            kind: kind.into(),
            set_identifier: None,
        };
        futures::executor::block_on(trace(&Fake, "ap-southeast-1", &r, |u| {
            updates += 1;
            for n in u.nodes {
                nodes.retain(|m| m.id != n.id);
                nodes.push(n);
            }
            edges.extend(u.edges);
        }))
        .unwrap();
        (nodes, edges, updates)
    }

    #[test]
    fn follows_a_record_through_load_balancers() {
        let (nodes, edges, updates) = run("www.example.com.", "CNAME");
        assert!(updates > 3, "streamed in steps");
        let titles: Vec<&str> = nodes.iter().map(|n| n.title.as_str()).collect();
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
            assert!(titles.contains(&want), "missing {want} in {titles:?}");
        }
        let depth = |t: &str| nodes.iter().find(|n| n.title == t).unwrap().depth;
        assert_eq!(
            (
                depth("www.example.com"),
                depth("app.example.com"),
                depth("edge")
            ),
            (0, 1, 2)
        );
        assert_eq!(depth("node-i-3"), 9);
        let edge = |from: &str, to: &str| {
            let id = |t: &str| nodes.iter().find(|n| n.title == t).unwrap().id.clone();
            edges
                .iter()
                .find(|e| e.from == id(from) && e.to == id(to))
                .cloned()
        };
        assert_eq!(
            edge("HTTPS :443", "tg-ip").unwrap().label.as_deref(),
            Some("path /api/*")
        );
        let bad = edge("tg-web", "node-i-2").unwrap();
        assert_eq!(
            (bad.label.as_deref(), bad.tone),
            (Some(":80 · unhealthy"), Some(FlowTone::Bad))
        );
        let web = nodes.iter().find(|n| n.title == "tg-web").unwrap();
        assert_eq!(web.tone, Some(FlowTone::Pending), "1 of 2 healthy");
        assert!(web.facts.contains(&("Healthy".into(), "1 of 2".into())));
    }

    #[test]
    fn matches_addresses_to_interfaces() {
        let (nodes, edges, _) = run("db.example.com", "A");
        let private = nodes.iter().find(|n| n.title == "10.0.0.9").unwrap();
        assert_eq!(private.subtitle.as_deref(), Some("aws-K8S-i-3"));
        assert!(
            edges
                .iter()
                .any(|e| e.from == private.id && e.to == "i:i-3")
        );
        let public = nodes.iter().find(|n| n.title == "203.0.113.1").unwrap();
        assert_eq!(
            public.subtitle.as_deref(),
            Some("not found in ap-southeast-1")
        );
        assert_eq!(public.tone, Some(FlowTone::Off));
    }

    #[test]
    fn a_missing_record_is_an_error() {
        let r = RecordRef {
            zone_id: "Z1".into(),
            name: "nope.example.com".into(),
            kind: "A".into(),
            set_identifier: None,
        };
        assert!(futures::executor::block_on(trace(&Fake, "ap-southeast-1", &r, |_| {})).is_err());
    }
}
