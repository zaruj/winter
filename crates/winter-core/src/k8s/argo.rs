//! Argo CD Applications: list them with their sync and health, and sync them the way
//! `argocd app sync` does, by setting the Application's `operation` field. The Argo CD
//! controller in the cluster then runs the sync; no Argo CD API server or login is needed, only
//! permission to patch Applications.
//!
//! An "app of apps" is an Application whose resources include other Applications. Syncing it
//! with its children syncs the parent, waits for it to finish (it may create or change the
//! children), then syncs each child the same way, level by level.

use std::borrow::Cow;
use std::collections::HashSet;
use std::time::{Duration, Instant};

use k8s_openapi::NamespaceResourceScope;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::Api;
use kube::api::{Patch, PatchParams};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Clusters;
use super::resources::{created, name};
use crate::{Error, Result};

const GROUP: &str = "argoproj.io";
/// Who shows as having started the sync, in the Argo CD UI and history.
const INITIATED_BY: &str = "winter";
const POLL: Duration = Duration::from_secs(2);
/// How long to wait for a parent's sync before giving up on its children.
const WAIT_LIMIT: Duration = Duration::from_secs(15 * 60);

/// An Argo CD Application, with only the parts read here typed.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Application {
    pub metadata: ObjectMeta,
    #[serde(default)]
    pub spec: Value,
    #[serde(default)]
    pub status: Value,
    /// Set while a sync is requested or running; the controller clears it when done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<Value>,
}

impl kube::Resource for Application {
    type DynamicType = ();
    type Scope = NamespaceResourceScope;

    fn kind(_: &()) -> Cow<'_, str> {
        "Application".into()
    }
    fn group(_: &()) -> Cow<'_, str> {
        GROUP.into()
    }
    fn version(_: &()) -> Cow<'_, str> {
        "v1alpha1".into()
    }
    fn plural(_: &()) -> Cow<'_, str> {
        "applications".into()
    }
    fn meta(&self) -> &ObjectMeta {
        &self.metadata
    }
    fn meta_mut(&mut self) -> &mut ObjectMeta {
        &mut self.metadata
    }
}

/// An Application, by namespace and name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AppRef {
    pub namespace: String,
    pub name: String,
}

impl std::fmt::Display for AppRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.namespace, self.name)
    }
}

/// The last (or current) operation, from `status.operationState`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    /// `Running`, `Terminating`, `Succeeded`, `Failed` or `Error`.
    pub phase: String,
    pub message: Option<String>,
    pub started: Option<String>,
    pub finished: Option<String>,
    pub initiated_by: Option<String>,
    pub automated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSummary {
    pub namespace: String,
    pub name: String,
    pub project: String,
    /// `Synced`, `OutOfSync` or `Unknown`.
    pub sync: String,
    /// `Healthy`, `Progressing`, `Degraded`, `Suspended`, `Missing` or `Unknown`.
    pub health: String,
    /// Commit (or chart version) last compared with, as Argo CD reports it.
    pub revision: Option<String>,
    pub repo: Option<String>,
    /// Path in the repo, or the Helm chart.
    pub path: Option<String>,
    pub target_revision: Option<String>,
    /// More than one for multi-source apps; `repo` and `path` are the first.
    pub sources: usize,
    /// `namespace` on `server` (or the cluster's name).
    pub destination: String,
    pub destination_namespace: Option<String>,
    pub auto_sync: bool,
    pub prune: bool,
    pub self_heal: bool,
    pub operation: Option<Operation>,
    /// A sync was asked for and has not finished yet.
    pub pending: bool,
    pub resources: usize,
    pub out_of_sync: usize,
    /// Applications this one manages (app of apps).
    pub children: Vec<AppRef>,
    pub created: Option<String>,
}

