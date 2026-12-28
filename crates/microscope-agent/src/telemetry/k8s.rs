//! Kubernetes API watchers using `kube` + `k8s-openapi`:
//! - `DaemonSet` node-scoped `Pod` watch (`fieldSelector=spec.nodeName=<node>`):
//!   container restart events, `prometheus.io/*` pod scrape discovery, and UDP `PodIpMap`.
//! - Cluster Deployment (`microscope agent run --cluster`):
//!   core `v1/Event`, `events.k8s.io/v1/Event`, and `v1/Node` watch with persisted
//!   `resourceVersion`.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write as _,
    net::IpAddr,
    path::Path,
    sync::Arc,
};

use k8s_openapi::api::{
    core::v1::{Event as CoreEvent, Node, Pod},
    events::v1::Event as EventsV1Event,
};
use kube::{Api, Client, runtime::watcher};
use tokio::sync::{mpsc, watch};
use tonic::codegen::tokio_stream::{Stream, StreamExt as _};

use super::{
    normalizer::{RawLog, RawSenderContext, TelemetryEvent, TelemetryStats, unix_now_ns},
    prometheus::{DynamicScrapeTargets, ScrapeTarget},
    statsd::{PodIdentity, PodIpMap},
};

/// State tracker across pod watch updates so restarts emit `container_restart`
/// events on transitions rather than spamming unchanged pods.
#[derive(Debug, Default)]
pub struct NodePodState {
    /// `(namespace, pod, container) -> (restart_count, last_reason)`
    seen_restarts: BTreeMap<(String, String, String), (i32, String)>,
    /// `(namespace, pod) -> Pod` cache for rebuilding `PodIpMap` and `DynamicScrapeTargets`.
    pods: BTreeMap<(String, String), PodSnapshot>,
}

#[derive(Clone, Debug)]
struct PodSnapshot {
    pod_ip: Option<IpAddr>,
    identity: PodIdentity,
    scrape_target: Option<ScrapeTarget>,
}

