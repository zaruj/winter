//! Port forwarding, like `kubectl port-forward`: listens on a port on 127.0.0.1 and tunnels each
//! connection to a pod through the API server. A service is forwarded to one of its ready pods,
//! picked again for every new connection, so it keeps working when pods are replaced.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use k8s_openapi::api::core::v1::{Pod, Service};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::api::ListParams;
use kube::{Api, Client};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;

use super::Clusters;
use super::object::path_segment;
use super::streams::StreamId;
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForwardKind {
    Pod,
    Service,
}

/// What to forward to: a pod's port, or a service's port (as `kubectl port-forward svc/x`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardTarget {
    pub namespace: String,
    pub kind: ForwardKind,
    pub name: String,
    pub port: u16,
}

/// A running port forward.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortForward {
    /// Stop it with `stop_stream`.
    pub id: StreamId,
    pub context: String,
    pub target: ForwardTarget,
    pub local_port: u16,
    /// Unix seconds.
    pub started: u64,
}

impl Clusters {
    /// Starts forwarding `127.0.0.1:<local_port>` to the target. Without a local port, uses the
    /// target's port when it is free (and not privileged), else any free port.
    pub async fn start_port_forward(
        &self,
        context: &str,
        target: ForwardTarget,
        local_port: Option<u16>,
    ) -> Result<PortForward> {
        path_segment(&target.namespace)?;
        path_segment(&target.name)?;
        let client = self.client(context).await?;
        // Fail now, not on the first connection, if the target cannot be reached.
        resolve(&client, &target).await?;

        let listener = match local_port {
            Some(port) => TcpListener::bind(("127.0.0.1", port))
                .await
                .map_err(|e| Error::Kube(format!("cannot listen on localhost:{port}: {e}")))?,
            None => {
                let same = if target.port >= 1024 {
                    TcpListener::bind(("127.0.0.1", target.port)).await.ok()
                } else {
                    None
                };
                match same {
                    Some(l) => l,
                    None => TcpListener::bind(("127.0.0.1", 0))
                        .await
                        .map_err(|e| Error::Kube(format!("cannot listen on localhost: {e}")))?,
                }
            }
        };
        let local_port = listener
            .local_addr()
            .map_err(|e| Error::Kube(e.to_string()))?
            .port();

        let id = self.streams.next_id();
        let forward = PortForward {
            id,
            context: context.to_owned(),
            target: target.clone(),
            local_port,
            started: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        };
        self.streams.add_forward(forward.clone());
        self.streams.spawn(id, async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let client = client.clone();
                let target = target.clone();
                // Each connection lives on after the forward is stopped until either side closes.
                tokio::spawn(async move {
                    let Ok((pod, port)) = resolve(&client, &target).await else {
                        return;
                    };
                    let api: Api<Pod> = Api::namespaced(client, &target.namespace);
                    let Ok(mut forwarder) = api.portforward(&pod, &[port]).await else {
                        return;
                    };
                    if let Some(mut upstream) = forwarder.take_stream(port) {
                        let _ = tokio::io::copy_bidirectional(&mut socket, &mut upstream).await;
                    }
                    let _ = forwarder.join().await;
                });
            }
        });
        Ok(forward)
    }

    /// Every port forward still running, oldest first.
    pub fn port_forwards(&self) -> Vec<PortForward> {
        self.streams.forwards()
    }
}

/// The pod and its port to connect to for `target`.
async fn resolve(client: &Client, target: &ForwardTarget) -> Result<(String, u16)> {
    let pods: Api<Pod> = Api::namespaced(client.clone(), &target.namespace);
    match target.kind {
        ForwardKind::Pod => {
            let pod = pods.get(&target.name).await?;
            if phase(&pod) != "Running" {
                return Err(Error::Kube(format!(
                    "pod {} is {}, not running",
                    target.name,
                    phase(&pod)
                )));
            }
            Ok((target.name.clone(), target.port))
        }
        ForwardKind::Service => {
            let services: Api<Service> = Api::namespaced(client.clone(), &target.namespace);
            let service = services.get(&target.name).await?;
            let spec = service.spec.unwrap_or_default();
            let selector = spec.selector.unwrap_or_default();
            if selector.is_empty() {
                return Err(Error::Kube(format!(
                    "service {} has no selector, so no pods to forward to",
                    target.name
                )));
            }
            let target_port = spec
                .ports
                .unwrap_or_default()
                .into_iter()
                .find(|p| p.port == i32::from(target.port))
                .ok_or_else(|| {
                    Error::Kube(format!(
                        "service {} has no port {}",
                        target.name, target.port
                    ))
                })?
                .target_port;
            let listed = pods
                .list(&ListParams::default().labels(&label_selector(&selector)))
                .await?;
            let pod = pick_pod(listed.items).ok_or_else(|| {
                Error::Kube(format!("service {} has no running pods", target.name))
            })?;
            let port = pod_port(&pod, target_port.as_ref(), target.port)?;
            Ok((pod.metadata.name.unwrap_or_default(), port))
        }
    }
}