fn text(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Applications among an app's resources. Without a namespace they live beside the parent.
pub fn children_of(app: &Application) -> Vec<AppRef> {
    let home = app.metadata.namespace.clone().unwrap_or_default();
    app.status["resources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["group"] == GROUP && r["kind"] == "Application")
        .filter_map(|r| {
            Some(AppRef {
                namespace: text(&r["namespace"]).unwrap_or_else(|| home.clone()),
                name: text(&r["name"])?,
            })
        })
        .collect()
}

fn operation_of(status: &Value) -> Option<Operation> {
    let state = &status["operationState"];
    Some(Operation {
        phase: text(&state["phase"])?,
        message: text(&state["message"]),
        started: text(&state["startedAt"]),
        finished: text(&state["finishedAt"]),
        initiated_by: text(&state["operation"]["initiatedBy"]["username"]),
        automated: state["operation"]["initiatedBy"]["automated"] == true,
    })
}

fn finished(phase: &str) -> bool {
    matches!(phase, "Succeeded" | "Failed" | "Error")
}

impl From<Application> for AppSummary {
    fn from(app: Application) -> Self {
        let children = children_of(&app);
        let Application {
            metadata,
            spec,
            status,
            operation,
        } = app;
        let sources: Vec<&Value> = match spec["sources"].as_array() {
            Some(list) if !list.is_empty() => list.iter().collect(),
            _ if spec["source"].is_object() => vec![&spec["source"]],
            _ => Vec::new(),
        };
        let first = sources.first().copied().unwrap_or(&Value::Null);
        let dest = &spec["destination"];
        let dest_ns = text(&dest["namespace"]);
        let dest_where = text(&dest["name"])
            .or_else(|| text(&dest["server"]))
            .unwrap_or_default();
        let destination = match &dest_ns {
            Some(ns) => format!("{ns} @ {dest_where}"),
            None => dest_where,
        };
        let automated = &spec["syncPolicy"]["automated"];
        let resources = status["resources"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let op = operation_of(&status);
        let pending = operation.is_some() || op.as_ref().is_some_and(|o| !finished(&o.phase));
        Self {
            namespace: metadata.namespace.clone().unwrap_or_default(),
            name: name(&metadata),
            project: text(&spec["project"]).unwrap_or_else(|| "default".into()),
            sync: text(&status["sync"]["status"]).unwrap_or_else(|| "Unknown".into()),
            health: text(&status["health"]["status"]).unwrap_or_else(|| "Unknown".into()),
            revision: text(&status["sync"]["revision"])
                .or_else(|| text(&status["sync"]["revisions"][0])),
            repo: text(&first["repoURL"]),
            path: text(&first["path"]).or_else(|| text(&first["chart"])),
            target_revision: text(&first["targetRevision"]),
            sources: sources.len(),
            destination,
            destination_namespace: dest_ns,
            // `automated: {}` turns auto-sync on; `enabled: false` (newer Argo CD) turns it off.
            auto_sync: automated.is_object() && automated["enabled"] != false,
            prune: automated["prune"] == true,
            self_heal: automated["selfHeal"] == true,
            operation: op,
            pending,
            resources: resources.len(),
            out_of_sync: resources
                .iter()
                .filter(|r| r["status"] == "OutOfSync")
                .count(),
            children,
            created: created(&metadata),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncOptions {
    /// Delete resources that are no longer in Git.
    pub prune: bool,
    /// Compare and report only; nothing is applied.
    pub dry_run: bool,
    /// For an app of apps: after it, sync the apps it manages (and theirs).
    pub children: bool,
}

/// Progress of a sync, one app at a time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "state")]
pub enum SyncStep {
    /// The sync was requested; the controller runs it.
    Requested {
        app: String,
    },
    /// Waiting for a parent to finish before syncing its apps.
    Waiting {
        app: String,
    },
    /// A parent finished; `phase` is Argo CD's (`Succeeded`, `Failed`, `Error`).
    Finished {
        app: String,
        phase: String,
        message: Option<String>,
    },
    Failed {
        app: String,
        error: String,
    },
}

/// The `operation` Argo CD's API server would set for `argocd app sync`. Sync options and retry
/// come from the app, since Argo CD does not copy them into an operation set by hand.
fn sync_operation(app: &Application, options: &SyncOptions) -> Value {
    let policy = &app.spec["syncPolicy"];
    let mut sync = json!({
        "prune": options.prune,
        "dryRun": options.dry_run,
        "syncStrategy": { "hook": {} },
    });
    if let Some(list) = policy["syncOptions"].as_array().filter(|l| !l.is_empty()) {
        sync["syncOptions"] = Value::Array(list.clone());
    }
    let mut operation = json!({
        "initiatedBy": { "username": INITIATED_BY },
        "info": [{ "name": "Reason", "value": "Sync from winter" }],
        "sync": sync,
    });
    if policy["retry"].is_object() {
        operation["retry"] = policy["retry"].clone();
    }
    operation
}

impl Clusters {
    fn apps(&self, client: kube::Client, namespace: &str) -> Api<Application> {
        Api::namespaced(client, namespace)
    }

    /// Asks Argo CD to sync `app`; with `options.children`, then the apps it manages.
    /// Resolves once every sync was requested (and, for parents, finished).
    pub async fn argo_sync(
        &self,
        context: &str,
        app: &AppRef,
        options: &SyncOptions,
        mut on_step: impl FnMut(SyncStep),
    ) -> Result<()> {
        let client = self.client(context).await?;
        // The first app's errors fail the call; later ones are reported and skipped.
        let first = self.request_sync(&client, app, options).await?;
        on_step(SyncStep::Requested {
            app: app.to_string(),
        });
        if !options.children {
            return Ok(());
        }
        let mut seen = HashSet::from([app.clone()]);
        let mut level = vec![(app.clone(), first)];
        while !level.is_empty() {
            let mut next = Vec::new();
            for (parent, before) in level {
                // Leaves need no waiting: nothing to sync after them.
                if children_of(&before).is_empty() {
                    continue;
                }
                on_step(SyncStep::Waiting {
                    app: parent.to_string(),
                });
                let done = match self.wait_for(&client, &parent).await {
                    Ok(done) => done,
                    Err(e) => {
                        on_step(SyncStep::Failed {
                            app: parent.to_string(),
                            error: e.to_string(),
                        });
                        continue;
                    }
                };
                let op = operation_of(&done.status);
                let phase = op.as_ref().map_or("Unknown".into(), |o| o.phase.clone());
                on_step(SyncStep::Finished {
                    app: parent.to_string(),
                    phase: phase.clone(),
                    message: op.and_then(|o| o.message),
                });
                // A failed parent may have left its apps half updated; do not build on it.
                if phase != "Succeeded" {
                    continue;
                }
                for child in children_of(&done) {
                    if !seen.insert(child.clone()) {
                        continue;
                    }
                    match self.request_sync(&client, &child, options).await {
                        Ok(before) => {
                            on_step(SyncStep::Requested {
                                app: child.to_string(),
                            });
                            next.push((child, before));
                        }
                        Err(e) => on_step(SyncStep::Failed {
                            app: child.to_string(),
                            error: e.to_string(),
                        }),
                    }
                }
            }
            level = next;
        }
        Ok(())
    }

    /// Sets the sync operation, unless one is already in progress. Returns the app as it was.
    async fn request_sync(
        &self,
        client: &kube::Client,
        app: &AppRef,
        options: &SyncOptions,
    ) -> Result<Application> {
        let api = self.apps(client.clone(), &app.namespace);
        let current = api.get(&app.name).await?;
        let running = operation_of(&current.status).is_some_and(|o| !finished(&o.phase));
        if current.operation.is_some() || running {
            return Err(Error::Argo(format!(
                "{} is already syncing; wait for it to finish",
                app.name
            )));
        }
        // The resource version makes this fail, rather than overwrite, if the app changed since.
        let patch = json!({
            "metadata": { "resourceVersion": current.metadata.resource_version },
            "operation": sync_operation(&current, options),
        });
        api.patch(&app.name, &PatchParams::default(), &Patch::Merge(&patch))
            .await
            .map_err(|e| match &e {
                kube::Error::Api(s) if s.code == 409 => Error::Argo(format!(
                    "{} changed while starting the sync; try again",
                    app.name
                )),
                kube::Error::Api(s) if s.code == 403 => {
                    Error::Argo(format!("no permission to sync {}: {}", app.name, s.message))
                }
                _ => e.into(),
            })?;
        Ok(current)
    }

    /// Waits until the controller has finished the app's operation.
    async fn wait_for(&self, client: &kube::Client, app: &AppRef) -> Result<Application> {
        let api = self.apps(client.clone(), &app.namespace);
        let start = Instant::now();
        loop {
            tokio::time::sleep(POLL).await;
            let now = api.get(&app.name).await?;
            let done = now.operation.is_none()
                && operation_of(&now.status).is_some_and(|o| finished(&o.phase));
            if done {
                return Ok(now);
            }
            if start.elapsed() > WAIT_LIMIT {
                return Err(Error::Argo(format!(
                    "{} is still syncing after {} minutes",
                    app.name,
                    WAIT_LIMIT.as_secs() / 60
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(v: Value) -> Application {
        serde_json::from_value(v).unwrap()
    }

    fn root() -> Application {
        app(json!({
            "metadata": { "name": "root", "namespace": "argocd", "resourceVersion": "7" },
            "spec": {
                "project": "platform",
                "source": { "repoURL": "https://git.example/apps.git", "path": "apps", "targetRevision": "main" },
                "destination": { "server": "https://kubernetes.default.svc", "namespace": "argocd" },
                "syncPolicy": {
                    "automated": { "prune": true },
                    "syncOptions": ["CreateNamespace=true"],
                    "retry": { "limit": 2 }
                }
            },
            "status": {
                "sync": { "status": "OutOfSync", "revision": "abc123" },
                "health": { "status": "Healthy" },
                "resources": [
                    { "group": "argoproj.io", "kind": "Application", "name": "web", "namespace": "argocd", "status": "Synced" },
                    { "group": "argoproj.io", "kind": "Application", "name": "db", "status": "OutOfSync" },
                    { "kind": "ConfigMap", "name": "x", "namespace": "argocd", "status": "Synced" }
                ],
                "operationState": {
                    "phase": "Succeeded", "message": "ok", "startedAt": "2026-11-27T01:00:00Z",
                    "operation": { "initiatedBy": { "automated": true } }
                }
            }
        }))
    }

    #[test]
    fn summarises_an_app_of_apps() {
        let s = AppSummary::from(root());
        assert_eq!(
            (s.sync.as_str(), s.health.as_str()),
            ("OutOfSync", "Healthy")
        );
        assert_eq!(s.project, "platform");
        assert_eq!(s.destination, "argocd @ https://kubernetes.default.svc");
        assert!(s.auto_sync && s.prune && !s.self_heal);
        assert_eq!((s.resources, s.out_of_sync), (3, 1));
        assert_eq!(s.revision.as_deref(), Some("abc123"));
        assert!(!s.pending);
        let op = s.operation.unwrap();
        assert!(op.automated);
        assert_eq!(op.phase, "Succeeded");
        // A child without a namespace lives beside its parent.
        assert_eq!(
            s.children,
            vec![
                AppRef {
                    namespace: "argocd".into(),
                    name: "web".into()
                },
                AppRef {
                    namespace: "argocd".into(),
                    name: "db".into()
                },
            ]
        );
    }

    #[test]
    fn a_requested_or_running_sync_is_pending() {
        let mut a = root();
        a.operation = Some(json!({ "sync": {} }));
        assert!(AppSummary::from(a).pending);
        let mut b = root();
        b.status["operationState"]["phase"] = json!("Running");
        assert!(AppSummary::from(b).pending);
    }

    #[test]
    fn multi_source_and_disabled_automation() {
        let s = AppSummary::from(app(json!({
            "metadata": { "name": "m", "namespace": "argocd" },
            "spec": {
                "sources": [{ "repoURL": "https://charts", "chart": "nginx", "targetRevision": "1.2.3" }, { "repoURL": "https://git" }],
                "destination": { "name": "prod" },
                "syncPolicy": { "automated": { "enabled": false } }
            }
        })));
        assert_eq!(s.sources, 2);
        assert_eq!(s.path.as_deref(), Some("nginx"));
        assert_eq!(s.destination, "prod");
        assert!(!s.auto_sync);
        assert_eq!((s.sync.as_str(), s.health.as_str()), ("Unknown", "Unknown"));
        assert!(s.operation.is_none() && !s.pending);
    }

    #[test]
    fn operation_carries_the_apps_options() {
        let options = SyncOptions {
            prune: true,
            dry_run: false,
            children: true,
        };
        let op = sync_operation(&root(), &options);
        assert_eq!(op["initiatedBy"]["username"], "winter");
        assert_eq!(op["sync"]["prune"], true);
        assert_eq!(op["sync"]["dryRun"], false);
        assert_eq!(op["sync"]["syncStrategy"], json!({ "hook": {} }));
        assert_eq!(op["sync"]["syncOptions"], json!(["CreateNamespace=true"]));
        assert_eq!(op["retry"], json!({ "limit": 2 }));
        // No revision: the controller syncs to the app's target revision.
        assert!(op["sync"].get("revision").is_none());
    }
}
