use super::super::config::{Project as Config, tests::temp};
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::time::{advance, sleep};

struct Fake {
    units: Mutex<BTreeMap<String, Status>>,
    log: Mutex<Vec<String>>,
    fail: Mutex<BTreeSet<String>>,
    busy: Mutex<BTreeSet<String>>,
    unready: Mutex<BTreeSet<String>>,
    starting: AtomicUsize,
    most: AtomicUsize,
}
impl Fake {
    fn new(names: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            units: Mutex::new(
                names
                    .iter()
                    .map(|n| (n.to_string(), Status::Running))
                    .collect(),
            ),
            log: Mutex::default(),
            fail: Mutex::default(),
            busy: Mutex::default(),
            unready: Mutex::default(),
            starting: AtomicUsize::new(0),
            most: AtomicUsize::new(0),
        })
    }
    fn act<'a>(&'a self, verb: &'static str, id: &'a str, to: Status, ms: u64) -> Fut<'a, ()> {
        Box::pin(async move {
            self.log.lock().unwrap().push(format!("{verb} {id}"));
            let n = self.starting.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(n, Ordering::SeqCst);
            sleep(Duration::from_millis(ms)).await;
            self.starting.fetch_sub(1, Ordering::SeqCst);
            ensure!(!self.fail.lock().unwrap().contains(id), "{verb} refused");
            self.units.lock().unwrap().insert(id.into(), to);
            Ok(())
        })
    }
    fn set(&self, id: &str, s: Status) {
        self.units.lock().unwrap().insert(id.into(), s);
    }
    fn get(&self, id: &str) -> Status {
        self.units.lock().unwrap()[id]
    }
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.log.lock().unwrap())
    }
}
impl Runtime for Fake {
    fn observe<'a>(&'a self, _: &'a str) -> Fut<'a, Observed> {
        Box::pin(async {
            Ok(self
                .units
                .lock()
                .unwrap()
                .iter()
                .map(|(n, s)| {
                    (
                        n.clone(),
                        vec![Unit {
                            id: n.clone(),
                            status: *s,
                        }],
                    )
                })
                .collect())
        })
    }
    fn pause<'a>(&'a self, id: &'a str) -> Fut<'a, ()> {
        self.act("pause", id, Status::Paused, 1)
    }
    fn resume<'a>(&'a self, id: &'a str) -> Fut<'a, ()> {
        self.act("resume", id, Status::Running, 1)
    }
    fn stop<'a>(&'a self, id: &'a str) -> Fut<'a, ()> {
        self.act("stop", id, Status::Stopped, 500)
    }
    fn start<'a>(&'a self, id: &'a str) -> Fut<'a, ()> {
        self.act("start", id, Status::Running, 500)
    }
    fn ready<'a>(
        &'a self,
        _: &'a str,
        s: &'a str,
        _: Option<&'a Health>,
        _: bool,
    ) -> Fut<'a, bool> {
        Box::pin(async move { Ok(!self.unready.lock().unwrap().contains(s)) })
    }
    fn busy<'a>(&'a self, _: &'a str, s: &'a str, _: f64) -> Fut<'a, bool> {
        Box::pin(async move { Ok(self.busy.lock().unwrap().contains(s)) })
    }
}
const STACK: &str = r#"{"version":1,"sleep":{"mode":"MODE","idle_seconds":60,"wake_timeout_seconds":10,"max_attempts":2,
"services":{"web":{"depends_on":["api","cache"]},"api":{"sleep":true,"depends_on":["db"]},"cache":{"sleep":true},"db":{"sleep":true}}}}"#;
fn stored(text: &str) -> Stored {
    Stored {
        config: Config::parse(text.as_bytes()).unwrap(),
        sleep_enabled: true,
        hold_until: 0,
    }
}
fn kinds(fake: &Fake) -> BTreeMap<String, Kind> {
    fake.units
        .lock()
        .unwrap()
        .keys()
        .map(|n| {
            (
                n.clone(),
                if n == "web" { Kind::Web } else { Kind::Unknown },
            )
        })
        .collect()
}
fn engine(paths: &Paths, fake: &Arc<Fake>, config: &Stored, boot: &str) -> Arc<Engine> {
    let e = Engine::new(paths.clone(), fake.clone(), boot.into());
    e.sync("demo", config.clone(), &kinds(fake));
    e
}
async fn idle(e: &Arc<Engine>, seconds: u64) {
    for _ in 0..seconds {
        advance(Duration::from_secs(1)).await;
        e.tick(true).await;
    }
}

