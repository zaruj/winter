//! Network explorer: VPCs, subnets, security groups, load balancers, target groups and gateways
//! of every account (one profile per account) in a region, to search; and a graph of what one of
//! them leads to, drawn as the Route 53 flow is (it shares its tracer):
//!
//! - load balancer → listeners → rules → target groups → targets (as from a record);
//! - target group → targets;
//! - VPC → internet gateway, load balancers (followed), NAT gateways, subnets;
//! - subnet → its routes and what is in it (instances, load balancers, other interfaces);
//! - security group → what uses it;
//! - internet or NAT gateway → its VPC → as above.

use std::collections::HashSet;

use aws_sdk_ec2::types::Filter;
use futures::stream::{FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};

use super::flow::{
    Account, At, AwsSource, FlowKind, FlowNode, FlowTone, FlowUpdate, Interface, MAX_TARGETS,
    NetInfo, Source, Step, Tracer, elb_of_interface, instance_node, lb_id, lb_node, opt,
    sign_in_all, tg_node,
};
use super::{Aws, aws_error};
use crate::{Error, Result};

// --- what is read --------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VpcRef {
    pub id: String,
    pub name: String,
    pub cidrs: Vec<String>,
    pub state: Option<String>,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubnetRef {
    pub id: String,
    pub name: String,
    pub cidr: Option<String>,
    pub zone: Option<String>,
    pub vpc: Option<String>,
    pub route_table: Option<String>,
    /// Destination → target (`local`, `igw-…`, `nat-…`, `tgw-…`, `pcx-…`, …).
    pub routes: Vec<(String, String)>,
    /// A default route to an internet gateway.
    pub public: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GatewayRef {
    pub id: String,
    /// `internet` or `nat`.
    pub kind: String,
    pub name: String,
    pub state: Option<String>,
    pub vpc: Option<String>,
    /// NAT gateways only.
    pub subnet: Option<String>,
    pub public_ips: Vec<String>,
    pub private_ips: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GroupRef {
    pub id: String,
    pub name: String,
    pub vpc: Option<String>,
    pub description: String,
    pub inbound: usize,
    pub outbound: usize,
}

fn name_tag(tags: &[aws_sdk_ec2::types::Tag]) -> String {
    tags.iter()
        .find(|t| t.key() == Some("Name"))
        .and_then(|t| t.value())
        .unwrap_or_default()
        .to_owned()
}

/// `ids` as an EC2 filter (which, unlike asking by ID, does not fail on one that is gone).
fn by_ids(name: &str, ids: &[String]) -> Option<Vec<Filter>> {
    (!ids.is_empty()).then(|| {
        vec![
            Filter::builder()
                .name(name)
                .set_values(Some(ids.to_vec()))
                .build(),
        ]
    })
}

pub(super) async fn read_vpcs(ec2: &aws_sdk_ec2::Client, ids: &[String]) -> Result<Vec<VpcRef>> {
    let mut pages = ec2
        .describe_vpcs()
        .set_filters(by_ids("vpc-id", ids))
        .into_paginator()
        .send();
    let mut found = Vec::new();
    while let Some(page) = pages.next().await {
        let page = page.map_err(aws_error)?;
        found.extend(page.vpcs().iter().map(|v| {
            VpcRef {
                id: v.vpc_id().unwrap_or_default().to_owned(),
                name: name_tag(v.tags()),
                cidrs: v
                    .cidr_block_association_set()
                    .iter()
                    .filter_map(|c| opt(c.cidr_block()))
                    .collect(),
                state: v.state().map(|s| s.as_str().to_owned()),
                is_default: v.is_default().unwrap_or(false),
            }
        }));
    }
    Ok(found)
}

pub(super) async fn read_subnets(
    ec2: &aws_sdk_ec2::Client,
    vpc: Option<&str>,
    ids: &[String],
) -> Result<Vec<SubnetRef>> {
    let filters = match vpc {
        Some(v) => Some(vec![Filter::builder().name("vpc-id").values(v).build()]),
        None => by_ids("subnet-id", ids),
    };
    let mut pages = ec2
        .describe_subnets()
        .set_filters(filters)
        .into_paginator()
        .send();
    let mut subnets = Vec::new();
    while let Some(page) = pages.next().await {
        let page = page.map_err(aws_error)?;
        subnets.extend(page.subnets().iter().cloned());
    }
    let vpcs: Vec<String> = subnets
        .iter()
        .filter_map(|s| opt(s.vpc_id()))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    // Routes are worth having but not worth failing for.
    let mut tables = Vec::new();
    if !vpcs.is_empty() {
        let mut pages = ec2
            .describe_route_tables()
            .filters(
                Filter::builder()
                    .name("vpc-id")
                    .set_values(Some(vpcs))
                    .build(),
            )
            .into_paginator()
            .send();
        while let Some(Ok(page)) = pages.next().await {
            tables.extend(page.route_tables().iter().cloned());
        }
    }
    let table_of = |subnet: &str, vpc: Option<&str>| {
        tables
            .iter()
            .find(|t| {
                t.associations()
                    .iter()
                    .any(|a| a.subnet_id() == Some(subnet))
            })
            .or_else(|| {
                tables.iter().find(|t| {
                    t.vpc_id() == vpc && t.associations().iter().any(|a| a.main() == Some(true))
                })
            })
    };
    Ok(subnets
        .iter()
        .map(|s| {
            let id = s.subnet_id().unwrap_or_default();
            let table = table_of(id, s.vpc_id());
            let routes: Vec<(String, String)> = table
                .map(|t| {
                    t.routes()
                        .iter()
                        .map(|r| {
                            let dest = r
                                .destination_cidr_block()
                                .or(r.destination_ipv6_cidr_block())
                                .or(r.destination_prefix_list_id())
                                .unwrap_or("?")
                                .to_owned();
                            let target = [
                                r.gateway_id(),
                                r.nat_gateway_id(),
                                r.transit_gateway_id(),
                                r.vpc_peering_connection_id(),
                                r.network_interface_id(),
                                r.instance_id(),
                                r.egress_only_internet_gateway_id(),
                                r.local_gateway_id(),
                                r.carrier_gateway_id(),
                                r.core_network_arn(),
                            ]
                            .into_iter()
                            .flatten()
                            .next()
                            .unwrap_or("?")
                            .to_owned();
                            let blackhole = r.state().is_some_and(|st| st.as_str() == "blackhole");
                            let target = if blackhole {
                                format!("{target} (blackhole)")
                            } else {
                                target
                            };
                            (dest, target)
                        })
                        .collect()
                })
                .unwrap_or_default();
            let public = routes
                .iter()
                .any(|(d, t)| d == "0.0.0.0/0" && t.starts_with("igw-"));
            SubnetRef {
                id: id.to_owned(),
                name: name_tag(s.tags()),
                cidr: opt(s.cidr_block()),
                zone: opt(s.availability_zone()),
                vpc: opt(s.vpc_id()),
                route_table: table.and_then(|t| opt(t.route_table_id())),
                routes,
                public,
            }
        })
        .collect())
}

pub(super) async fn read_gateways(
    ec2: &aws_sdk_ec2::Client,
    vpc: Option<&str>,
    ids: &[String],
) -> Result<Vec<GatewayRef>> {
    let igw_ids: Vec<String> = ids
        .iter()
        .filter(|i| i.starts_with("igw-"))
        .cloned()
        .collect();
    let nat_ids: Vec<String> = ids
        .iter()
        .filter(|i| i.starts_with("nat-"))
        .cloned()
        .collect();
    let mut found = Vec::new();
    if ids.is_empty() || !igw_ids.is_empty() {
        let filters = match vpc {
            Some(v) => Some(vec![
                Filter::builder()
                    .name("attachment.vpc-id")
                    .values(v)
                    .build(),
            ]),
            None => by_ids("internet-gateway-id", &igw_ids),
        };
        let mut pages = ec2
            .describe_internet_gateways()
            .set_filters(filters)
            .into_paginator()
            .send();
        while let Some(page) = pages.next().await {
            let page = page.map_err(aws_error)?;
            found.extend(page.internet_gateways().iter().map(|g| {
                let attachment = g.attachments().first();
                GatewayRef {
                    id: g.internet_gateway_id().unwrap_or_default().to_owned(),
                    kind: "internet".into(),
                    name: name_tag(g.tags()),
                    state: attachment
                        .and_then(|a| a.state())
                        .map(|s| s.as_str().to_owned()),
                    vpc: attachment.and_then(|a| opt(a.vpc_id())),
                    subnet: None,
                    public_ips: Vec::new(),
                    private_ips: Vec::new(),
                }
            }));
        }
    }
    if ids.is_empty() || !nat_ids.is_empty() {
        let filters = match vpc {
            Some(v) => Some(vec![Filter::builder().name("vpc-id").values(v).build()]),
            None => by_ids("nat-gateway-id", &nat_ids),
        };
        let mut pages = ec2
            .describe_nat_gateways()
            .set_filter(filters)
            .into_paginator()
            .send();
        while let Some(page) = pages.next().await {
            let page = page.map_err(aws_error)?;
            found.extend(page.nat_gateways().iter().map(|g| {
                GatewayRef {
                    id: g.nat_gateway_id().unwrap_or_default().to_owned(),
                    kind: "nat".into(),
                    name: name_tag(g.tags()),
                    state: g.state().map(|s| s.as_str().to_owned()),
                    vpc: opt(g.vpc_id()),
                    subnet: opt(g.subnet_id()),
                    public_ips: g
                        .nat_gateway_addresses()
                        .iter()
                        .filter_map(|a| opt(a.public_ip()))
                        .collect(),
                    private_ips: g
                        .nat_gateway_addresses()
                        .iter()
                        .filter_map(|a| opt(a.private_ip()))
                        .collect(),
                }
            }));
        }
    }
    Ok(found)
}

pub(super) async fn read_groups(
    ec2: &aws_sdk_ec2::Client,
    ids: &[String],
) -> Result<Vec<GroupRef>> {
    let mut pages = ec2
        .describe_security_groups()
        .set_filters(by_ids("group-id", ids))
        .into_paginator()
        .send();
    let mut found = Vec::new();
    while let Some(page) = pages.next().await {
        let page = page.map_err(aws_error)?;
        found.extend(page.security_groups().iter().map(|g| {
            let count = |p: &[aws_sdk_ec2::types::IpPermission]| {
                p.iter()
                    .map(|p| {
                        p.ip_ranges().len()
                            + p.ipv6_ranges().len()
                            + p.prefix_list_ids().len()
                            + p.user_id_group_pairs().len()
                    })
                    .sum()
            };
            GroupRef {
                id: g.group_id().unwrap_or_default().to_owned(),
                name: g.group_name().unwrap_or_default().to_owned(),
                vpc: opt(g.vpc_id()),
                description: g.description().unwrap_or_default().to_owned(),
                inbound: count(g.ip_permissions()),
                outbound: count(g.ip_permissions_egress()),
            }
        }));
    }
    Ok(found)
}

// --- nodes ---------------------------------------------------------------------------------

fn titled(name: &str, id: &str) -> String {
    if name.is_empty() { id } else { name }.to_owned()
}

fn vpc_node(at: &At, v: &VpcRef) -> FlowNode {
    FlowNode::new(
        format!("vpc:{}", v.id),
        FlowKind::Vpc,
        titled(&v.name, &v.id),
    )
    .sub(format!(
        "{}{} · {}",
        v.cidrs.join(", "),
        if v.is_default { " · default" } else { "" },
        at.region
    ))
    .fact("VPC", &v.id)
    .fact("Name", &v.name)
    .fact("CIDR", v.cidrs.join(", "))
    .fact("State", v.state.clone().unwrap_or_default())
    .fact("Default", if v.is_default { "yes" } else { "" })
    .net(NetInfo {
        vpc: Some(v.id.clone()),
        ..NetInfo::at(at)
    })
}

fn subnet_node(at: &At, s: &SubnetRef) -> FlowNode {
    let routes = s
        .routes
        .iter()
        .map(|(d, t)| format!("{d} → {t}"))
        .collect::<Vec<_>>()
        .join(", ");
    FlowNode::new(
        format!("subnet:{}", s.id),
        FlowKind::Subnet,
        titled(&s.name, &s.id),
    )
    .sub(format!(
        "{} · {} · {}",
        s.cidr.clone().unwrap_or_default(),
        s.zone.clone().unwrap_or_default(),
        if s.public { "public" } else { "private" }
    ))
    .fact("Subnet", &s.id)
    .fact("Name", &s.name)
    .fact("CIDR", s.cidr.clone().unwrap_or_default())
    .fact("Zone", s.zone.clone().unwrap_or_default())
    .fact("VPC", s.vpc.clone().unwrap_or_default())
    .fact("Route table", s.route_table.clone().unwrap_or_default())
    .fact("Routes", routes)
    .net(NetInfo {
        subnets: vec![s.id.clone()],
        vpc: s.vpc.clone(),
        ..NetInfo::at(at)
    })
}

fn gateway_node(at: &At, g: &GatewayRef) -> FlowNode {
    let what = if g.kind == "nat" {
        "NAT gateway"
    } else {
        "Internet gateway"
    };
    let tone = g.state.as_deref().map(|s| match s {
        "available" | "attached" => FlowTone::Ok,
        "pending" | "attaching" | "detaching" | "deleting" => FlowTone::Pending,
        "deleted" | "detached" => FlowTone::Off,
        _ => FlowTone::Bad,
    });
    FlowNode::new(
        format!("gw:{}", g.id),
        FlowKind::Gateway,
        titled(&g.name, &g.id),
    )
    .sub(
        [Some(what.to_owned()), g.public_ips.first().cloned()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · "),
    )
    .tone(tone)
    .fact("Gateway", &g.id)
    .fact("Type", what)
    .fact("Name", &g.name)
    .fact("State", g.state.clone().unwrap_or_default())
    .fact("VPC", g.vpc.clone().unwrap_or_default())
    .fact("Subnet", g.subnet.clone().unwrap_or_default())
    .fact("Public IPs", g.public_ips.join(", "))
    .fact("Private IPs", g.private_ips.join(", "))
    .net(NetInfo {
        vpc: g.vpc.clone(),
        subnets: g.subnet.iter().cloned().collect(),
        addresses: g.private_ips.clone(),
        ..NetInfo::at(at)
    })
}

fn group_node(at: &At, g: &GroupRef) -> FlowNode {
    FlowNode::new(format!("sg:{}", g.id), FlowKind::SecurityGroup, &g.name)
        .sub(format!("{} · {} in · {} out", g.id, g.inbound, g.outbound))
        .fact("Group", &g.id)
        .fact("Name", &g.name)
        .fact("Description", &g.description)
        .fact("VPC", g.vpc.clone().unwrap_or_default())
        .net(NetInfo {
            security_groups: vec![g.id.clone()],
            vpc: g.vpc.clone(),
            ..NetInfo::at(at)
        })
}

fn route_node(subnet: &str, dest: &str, target: &str) -> FlowNode {
    let tone = if target.ends_with("(blackhole)") {
        Some(FlowTone::Bad)
    } else {
        None
    };
    FlowNode::new(format!("route:{subnet}:{dest}"), FlowKind::Route, dest)
        .sub(format!("→ {target}"))
        .tone(tone)
        .fact("Destination", dest)
        .fact("Target", target)
}

// --- the explorer's steps ------------------------------------------------------------------

impl<S: Source> Tracer<'_, S> {
    /// A VPC's gateways, load balancers and subnets.
    pub(super) async fn vpc(&mut self, at: &At, node: &str, vpc: &str, via: bool) {
        let mut parent = node.to_owned();
        if via {
            match self.src.vpcs(at, &[vpc.to_owned()]).await {
                Ok(found) => {
                    let Some(v) = found.first() else {
                        return self.dead_end(at, node, "VPC not found", vpc);
                    };
                    let n = vpc_node(at, v);
                    parent = n.id.clone();
                    self.add(at, Some(node), n, None, None);
                }
                Err(e) => return self.note(at, node, "VPC not readable", e.to_string()),
            }
        }
        let parent = parent.as_str();
        let mut gateways = match self.src.gateways(at, Some(vpc), &[]).await {
            Ok(g) => g,
            Err(e) => {
                self.note(at, parent, "Gateways not readable", e.to_string());
                Vec::new()
            }
        };
        gateways.sort_by_key(|g| g.kind != "internet");
        let (internet, nat): (Vec<_>, Vec<_>) =
            gateways.into_iter().partition(|g| g.kind == "internet");
        for g in &internet {
            let n = gateway_node(at, g);
            if !self.nodes.contains_key(&n.id) {
                self.add(at, Some(parent), n, None, None);
            }
        }
        match self.lbs(at).await {
            Ok(lbs) => {
                for lb in lbs.into_iter().filter(|lb| lb.vpc.as_deref() == Some(vpc)) {
                    let label = lb.scheme.clone();
                    self.push_lb(at, parent, lb, label, None);
                }
            }
            Err(e) => self.note(at, parent, "Load balancers not readable", e.to_string()),
        }
        for g in &nat {
            let n = gateway_node(at, g);
            if !self.nodes.contains_key(&n.id) {
                self.add(at, Some(parent), n, None, None);
            }
        }
        match self.src.subnets(at, Some(vpc), &[]).await {
            Ok(mut subnets) => {
                subnets.sort_by(|a, b| {
                    (!a.public, &a.zone, &a.cidr).cmp(&(!b.public, &b.zone, &b.cidr))
                });
                for s in subnets {
                    self.add(at, Some(parent), subnet_node(at, &s), None, None);
                }
            }
            Err(e) => self.note(at, parent, "Subnets not readable", e.to_string()),
        }
    }

    /// A subnet's routes and, when it is where the graph starts, what is in it.
    pub(super) async fn subnet(&mut self, at: &At, node: &str, subnet: &SubnetRef, full: bool) {
        if !full {
            return;
        }
        for (dest, target) in &subnet.routes {
            self.add(
                at,
                Some(node),
                route_node(&subnet.id, dest, target),
                None,
                None,
            );
        }
        match self.src.interfaces_where(at, "subnet-id", &subnet.id).await {
            Ok(found) => self.members(at, node, found).await,
            Err(e) => self.note(at, node, "Interfaces not readable", e.to_string()),
        }
    }

    /// What uses a security group.
    pub(super) async fn group_members(&mut self, at: &At, node: &str, group: &str) {
        match self.src.interfaces_where(at, "group-id", group).await {
            Ok(found) if found.is_empty() => self.note(
                at,
                node,
                "Not in use",
                "no network interface has this group",
            ),
            Ok(found) => self.members(at, node, found).await,
            Err(e) => self.note(at, node, "Interfaces not readable", e.to_string()),
        }
    }

    /// Network interfaces drawn as what owns them: instances, load balancers (followed), or the
    /// interface itself.
    async fn members(&mut self, at: &At, parent: &str, interfaces: Vec<Interface>) {
        let mut instances: Vec<(String, Interface)> = Vec::new();
        let mut balancers: Vec<String> = Vec::new();
        let mut others: Vec<Interface> = Vec::new();
        for eni in interfaces {
            if let Some(i) = eni.instance.clone() {
                if !instances.iter().any(|(id, _)| id == &i) {
                    instances.push((i, eni));
                }
            } else if let Some(name) = elb_of_interface(&eni.description) {
                if !balancers.iter().any(|b| b == name) {
                    balancers.push(name.to_owned());
                }
            } else {
                others.push(eni);
            }
        }
        let mut drawn = 0;
        let mut left_out = instances.len().saturating_sub(MAX_TARGETS);
        if !balancers.is_empty() {
            match self.lbs(at).await {
                Ok(lbs) => {
                    for name in &balancers {
                        match lbs.iter().find(|lb| &lb.name == name).cloned() {
                            Some(lb) => {
                                let label = lb.scheme.clone();
                                self.push_lb(at, parent, lb, label, None);
                            }
                            None => self.note(at, parent, "Load balancer not found", name.clone()),
                        }
                        drawn += 1;
                    }
                }
                Err(e) => self.note(at, parent, "Load balancers not readable", e.to_string()),
            }
        }
        instances.truncate(MAX_TARGETS);
        if !instances.is_empty() {
            let ids: Vec<String> = instances.iter().map(|(id, _)| id.clone()).collect();
            let found = self.src.instances(at, &ids).await.unwrap_or_default();
            for (id, eni) in &instances {
                let n = match found.iter().find(|i| &i.id == id) {
                    Some(i) => instance_node(at, i),
                    None => {
                        FlowNode::new(format!("i:{id}"), FlowKind::Instance, id).net(eni.net(at))
                    }
                };
                self.add(at, Some(parent), n, eni.private_ip.clone(), None);
                drawn += 1;
            }
        }
        let room = MAX_TARGETS.saturating_sub(drawn);
        left_out += others.len().saturating_sub(room);
        for eni in others.iter().take(room) {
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
                .fact("Security groups", eni.security_groups.join(", "))
                .net(eni.net(at));
            self.add(at, Some(parent), n, eni.private_ip.clone(), None);
        }
        if left_out > 0 {
            self.note(
                at,
                parent,
                "More interfaces",
                format!("{left_out} more not drawn"),
            );
        }
    }
}

/// Where an explorer graph starts: a search result.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetStart {
    /// As in [`NetItem::kind`].
    pub kind: String,
    pub id: String,
    pub profile: String,
    pub region: String,
}

/// Draws what `start` leads to, as [`super::flow::trace`] does for a record.
pub(crate) async fn explore<S: Source>(
    src: &S,
    start: &NetStart,
    on_update: impl FnMut(FlowUpdate),
) -> Result<()> {
    let at = At::new(&start.profile, &start.region);
    let id = start.id.clone();
    let ids = std::slice::from_ref(&id);
    let missing = || Error::Aws(format!("{} {id} not found in {}", start.kind, start.region));
    let mut t = Tracer::new(src, at.clone());
    let (root, step) = match start.kind.as_str() {
        "alb" | "nlb" | "gwlb" | "clb" | "lb" => {
            let classic = id.strip_prefix("classic/");
            let lb = t
                .lbs(&at)
                .await?
                .into_iter()
                .find(|lb| match classic {
                    Some(name) => lb.arn.is_none() && lb.name == name,
                    None => lb.arn.as_deref() == Some(id.as_str()),
                })
                .ok_or_else(missing)?;
            let node = lb_node(&at, &lb);
            let step = Step::Lb {
                node: lb_id(&at, &lb),
                at: at.clone(),
                lb,
            };
            (node, step)
        }
        "tg" => {
            let group = src
                .target_groups(&at, ids)
                .await?
                .into_iter()
                .next()
                .ok_or_else(missing)?;
            let node = tg_node(&at, &group);
            let step = Step::TargetGroup {
                node: node.id.clone(),
                at: at.clone(),
                group,
            };
            (node, step)
        }
        "vpc" => {
            let v = src
                .vpcs(&at, ids)
                .await?
                .into_iter()
                .next()
                .ok_or_else(missing)?;
            let node = vpc_node(&at, &v);
            let step = Step::Vpc {
                node: node.id.clone(),
                at: at.clone(),
                vpc: v.id,
                via: false,
            };
            (node, step)
        }
        "subnet" => {
            let s = src
                .subnets(&at, None, ids)
                .await?
                .into_iter()
                .next()
                .ok_or_else(missing)?;
            let node = subnet_node(&at, &s);
            let step = Step::Subnet {
                node: node.id.clone(),
                at: at.clone(),
                subnet: s,
                full: true,
            };
            (node, step)
        }
        "sg" => {
            let g = src
                .security_groups(&at, ids)
                .await?
                .into_iter()
                .next()
                .ok_or_else(missing)?;
            let node = group_node(&at, &g);
            let step = Step::Group {
                node: node.id.clone(),
                at: at.clone(),
                group: g.id,
            };
            (node, step)
        }
        "igw" | "nat" => {
            let g = src
                .gateways(&at, None, ids)
                .await?
                .into_iter()
                .next()
                .ok_or_else(missing)?;
            let node = gateway_node(&at, &g);
            let Some(vpc) = g.vpc.clone() else {
                t.run(node, None, on_update).await;
                return Ok(());
            };
            let step = Step::Vpc {
                node: node.id.clone(),
                at: at.clone(),
                vpc,
                via: true,
            };
            (node, step)
        }
        other => return Err(Error::Aws(format!("cannot explore {other}"))),
    };
    t.run(root, Some(step), on_update).await;
    Ok(())
}

// --- search --------------------------------------------------------------------------------

/// A search result: one networking resource in one account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetItem {
    /// `vpc`, `subnet`, `sg`, `alb`, `nlb`, `gwlb`, `clb`, `tg`, `igw` or `nat`.
    pub kind: String,
    /// What [`NetStart::id`] takes: an ID, an ARN, or `classic/<name>`.
    pub id: String,
    pub name: String,
    /// A line about it: CIDR, scheme, DNS name, ...
    pub detail: String,
    pub vpc: Option<String>,
    pub profile: String,
    pub account: String,
    pub region: String,
    /// More text the search matches: DNS names, CIDRs, addresses.
    pub terms: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetSearchUpdate {
    pub items: Vec<NetItem>,
    /// Accounts searched, as `(profile, account ID)`; sent once.
    pub accounts: Option<Vec<(String, String)>>,
    /// Profiles (or lists in them) that could not be read, with why; sent when it changes.
    pub skipped: Option<Vec<(String, String)>>,
    pub done: bool,
}

/// What the search lists in each account.
const SEARCHED: [&str; 6] = ["vpc", "subnet", "sg", "lb", "tg", "gateways"];

impl Aws {
    /// Lists the networking resources of every account (one profile each) in `region`, sending
    /// each list as it arrives.
    pub async fn network_search(
        &self,
        profile: &str,
        region: &str,
        mut on_update: impl FnMut(NetSearchUpdate),
    ) -> Result<()> {
        let src = AwsSource { aws: self, region };
        let (accounts, _, mut skipped) = sign_in_all(&src, profile).await;
        on_update(NetSearchUpdate {
            accounts: Some(
                accounts
                    .iter()
                    .map(|a| (a.profile.clone(), a.id.clone()))
                    .collect(),
            ),
            skipped: Some(skipped.clone()),
            ..Default::default()
        });
        let mut lists: FuturesUnordered<_> = accounts
            .iter()
            .flat_map(|a| SEARCHED.map(|kind| self.search_list(a, region, kind)))
            .collect();
        while let Some((profile, kind, result)) = lists.next().await {
            match result {
                Ok(items) => on_update(NetSearchUpdate {
                    items,
                    ..Default::default()
                }),
                Err(e) => {
                    skipped.push((profile, format!("{kind}: {e}")));
                    on_update(NetSearchUpdate {
                        skipped: Some(skipped.clone()),
                        ..Default::default()
                    });
                }
            }
        }
        on_update(NetSearchUpdate {
            done: true,
            ..Default::default()
        });
        Ok(())
    }

    async fn search_list(
        &self,
        account: &Account,
        region: &str,
        kind: &'static str,
    ) -> (String, &'static str, Result<Vec<NetItem>>) {
        let profile = account.profile.clone();
        let result = self.search_kind(account, region, kind).await;
        (profile, kind, result)
    }

    async fn search_kind(
        &self,
        account: &Account,
        region: &str,
        kind: &str,
    ) -> Result<Vec<NetItem>> {
        let config = self.config(&account.profile, region).await;
        let ec2 = aws_sdk_ec2::Client::new(&config);
        let item =
            |kind: &str, id: &str, name: &str, detail: String, vpc: Option<String>| NetItem {
                kind: kind.to_owned(),
                id: id.to_owned(),
                name: titled(name, id),
                detail,
                vpc,
                profile: account.profile.clone(),
                account: account.id.clone(),
                region: region.to_owned(),
                terms: Vec::new(),
            };
        let with = |mut i: NetItem, terms: Vec<String>| {
            i.terms = terms;
            i
        };
        Ok(match kind {
            "vpc" => read_vpcs(&ec2, &[])
                .await?
                .into_iter()
                .map(|v| {
                    let detail = format!(
                        "{}{}",
                        v.cidrs.join(", "),
                        if v.is_default { " · default" } else { "" }
                    );
                    with(
                        item("vpc", &v.id, &v.name, detail, Some(v.id.clone())),
                        v.cidrs,
                    )
                })
                .collect(),
            "subnet" => read_subnets(&ec2, None, &[])
                .await?
                .into_iter()
                .map(|s| {
                    let detail = format!(
                        "{} · {} · {}",
                        s.cidr.clone().unwrap_or_default(),
                        s.zone.clone().unwrap_or_default(),
                        if s.public { "public" } else { "private" }
                    );
                    let terms = s.cidr.iter().cloned().collect();
                    with(item("subnet", &s.id, &s.name, detail, s.vpc.clone()), terms)
                })
                .collect(),
            "sg" => read_groups(&ec2, &[])
                .await?
                .into_iter()
                .map(|g| {
                    let detail = format!(
                        "{} · {} in · {} out",
                        if g.description.is_empty() {
                            &g.id
                        } else {
                            &g.description
                        },
                        g.inbound,
                        g.outbound
                    );
                    with(
                        item("sg", &g.id, &g.name, detail, g.vpc.clone()),
                        vec![g.id],
                    )
                })
                .collect(),
            "gateways" => read_gateways(&ec2, None, &[])
                .await?
                .into_iter()
                .map(|g| {
                    let nat = g.kind == "nat";
                    let detail = if nat {
                        format!(
                            "NAT gateway · {} · {}",
                            g.public_ips.join(", "),
                            g.subnet.clone().unwrap_or_default()
                        )
                    } else {
                        format!(
                            "Internet gateway · {}",
                            g.vpc.clone().unwrap_or_else(|| "detached".into())
                        )
                    };
                    let kind = if nat { "nat" } else { "igw" };
                    let terms = [g.public_ips, g.private_ips].concat();
                    with(item(kind, &g.id, &g.name, detail, g.vpc.clone()), terms)
                })
                .collect(),
            "lb" => {
                let src = AwsSource { aws: self, region };
                let at = At::new(&account.profile, region);
                src.load_balancers(&at)
                    .await?
                    .into_iter()
                    .map(|lb| {
                        let (kind, short) = match lb.kind.as_str() {
                            "application" => ("alb", "ALB"),
                            "network" => ("nlb", "NLB"),
                            "gateway" => ("gwlb", "GWLB"),
                            _ => ("clb", "Classic"),
                        };
                        let id = lb
                            .arn
                            .clone()
                            .unwrap_or_else(|| format!("classic/{}", lb.name));
                        let detail = format!(
                            "{short} · {} · {}",
                            lb.scheme.clone().unwrap_or_default(),
                            lb.dns
                        );
                        with(
                            item(kind, &id, &lb.name, detail, lb.vpc.clone()),
                            vec![lb.dns],
                        )
                    })
                    .collect()
            }
            "tg" => {
                let elb = aws_sdk_elasticloadbalancingv2::Client::new(&config);
                let mut pages = elb.describe_target_groups().into_paginator().send();
                let mut items = Vec::new();
                while let Some(page) = pages.next().await {
                    let page = page.map_err(aws_error)?;
                    for g in page.target_groups() {
                        let arn = g.target_group_arn().unwrap_or_default();
                        let lbs: Vec<String> = g
                            .load_balancer_arns()
                            .iter()
                            .filter_map(|a| a.rsplit('/').nth(1).map(str::to_owned))
                            .collect();
                        let detail = format!(
                            "{} {} · {}{}",
                            g.protocol().map(|p| p.as_str()).unwrap_or_default(),
                            g.port().map(|p| p.to_string()).unwrap_or_default(),
                            g.target_type().map(|t| t.as_str()).unwrap_or("instance"),
                            if lbs.is_empty() {
                                " · no load balancer".to_owned()
                            } else {
                                format!(" · {}", lbs.join(", "))
                            }
                        );
                        items.push(with(
                            item(
                                "tg",
                                arn,
                                g.target_group_name().unwrap_or_default(),
                                detail,
                                opt(g.vpc_id()),
                            ),
                            lbs,
                        ));
                    }
                }
                items
            }
            other => return Err(Error::Aws(format!("unknown list {other}"))),
        })
    }
}

impl Aws {
    /// Draws what a search result leads to; see the module docs.
    pub async fn network_flow(
        &self,
        start: &NetStart,
        on_update: impl FnMut(FlowUpdate),
    ) -> Result<()> {
        let src = AwsSource {
            aws: self,
            region: &start.region,
        };
        explore(&src, start, on_update).await
    }
}
