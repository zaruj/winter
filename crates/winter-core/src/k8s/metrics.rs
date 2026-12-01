//! Live usage: per pod from metrics-server (`kubectl top pods`), and per node from the kubelet's
//! stats summary (CPU, memory, disk, network, processes and the busiest pods), which is what
//! metrics-server itself reads.

use std::collections::BTreeMap;

use http::header::ACCEPT;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Clusters;
use super::nodes::parse_quantity;
use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PodUsage {
    pub namespace: String,
    pub name: String,
    /// All containers together.
    pub cpu_millis: u64,
    pub memory_bytes: u64,
}

#[derive(Deserialize)]
struct PodMetricsList {
    #[serde(default)]
    items: Vec<PodMetrics>,
}

#[derive(Deserialize)]
struct PodMetrics {
    metadata: Meta,
    #[serde(default)]
    containers: Vec<ContainerMetrics>,
}

#[derive(Deserialize)]
struct Meta {
    name: String,
    #[serde(default)]
    namespace: String,
}

#[derive(Deserialize)]
struct ContainerMetrics {
    #[serde(default)]
    usage: BTreeMap<String, String>,
}

fn pod_usage_of(m: PodMetrics) -> PodUsage {
    let sum = |key: &str| -> f64 {
        m.containers
            .iter()
            .filter_map(|c| c.usage.get(key).and_then(|q| parse_quantity(q)))
            .sum()
    };
    PodUsage {
        cpu_millis: (sum("cpu") * 1000.0).round() as u64,
        memory_bytes: sum("memory").round() as u64,
        namespace: m.metadata.namespace,
        name: m.metadata.name,
    }
}

/// Usage of a node, from the kubelet. Byte counters for the network are totals since boot; the
/// GUI turns two readings into a rate.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeStats {
    /// When the kubelet took the reading (RFC 3339).
    pub time: Option<String>,
    pub cpu_millis: Option<f64>,
    /// What the kubelet counts as used (and evicts on): the working set.
    pub memory_working_set: Option<u64>,
    pub memory_available: Option<u64>,
    pub fs_used: Option<u64>,
    pub fs_capacity: Option<u64>,
    pub image_fs_used: Option<u64>,
    pub image_fs_capacity: Option<u64>,
    pub network_rx: Option<u64>,
    pub network_tx: Option<u64>,
    pub processes: Option<u64>,
    pub max_processes: Option<u64>,
    pub swap_used: Option<u64>,
    /// Share of the last 10 s some task waited, in percent (Linux pressure stall information).
    pub cpu_pressure: Option<f64>,
    pub memory_pressure: Option<f64>,
    pub io_pressure: Option<f64>,
    pub pods: Vec<PodStats>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PodStats {
    pub namespace: String,
    pub name: String,
    pub cpu_millis: Option<f64>,
    pub memory_working_set: Option<u64>,
}

fn u64_at(v: &Value) -> Option<u64> {
    v.as_u64()
}

fn millis(v: &Value) -> Option<f64> {
    v["usageNanoCores"].as_f64().map(|n| n / 1_000_000.0)
}

fn pressure(v: &Value) -> Option<f64> {
    v["psi"]["some"]["avg10"].as_f64()
}