impl NodePodState {
    /// Applies a `Pod` create/update, returning any `container_restart` events
    /// and updating `pod_ips` and `dynamic_scrapes`.
    #[expect(
        clippy::too_many_lines,
        reason = "reconciles pod identity, annotations, restarts, and scrape targets together"
    )]
    pub fn apply_pod(
        &mut self,
        pod: &Pod,
        default_project: Option<&str>,
        pod_ips: &PodIpMap,
        dynamic_scrapes: &DynamicScrapeTargets,
    ) -> Vec<TelemetryEvent> {
        let meta = &pod.metadata;
        let namespace = meta.namespace.clone().unwrap_or_default();
        let pod_name = meta.name.clone().unwrap_or_default();
        if pod_name.is_empty() {
            return Vec::new();
        }
        let annotations = meta.annotations.as_ref();
        let explicit_project = annotations
            .and_then(|a| {
                a.get("microscope.dev/project")
                    .or_else(|| a.get("microscope.project"))
            })
            .cloned();
        let service_ann = annotations
            .and_then(|a| {
                a.get("microscope.dev/service")
                    .or_else(|| a.get("microscope.service"))
            })
            .cloned();
        let first_container = pod
            .spec
            .as_ref()
            .and_then(|s| s.containers.first())
            .map(|c| c.name.clone())
            .unwrap_or_default();

        let pod_ip = pod
            .status
            .as_ref()
            .and_then(|s| s.pod_ip.as_deref())
            .and_then(|ip| ip.parse::<IpAddr>().ok());

        let scrape_target = extract_prometheus_scrape_target(
            pod,
            &namespace,
            &pod_name,
            &first_container,
            explicit_project.as_deref().or(default_project),
            service_ann.as_deref(),
        );

        let identity = PodIdentity {
            namespace: namespace.clone(),
            pod: pod_name.clone(),
            container: first_container.clone(),
            service: service_ann.clone().unwrap_or(first_container),
            project: explicit_project.clone(),
        };

        self.pods.insert(
            (namespace.clone(), pod_name.clone()),
            PodSnapshot {
                pod_ip,
                identity,
                scrape_target,
            },
        );
        self.sync_shared_maps(pod_ips, dynamic_scrapes);

        // Inspect container statuses for restart transitions or CrashLoop/ImagePull reasons.
        let mut events = Vec::new();
        let now_ns = unix_now_ns();
        let statuses = pod
            .status
            .as_ref()
            .and_then(|s| s.container_statuses.as_deref())
            .unwrap_or(&[]);
        for cs in statuses {
            let reason = cs
                .last_state
                .as_ref()
                .and_then(|ls| ls.terminated.as_ref())
                .and_then(|t| t.reason.clone())
                .or_else(|| {
                    cs.state
                        .as_ref()
                        .and_then(|s| s.waiting.as_ref())
                        .and_then(|w| w.reason.clone())
                })
                .or_else(|| {
                    cs.state
                        .as_ref()
                        .and_then(|s| s.terminated.as_ref())
                        .and_then(|t| t.reason.clone())
                })
                .unwrap_or_default();
            let interesting = cs.restart_count > 0
                || matches!(
                    reason.as_str(),
                    "OOMKilled"
                        | "CrashLoopBackOff"
                        | "ImagePullBackOff"
                        | "ErrImagePull"
                        | "Error"
                );
            if !interesting {
                continue;
            }
            let key = (namespace.clone(), pod_name.clone(), cs.name.clone());
            let prev = self.seen_restarts.get(&key);
            let changed = prev.is_none_or(|(cnt, prev_r)| {
                cs.restart_count > *cnt || (!reason.is_empty() && *prev_r != reason)
            });
            if changed {
                self.seen_restarts
                    .insert(key, (cs.restart_count, reason.clone()));
                let mut attrs = BTreeMap::new();
                attrs.insert("reason".to_owned(), reason.clone());
                attrs.insert("restart_count".to_owned(), cs.restart_count.to_string());
                if let Some(code) = cs
                    .last_state
                    .as_ref()
                    .and_then(|ls| ls.terminated.as_ref())
                    .map(|t| t.exit_code)
                {
                    attrs.insert("exit_code".to_owned(), code.to_string());
                }
                let mut resource = BTreeMap::new();
                resource.insert("k8s.pod.name".to_owned(), pod_name.clone());
                resource.insert("k8s.namespace.name".to_owned(), namespace.clone());
                resource.insert("k8s.container.name".to_owned(), cs.name.clone());
                let body = format!(
                    "container {}/{}/{} restart_count={} reason={}",
                    namespace, pod_name, cs.name, cs.restart_count, reason
                );
                events.push(TelemetryEvent::Log(RawLog {
                    ts_ns: now_ns,
                    observed_ts_ns: now_ns,
                    trace_id: [0; 16],
                    span_id: 0,
                    severity: if reason == "OOMKilled" { 21 } else { 17 },
                    severity_text: if reason == "OOMKilled" {
                        "FATAL"
                    } else {
                        "ERROR"
                    }
                    .to_owned(),
                    event: "container_restart".to_owned(),
                    body,
                    scope: "k8s_pod_watch".to_owned(),
                    attrs,
                    sender: RawSenderContext {
                        project: explicit_project
                            .clone()
                            .or_else(|| default_project.map(str::to_owned)),
                        service: service_ann.clone().unwrap_or_else(|| cs.name.clone()),
                        container: cs.name.clone(),
                        namespace: namespace.clone(),
                        resource,
                        ..RawSenderContext::default()
                    },
                }));
            }
        }
        events
    }

    pub fn remove_pod(
        &mut self,
        pod: &Pod,
        pod_ips: &PodIpMap,
        dynamic_scrapes: &DynamicScrapeTargets,
    ) {
        let namespace = pod.metadata.namespace.clone().unwrap_or_default();
        let pod_name = pod.metadata.name.clone().unwrap_or_default();
        self.pods.remove(&(namespace, pod_name));
        self.sync_shared_maps(pod_ips, dynamic_scrapes);
    }

    fn sync_shared_maps(&self, pod_ips: &PodIpMap, dynamic_scrapes: &DynamicScrapeTargets) {
        if let Ok(mut ip_map) = pod_ips.write() {
            ip_map.clear();
            for snap in self.pods.values() {
                if let Some(ip) = snap.pod_ip {
                    ip_map.insert(ip, snap.identity.clone());
                }
            }
        }
        if let Ok(mut scrapes) = dynamic_scrapes.write() {
            scrapes.clear();
            for snap in self.pods.values() {
                if let Some(tgt) = &snap.scrape_target {
                    scrapes.push(tgt.clone());
                }
            }
        }
    }
}