#[tokio::test(start_paused = true)]
async fn orderly_stop_and_parallel_wake() {
    let t = temp("order");
    let fake = Fake::new(&["web", "api", "cache", "db"]);
    let e = engine(&t.0, &fake, &stored(&STACK.replace("MODE", "stop")), "b");
    idle(&e, 58).await;
    assert!(fake.take().is_empty());
    idle(&e, 5).await;
    let log = fake.take();
    assert_eq!(log[0], "stop web");
    let at = |s: &str| log.iter().position(|l| l == s).unwrap();
    assert!(at("stop api") < at("stop db") && log.len() == 4, "{log:?}");
    // Only the needed services return.
    drop(e.acquire("demo", "api").await.unwrap());
    assert_eq!(fake.take(), ["start db", "start api"]);
    fake.most.store(0, Ordering::SeqCst);
    let begin = Instant::now();
    e.acquire("demo", "web").await.unwrap();
    assert_eq!(fake.take(), ["start cache", "start web"]);
    assert!(begin.elapsed() < Duration::from_millis(1200));
}
#[tokio::test(start_paused = true)]
async fn independent_services_start_together() {
    let t = temp("parallel");
    let fake = Fake::new(&["web", "api", "cache", "db"]);
    let e = engine(&t.0, &fake, &stored(&STACK.replace("MODE", "stop")), "b");
    idle(&e, 65).await;
    fake.take();
    fake.most.store(0, Ordering::SeqCst);
    e.acquire("demo", "web").await.unwrap();
    assert_eq!(fake.most.load(Ordering::SeqCst), 2);
    assert_eq!(fake.take().len(), 4);
}
#[tokio::test(start_paused = true)]
async fn fifty_requests_wake_once() {
    let t = temp("fifty");
    let fake = Fake::new(&["web"]);
    let e = engine(
        &t.0,
        &fake,
        &stored(r#"{"version":1,"sleep":{"mode":"stop","idle_seconds":60}}"#),
        "b",
    );
    idle(&e, 61).await;
    assert_eq!(fake.take(), ["stop web"]);
    let results = join_all((0..50).map(|_| e.acquire("demo", "web"))).await;
    assert!(results.iter().all(|r| r.is_ok()));
    assert_eq!(fake.take(), ["start web"]);
    // Open leases such as WebSockets block sleep for as long as they live.
    idle(&e, 300).await;
    assert!(fake.take().is_empty());
    drop(results);
    idle(&e, 59).await;
    assert!(fake.take().is_empty());
    idle(&e, 2).await;
    assert_eq!(fake.take(), ["stop web"]);
}
#[tokio::test(start_paused = true)]
async fn failed_wake_is_shared_limited_and_recovers() {
    let t = temp("fail");
    let fake = Fake::new(&["web"]);
    let config =
        stored(r#"{"version":1,"sleep":{"mode":"stop","idle_seconds":60,"max_attempts":2}}"#);
    let e = engine(&t.0, &fake, &config, "b");
    idle(&e, 61).await;
    fake.take();
    fake.fail.lock().unwrap().insert("web".into());
    let results = join_all((0..50).map(|_| e.acquire("demo", "web"))).await;
    assert!(results.iter().all(|r| matches!(r, Err(Denied::Failed(_)))));
    assert_eq!(fake.take(), ["start web"]);
    assert!(matches!(
        e.acquire("demo", "web").await,
        Err(Denied::Failed(_))
    ));
    assert!(matches!(
        e.acquire("demo", "web").await,
        Err(Denied::Backoff { .. })
    ));
    assert_eq!(fake.take().len(), 1);
    fake.fail.lock().unwrap().clear();
    advance(Duration::from_secs(31)).await;
    assert!(e.acquire("demo", "web").await.is_ok());
    assert_eq!(fake.take(), ["start web"]);
}
#[tokio::test(start_paused = true)]
async fn unhealthy_service_times_out_without_a_second_start() {
    let t = temp("health");
    let fake = Fake::new(&["web"]);
    let config = stored(
        r#"{"version":1,"sleep":{"mode":"stop","idle_seconds":60,"wake_timeout_seconds":5}}"#,
    );
    let e = engine(&t.0, &fake, &config, "b");
    idle(&e, 61).await;
    fake.take();
    fake.unready.lock().unwrap().insert("web".into());
    let begin = Instant::now();
    let Err(Denied::Failed(text)) = e.acquire("demo", "web").await else {
        panic!("expected a timeout")
    };
    assert!(text.contains("not ready within 5 s") && begin.elapsed() < Duration::from_secs(6));
    e.tick(true).await;
    fake.unready.lock().unwrap().clear();
    assert!(e.acquire("demo", "web").await.is_ok());
    assert_eq!(fake.take(), ["start web"]);
}
#[tokio::test(start_paused = true)]
async fn abandoned_request_does_not_cancel_the_wake() {
    let t = temp("abort");
    let fake = Fake::new(&["web"]);
    let e = engine(
        &t.0,
        &fake,
        &stored(r#"{"version":1,"sleep":{"mode":"stop","idle_seconds":60}}"#),
        "b",
    );
    idle(&e, 61).await;
    let gone = tokio::time::timeout(Duration::from_millis(10), e.acquire("demo", "web")).await;
    assert!(gone.is_err());
    sleep(Duration::from_secs(1)).await;
    assert_eq!(fake.get("web"), Status::Running);
    assert_eq!(e.status()[0]["services"]["web"]["active"], 0);
}
#[tokio::test(start_paused = true)]
async fn request_during_stop_waits_and_wakes() {
    let t = temp("race");
    let fake = Fake::new(&["web"]);
    let e = engine(
        &t.0,
        &fake,
        &stored(r#"{"version":1,"sleep":{"mode":"stop","idle_seconds":60}}"#),
        "b",
    );
    advance(Duration::from_secs(61)).await;
    let other = e.clone();
    let stopping = tokio::spawn(async move { other.tick(true).await });
    sleep(Duration::from_millis(100)).await;
    assert_eq!(e.status()[0]["services"]["web"]["state"], "changing");
    let lease = e.acquire("demo", "web").await.unwrap();
    stopping.await.unwrap();
    assert_eq!(fake.take(), ["stop web", "start web"]);
    drop(lease);
}
#[tokio::test(start_paused = true)]
async fn pause_deepens_to_a_stop() {
    let t = temp("deepen");
    let fake = Fake::new(&["web"]);
    let e = engine(
        &t.0,
        &fake,
        &stored(r#"{"version":1,"sleep":{"idle_seconds":60,"stop_after_seconds":100}}"#),
        "b",
    );
    idle(&e, 61).await;
    assert_eq!(fake.take(), ["pause web"]);
    idle(&e, 101).await;
    assert_eq!(fake.take(), ["resume web", "stop web"]);
    drop(e.acquire("demo", "web").await.unwrap());
    assert_eq!(fake.take(), ["start web"]);
}
#[tokio::test(start_paused = true)]
async fn jobs_and_exemptions_block_sleep() {
    let t = temp("busy");
    let fake = Fake::new(&["web", "worker", "db"]);
    let mut config = stored(r#"{"version":1,"sleep":{"idle_seconds":60}}"#);
    let e = engine(&t.0, &fake, &config, "b");
    fake.busy.lock().unwrap().insert("web".into());
    idle(&e, 200).await;
    assert!(fake.take().is_empty());
    fake.busy.lock().unwrap().clear();
    idle(&e, 66).await;
    assert_eq!(fake.take(), ["pause web"]);
    e.wake_project("demo").await.unwrap();
    fake.take();
    config
        .config
        .sleep
        .services
        .entry("web".into())
        .or_default()
        .keep_alive = true;
    e.sync("demo", config.clone(), &kinds(&fake));
    idle(&e, 200).await;
    assert!(fake.take().is_empty());
    config.config.sleep.services.clear();
    config.hold_until = u64::MAX;
    e.sync("demo", config, &kinds(&fake));
    idle(&e, 200).await;
    assert!(fake.take().is_empty());
    assert_eq!(kind("docker.io/library/postgres:18", true), Kind::Database);
    assert_eq!(kind("ghcr.io/postgres/web@sha256:00", true), Kind::Web);
    assert_eq!(kind("worker", false), Kind::Unknown);
}
#[tokio::test(start_paused = true)]
async fn manual_stops_stay_off() {
    let t = temp("manual");
    let fake = Fake::new(&["web", "api", "cache", "db"]);
    let config = stored(&STACK.replace("MODE", "pause"));
    let e = engine(&t.0, &fake, &config, "b");
    fake.set("db", Status::Stopped);
    idle(&e, 65).await;
    fake.take();
    // Stopped by hand while Hatch had it paused.
    fake.set("cache", Status::Stopped);
    e.tick(true).await;
    drop(e.acquire("demo", "web").await.unwrap());
    let log = fake.take();
    assert!(
        log.iter()
            .all(|l| !l.contains("cache") && !l.contains("db")),
        "{log:?}"
    );
    fake.set("web", Status::Stopped);
    e.tick(true).await;
    assert_eq!(
        e.acquire("demo", "web").await.err(),
        Some(Denied::Off("web".into()))
    );
    assert!(fake.take().is_empty());
    // Paused by someone else.
    fake.set("api", Status::Running);
    e.tick(true).await;
    fake.set("api", Status::Paused);
    e.tick(true).await;
    assert!(matches!(
        e.acquire("demo", "api").await,
        Err(Denied::PausedElsewhere(_))
    ));
}
#[tokio::test(start_paused = true)]
async fn release_makes_sleep_manual() {
    let t = temp("release");
    let fake = Fake::new(&["web"]);
    let config = stored(
        r#"{"version":1,"sleep":{"mode":"stop","idle_seconds":60,"services":{"api":{"sleep":true}}}}"#,
    );
    let e = engine(&t.0, &fake, &config, "b");
    idle(&e, 61).await;
    e.release("demo").await.unwrap();
    assert!(matches!(
        e.acquire("demo", "web").await,
        Err(Denied::Off(_))
    ));
    let again = engine(&t.0, &fake, &config, "b");
    again.tick(true).await;
    assert!(matches!(
        again.acquire("demo", "web").await,
        Err(Denied::Off(_))
    ));
    assert_eq!(fake.take(), ["stop web"]);
}
/// Every interruption point of a transition, checked after a process restart.
#[tokio::test(start_paused = true)]
async fn recover_after_a_crash() {
    let config = stored(r#"{"version":1,"sleep":{"idle_seconds":60}}"#);
    for (step, status, boot, wakes) in [
        (Step::Pausing, Status::Running, "b", Some(false)),
        (Step::Pausing, Status::Paused, "b", Some(true)),
        (Step::Paused, Status::Stopped, "b", None),
        (Step::Paused, Status::Stopped, "after-reboot", Some(true)),
        (Step::Stopping, Status::Running, "b", Some(false)),
        (Step::Stopping, Status::Paused, "b", Some(true)),
        (Step::Stopping, Status::Stopped, "b", Some(true)),
        (Step::Stopped, Status::Stopped, "after-reboot", Some(true)),
        (Step::Waking, Status::Stopped, "b", Some(true)),
        (Step::Waking, Status::Running, "b", Some(false)),
    ] {
        let t = temp("crash");
        let fake = Fake::new(&["web"]);
        fake.set("web", status);
        let first = engine(&t.0, &fake, &config, "b");
        let p = first.get("demo").unwrap();
        first
            .mark(
                &p,
                "web",
                Some(step),
                &[Unit {
                    id: "web".into(),
                    status,
                }],
            )
            .unwrap();
        let next = engine(&t.0, &fake, &config, boot);
        next.tick(true).await;
        let result = next.acquire("demo", "web").await;
        match wakes {
            Some(any) => {
                assert!(result.is_ok(), "{step:?} {status:?}");
                assert_eq!(!fake.take().is_empty(), any, "{step:?} {status:?}");
            }
            None => assert!(matches!(result, Err(Denied::Off(_))), "{step:?} {status:?}"),
        }
    }
}
#[tokio::test(start_paused = true)]
async fn unreadable_state_disables_the_policy() {
    let t = temp("broken");
    let fake = Fake::new(&["web"]);
    std::fs::write(t.0.sleeping().join("demo.json"), "{\"ver").unwrap();
    let e = engine(
        &t.0,
        &fake,
        &stored(r#"{"version":1,"sleep":{"idle_seconds":1}}"#),
        "b",
    );
    idle(&e, 20).await;
    assert!(fake.take().is_empty());
    assert!(e.acquire("demo", "web").await.is_ok());
    assert!(e.status()[0]["error"].is_string());
    assert_eq!(
        std::fs::read(t.0.sleeping().join("demo.json")).unwrap(),
        b"{\"ver"
    );
}
#[tokio::test(start_paused = true)]
async fn projects_without_a_policy_are_untouched() {
    let t = temp("foreign");
    let fake = Fake::new(&["web"]);
    let e = Engine::new(t.0.clone(), fake.clone(), "b".into());
    let mut off = stored(r#"{"version":1,"sleep":{"idle_seconds":1}}"#);
    off.sleep_enabled = false;
    e.sync("other", off, &kinds(&fake));
    idle(&e, 50).await;
    assert!(e.tracked().is_empty() && e.acquire("other", "web").await.is_ok());
    assert!(fake.take().is_empty());
    assert_eq!(std::fs::read_dir(t.0.sleeping()).unwrap().count(), 0);
}
#[tokio::test(start_paused = true)]
async fn a_broken_service_does_not_block_its_neighbors() {
    let t = temp("neighbors");
    let fake = Fake::new(&["web", "broken"]);
    let config = stored(
        r#"{"version":1,"sleep":{"mode":"stop","idle_seconds":60,"max_attempts":1,"services":{"broken":{"sleep":true}}}}"#,
    );
    let e = engine(&t.0, &fake, &config, "b");
    idle(&e, 62).await;
    fake.fail.lock().unwrap().insert("broken".into());
    // Both wait for the same project. Only the failing one gets an error.
    let results = join_all(["broken", "web"].map(|s| e.acquire("demo", s))).await;
    assert!(results[0].is_err() && results[1].is_ok());
    assert!(matches!(
        e.acquire("demo", "broken").await,
        Err(Denied::Backoff { .. })
    ));
    assert_eq!(e.status()[0]["services"]["broken"]["failures"], 1);
}
#[tokio::test(start_paused = true)]
async fn waking_a_project_continues_after_a_failure() {
    let t = temp("wakeall");
    let fake = Fake::new(&["api", "web"]);
    let config = stored(
        r#"{"version":1,"sleep":{"mode":"stop","idle_seconds":60,"services":{"api":{"sleep":true}}}}"#,
    );
    let e = engine(&t.0, &fake, &config, "b");
    idle(&e, 62).await;
    // The failing service comes first.
    fake.fail.lock().unwrap().insert("api".into());
    let result = e.wake_project("demo").await.unwrap();
    assert_eq!(result.woken, ["web"]);
    assert_eq!(result.failed.keys().collect::<Vec<_>>(), ["api"]);
    assert_eq!(e.status()[0]["services"]["web"]["state"], "awake");
}
