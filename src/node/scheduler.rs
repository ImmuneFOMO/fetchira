use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[derive(Default)]
pub(crate) struct Activity(Mutex<(usize, Option<Instant>)>);
pub(crate) struct Lease(Arc<Activity>);
impl Activity {
    pub(crate) fn enter(self: &Arc<Self>) -> Lease {
        let mut state = self.0.lock().unwrap();
        state.0 += 1;
        state.1 = Some(Instant::now());
        Lease(self.clone())
    }
    pub(crate) fn status(&self) -> Status {
        let state = self.0.lock().unwrap();
        Status {
            busy: state.0 != 0,
            idle_seconds: state.1.map(|t| t.elapsed().as_secs()).unwrap_or(0),
        }
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.0 .0.lock().unwrap();
        state.0 -= 1;
        state.1 = Some(Instant::now());
    }
}
pub(crate) fn hold(response: Response, lease: Lease) -> Response {
    let (parts, body) = response.into_parts();
    let stream = futures_util::stream::unfold(
        (body.into_data_stream(), lease),
        |(mut body, lease)| async move { body.next().await.map(|chunk| (chunk, (body, lease))) },
    );
    Response::from_parts(parts, Body::from_stream(stream))
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Status {
    pub busy: bool,
    pub idle_seconds: u64,
}
struct Tenant {
    gate: tokio::sync::Mutex<()>,
    stopping: AtomicBool,
    reconciled: AtomicBool,
    export: AtomicBool,
    queue: Arc<tokio::sync::Semaphore>,
    activity: Arc<Activity>,
    last: Mutex<Instant>,
}
pub(crate) struct Scheduler {
    root: PathBuf,
    control: PathBuf,
    tenants: Mutex<HashMap<String, Arc<Tenant>>>,
    idle: Duration,
    timeout: Duration,
    eviction: tokio::sync::Mutex<()>,
}
impl Scheduler {
    pub(crate) fn load(root: PathBuf) -> anyhow::Result<Arc<Self>> {
        let control = std::env::var("FETCHIRA_SUPERVISOR_SOCKET")?.into();
        let minutes = std::env::var("FETCHIRA_IDLE_MINUTES")
            .unwrap_or_else(|_| "10".into())
            .parse::<u64>()?;
        anyhow::ensure!(
            (5..=15).contains(&minutes),
            "idle timeout must be 5–15 minutes"
        );
        let scheduler = Arc::new(Self {
            root,
            control,
            tenants: Default::default(),
            idle: Duration::from_secs(minutes * 60),
            timeout: Duration::from_secs(10),
            eviction: Default::default(),
        });
        for entry in std::fs::read_dir(&scheduler.root)? {
            let entry = entry?;
            let id = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type()?.is_dir() && crate::gateway::proxy::valid_tenant(&id) {
                scheduler.tenant(&id);
            }
        }
        let weak = Arc::downgrade(&scheduler);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let Some(scheduler) = weak.upgrade() else {
                    break;
                };
                scheduler.sweep().await;
            }
        });
        Ok(scheduler)
    }
    fn tenant(&self, id: &str) -> Arc<Tenant> {
        self.tenants
            .lock()
            .unwrap()
            .entry(id.into())
            .or_insert_with(|| {
                Arc::new(Tenant {
                    gate: Default::default(),
                    stopping: Default::default(),
                    reconciled: Default::default(),
                    export: Default::default(),
                    queue: Arc::new(tokio::sync::Semaphore::new(4)),
                    activity: Default::default(),
                    last: Mutex::new(Instant::now()),
                })
            })
            .clone()
    }
    async fn control(&self, op: &str, id: &str) -> anyhow::Result<String> {
        tokio::time::timeout(self.timeout, async {
            let mut stream = tokio::net::UnixStream::connect(&self.control).await?;
            stream.write_all(format!("{op} {id}\n").as_bytes()).await?;
            let mut reply = String::new();
            use tokio::io::AsyncReadExt;
            BufReader::new(stream)
                .take(128)
                .read_line(&mut reply)
                .await?;
            anyhow::ensure!(reply.ends_with('\n'), "incomplete control reply");
            Ok(reply.trim().into())
        })
        .await?
    }
    async fn stop(&self, id: &str, tenant: &Tenant) -> bool {
        tenant.stopping.store(true, Ordering::SeqCst);
        tenant.reconciled.store(false, Ordering::SeqCst);
        let stopped = self
            .control("stop", id)
            .await
            .is_ok_and(|reply| reply == "stopped");
        if stopped {
            tenant.stopping.store(false, Ordering::SeqCst);
        }
        stopped
    }
    async fn health(&self, id: &str) -> bool {
        let stream =
            match tokio::net::UnixStream::connect(self.root.join(id).join("worker.sock")).await {
                Ok(s) => s,
                Err(_) => return false,
            };
        let Ok((mut sender, connection)) =
            hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream)).await
        else {
            return false;
        };
        let task = tokio::spawn(async move {
            let _ = connection.await;
        });
        let result = sender
            .send_request(
                Request::builder()
                    .uri("/healthz")
                    .header("host", "worker")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .is_ok_and(|r| r.status().is_success());
        task.abort();
        result
    }
    pub(crate) async fn ready(&self, id: &str) -> anyhow::Result<Lease> {
        self.ready_mode(id, false).await
    }
    pub(crate) async fn ready_mode(&self, id: &str, export: bool) -> anyhow::Result<Lease> {
        anyhow::ensure!(crate::gateway::proxy::valid_tenant(id), "invalid tenant");
        let tenant = self.tenant(id);
        let _queue = tenant.queue.clone().try_acquire_owned()?;
        tokio::time::timeout(self.timeout, async {
            let _gate = tenant.gate.lock().await;
            if !tenant.reconciled.load(Ordering::SeqCst)
                || tenant.stopping.load(Ordering::SeqCst)
                || tenant.export.load(Ordering::SeqCst) != export
                || !self.health(id).await
            {
                tenant.reconciled.store(false, Ordering::SeqCst);
                let command = if export { "start-export" } else { "start" };
                let mut reply = self.control(command, id).await?;
                if reply == "capacity" {
                    let _eviction = self.eviction.lock().await;
                    if self.evict(id).await {
                        reply = self.control(command, id).await?;
                    }
                }
                anyhow::ensure!(reply == "running", "worker unavailable");
                tenant.stopping.store(false, Ordering::SeqCst);
                while !self.health(id).await {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            tenant.export.store(export, Ordering::SeqCst);
            tenant.reconciled.store(true, Ordering::SeqCst);
            *tenant.last.lock().unwrap() = Instant::now();
            Ok(tenant.activity.enter())
        })
        .await?
    }
    fn candidates(&self) -> Vec<(String, Arc<Tenant>)> {
        let mut tenants: Vec<_> = self
            .tenants
            .lock()
            .unwrap()
            .iter()
            .map(|(id, t)| (id.clone(), t.clone()))
            .collect();
        tenants.sort_by_key(|(_, t)| *t.last.lock().unwrap());
        tenants
    }
    async fn idle(&self, id: &str) -> Option<Status> {
        let response = crate::gateway::proxy::status(&self.root, id).await.ok()?;
        Some(response)
    }
    async fn evict(&self, except: &str) -> bool {
        for (id, tenant) in self.candidates() {
            if id == except {
                continue;
            }
            let Ok(_gate) = tenant.gate.try_lock() else {
                continue;
            };
            if !tenant.activity.status().busy
                && tokio::time::timeout(Duration::from_secs(2), self.idle(&id))
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|s| !s.busy)
                && self.stop(&id, &tenant).await
            {
                return true;
            }
        }
        false
    }
    async fn sweep(&self) {
        self.tenants
            .lock()
            .unwrap()
            .retain(|id, _| self.root.join(id).try_exists().unwrap_or(true));
        for (id, tenant) in self.candidates() {
            let Ok(_gate) = tenant.gate.try_lock() else {
                continue;
            };
            let elapsed = tenant.last.lock().unwrap().elapsed();
            if elapsed < self.idle {
                continue;
            }
            let status = tokio::time::timeout(Duration::from_secs(2), self.idle(&id))
                .await
                .ok()
                .flatten();
            if should_stop(
                elapsed,
                self.idle,
                tenant.activity.status().busy,
                status.as_ref(),
            ) {
                let _ =
                    tokio::time::timeout(Duration::from_secs(15), self.stop(&id, &tenant)).await;
            }
        }
    }
}
fn should_stop(elapsed: Duration, timeout: Duration, busy: bool, status: Option<&Status>) -> bool {
    elapsed >= timeout + Duration::from_secs(3600)
        || (!busy
            && elapsed >= timeout
            && status.is_some_and(|s| !s.busy && s.idle_seconds >= timeout.as_secs()))
}
pub(crate) fn unavailable() -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, [("retry-after", "1")]).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn scheduler(root: PathBuf, timeout: Duration) -> Arc<Scheduler> {
        Arc::new(Scheduler {
            control: root.join("control"),
            root,
            tenants: Default::default(),
            idle: Duration::from_secs(300),
            timeout,
            eviction: Default::default(),
        })
    }
    #[tokio::test]
    async fn eviction_status_has_a_deadline() {
        let root = PathBuf::from(format!("/tmp/sched-evict-{}", rand::random::<u64>()));
        std::fs::create_dir_all(root.join("tenant")).unwrap();
        let listener = tokio::net::UnixListener::bind(root.join("tenant/worker.sock")).unwrap();
        let worker = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let s = scheduler(root.clone(), Duration::from_secs(10));
        s.tenant("tenant");
        assert!(
            !tokio::time::timeout(Duration::from_secs(3), s.evict("other"))
                .await
                .unwrap()
        );
        worker.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn sweep_forgets_deleted_tenants() {
        let root = std::env::temp_dir().join(format!("scheduler-delete-{}", rand::random::<u64>()));
        std::fs::create_dir_all(root.join("present")).unwrap();
        let s = scheduler(root.clone(), Duration::from_millis(100));
        s.tenant("deleted");
        s.tenant("present");
        s.sweep().await;
        let ids: Vec<_> = s.candidates().into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, ["present"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn single_flight_and_queue_bound() {
        let root = PathBuf::from(format!("/tmp/sched-{}", rand::random::<u64>()));
        std::fs::create_dir_all(root.join("tenant")).unwrap();
        let s = scheduler(root.clone(), Duration::from_secs(2));
        let listener = tokio::net::UnixListener::bind(&s.control).unwrap();
        let starts = Arc::new(AtomicUsize::new(0));
        let count = starts.clone();
        let worker_path = root.join("tenant/worker.sock");
        let (release, wait) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut command = String::new();
            BufReader::new(&mut stream)
                .read_line(&mut command)
                .await
                .unwrap();
            assert_eq!(command, "start tenant\n");
            count.fetch_add(1, Ordering::SeqCst);
            wait.await.unwrap();
            let worker = tokio::net::UnixListener::bind(worker_path).unwrap();
            stream.write_all(b"running\n").await.unwrap();
            loop {
                let (stream, _) = worker.accept().await.unwrap();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(|_| async {
                        Ok::<_, std::convert::Infallible>(Response::new(Body::empty()))
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        let mut requests = Vec::new();
        for _ in 0..4 {
            let s = s.clone();
            requests.push(tokio::spawn(async move { s.ready("tenant").await }));
        }
        while starts.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        assert!(s.ready("tenant").await.is_err());
        release.send(()).unwrap();
        for request in requests {
            assert!(request.await.unwrap().is_ok());
        }
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        worker.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
    async fn worker(root: &std::path::Path, id: &str, busy: bool) -> tokio::task::JoinHandle<()> {
        std::fs::create_dir_all(root.join(id)).unwrap();
        let listener = tokio::net::UnixListener::bind(root.join(id).join("worker.sock")).unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(
                        move |req: Request<hyper::body::Incoming>| async move {
                            let body = if req.uri().path() == "/internal/status" {
                                serde_json::to_vec(&Status {
                                    busy,
                                    idle_seconds: 600,
                                })
                                .unwrap()
                            } else {
                                Vec::new()
                            };
                            Ok::<_, std::convert::Infallible>(Response::new(Body::from(body)))
                        },
                    );
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                        .await;
                });
            }
        })
    }
    #[tokio::test]
    async fn export_mode_switches_even_with_a_healthy_socket() {
        let root = PathBuf::from(format!("/tmp/sched-{}", rand::random::<u64>()));
        std::fs::create_dir(&root).unwrap();
        let s = scheduler(root.clone(), Duration::from_secs(2));
        let task = worker(&root, "tenant", false).await;
        let listener = tokio::net::UnixListener::bind(&s.control).unwrap();
        let supervisor = tokio::spawn(async move {
            for expected in ["start-export tenant", "start tenant"] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut command = String::new();
                BufReader::new(&mut stream)
                    .read_line(&mut command)
                    .await
                    .unwrap();
                assert_eq!(command.trim(), expected);
                stream.write_all(b"running\n").await.unwrap();
            }
        });
        drop(s.ready_mode("tenant", true).await.unwrap());
        drop(s.ready("tenant").await.unwrap());
        supervisor.await.unwrap();
        task.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn capacity_evicts_lru_idle_tenant() {
        let root = PathBuf::from(format!("/tmp/sched-{}", rand::random::<u64>()));
        std::fs::create_dir(&root).unwrap();
        let s = scheduler(root.clone(), Duration::from_secs(2));
        let now = Instant::now();
        for (index, id) in ["busy", "old", "new"].into_iter().enumerate() {
            *s.tenant(id).last.lock().unwrap() = now - Duration::from_secs(3 - index as u64);
        }
        let busy = worker(&root, "busy", true).await;
        let old = worker(&root, "old", false).await;
        let new = worker(&root, "new", false).await;
        let control = tokio::net::UnixListener::bind(&s.control).unwrap();
        let path = root.clone();
        let supervisor = tokio::spawn(async move {
            let mut target = None;
            for (expected, reply) in [
                ("start target", "capacity"),
                ("stop old", "stopped"),
                ("start target", "running"),
            ] {
                let (mut stream, _) = control.accept().await.unwrap();
                let mut command = String::new();
                BufReader::new(&mut stream)
                    .read_line(&mut command)
                    .await
                    .unwrap();
                assert_eq!(command.trim(), expected);
                if reply == "running" {
                    target = Some(worker(&path, "target", false).await);
                }
                stream
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
            vec![target.unwrap()]
        });
        assert!(s.ready("target").await.is_ok());
        let target = supervisor.await.unwrap().pop().unwrap();
        for task in [busy, old, new, target] {
            task.abort();
        }
        std::fs::remove_dir_all(root).unwrap();
    }
    #[tokio::test]
    async fn externally_stopped_tenant_retries_fenced_wake() {
        let root = PathBuf::from(format!("/tmp/sched-{}", rand::random::<u64>()));
        std::fs::create_dir(&root).unwrap();
        let s = scheduler(root.clone(), Duration::from_secs(2));
        let tenant = s.tenant("tenant");
        tenant.reconciled.store(true, Ordering::SeqCst);
        let dead = worker(&root, "tenant", false).await;
        dead.abort();
        let _ = dead.await;
        let listener = tokio::net::UnixListener::bind(&s.control).unwrap();
        let path = root.clone();
        let supervisor = tokio::spawn(async move {
            let mut task = None;
            for reply in ["error", "running"] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut command = String::new();
                BufReader::new(&mut stream)
                    .read_line(&mut command)
                    .await
                    .unwrap();
                assert_eq!(command, "start tenant\n");
                if reply == "running" {
                    std::fs::remove_file(path.join("tenant/worker.sock")).unwrap();
                    task = Some(worker(&path, "tenant", false).await);
                }
                stream
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
            vec![task.unwrap()]
        });
        assert!(s.ready("tenant").await.is_err());
        assert!(!tenant.activity.status().busy);
        assert!(!tenant.reconciled.load(Ordering::SeqCst));
        assert!(!tenant.stopping.load(Ordering::SeqCst));
        assert_eq!(unavailable().status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(s.ready("tenant").await.is_ok());
        supervisor.await.unwrap().pop().unwrap().abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn timeout_is_retryable() {
        let root = PathBuf::from(format!("/tmp/sched-{}", rand::random::<u64>()));
        std::fs::create_dir(&root).unwrap();
        let s = scheduler(root.clone(), Duration::from_millis(30));
        let listener = tokio::net::UnixListener::bind(&s.control).unwrap();
        let task = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        assert!(s.ready("tenant").await.is_err());
        let response = unavailable();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["retry-after"], "1");
        task.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
    #[tokio::test]
    async fn cancelled_stop_reconciles_before_lease_after_restart() {
        for restart in [false, true] {
            let root = PathBuf::from(format!("/tmp/sched-{}", rand::random::<u64>()));
            std::fs::create_dir(&root).unwrap();
            let s = scheduler(root.clone(), Duration::from_secs(2));
            let tenant = s.tenant("tenant");
            let worker = worker(&root, "tenant", false).await;
            let listener = tokio::net::UnixListener::bind(&s.control).unwrap();
            let (sent, received) = tokio::sync::oneshot::channel();
            let (queued, waiting) = tokio::sync::oneshot::channel();
            let (ack, wait) = tokio::sync::oneshot::channel();
            let supervisor = tokio::spawn(async move {
                let (mut stop, _) = listener.accept().await.unwrap();
                let mut command = String::new();
                BufReader::new(&mut stop)
                    .read_line(&mut command)
                    .await
                    .unwrap();
                assert_eq!(command, "stop tenant\n");
                sent.send(()).unwrap();
                let (mut start, _) = listener.accept().await.unwrap();
                command.clear();
                BufReader::new(&mut start)
                    .read_line(&mut command)
                    .await
                    .unwrap();
                assert_eq!(command, "start tenant\n");
                queued.send(()).unwrap();
                wait.await.unwrap();
                let _ = stop.write_all(b"stopped\n").await;
                start.write_all(b"running\n").await.unwrap();
            });
            let current = s.clone();
            let target = tenant.clone();
            let stop = tokio::spawn(async move {
                let _gate = target.gate.lock().await;
                current.stop("tenant", &target).await
            });
            received.await.unwrap();
            stop.abort();
            let _ = stop.await;
            assert!(tenant.stopping.load(Ordering::SeqCst));
            let s = if restart {
                scheduler(root.clone(), Duration::from_secs(2))
            } else {
                s
            };
            let request = tokio::spawn(async move { s.ready("tenant").await });
            waiting.await.unwrap();
            assert!(!request.is_finished());
            ack.send(()).unwrap();
            assert!(request.await.unwrap().is_ok());
            supervisor.await.unwrap();
            worker.abort();
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn never_started_tenant_wakes_after_hard_stop() {
        let root = PathBuf::from(format!("/tmp/sched-{}", rand::random::<u64>()));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join("tenant")).unwrap();
        let s = scheduler(root.clone(), Duration::from_secs(2));
        let tenant = s.tenant("tenant");
        *tenant.last.lock().unwrap() = Instant::now() - s.idle - Duration::from_secs(3600);
        let listener = tokio::net::UnixListener::bind(&s.control).unwrap();
        let path = root.clone();
        let supervisor = tokio::spawn(async move {
            let mut worker_task = None;
            for (expected, reply) in [("stop tenant", "stopped"), ("start tenant", "running")] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut command = String::new();
                BufReader::new(&mut stream)
                    .read_line(&mut command)
                    .await
                    .unwrap();
                assert_eq!(command.trim(), expected);
                if reply == "running" {
                    worker_task = Some(worker(&path, "tenant", false).await);
                }
                stream
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
            vec![worker_task.unwrap()]
        });
        s.sweep().await;
        assert!(!tenant.stopping.load(Ordering::SeqCst));
        assert!(s.ready("tenant").await.is_ok());
        supervisor.await.unwrap().pop().unwrap().abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn unanswered_stop_has_a_deadline() {
        let root = PathBuf::from(format!("/tmp/sched-{}", rand::random::<u64>()));
        std::fs::create_dir(&root).unwrap();
        let s = scheduler(root.clone(), Duration::from_millis(30));
        let listener = tokio::net::UnixListener::bind(&s.control).unwrap();
        let task = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let tenant = s.tenant("tenant");
        assert!(!s.stop("tenant", &tenant).await);
        assert!(tenant.stopping.load(Ordering::SeqCst));
        task.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn idle_and_hard_bound() {
        let timeout = Duration::from_secs(300);
        let idle = Status {
            busy: false,
            idle_seconds: 300,
        };
        let busy = Status {
            busy: true,
            idle_seconds: 600,
        };
        assert!(!should_stop(
            timeout - Duration::from_secs(1),
            timeout,
            false,
            Some(&idle)
        ));
        assert!(should_stop(timeout, timeout, false, Some(&idle)));
        assert!(!should_stop(timeout, timeout, true, Some(&idle)));
        assert!(!should_stop(timeout, timeout, false, Some(&busy)));
        assert!(!should_stop(timeout, timeout, false, None));
        assert!(should_stop(
            timeout + Duration::from_secs(3600),
            timeout,
            true,
            Some(&busy)
        ));
        assert!(should_stop(
            timeout + Duration::from_secs(3600),
            timeout,
            true,
            None
        ));
        let activity = Arc::new(Activity::default());
        let lease = activity.enter();
        assert!(activity.status().busy);
        drop(lease);
        assert!(!activity.status().busy);
    }
    #[tokio::test]
    async fn revocation_does_not_contact_supervisor() {
        let root = PathBuf::from(format!("/tmp/sched-{}", rand::random::<u64>()));
        std::fs::create_dir(&root).unwrap();
        let control = tokio::net::UnixListener::bind(root.join("control")).unwrap();
        crate::gateway::proxy::revoke(&root, "tenant", "subject", 1)
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), control.accept())
                .await
                .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