fn extract_prometheus_scrape_target(
    pod: &Pod,
    namespace: &str,
    pod_name: &str,
    container: &str,
    project: Option<&str>,
    service: Option<&str>,
) -> Option<ScrapeTarget> {
    let anns = pod.metadata.annotations.as_ref()?;
    if anns.get("prometheus.io/scrape").map(String::as_str) != Some("true") {
        return None;
    }
    let pod_ip = pod.status.as_ref()?.pod_ip.as_deref()?;
    let port = anns
        .get("prometheus.io/port")
        .cloned()
        .or_else(|| {
            pod.spec
                .as_ref()?
                .containers
                .first()?
                .ports
                .as_ref()?
                .first()
                .map(|p| p.container_port.to_string())
        })
        .unwrap_or_else(|| "9090".to_owned());
    let path = anns
        .get("prometheus.io/path")
        .map_or("/metrics", String::as_str);
    let scheme = anns
        .get("prometheus.io/scheme")
        .map_or("http", String::as_str);
    let path_clean = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    Some(ScrapeTarget {
        url: format!("{scheme}://{pod_ip}:{port}{path_clean}"),
        job: format!("{namespace}/{container}"),
        project: project.map(str::to_owned),
        service: service
            .map(str::to_owned)
            .or_else(|| Some(container.to_owned())),
        namespace: namespace.to_owned(),
        pod: pod_name.to_owned(),
        container: container.to_owned(),
    })
}

/// Converts a core `v1/Event` into a `TelemetryEvent::Log` (`event = "k8s_event"`).
#[must_use]
pub fn core_event_to_telemetry(
    ev: &CoreEvent,
    node_labels: &BTreeMap<String, BTreeMap<String, String>>,
    default_project: Option<&str>,
) -> TelemetryEvent {
    let now_ns = unix_now_ns();
    let namespace = ev.metadata.namespace.clone().unwrap_or_default();
    let reason = ev.reason.clone().unwrap_or_default();
    let msg = ev.message.clone().unwrap_or_default();
    let kind_type = ev.type_.as_deref().unwrap_or("Normal");
    let obj = &ev.involved_object;
    let pod_name = if obj.kind.as_deref() == Some("Pod") {
        obj.name.clone().unwrap_or_default()
    } else {
        String::new()
    };

    let mut attrs = BTreeMap::new();
    attrs.insert("k8s.event.reason".to_owned(), reason.clone());
    attrs.insert("k8s.event.type".to_owned(), kind_type.to_owned());
    if let Some(k) = &obj.kind {
        attrs.insert("k8s.object.kind".to_owned(), k.clone());
    }
    if let Some(n) = &obj.name {
        attrs.insert("k8s.object.name".to_owned(), n.clone());
    }
    if let Some(src_host) = ev.source.as_ref().and_then(|s| s.host.as_deref()) {
        attrs.insert("k8s.node.name".to_owned(), src_host.to_owned());
        if let Some(lbls) = node_labels.get(src_host) {
            for (lk, lv) in lbls {
                attrs.insert(format!("k8s.node.label.{lk}"), lv.clone());
            }
        }
    }
    let mut resource = BTreeMap::new();
    if !pod_name.is_empty() {
        resource.insert("k8s.pod.name".to_owned(), pod_name);
    }

    let (sev, sev_txt) = if kind_type.eq_ignore_ascii_case("Warning") {
        (13_u8, "WARN")
    } else {
        (9_u8, "INFO")
    };
    TelemetryEvent::Log(RawLog {
        ts_ns: now_ns,
        observed_ts_ns: now_ns,
        trace_id: [0; 16],
        span_id: 0,
        severity: sev,
        severity_text: sev_txt.to_owned(),
        event: "k8s_event".to_owned(),
        body: if msg.is_empty() {
            reason
        } else {
            format!("{reason}: {msg}")
        },
        scope: "k8s_cluster_events".to_owned(),
        attrs,
        sender: RawSenderContext {
            project: default_project.map(str::to_owned),
            service: "kubernetes".to_owned(),
            namespace,
            resource,
            ..RawSenderContext::default()
        },
    })
}