fn phase(pod: &Pod) -> &str {
    pod.status
        .as_ref()
        .and_then(|s| s.phase.as_deref())
        .unwrap_or("Unknown")
}

fn ready(pod: &Pod) -> bool {
    pod.status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .is_some_and(|c| c.iter().any(|c| c.type_ == "Ready" && c.status == "True"))
}

fn label_selector(selector: &BTreeMap<String, String>) -> String {
    selector
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// A ready running pod if there is one (as kubectl picks), else any running one.
fn pick_pod(pods: Vec<Pod>) -> Option<Pod> {
    let running: Vec<Pod> = pods
        .into_iter()
        .filter(|p| phase(p) == "Running" && p.metadata.deletion_timestamp.is_none())
        .collect();
    let at = running.iter().position(ready).unwrap_or(0);
    running.into_iter().nth(at)
}

/// The container port a service's `targetPort` means in this pod (a number, or a port name).
fn pod_port(pod: &Pod, target: Option<&IntOrString>, service_port: u16) -> Result<u16> {
    match target {
        None => Ok(service_port),
        Some(IntOrString::Int(n)) => {
            u16::try_from(*n).map_err(|_| Error::Kube(format!("bad target port {n}")))
        }
        Some(IntOrString::String(name)) => pod
            .spec
            .iter()
            .flat_map(|s| &s.containers)
            .flat_map(|c| c.ports.iter().flatten())
            .find(|p| p.name.as_deref() == Some(name))
            .and_then(|p| u16::try_from(p.container_port).ok())
            .ok_or_else(|| Error::Kube(format!("no container port named \"{name}\""))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pod(name: &str, phase: &str, ready: bool) -> Pod {
        serde_json::from_value(json!({
            "metadata": { "name": name },
            "spec": { "containers": [{ "name": "c", "ports": [{ "name": "http", "containerPort": 8080 }] }] },
            "status": { "phase": phase, "conditions": [{ "type": "Ready", "status": if ready { "True" } else { "False" } }] }
        }))
        .unwrap()
    }

    #[test]
    fn picks_a_ready_running_pod() {
        let picked = pick_pod(vec![
            pod("pending", "Pending", false),
            pod("starting", "Running", false),
            pod("ready", "Running", true),
        ]);
        assert_eq!(picked.unwrap().metadata.name.as_deref(), Some("ready"));
        let fallback = pick_pod(vec![pod("starting", "Running", false)]);
        assert_eq!(fallback.unwrap().metadata.name.as_deref(), Some("starting"));
        assert!(pick_pod(vec![pod("done", "Succeeded", false)]).is_none());
    }

    #[test]
    fn maps_target_ports() {
        let p = pod("a", "Running", true);
        assert_eq!(pod_port(&p, None, 80).unwrap(), 80);
        assert_eq!(
            pod_port(&p, Some(&IntOrString::Int(9000)), 80).unwrap(),
            9000
        );
        assert_eq!(
            pod_port(&p, Some(&IntOrString::String("http".into())), 80).unwrap(),
            8080
        );
        assert!(pod_port(&p, Some(&IntOrString::String("grpc".into())), 80).is_err());
    }

    #[test]
    fn builds_label_selectors() {
        let s = BTreeMap::from([
            ("app".to_owned(), "web".to_owned()),
            ("tier".to_owned(), "fe".to_owned()),
        ]);
        assert_eq!(label_selector(&s), "app=web,tier=fe");
    }
}