/// Reads `/stats/summary` as the kubelet returns it.
fn node_stats_of(summary: &Value) -> NodeStats {
    let node = &summary["node"];
    let image_fs = &node["runtime"]["imageFs"];
    let pods = summary["pods"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| PodStats {
            namespace: p["podRef"]["namespace"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            name: p["podRef"]["name"].as_str().unwrap_or_default().to_owned(),
            cpu_millis: millis(&p["cpu"]),
            memory_working_set: u64_at(&p["memory"]["workingSetBytes"]),
        })
        .collect();
    NodeStats {
        time: node["cpu"]["time"].as_str().map(str::to_owned),
        cpu_millis: millis(&node["cpu"]),
        memory_working_set: u64_at(&node["memory"]["workingSetBytes"]),
        memory_available: u64_at(&node["memory"]["availableBytes"]),
        fs_used: u64_at(&node["fs"]["usedBytes"]),
        fs_capacity: u64_at(&node["fs"]["capacityBytes"]),
        image_fs_used: u64_at(&image_fs["usedBytes"]),
        image_fs_capacity: u64_at(&image_fs["capacityBytes"]),
        network_rx: u64_at(&node["network"]["rxBytes"]),
        network_tx: u64_at(&node["network"]["txBytes"]),
        processes: u64_at(&node["rlimit"]["curproc"]),
        max_processes: u64_at(&node["rlimit"]["maxpid"]),
        swap_used: u64_at(&node["swap"]["swapUsageBytes"]),
        cpu_pressure: pressure(&node["cpu"]),
        memory_pressure: pressure(&node["memory"]),
        io_pressure: pressure(&node["io"]),
        pods,
    }
}

fn get(path: &str) -> Result<http::Request<Vec<u8>>> {
    http::Request::get(path)
        .header(ACCEPT, "application/json")
        .body(Vec::new())
        .map_err(|e| Error::Kube(e.to_string()))
}

impl Clusters {
    /// CPU and memory each pod uses now, like `kubectl top pods`; `namespace: None` for all.
    /// `None` when the cluster has no metrics-server.
    pub async fn pod_usage(
        &self,
        context: &str,
        namespace: Option<&str>,
    ) -> Result<Option<Vec<PodUsage>>> {
        let client = self.client(context).await?;
        let path = match namespace {
            Some(ns) => format!(
                "/apis/metrics.k8s.io/v1beta1/namespaces/{}/pods",
                super::object::path_segment(ns)?
            ),
            None => "/apis/metrics.k8s.io/v1beta1/pods".to_owned(),
        };
        match client.request::<PodMetricsList>(get(&path)?).await {
            Ok(list) => Ok(Some(list.items.into_iter().map(pod_usage_of).collect())),
            Err(kube::Error::Api(s)) if matches!(s.code, 404 | 503) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// The kubelet's stats for a node (through the API server's node proxy). `None` when it
    /// cannot be read, e.g. without permission for `nodes/proxy`.
    pub async fn node_stats(&self, context: &str, node: &str) -> Result<Option<NodeStats>> {
        let client = self.client(context).await?;
        let path = format!(
            "/api/v1/nodes/{}/proxy/stats/summary",
            super::object::path_segment(node)?
        );
        match client.request::<Value>(get(&path)?).await {
            Ok(summary) => Ok(Some(node_stats_of(&summary))),
            Err(kube::Error::Api(s)) if matches!(s.code, 403 | 404 | 503) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sums_containers_of_a_pod() {
        let m: PodMetrics = serde_json::from_value(json!({
            "metadata": { "name": "web", "namespace": "shop" },
            "containers": [
                { "usage": { "cpu": "1500000n", "memory": "100Mi" } },
                { "usage": { "cpu": "2m", "memory": "28Mi" } }
            ]
        }))
        .unwrap();
        let u = pod_usage_of(m);
        assert_eq!((u.cpu_millis, u.memory_bytes), (4, 128 * 1024 * 1024));
        assert_eq!((u.namespace.as_str(), u.name.as_str()), ("shop", "web"));
    }

    #[test]
    fn reads_a_kubelet_summary() {
        let s = node_stats_of(&json!({
            "node": {
                "cpu": { "time": "2026-11-27T10:00:00Z", "usageNanoCores": 250_000_000u64, "psi": { "some": { "avg10": 1.5 } } },
                "memory": { "workingSetBytes": 2048, "availableBytes": 1024 },
                "fs": { "usedBytes": 10, "capacityBytes": 100 },
                "network": { "rxBytes": 5, "txBytes": 6 },
                "rlimit": { "curproc": 300, "maxpid": 4_194_304 },
                "runtime": { "imageFs": { "usedBytes": 7, "capacityBytes": 70 } }
            },
            "pods": [{ "podRef": { "name": "a", "namespace": "n" }, "cpu": { "usageNanoCores": 1_000_000 }, "memory": { "workingSetBytes": 9 } }]
        }));
        assert_eq!(s.cpu_millis, Some(250.0));
        assert_eq!(s.cpu_pressure, Some(1.5));
        assert_eq!(
            (s.memory_working_set, s.memory_available),
            (Some(2048), Some(1024))
        );
        assert_eq!(
            (s.fs_used, s.fs_capacity, s.image_fs_used),
            (Some(10), Some(100), Some(7))
        );
        assert_eq!(
            (s.network_rx, s.network_tx, s.processes),
            (Some(5), Some(6), Some(300))
        );
        assert_eq!(s.swap_used, None);
        assert_eq!(s.pods[0].cpu_millis, Some(1.0));
        assert_eq!(s.pods[0].memory_working_set, Some(9));
    }
}