/// Converts an `events.k8s.io/v1/Event` into a `TelemetryEvent::Log` (`event = "k8s_event"`).
#[must_use]
pub fn events_v1_to_telemetry(ev: &EventsV1Event, default_project: Option<&str>) -> TelemetryEvent {
    let now_ns = unix_now_ns();
    let namespace = ev.metadata.namespace.clone().unwrap_or_default();
    let reason = ev.reason.clone().unwrap_or_default();
    let note = ev.note.clone().unwrap_or_default();
    let kind_type = ev.type_.as_deref().unwrap_or("Normal");

    let mut attrs = BTreeMap::new();
    attrs.insert("k8s.event.reason".to_owned(), reason.clone());
    attrs.insert("k8s.event.type".to_owned(), kind_type.to_owned());
    let mut resource = BTreeMap::new();
    if let Some(reg) = &ev.regarding {
        if let Some(k) = &reg.kind {
            attrs.insert("k8s.object.kind".to_owned(), k.clone());
            if k == "Pod"
                && let Some(n) = &reg.name
            {
                resource.insert("k8s.pod.name".to_owned(), n.clone());
            }
        }
        if let Some(n) = &reg.name {
            attrs.insert("k8s.object.name".to_owned(), n.clone());
        }
    }

    let (sev, sev_txt) = if kind_type.eq_ignore_ascii_case("Warning") {
        (13_u8, "WARN")
    } else {
        (9_u8, "INFO")
    };
    TelemetryEvent::Log(RawLog {
        ts_ns: now_ns,
        observed_ts_ns: now_ns,
        trace_id: [0; 16],
        span_id: 0,
        severity: sev,
        severity_text: sev_txt.to_owned(),
        event: "k8s_event".to_owned(),
        body: if note.is_empty() {
            reason
        } else {
            format!("{reason}: {note}")
        },
        scope: "k8s_cluster_events_v1".to_owned(),
        attrs,
        sender: RawSenderContext {
            project: default_project.map(str::to_owned),
            service: "kubernetes".to_owned(),
            namespace,
            resource,
            ..RawSenderContext::default()
        },
    })
}

/// Atomically persists the last seen Kubernetes `resourceVersion`.
pub fn save_resource_version(path: &Path, rv: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    {
        let mut f = File::create(&tmp)?;
        writeln!(f, "{rv}")?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Loads the persisted Kubernetes `resourceVersion` if present.
#[must_use]
pub fn load_resource_version(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Spawns the `DaemonSet` node-scoped `Pod` watch using `fieldSelector=spec.nodeName=<node_name>`.
/// Gracefully disables and records status if RBAC is unavailable.
#[expect(
    clippy::too_many_arguments,
    reason = "passes independent k8s watcher state handles and shutdown channels into spawned task"
)]
pub fn spawn_node_pod_watch(
    client: Client,
    node_name: String,
    default_project: Option<String>,
    pod_ips: PodIpMap,
    dynamic_scrapes: DynamicScrapeTargets,
    tx: mpsc::Sender<TelemetryEvent>,
    stats: Arc<TelemetryStats>,
    mut stop: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let api: Api<Pod> = Api::all(client);
        let wc = watcher::Config::default().fields(&format!("spec.nodeName={node_name}"));
        let stream = watcher::watcher(api, wc);
        tokio::pin!(stream);
        let mut tracker = NodePodState::default();
        stats.set_receiver_status("k8s_pod_watch", format!("watching node {node_name}"));

        loop {
            tokio::select! {
                _ = stop.changed() => {
                    if *stop.borrow() {
                        break;
                    }
                }
                next = stream.next() => {
                    match next {
                        Some(Ok(watcher::Event::Apply(pod) | watcher::Event::InitApply(pod))) => {
                            for ev in tracker.apply_pod(&pod, default_project.as_deref(), &pod_ips, &dynamic_scrapes) {
                                if tx.try_send(ev).is_err() {
                                    stats.record_drop("k8s_pod_watch", "queue_full", 1);
                                }
                            }
                        }
                        Some(Ok(watcher::Event::Delete(pod))) => {
                            tracker.remove_pod(&pod, &pod_ips, &dynamic_scrapes);
                        }
                        Some(Ok(watcher::Event::Init | watcher::Event::InitDone)) => {}
                        Some(Err(err)) => {
                            if is_watcher_forbidden(&err) {
                                stats.set_receiver_status("k8s_pod_watch", "disabled: RBAC forbidden");
                                break;
                            }
                            stats.record_drop("k8s_pod_watch", "watch_error", 1);
                        }
                        None => break,
                    }
                }
            }
        }
    });
}

/// Spawns the node pod watcher or cluster-wide Kubernetes watchers on `rt`
/// when Kubernetes telemetry is enabled.
pub fn start(
    rt: &super::TelemetryRuntime,
    node: &str,
    state_dir: &Path,
    cluster: bool,
    default_project: Option<String>,
) {
    let default_project = rt.effective_project(default_project);
    let node = node.to_owned();
    let rv = state_dir.join("k8s_resource_version");
    let tx = rt.sender();
    let stats = Arc::clone(&rt.stats);
    let stop = rt.stop_receiver();
    let ips = rt.pod_ips();
    let targets = rt.dynamic_scrapes();
    rt.spawn_async(async move {
        // Never use a developer's ambient kubeconfig for automatic node discovery.
        let client = if cluster {
            kube::Client::try_default().await
        } else {
            match kube::Config::incluster() {
                Ok(config) => kube::Client::try_from(config),
                Err(e) => {
                    stats.set_receiver_status("k8s_pod_watch", format!("disabled: {e}"));
                    return;
                }
            }
        };
        match client {
            Ok(client) if cluster => {
                spawn_cluster_watchers(client, default_project, Some(rv), tx, stats, stop);
            }
            Ok(client) => {
                spawn_node_pod_watch(client, node, default_project, ips, targets, tx, stats, stop);
            }
            Err(e) => stats.set_receiver_status(
                if cluster {
                    "k8s_cluster_events"
                } else {
                    "k8s_pod_watch"
                },
                format!("disabled: {e}"),
            ),
        }
    });
}

fn is_kube_forbidden(err: &kube::Error) -> bool {
    matches!(err, kube::Error::Api(resp) if resp.code == 403)
}

fn is_watcher_forbidden(err: &watcher::Error) -> bool {
    match err {
        watcher::Error::InitialListFailed(e)
        | watcher::Error::WatchStartFailed(e)
        | watcher::Error::WatchFailed(e) => is_kube_forbidden(e),
        watcher::Error::WatchError(resp) => resp.code == 403,
        watcher::Error::NoResourceVersion => false,
    }
}

struct ClusterWatchCtx<'a> {
    node_labels: &'a BTreeMap<String, BTreeMap<String, String>>,
    default_project: Option<&'a str>,
    rv_path: Option<&'a Path>,
    tx: &'a mpsc::Sender<TelemetryEvent>,
    stats: &'a TelemetryStats,
}

async fn drive_cluster_event_streams<C, V>(
    core_stream: C,
    v1_stream: V,
    ctx: &ClusterWatchCtx<'_>,
    mut stop: watch::Receiver<bool>,
) where
    C: Stream<Item = Result<watcher::Event<CoreEvent>, watcher::Error>>,
    V: Stream<Item = Result<watcher::Event<EventsV1Event>, watcher::Error>>,
{
    tokio::pin!(core_stream);
    tokio::pin!(v1_stream);
    let mut core_done = false;
    let mut v1_done = false;

    while !core_done || !v1_done {
        tokio::select! {
            _ = stop.changed() => {
                if *stop.borrow() {
                    break;
                }
            }
            next = core_stream.next(), if !core_done => {
                match next {
                    Some(Ok(watcher::Event::Apply(ev) | watcher::Event::InitApply(ev))) => {
                        if let Some(rv) = &ev.metadata.resource_version
                            && let Some(p) = ctx.rv_path
                        {
                            let _ = save_resource_version(p, rv);
                        }
                        let tel = core_event_to_telemetry(&ev, ctx.node_labels, ctx.default_project);
                        if ctx.tx.try_send(tel).is_err() {
                            ctx.stats.record_drop("k8s_cluster_events", "queue_full", 1);
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        if is_watcher_forbidden(&err) {
                            ctx.stats.set_receiver_status("k8s_cluster_events", "disabled: RBAC forbidden");
                            core_done = true;
                        } else {
                            ctx.stats.record_drop("k8s_cluster_events", "watch_error", 1);
                        }
                    }
                    None => {
                        core_done = true;
                    }
                }
            }
            next = v1_stream.next(), if !v1_done => {
                match next {
                    Some(Ok(watcher::Event::Apply(ev) | watcher::Event::InitApply(ev))) => {
                        let tel = events_v1_to_telemetry(&ev, ctx.default_project);
                        if ctx.tx.try_send(tel).is_err() {
                            ctx.stats.record_drop("k8s_cluster_events", "queue_full", 1);
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        if is_watcher_forbidden(&err) {
                            ctx.stats.set_receiver_status(
                                "k8s_cluster_events_v1",
                                "disabled: RBAC forbidden",
                            );
                            v1_done = true;
                        } else {
                            ctx.stats.record_drop("k8s_cluster_events", "watch_error", 1);
                        }
                    }
                    None => {
                        v1_done = true;
                    }
                }
            }
        }
    }
}

/// Spawns the cluster-wide watchers (`v1/Event`, `events.k8s.io/v1/Event`, `v1/Node`)
/// used by `microscope agent run --cluster`.
pub fn spawn_cluster_watchers(
    client: Client,
    default_project: Option<String>,
    rv_path: Option<std::path::PathBuf>,
    tx: mpsc::Sender<TelemetryEvent>,
    stats: Arc<TelemetryStats>,
    stop: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let node_api: Api<Node> = Api::all(client.clone());
        let core_ev_api: Api<CoreEvent> = Api::all(client.clone());
        let v1_ev_api: Api<EventsV1Event> = Api::all(client);

        let mut node_labels: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        if let Ok(nodes) = node_api.list(&kube::api::ListParams::default()).await {
            for n in nodes.items {
                if let Some(name) = n.metadata.name {
                    node_labels.insert(name, n.metadata.labels.unwrap_or_default());
                }
            }
        }

        let core_stream = watcher::watcher(core_ev_api, watcher::Config::default());
        let v1_stream = watcher::watcher(v1_ev_api, watcher::Config::default());
        stats.set_receiver_status("k8s_cluster_events", "watching cluster events");

        let ctx = ClusterWatchCtx {
            node_labels: &node_labels,
            default_project: default_project.as_deref(),
            rv_path: rv_path.as_deref(),
            tx: &tx,
            stats: &stats,
        };
        drive_cluster_event_streams(core_stream, v1_stream, &ctx, stop).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::api::core::v1::{
        Container, ContainerState, ContainerStateTerminated, ContainerStatus, ObjectReference,
        PodSpec, PodStatus,
    };
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

    #[test]
    fn node_pod_watch_emits_oom_restart_extracts_prom_target_and_updates_pod_ip_map() {
        let pod_ips: PodIpMap = Arc::new(std::sync::RwLock::new(BTreeMap::new()));
        let scrapes: DynamicScrapeTargets = Arc::new(std::sync::RwLock::new(Vec::new()));
        let mut state = NodePodState::default();

        let pod = Pod {
            metadata: ObjectMeta {
                name: Some("checkout-0".into()),
                namespace: Some("shop".into()),
                annotations: Some(BTreeMap::from([
                    ("prometheus.io/scrape".into(), "true".into()),
                    ("prometheus.io/port".into(), "9102".into()),
                    ("prometheus.io/path".into(), "/metrics".into()),
                    ("microscope.dev/project".into(), "commerce".into()),
                ])),
                ..ObjectMeta::default()
            },
            spec: Some(PodSpec {
                containers: vec![Container {
                    name: "checkout".into(),
                    ..Container::default()
                }],
                ..PodSpec::default()
            }),
            status: Some(PodStatus {
                pod_ip: Some("10.244.1.15".into()),
                container_statuses: Some(vec![ContainerStatus {
                    name: "checkout".into(),
                    restart_count: 1,
                    last_state: Some(ContainerState {
                        terminated: Some(ContainerStateTerminated {
                            reason: Some("OOMKilled".into()),
                            exit_code: 137,
                            ..ContainerStateTerminated::default()
                        }),
                        ..ContainerState::default()
                    }),
                    ..ContainerStatus::default()
                }]),
                ..PodStatus::default()
            }),
        };

        let events = state.apply_pod(&pod, Some("infra"), &pod_ips, &scrapes);
        assert_eq!(events.len(), 1);
        match &events[0] {
            TelemetryEvent::Log(l) => {
                assert_eq!(l.event, "container_restart");
                assert_eq!(l.severity, 21);
                assert_eq!(l.attrs.get("reason").map(String::as_str), Some("OOMKilled"));
                assert_eq!(l.attrs.get("exit_code").map(String::as_str), Some("137"));
                assert_eq!(l.sender.project.as_deref(), Some("commerce"));
                assert_eq!(
                    l.sender.resource.get("k8s.pod.name").map(String::as_str),
                    Some("checkout-0")
                );
            }
            _ => panic!("expected log"),
        }

        // Duplicate unchanged update does NOT emit a duplicate restart event.
        assert!(
            state
                .apply_pod(&pod, Some("infra"), &pod_ips, &scrapes)
                .is_empty()
        );

        // Pod IP map & Prometheus scrape target were updated!
        let ip: IpAddr = "10.244.1.15".parse().unwrap();
        assert_eq!(pod_ips.read().unwrap().get(&ip).unwrap().pod, "checkout-0");
        assert_eq!(
            scrapes.read().unwrap()[0].url,
            "http://10.244.1.15:9102/metrics"
        );
    }

    #[test]
    fn cluster_event_and_resource_version_checkpoint_work() {
        let ev = CoreEvent {
            metadata: ObjectMeta {
                namespace: Some("shop".into()),
                resource_version: Some("99123".into()),
                ..ObjectMeta::default()
            },
            involved_object: ObjectReference {
                kind: Some("Pod".into()),
                name: Some("checkout-0".into()),
                ..ObjectReference::default()
            },
            reason: Some("OOMKilling".into()),
            message: Some("Memory cgroup out of memory".into()),
            type_: Some("Warning".into()),
            ..CoreEvent::default()
        };
        let tel = core_event_to_telemetry(&ev, &BTreeMap::new(), Some("infra"));
        match tel {
            TelemetryEvent::Log(l) => {
                assert_eq!(l.event, "k8s_event");
                assert_eq!(l.severity, 13);
                assert_eq!(
                    l.attrs.get("k8s.event.reason").map(String::as_str),
                    Some("OOMKilling")
                );
                assert_eq!(
                    l.sender.resource.get("k8s.pod.name").map(String::as_str),
                    Some("checkout-0")
                );
            }
            _ => panic!("expected log"),
        }

        let dir = crate::scratch::Scratch::new();
        let rv_path = dir.path().join("k8s_resource_version");
        save_resource_version(&rv_path, "99123").unwrap();
        assert_eq!(load_resource_version(&rv_path).as_deref(), Some("99123"));
    }

    #[test]
    fn node_pod_watch_gracefully_disables_on_403_rbac_forbidden() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            use axum::{Router, http::StatusCode, routing::get};

            let app = Router::new().route(
                "/api/v1/pods",
                get(|| async {
                    (
                        StatusCode::FORBIDDEN,
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        r#"{"kind":"Status","apiVersion":"v1","status":"Failure","message":"pods is forbidden","reason":"Forbidden","code":403}"#,
                    )
                }),
            );
            let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = ln.local_addr().unwrap();
            let (srv_stop_tx, mut srv_stop_rx) = watch::channel(false);
            tokio::spawn(async move {
                let _ = axum::serve(ln, app)
                    .with_graceful_shutdown(async move {
                        let _ = srv_stop_rx.changed().await;
                    })
                    .await;
            });

            let cfg = kube::Config::new(format!("http://{addr}").parse().unwrap());
            let client = Client::try_from(cfg).unwrap();
            let (tx, _rx) = mpsc::channel(16);
            let stats = Arc::new(TelemetryStats::default());
            let (stop_tx, stop_rx) = watch::channel(false);
            spawn_node_pod_watch(
                client,
                "node-a".into(),
                Some("infra".into()),
                Arc::new(std::sync::RwLock::new(BTreeMap::new())),
                Arc::new(std::sync::RwLock::new(Vec::new())),
                tx,
                Arc::clone(&stats),
                stop_rx,
            );

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let snap = stats.snapshot();
                if snap
                    .receivers
                    .get("k8s_pod_watch")
                    .is_some_and(|s| s.contains("RBAC forbidden"))
                {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "expected k8s_pod_watch to disable on 403, got {:?}",
                    snap.receivers
                );
                tokio::task::yield_now().await;
            }
            let _ = stop_tx.send(true);
            let _ = srv_stop_tx.send(true);
        });
    }

    #[test]
    fn watcher_forbidden_matches_api_status_403_not_arbitrary_message_text() {
        let forbidden = watcher::Error::InitialListFailed(kube::Error::Api(Box::new(
            kube::core::Status::failure("pods is forbidden", "Forbidden").with_code(403),
        )));
        assert!(is_watcher_forbidden(&forbidden));

        let watch_403 = watcher::Error::WatchError(Box::new(
            kube::core::Status::failure("events forbidden", "Forbidden").with_code(403),
        ));
        assert!(is_watcher_forbidden(&watch_403));

        // A 500 error whose message mentions "403" must NOT be misclassified as RBAC forbidden.
        let server_err_mentioning_403 =
            watcher::Error::InitialListFailed(kube::Error::Api(Box::new(
                kube::core::Status::failure(
                    "upstream proxy returned 403 Forbidden",
                    "InternalError",
                )
                .with_code(500),
            )));
        assert!(!is_watcher_forbidden(&server_err_mentioning_403));
    }

    #[test]
    fn cluster_event_streams_exit_cleanly_without_spinning_on_stream_end_or_v1_403() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (tx, mut rx) = mpsc::channel(16);
            let stats = TelemetryStats::default();
            let (_stop_tx, stop_rx) = watch::channel(false);

            let core_stream = tonic::codegen::tokio_stream::empty::<
                Result<watcher::Event<CoreEvent>, watcher::Error>,
            >();
            let v1_ev = EventsV1Event {
                metadata: ObjectMeta {
                    name: Some("ev-1".into()),
                    namespace: Some("default".into()),
                    ..Default::default()
                },
                note: Some("scheduled".into()),
                ..Default::default()
            };
            let v1_403 = watcher::Error::WatchError(Box::new(
                kube::core::Status::failure("forbidden", "Forbidden").with_code(403),
            ));
            let v1_stream = tonic::codegen::tokio_stream::iter(vec![
                Ok(watcher::Event::Apply(v1_ev)),
                Err(v1_403),
            ]);

            let node_labels = BTreeMap::new();
            let ctx = ClusterWatchCtx {
                node_labels: &node_labels,
                default_project: Some("infra"),
                rv_path: None,
                tx: &tx,
                stats: &stats,
            };
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                drive_cluster_event_streams(core_stream, v1_stream, &ctx, stop_rx),
            )
            .await
            .expect("cluster streams must terminate promptly instead of spinning on None");

            assert!(rx.try_recv().is_ok(), "expected v1 event before 403");
            let snap = stats.snapshot();
            assert!(
                snap.receivers
                    .get("k8s_cluster_events_v1")
                    .is_some_and(|s| s.contains("RBAC forbidden")),
                "expected v1 403 status, got {:?}",
                snap.receivers
            );
        });
    }
}
