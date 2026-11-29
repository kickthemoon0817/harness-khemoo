//! Leases: grants, tokens and generations, waiting and its order, durability, roles, limits
//! and what each role sees.

use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use fleet_proto::{Connection, Grant, Hello, PROTOCOL_VERSION, Response, ResponseBody, Role};
use fleetd::config::Config;
use fleetd::server::Running;
use serde_json::{Value, json};
use tokio::net::UnixStream;

use crate::support::{
    TempDir, base_config, connect, connect_rev, error_code, next, request, start,
};

/// The resource most tests lease. A `gpu` or `cpu` one is only for a holder on the device
/// itself, which the tests make up; a docker one may be leased from anywhere.
const DOCKER: &str = r#"
[resources.dock0]
kind = "docker"
slots = 1
labels = { vram_gb = 24, model = "a6000" }
grant_env = { DOCKER_HOST = "unix:///run/d{slot}.sock" }
"#;

const GPU: &str = r#"
[resources.gpu0]
kind = "gpu"
slots = 1
labels = { vram_gb = 24, model = "a6000" }
grant_env = { CUDA_VISIBLE_DEVICES = "{slot}" }
"#;

/// The scheduling tests take seconds to line their waiters up; the holder must not run out
/// meanwhile.
fn long_config(dir: &TempDir, leases: &str, resources: &str) -> String {
    config(dir, leases, resources).replace("ttl_s = 10", "ttl_s = 60")
}

fn config(dir: &TempDir, leases: &str, resources: &str) -> String {
    format!(
        "{}\n[leases]\nttl_s = 10\nkeepalive_s = 1\n{leases}\n{resources}",
        base_config(dir)
    )
}

fn holder(pid: u32, project: &str) -> Value {
    json!({"boot_id": "test-boot", "pid": pid, "start_ticks": 1, "project": project, "issue": 42})
}

fn acquire(pid: u32, project: &str, key: &str, priority: &str, wait_s: u64) -> Value {
    json!({"op": "lease_acquire", "kind": "docker", "holder": holder(pid, project),
           "priority": priority, "key": key, "wait_s": wait_s})
}

async fn lease_conn(running: &Running) -> Connection<UnixStream> {
    let (conn, role) = connect(running, Role::Lease).await;
    assert_eq!(role, Role::Lease);
    conn
}

/// A connection whose hello names `client`, as a relay with `--client` sends.
async fn named(running: &Running, client: &str) -> Connection<UnixStream> {
    let mut conn = Connection::new(UnixStream::connect(running.socket()).await.unwrap());
    conn.client_hello_as(Hello {
        protocol_version: PROTOCOL_VERSION,
        role: Role::Lease,
        revision: fleet_proto::PROTOCOL_REVISION,
        client: Some(client.parse().unwrap()),
    })
    .await
    .unwrap();
    conn
}

/// The grant answering request `id`, past any `waiting` frames.
async fn granted(conn: &mut Connection<UnixStream>, id: u64) -> Grant {
    loop {
        let resp = next(conn).await;
        assert_eq!(resp.id, id);
        match resp.body {
            ResponseBody::Waiting {} => {}
            ResponseBody::Granted(g) => return g,
            other => panic!("expected a grant, got {other:?}"),
        }
    }
}

async fn ask(conn: &mut Connection<UnixStream>, id: u64, body: Value) -> Response {
    conn.send(&json!({"id": id, "body": body})).await.unwrap();
    next(conn).await
}

async fn renew(conn: &mut Connection<UnixStream>, id: u64, g: &Grant, token: &str) -> Response {
    let body = json!({"op": "lease_renew", "lease": g.lease, "token": token});
    ask(conn, id, body).await
}

async fn release(conn: &mut Connection<UnixStream>, id: u64, g: &Grant) -> Response {
    let body = json!({"op": "lease_release", "lease": g.lease, "token": g.token.as_str()});
    ask(conn, id, body).await
}

async fn list(conn: &mut Connection<UnixStream>) -> Value {
    let resp = ask(conn, 99, json!({"op": "leases"})).await;
    let ResponseBody::Leases { .. } = &resp.body else {
        panic!("expected leases, got {:?}", resp.body)
    };
    serde_json::to_value(&resp.body).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grant_carries_a_token_a_rising_generation_and_its_environment() {
    let dir = TempDir::new();
    let running = start(&config(&dir, "", DOCKER)).await;
    let mut conn = lease_conn(&running).await;
    conn.send(&json!({"id": 1, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    let first = granted(&mut conn, 1).await;
    assert_eq!((first.resource.as_str(), first.slot), ("dock0", 0));
    assert_eq!(first.generation, 1);
    assert_eq!(first.ttl_s, 10);
    assert_eq!(first.token.as_str().len(), 32);
    assert_eq!(first.env["DOCKER_HOST"], "unix:///run/d0.sock");
    assert_eq!(first.env["FLEET_LEASE_GEN"], "1");
    assert_eq!(first.env["FLEET_LEASE_RESOURCE"], "dock0");
    fleet_proto::check_grant_env(first.resource_kind, &first.env).unwrap();

    // The slot is held: another acquire that will not wait is busy.
    let resp = ask(&mut conn, 2, acquire(101, "p1", "k2", "work", 0)).await;
    assert_eq!(error_code(&resp.body), "busy");

    let resp = release(&mut conn, 3, &first).await;
    assert!(matches!(resp.body, ResponseBody::Released { .. }));
    conn.send(&json!({"id": 4, "body": acquire(101, "p1", "k3", "work", 0)}))
        .await
        .unwrap();
    let second = granted(&mut conn, 4).await;
    assert_eq!(second.generation, 2, "the generation only goes up");
    assert_eq!(second.env["FLEET_LEASE_GEN"], "2");
    assert_ne!(second.token, first.token);
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retried_acquire_gets_the_same_lease_and_another_client_cannot_take_it() {
    let dir = TempDir::new();
    let running = start(&config(&dir, "", DOCKER)).await;
    let mut conn = lease_conn(&running).await;
    conn.send(&json!({"id": 1, "body": acquire(100, "p1", "tick:1:abc", "work", 0)}))
        .await
        .unwrap();
    let first = granted(&mut conn, 1).await;
    // The reply was lost, say, and the holder asks again on a new connection.
    let mut again = lease_conn(&running).await;
    again
        .send(&json!({"id": 1, "body": acquire(100, "p1", "tick:1:abc", "work", 0)}))
        .await
        .unwrap();
    let second = granted(&mut again, 1).await;
    assert_eq!(second.lease, first.lease);
    assert_eq!(second.token, first.token);
    assert_eq!(second.generation, first.generation);

    let mut other = named(&running, "hub-b").await;
    let resp = ask(&mut other, 1, acquire(100, "p1", "tick:1:abc", "work", 0)).await;
    assert_eq!(error_code(&resp.body), "forbidden");
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renewals_and_releases_need_the_holder_token() {
    let dir = TempDir::new();
    let running = start(&config(&dir, "", DOCKER)).await;
    let mut conn = lease_conn(&running).await;
    conn.send(&json!({"id": 1, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    let g = granted(&mut conn, 1).await;
    let wrong = "0".repeat(32);
    assert_eq!(
        error_code(&renew(&mut conn, 2, &g, &wrong).await.body),
        "not_found"
    );
    let resp = ask(
        &mut conn,
        3,
        json!({"op": "lease_release", "lease": g.lease, "token": wrong}),
    )
    .await;
    assert_eq!(error_code(&resp.body), "not_found");
    let resp = renew(&mut conn, 4, &g, g.token.as_str()).await;
    let ResponseBody::Renewed { expires_at, .. } = resp.body else {
        panic!("{:?}", resp.body)
    };
    // Renewed at once, it keeps the expiry it has: nothing changed, nothing was written.
    assert!(expires_at + 1 >= g.expires_at);
    assert!(matches!(
        release(&mut conn, 5, &g).await.body,
        ResponseBody::Released { .. }
    ));
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renewal_after_the_expiry_is_expired_and_the_slot_is_free() {
    let dir = TempDir::new();
    let running = start(&config(&dir, "", DOCKER)).await;
    let mut conn = lease_conn(&running).await;
    conn.send(&json!({"id": 1, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    let g = granted(&mut conn, 1).await;
    assert_eq!(g.ttl_s, 10);
    tokio::time::sleep(Duration::from_millis(10_500)).await;
    let resp = renew(&mut conn, 2, &g, g.token.as_str()).await;
    assert_eq!(error_code(&resp.body), "expired");
    conn.send(&json!({"id": 3, "body": acquire(101, "p1", "k2", "work", 0)}))
        .await
        .unwrap();
    let next_holder = granted(&mut conn, 3).await;
    assert_eq!(next_holder.generation, 2);
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renewal_is_refused_past_max_hold_s() {
    let dir = TempDir::new();
    let gpu = DOCKER.replace("slots = 1", "slots = 1\nmax_hold_s = 1");
    let running = start(&config(&dir, "", &gpu)).await;
    let mut conn = lease_conn(&running).await;
    conn.send(&json!({"id": 1, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    let g = granted(&mut conn, 1).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let resp = renew(&mut conn, 2, &g, g.token.as_str()).await;
    assert_eq!(error_code(&resp.body), "forbidden");
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_lease_is_on_disk_before_the_grant_is_sent() {
    let dir = TempDir::new();
    let running = start(&config(&dir, "", DOCKER)).await;
    let mut conn = lease_conn(&running).await;
    conn.send(&json!({"id": 1, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    let g = granted(&mut conn, 1).await;
    // Read at once: the reply left only after the write was synced.
    let path = dir.join("state/leases.json");
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["leases"][0]["lease"], g.lease.as_str());
    assert_eq!(saved["leases"][0]["token"], g.token.as_str());
    assert_eq!(saved["generations"]["dock0"], 1);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_keeps_leases_for_at_most_the_ttl_and_the_generation() {
    let dir = TempDir::new();
    let toml = config(
        &dir,
        "",
        &(DOCKER.to_owned() + &DOCKER.replace("dock0", "dock1")),
    );
    let running = start(&toml).await;
    let mut conn = lease_conn(&running).await;
    conn.send(&json!({"id": 1, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    let g = granted(&mut conn, 1).await;
    running.shutdown().await;

    // However much the file says is left, the lease's TTL caps it: here it claims hours.
    let path = dir.join("state/leases.json");
    let mut saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    saved["leases"][0]["left_ms"] = json!(36_000_000);
    // A second lease that had run out by the restart is not brought back.
    let mut gone = saved["leases"][0].clone();
    gone["lease"] = json!("l-1-ffffffffffffffff");
    gone["resource"] = json!("dock1");
    gone["key"] = json!("k-gone");
    gone["left_ms"] = json!(0);
    saved["leases"].as_array_mut().unwrap().push(gone);
    std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();

    let running = start(&toml).await;
    let mut conn = lease_conn(&running).await;
    let listed = list(&mut conn).await;
    let leases = listed["leases"].as_array().unwrap();
    assert_eq!(leases.len(), 1, "{listed}");
    assert_eq!(leases[0]["resource"], "dock0");
    let expires = leases[0]["expires_at"].as_u64().unwrap();
    assert!(
        expires <= now + 10 + 2,
        "the TTL caps what a restart restores"
    );
    // The holder renews it as before.
    let resp = renew(&mut conn, 2, &g, g.token.as_str()).await;
    assert!(
        matches!(resp.body, ResponseBody::Renewed { .. }),
        "{:?}",
        resp.body
    );
    // The generation goes on from the saved one.
    let resp = release(&mut conn, 3, &g).await;
    assert!(matches!(resp.body, ResponseBody::Released { .. }));
    conn.send(&json!({"id": 4, "body": acquire(101, "p1", "k2", "work", 0)}))
        .await
        .unwrap();
    assert_eq!(granted(&mut conn, 4).await.generation, 2);
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_drops_the_waiting_queue() {
    let dir = TempDir::new();
    let toml = config(&dir, "", DOCKER);
    let running = start(&toml).await;
    let mut holder = lease_conn(&running).await;
    holder
        .send(&json!({"id": 1, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    granted(&mut holder, 1).await;
    let mut waiter = lease_conn(&running).await;
    waiter
        .send(&json!({"id": 1, "body": acquire(101, "p2", "k2", "work", 60)}))
        .await
        .unwrap();
    assert!(matches!(
        next(&mut waiter).await.body,
        ResponseBody::Waiting {}
    ));
    running.shutdown().await;
    // The waiter's connection is gone with the daemon.
    assert!(
        tokio::time::timeout(Duration::from_secs(5), waiter.recv::<Response>())
            .await
            .unwrap()
            .map_or(true, |r| r.is_none())
    );
    let running = start(&toml).await;
    let mut conn = lease_conn(&running).await;
    let listed = list(&mut conn).await;
    assert_eq!(listed["resources"][0]["waiting"], 0);
    assert_eq!(listed["resources"][0]["held"], 1);
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiter_is_kept_alive_and_gets_the_slot_once_it_frees() {
    let dir = TempDir::new();
    let running = start(&config(&dir, "", DOCKER)).await;
    let mut holder = lease_conn(&running).await;
    holder
        .send(&json!({"id": 1, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    let g = granted(&mut holder, 1).await;
    let mut waiter = lease_conn(&running).await;
    waiter
        .send(&json!({"id": 7, "body": acquire(101, "p2", "k2", "work", 30)}))
        .await
        .unwrap();
    // keepalive_s is 1: two keep-alives before anything frees.
    for _ in 0..2 {
        let resp = next(&mut waiter).await;
        assert_eq!((resp.id, &resp.body), (7, &ResponseBody::Waiting {}));
    }
    // The same connection answers other requests while it waits.
    let listed = list(&mut waiter).await;
    assert_eq!(listed["resources"][0]["waiting"], 1);
    release(&mut holder, 2, &g).await;
    let got = granted(&mut waiter, 7).await;
    assert_eq!(got.generation, 2);
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_connection_takes_its_waiter_out_of_the_queue() {
    let dir = TempDir::new();
    let running = start(&config(&dir, "", DOCKER)).await;
    let mut holder = lease_conn(&running).await;
    holder
        .send(&json!({"id": 1, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    let g = granted(&mut holder, 1).await;
    let mut waiter = lease_conn(&running).await;
    waiter
        .send(&json!({"id": 1, "body": acquire(101, "p2", "k2", "work", 30)}))
        .await
        .unwrap();
    assert!(matches!(
        next(&mut waiter).await.body,
        ResponseBody::Waiting {}
    ));
    drop(waiter);
    let mut seen = Value::Null;
    for _ in 0..50 {
        seen = list(&mut holder).await;
        if seen["resources"][0]["waiting"] == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(seen["resources"][0]["waiting"], 0);
    // So the freed slot is not granted to a holder that is gone.
    release(&mut holder, 2, &g).await;
    let listed = list(&mut holder).await;
    assert_eq!(listed["resources"][0]["held"], 0);
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wait_that_runs_out_is_busy() {
    let dir = TempDir::new();
    let running = start(&config(&dir, "", DOCKER)).await;
    let mut holder = lease_conn(&running).await;
    holder
        .send(&json!({"id": 1, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    granted(&mut holder, 1).await;
    let mut waiter = lease_conn(&running).await;
    waiter
        .send(&json!({"id": 1, "body": acquire(101, "p2", "k2", "work", 1)}))
        .await
        .unwrap();
    let mut resp = next(&mut waiter).await;
    while matches!(resp.body, ResponseBody::Waiting {}) {
        resp = next(&mut waiter).await;
    }
    assert_eq!(error_code(&resp.body), "busy");
    let listed = list(&mut holder).await;
    assert_eq!(listed["resources"][0]["waiting"], 0);
    running.shutdown().await;
}

/// Starts waiters in order, each on its own connection, waiting until fleetd counts it.
async fn queue(
    running: &Running,
    watcher: &mut Connection<UnixStream>,
    waiters: &[(u32, &str, &str)],
) -> Vec<Connection<UnixStream>> {
    let mut conns = Vec::new();
    let before = list(watcher).await["resources"][0]["waiting"]
        .as_u64()
        .unwrap();
    for (n, &(pid, project, priority)) in (0u64..).zip(waiters) {
        let mut c = lease_conn(running).await;
        let key = format!("w{pid}");
        c.send(&json!({"id": 1, "body": acquire(pid, project, &key, priority, 60)}))
            .await
            .unwrap();
        assert!(matches!(next(&mut c).await.body, ResponseBody::Waiting {}));
        let listed = list(watcher).await;
        assert_eq!(listed["resources"][0]["waiting"], before + n + 1);
        conns.push(c);
    }
    conns
}

/// Frees `holder`'s lease and returns which of `waiters` got the slot, and its grant.
async fn served(
    holder: &mut Connection<UnixStream>,
    g: &Grant,
    waiters: &mut [Connection<UnixStream>],
    left: &mut Vec<usize>,
) -> (usize, Grant) {
    release(holder, 50, g).await;
    loop {
        for &i in left.iter() {
            if let Ok(Ok(Some(resp))) =
                tokio::time::timeout(Duration::from_millis(100), waiters[i].recv::<Response>())
                    .await
                && let ResponseBody::Granted(grant) = resp.body
            {
                left.retain(|&j| j != i);
                return (i, grant);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waiters_are_served_landing_then_lane_then_work() {
    let dir = TempDir::new();
    let running = start(&long_config(&dir, "", DOCKER)).await;
    let mut holder = lease_conn(&running).await;
    holder
        .send(&json!({"id": 1, "body": acquire(100, "p0", "k0", "work", 0)}))
        .await
        .unwrap();
    let mut g = granted(&mut holder, 1).await;
    let mut waiters = queue(
        &running,
        &mut holder,
        &[
            (101, "p1", "work"),
            (102, "p2", "lane"),
            (103, "p3", "landing"),
        ],
    )
    .await;
    let mut left = vec![0, 1, 2];
    let mut order = Vec::new();
    for _ in 0..3 {
        let (i, grant) = served(&mut holder, &g, &mut waiters, &mut left).await;
        order.push(i);
        // The winner's lease is freed in turn, through its own token.
        g = grant;
    }
    assert_eq!(order, [2, 1, 0]);
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_work_waiter_ages_into_lane_but_never_above_landing() {
    let dir = TempDir::new();
    let running = start(&long_config(&dir, "aging_s = 1", DOCKER)).await;
    let mut holder = lease_conn(&running).await;
    holder
        .send(&json!({"id": 1, "body": acquire(100, "p0", "k0", "work", 0)}))
        .await
        .unwrap();
    let mut g = granted(&mut holder, 1).await;
    let mut waiters = queue(&running, &mut holder, &[(101, "p1", "work")]).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    // Younger lane and landing waiters arrive after the work waiter has aged.
    let more = queue(
        &running,
        &mut holder,
        &[(102, "p2", "lane"), (103, "p3", "landing")],
    )
    .await;
    waiters.extend(more);
    let mut left = vec![0, 1, 2];
    let mut order = Vec::new();
    for _ in 0..3 {
        let (i, grant) = served(&mut holder, &g, &mut waiters, &mut left).await;
        order.push(i);
        g = grant;
    }
    // Landing first; the aged work waiter is lane now, and older than the lane one.
    assert_eq!(order, [2, 0, 1]);
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn within_a_class_the_project_holding_fewer_goes_first_then_the_oldest() {
    let dir = TempDir::new();
    let gpu = DOCKER.replace("slots = 1", "slots = 2");
    let running = start(&long_config(&dir, "", &gpu)).await;
    let mut holder = lease_conn(&running).await;
    // p1 holds one slot; the other is the one that will free.
    holder
        .send(&json!({"id": 1, "body": acquire(100, "p1", "k0", "work", 0)}))
        .await
        .unwrap();
    granted(&mut holder, 1).await;
    holder
        .send(&json!({"id": 2, "body": acquire(99, "p0", "k9", "work", 0)}))
        .await
        .unwrap();
    let g = granted(&mut holder, 2).await;
    let mut waiters = queue(
        &running,
        &mut holder,
        &[
            (101, "p1", "work"),
            (102, "p2", "work"),
            (103, "p2", "work"),
        ],
    )
    .await;
    let mut left = vec![0, 1, 2];
    let (first, _) = served(&mut holder, &g, &mut waiters, &mut left).await;
    // p1 already holds a slot there; of p2's two, the older.
    assert_eq!(first, 1);
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn roles_nest_monitor_in_lease_in_dispatch() {
    let dir = TempDir::new();
    let running = start(&config(&dir, "", DOCKER)).await;
    let (mut monitor, role) = connect(&running, Role::Monitor).await;
    assert_eq!(role, Role::Monitor);
    let resp = ask(&mut monitor, 1, acquire(100, "p1", "k1", "work", 0)).await;
    assert_eq!(error_code(&resp.body), "unauthorized");
    list(&mut monitor).await;

    let mut lease = lease_conn(&running).await;
    let resp = request(
        &mut lease,
        2,
        json!({"op": "dispatch", "adapter": "a", "workdir": "/", "prompt": "p"}),
    )
    .await;
    assert_eq!(error_code(&resp.body), "unauthorized");
    lease
        .send(&json!({"id": 3, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    granted(&mut lease, 3).await;

    let (mut dispatch, role) = connect(&running, Role::Dispatch).await;
    assert_eq!(role, Role::Dispatch);
    dispatch
        .send(&json!({"id": 4, "body": acquire(101, "p1", "k2", "work", 0)}))
        .await
        .unwrap();
    let resp = next(&mut dispatch).await;
    assert_eq!(
        error_code(&resp.body),
        "busy",
        "the dispatch role may lease too"
    );

    // A client before revision 2 cannot decode `lease`, so it is granted monitor instead,
    // and its lease requests are refused.
    let (mut old, role) = connect_rev(&running, Role::Lease, 1).await;
    assert_eq!(role, Role::Monitor);
    let (mut old_dispatch, _) = connect_rev(&running, Role::Dispatch, 1).await;
    let resp = request(&mut old_dispatch, 5, acquire(102, "p1", "k3", "work", 0)).await;
    assert_eq!(
        (resp.id, error_code(&resp.body)),
        (5, "bad_request"),
        "lease requests need revision 2"
    );
    let resp = request(&mut old, 6, json!({"op": "status"})).await;
    assert!(matches!(resp.body, ResponseBody::Status(_)));
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn limits_count_per_authenticated_client_and_per_holder() {
    let dir = TempDir::new();
    let gpu = DOCKER.replace("slots = 1", "slots = 8");
    let running = start(&config(
        &dir,
        "max_per_client = 2\nmax_per_holder = 1",
        &gpu,
    ))
    .await;
    let mut conn = lease_conn(&running).await;
    conn.send(&json!({"id": 1, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    granted(&mut conn, 1).await;
    let resp = ask(&mut conn, 2, acquire(100, "p1", "k2", "work", 0)).await;
    assert_eq!(error_code(&resp.body), "forbidden", "one lease per holder");
    conn.send(&json!({"id": 3, "body": acquire(101, "p1", "k3", "work", 0)}))
        .await
        .unwrap();
    granted(&mut conn, 3).await;
    // A third holder of the same client is over max_per_client, whatever project it names.
    let resp = ask(&mut conn, 4, acquire(102, "other-project", "k4", "work", 0)).await;
    assert_eq!(error_code(&resp.body), "forbidden");
    // Another authenticated client has its own count.
    let mut other = named(&running, "hub-b").await;
    other
        .send(&json!({"id": 1, "body": acquire(102, "p1", "k5", "work", 0)}))
        .await
        .unwrap();
    granted(&mut other, 1).await;
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allow_clients_admits_only_the_clients_it_names() {
    let dir = TempDir::new();
    let gpu = DOCKER.replace("slots = 1", "slots = 1\nallow_clients = [\"ssh:hub-b\"]");
    let running = start(&config(&dir, "", &gpu)).await;
    let mut local = lease_conn(&running).await;
    let resp = ask(&mut local, 1, acquire(100, "p1", "k1", "work", 0)).await;
    assert_eq!(error_code(&resp.body), "forbidden");
    let mut named_conn = named(&running, "hub-b").await;
    named_conn
        .send(&json!({"id": 1, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    granted(&mut named_conn, 1).await;
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_monitor_sees_only_the_resource_slot_expiry_and_an_opaque_holder() {
    let dir = TempDir::new();
    let running = start(&config(&dir, "", DOCKER)).await;
    let mut lease = lease_conn(&running).await;
    lease
        .send(&json!({"id": 1, "body": acquire(100, "secret-project", "k1", "work", 0)}))
        .await
        .unwrap();
    let g = granted(&mut lease, 1).await;

    let (mut monitor, _) = connect(&running, Role::Monitor).await;
    let listed = list(&mut monitor).await;
    let shown = &listed["leases"][0];
    let mut keys: Vec<&str> = shown
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["expires_at", "holder", "resource", "slot"]);
    assert_eq!(shown["holder"].as_str().unwrap().len(), 16);
    let text = listed.to_string();
    for hidden in [
        "secret-project",
        g.token.as_str(),
        g.lease.as_str(),
        "test-boot",
    ] {
        assert!(!text.contains(hidden), "a monitor saw {hidden}: {text}");
    }
    assert_eq!(listed["resources"][0]["labels"]["vram_gb"], "24");
    assert_eq!(listed["resources"][0]["labels"]["model"], "a6000");
    assert!(listed["resources"][0]["labels"]["family"].is_string());

    let full = list(&mut lease).await;
    assert_eq!(full["leases"][0]["project"], "secret-project");
    assert_eq!(full["leases"][0]["issue"], 42);
    assert!(!full.to_string().contains(g.token.as_str()));
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matches_pick_the_resource_and_none_matching_is_not_found() {
    let dir = TempDir::new();
    let big = DOCKER
        .replace("dock0", "big")
        .replace("vram_gb = 24", "vram_gb = 80");
    let running = start(&config(&dir, "", &(DOCKER.to_owned() + &big))).await;
    let mut conn = lease_conn(&running).await;
    let mut body = acquire(100, "p1", "k1", "work", 0);
    body["matches"] = json!(["vram_gb>=48"]);
    conn.send(&json!({"id": 1, "body": body})).await.unwrap();
    assert_eq!(granted(&mut conn, 1).await.resource.as_str(), "big");
    let mut body = acquire(101, "p1", "k2", "work", 0);
    body["matches"] = json!(["model=h100"]);
    let resp = ask(&mut conn, 2, body).await;
    assert_eq!(error_code(&resp.body), "not_found");
    let mut body = acquire(101, "p1", "k3", "work", 0);
    body["kind"] = json!("build");
    assert_eq!(error_code(&ask(&mut conn, 3, body).await.body), "not_found");
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_resources_no_lease_is_granted() {
    let dir = TempDir::new();
    let running = start(&base_config(&dir)).await;
    let mut conn = lease_conn(&running).await;
    let resp = ask(&mut conn, 1, acquire(100, "p1", "k1", "work", 0)).await;
    assert_eq!(error_code(&resp.body), "not_found");
    let listed = list(&mut conn).await;
    assert_eq!(listed["resources"], json!([]));
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_runners_jobs_are_not_supported_and_without_resources_records_are_not() {
    let dir = TempDir::new();
    let bare = start(&base_config(&dir)).await;
    let (mut conn, _) = connect_rev(&bare, Role::Monitor, fleet_proto::PROTOCOL_REVISION).await;
    let resp = ask(&mut conn, 1, json!({"op": "records", "since": 0})).await;
    assert_eq!(error_code(&resp.body), "not_supported");
    bare.shutdown().await;
    assert!(!dir.join("state/records").exists() && !dir.join("state/jobs").exists());

    let dir = TempDir::new();
    let running = start(&config(&dir, "", DOCKER)).await;
    let mut conn = lease_conn(&running).await;
    let resp = ask(&mut conn, 3, json!({"op": "records", "since": 0})).await;
    assert!(
        matches!(resp.body, ResponseBody::Records { .. }),
        "{:?}",
        resp.body
    );
    for (id, body) in [
        (1, json!({"op": "jobs"})),
        (2, json!({"op": "job_status", "job": "j-1-00"})),
        (
            4,
            json!({"op": "job_submit", "runner": "train", "params": {"steps": "10"},
                   "commit": "a".repeat(40), "deadline": 1, "holder": holder(100, "p1"),
                   "priority": "work", "key": "j1"}),
        ),
    ] {
        let resp = ask(&mut conn, id, body).await;
        assert_eq!((resp.id, error_code(&resp.body)), (id, "not_supported"));
    }
    running.shutdown().await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_whose_holder_on_this_device_is_gone_is_not_renewed_nor_handed_on_early() {
    let dir = TempDir::new();
    let running = start(&config(&dir, "", DOCKER)).await;
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pid = child.id();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let start_ticks: u64 = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap();
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let mut body = acquire(pid, "p1", "k1", "work", 0);
    body["holder"]["boot_id"] = json!(boot.trim());
    body["holder"]["start_ticks"] = json!(start_ticks);
    let mut conn = lease_conn(&running).await;
    conn.send(&json!({"id": 1, "body": body.clone()}))
        .await
        .unwrap();
    let g = granted(&mut conn, 1).await;
    child.kill().unwrap();
    child.wait().unwrap();
    // Within a sweep or two the holder is found gone: its command, which may outlive it, is
    // told the lease has ended at its next renewal, and so fences itself.
    let mut code = "";
    for n in 0..50 {
        code = match renew(&mut conn, 10 + n, &g, g.token.as_str()).await.body {
            ResponseBody::Error(e) => e.code.as_str(),
            _ => "renewed",
        };
        if code != "renewed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(code, "expired");
    // The slot is not another's until the command has been fenced and the lease released.
    assert_eq!(list(&mut conn).await["resources"][0]["held"], 1);
    assert!(matches!(
        release(&mut conn, 90, &g).await.body,
        ResponseBody::Released { .. }
    ));
    assert_eq!(list(&mut conn).await["resources"][0]["held"], 0);
    // A holder that names this device but is no live process is refused outright.
    let resp = ask(&mut conn, 2, body).await;
    assert_eq!(error_code(&resp.body), "forbidden");
    running.shutdown().await;
}

#[test]
fn resource_config_is_checked() {
    let dir = TempDir::new();
    let ok = Config::parse(&config(&dir, "", GPU)).unwrap();
    assert_eq!(ok.resources.len(), 1);
    assert_eq!(ok.leases.ttl, Duration::from_secs(10));
    for (bad, key) in [
        (GPU.replace("{slot}", "{device}"), "grant_env"),
        (
            GPU.replace("CUDA_VISIBLE_DEVICES", "LD_PRELOAD"),
            "grant_env",
        ),
        (
            GPU.replace("CUDA_VISIBLE_DEVICES", "FLEET_LEASE_TOKEN"),
            "grant_env",
        ),
        (
            GPU.replace("CUDA_VISIBLE_DEVICES", "FLEET_LEASE_GEN"),
            "grant_env",
        ),
        (
            GPU.replace("\"{slot}\"", "\"https://user:pw@registry\""),
            "grant_env",
        ),
        (
            GPU.replace("kind = \"gpu\"", "kind = \"docker\""),
            "grant_env",
        ),
        (GPU.replace("vram_gb = 24", "family = \"linux\""), "labels"),
        (GPU.replace("slots = 1", "slots = 0"), "slots"),
        (
            GPU.replace("slots = 1", "slots = 1\nallow_clients = [\"everyone\"]"),
            "allow_clients",
        ),
        (
            GPU.replace("[resources.gpu0]", "[resources.GPU]"),
            "resources.GPU",
        ),
    ] {
        let e = Config::parse(&config(&dir, "", &bad))
            .unwrap_err()
            .to_string();
        assert!(e.contains(key), "{key}: {e}");
    }
    let docker = "[resources.dock]\nkind = \"docker\"\ngrant_env = { DOCKER_HOST = \"unix:///run/d{slot}.sock\" }\n";
    Config::parse(&config(&dir, "", docker)).unwrap();
    let e = Config::parse(&config(&dir, "ttl_s = 9", GPU).replace("ttl_s = 10\n", ""))
        .unwrap_err()
        .to_string();
    assert!(e.contains("leases.ttl_s"), "{e}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_leases_file_stops_the_daemon_from_starting() {
    let dir = TempDir::new();
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::set_permissions(dir.join("state"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(dir.join("state/leases.json"), b"{not json").unwrap();
    let cfg = Config::parse(&config(&dir, "", DOCKER)).unwrap();
    let e = fleetd::server::start(cfg, None).await.err().unwrap();
    assert!(format!("{e:#}").contains("leases.json"), "{e:#}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_waiter_that_queues_again_with_its_key_keeps_its_age() {
    let dir = TempDir::new();
    let running = start(&long_config(&dir, "aging_s = 2", DOCKER)).await;
    let mut holder = lease_conn(&running).await;
    holder
        .send(&json!({"id": 1, "body": acquire(100, "p0", "k0", "work", 0)}))
        .await
        .unwrap();
    let g = granted(&mut holder, 1).await;
    // The work waiter gives its wait up after a second, as the hub does to place it again.
    let mut first = lease_conn(&running).await;
    let mut resp = ask(&mut first, 1, acquire(101, "p1", "w101", "work", 1)).await;
    while matches!(resp.body, ResponseBody::Waiting {}) {
        resp = next(&mut first).await;
    }
    assert_eq!(error_code(&resp.body), "busy");
    let mut waiters = queue(&running, &mut holder, &[(102, "p2", "lane")]).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    // Queued again with the same key, it counts from its first wait: aged into lane, and older.
    let again = queue(&running, &mut holder, &[(101, "p1", "work")]).await;
    waiters.extend(again);
    let mut left = vec![0, 1];
    let (i, _) = served(&mut holder, &g, &mut waiters, &mut left).await;
    assert_eq!(i, 1);
    running.shutdown().await;
}

#[test]
fn a_grant_that_reaches_a_waiter_already_gone_is_given_back() {
    let dir = TempDir::new();
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::set_permissions(dir.join("state"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let cfg = std::sync::Arc::new(Config::parse(&config(&dir, "", DOCKER)).unwrap());
    let leases = fleetd::leases::Leases::open(cfg, None).unwrap();
    let spec = |pid: u32, key: &str, wait_s: u64| {
        let mut body = acquire(pid, "p", key, "work", wait_s);
        body.as_object_mut().unwrap().remove("op");
        serde_json::from_value::<fleet_proto::AcquireSpec>(body).unwrap()
    };
    let now = std::time::Instant::now();
    let fleetd::leases::Acquired::Granted(first) =
        leases.acquire(spec(100, "k1", 0), "unix", now).unwrap()
    else {
        panic!("the free slot was not granted")
    };
    let fleetd::leases::Acquired::Waiting(wait) =
        leases.acquire(spec(101, "k2", 60), "unix", now).unwrap()
    else {
        panic!("the held slot was granted")
    };
    // The slot frees and goes to the waiter, whose connection closes before it reads it.
    leases.release(&first.lease, &first.token, now).unwrap();
    assert_eq!(leases.list(false, now).0[0].held, 1);
    drop(wait);
    assert_eq!(
        leases.list(false, now).0[0].held,
        0,
        "no slot is held for a waiter that is gone"
    );
}

/// The lease table itself, with one gpu slot, for tests that set the clock.
fn table(dir: &TempDir, leases: &str) -> std::sync::Arc<fleetd::leases::Leases> {
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::set_permissions(dir.join("state"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let cfg = Config::parse(&long_config(dir, leases, DOCKER)).unwrap();
    fleetd::leases::Leases::open(std::sync::Arc::new(cfg), None).unwrap()
}

fn spec_of(pid: u32, key: &str, priority: &str, matches: &[&str]) -> fleet_proto::AcquireSpec {
    let mut body = acquire(pid, "p", key, priority, 60);
    body.as_object_mut().unwrap().remove("op");
    body["matches"] = json!(matches);
    serde_json::from_value(body).unwrap()
}

fn waiting(
    leases: &std::sync::Arc<fleetd::leases::Leases>,
    spec: fleet_proto::AcquireSpec,
    client: &str,
    at: std::time::Instant,
) -> fleetd::leases::Wait {
    match leases.acquire(spec, client, at).unwrap() {
        fleetd::leases::Acquired::Waiting(w) => w,
        _ => panic!("the held slot was granted"),
    }
}

/// Whether the lease that frees at `at` goes to `a` rather than `b`.
fn first_served(
    leases: &fleetd::leases::Leases,
    held: &Grant,
    a: fleetd::leases::Wait,
    b: fleetd::leases::Wait,
    at: std::time::Instant,
) -> bool {
    leases.release(&held.lease, &held.token, at).unwrap();
    let got_a = a.give_up();
    let got_b = b.give_up();
    assert!(
        got_a.is_some() != got_b.is_some(),
        "one waiter gets the slot"
    );
    got_a.is_some()
}

#[test]
fn remembered_age_belongs_to_the_same_request_only() {
    let t0 = std::time::Instant::now();
    let later = t0 + Duration::from_secs(11);
    let matched = ["vram_gb>=1"];
    // Each case: what queues again under the key that waited since t0, and whether it is aged.
    for (pid, priority, matches, aged) in [
        (101, "work", &[][..], true),
        (105, "work", &[][..], false),
        (101, "work", &matched[..], false),
        // As lane it ties the lane waiter on class; only a remembered age would put it first.
        (101, "lane", &[][..], false),
    ] {
        let dir = TempDir::new();
        let leases = table(&dir, "aging_s = 10\nmax_per_holder = 8");
        let fleetd::leases::Acquired::Granted(held) = leases
            .acquire(spec_of(100, "k0", "work", &[]), "unix", t0)
            .unwrap()
        else {
            panic!("the free slot was not granted")
        };
        drop(waiting(&leases, spec_of(101, "w", "work", &[]), "unix", t0).give_up());
        let lane = waiting(&leases, spec_of(102, "l", "lane", &[]), "unix", later);
        let again = waiting(&leases, spec_of(pid, "w", priority, matches), "unix", later);
        assert_eq!(
            first_served(&leases, &held, again, lane, later),
            aged,
            "pid {pid} {priority} {matches:?}"
        );
    }
}

#[test]
fn one_client_filling_its_memory_leaves_another_s_alone() {
    let t0 = std::time::Instant::now();
    let later = t0 + Duration::from_secs(11);
    let dir = TempDir::new();
    let leases = table(
        &dir,
        "aging_s = 10\nmax_per_client = 200\nmax_per_holder = 200\nmax_waiters = 200",
    );
    let fleetd::leases::Acquired::Granted(held) = leases
        .acquire(spec_of(100, "k0", "work", &[]), "unix", t0)
        .unwrap()
    else {
        panic!("the free slot was not granted")
    };
    // The local client queues and leaves 64 requests, all it may have remembered, and a 65th.
    for n in 0..=64 {
        let key = format!("a{n}");
        drop(waiting(&leases, spec_of(200 + n, &key, "work", &[]), "unix", t0).give_up());
    }
    // Another client's request is still remembered.
    drop(waiting(&leases, spec_of(101, "b", "work", &[]), "ssh:hub-b", t0).give_up());
    let lane = waiting(&leases, spec_of(102, "l", "lane", &[]), "unix", later);
    let b = waiting(&leases, spec_of(101, "b", "work", &[]), "ssh:hub-b", later);
    assert!(
        first_served(&leases, &held, b, lane, later),
        "hub-b's age was kept"
    );

    // The local client's 65th found its memory full: it queues again as new.
    let dir = TempDir::new();
    let leases = table(
        &dir,
        "aging_s = 10\nmax_per_client = 200\nmax_per_holder = 200\nmax_waiters = 200",
    );
    let fleetd::leases::Acquired::Granted(held) = leases
        .acquire(spec_of(100, "k0", "work", &[]), "unix", t0)
        .unwrap()
    else {
        panic!("the free slot was not granted")
    };
    for n in 0..=64 {
        let key = format!("a{n}");
        drop(waiting(&leases, spec_of(200 + n, &key, "work", &[]), "unix", t0).give_up());
    }
    let lane = waiting(&leases, spec_of(102, "l", "lane", &[]), "ssh:hub-c", later);
    let last = waiting(&leases, spec_of(264, "a64", "work", &[]), "unix", later);
    assert!(!first_served(&leases, &held, last, lane, later));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_keeps_its_own_ttl_across_a_restart_until_its_holder_learns_the_new_one() {
    let dir = TempDir::new();
    let long = config(&dir, "", DOCKER).replace("ttl_s = 10", "ttl_s = 60");
    let running = start(&long).await;
    let mut conn = lease_conn(&running).await;
    conn.send(&json!({"id": 1, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    let g = granted(&mut conn, 1).await;
    assert_eq!(g.ttl_s, 60);
    running.shutdown().await;
    // Its holder fences 30 s after its last renewal; the device restarts with a 4 s TTL, and
    // the lease has 20 s left.
    let path = dir.join("state/leases.json");
    let mut saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    saved["leases"][0]["left_ms"] = json!(20_000);
    std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
    let running = start(&config(&dir, "", DOCKER)).await;
    let mut conn = lease_conn(&running).await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let listed = list(&mut conn).await;
    let expires = listed["leases"][0]["expires_at"].as_u64().unwrap();
    assert!(
        expires >= now + 18,
        "the new, shorter TTL does not cut it short: {listed}"
    );
    // Its next renewal moves it to the device's TTL, and says so.
    let resp = renew(&mut conn, 2, &g, g.token.as_str()).await;
    let ResponseBody::Renewed {
        ttl_s, expires_at, ..
    } = resp.body
    else {
        panic!("{:?}", resp.body)
    };
    assert_eq!(ttl_s, 10);
    assert!(expires_at <= now + 10 + 1);
    running.shutdown().await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wall_clock_set_forward_across_a_restart_does_not_shorten_a_lease() {
    let dir = TempDir::new();
    let long = config(&dir, "", DOCKER).replace("ttl_s = 10", "ttl_s = 60");
    let running = start(&long).await;
    let mut conn = lease_conn(&running).await;
    conn.send(&json!({"id": 1, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    granted(&mut conn, 1).await;
    running.shutdown().await;
    // As if the wall clock jumped an hour ahead between the save and the start.
    let path = dir.join("state/leases.json");
    let mut saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    saved["written_at"] = json!(saved["written_at"].as_u64().unwrap() - 3600);
    std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
    let running = start(&long).await;
    let mut conn = lease_conn(&running).await;
    let listed = list(&mut conn).await;
    assert_eq!(
        listed["leases"].as_array().unwrap().len(),
        1,
        "on the same boot the boot clock measures the restart: {listed}"
    );
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gpu_lease_is_only_for_a_holder_on_this_device() {
    let dir = TempDir::new();
    let running = start(&config(&dir, "", GPU)).await;
    let mut conn = lease_conn(&running).await;
    let mut body = acquire(100, "p1", "k1", "work", 0);
    body["kind"] = json!("gpu");
    let resp = ask(&mut conn, 1, body.clone()).await;
    assert_eq!(error_code(&resp.body), "forbidden", "a holder elsewhere");
    #[cfg(target_os = "linux")]
    {
        // This test's own process, on this device, may.
        let pid = std::process::id();
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let start: u64 = stat
            .rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .nth(19)
            .unwrap()
            .parse()
            .unwrap();
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
        body["holder"]["pid"] = json!(pid);
        body["holder"]["start_ticks"] = json!(start);
        body["holder"]["boot_id"] = json!(boot.trim());
        conn.send(&json!({"id": 2, "body": body})).await.unwrap();
        granted(&mut conn, 2).await;
    }
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeated_key_must_name_the_same_holder_and_kind_and_is_never_given_back() {
    let dir = TempDir::new();
    let both = DOCKER.to_owned() + "\n[resources.b0]\nkind = \"build\"\n";
    let running = start(&config(&dir, "", &both)).await;
    let mut conn = lease_conn(&running).await;
    conn.send(&json!({"id": 1, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    let g = granted(&mut conn, 1).await;
    // The same key from another holder, or for another kind, learns nothing of the lease.
    let resp = ask(&mut conn, 2, acquire(101, "p1", "k1", "work", 0)).await;
    assert_eq!(error_code(&resp.body), "forbidden");
    let mut other_kind = acquire(100, "p1", "k1", "work", 0);
    other_kind["kind"] = json!("build");
    assert_eq!(
        error_code(&ask(&mut conn, 3, other_kind).await.body),
        "forbidden"
    );
    // A retry whose connection closes at once leaves the lease with its holder.
    let mut retry = lease_conn(&running).await;
    retry
        .send(&json!({"id": 1, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    drop(retry);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let resp = renew(&mut conn, 4, &g, g.token.as_str()).await;
    assert!(
        matches!(resp.body, ResponseBody::Renewed { .. }),
        "{:?}",
        resp.body
    );
    running.shutdown().await;
}

#[test]
fn a_clients_class_is_capped_by_max_class() {
    let t0 = std::time::Instant::now();
    let dir = TempDir::new();
    let leases = table(&dir, "[leases.max_class]\nunix = \"work\"");
    let fleetd::leases::Acquired::Granted(held) = leases
        .acquire(spec_of(100, "k0", "work", &[]), "ssh:hub-b", t0)
        .unwrap()
    else {
        panic!("the free slot was not granted")
    };
    // The local client asks for landing first; it is served as work, after hub-b's lane.
    let forged = waiting(&leases, spec_of(101, "a", "landing", &[]), "unix", t0);
    let lane = waiting(&leases, spec_of(102, "b", "lane", &[]), "ssh:hub-b", t0);
    assert!(!first_served(&leases, &held, forged, lane, t0));
}

#[test]
fn client_names_remembered_for_aging_are_bounded() {
    let t0 = std::time::Instant::now();
    let later = t0 + Duration::from_secs(11);
    for (others, aged) in [(255, true), (256, false)] {
        let dir = TempDir::new();
        let leases = table(
            &dir,
            "aging_s = 10\nmax_waiters = 4096\nmax_per_holder = 4096",
        );
        let fleetd::leases::Acquired::Granted(held) = leases
            .acquire(spec_of(100, "k0", "work", &[]), "unix", t0)
            .unwrap()
        else {
            panic!("the free slot was not granted")
        };
        drop(waiting(&leases, spec_of(101, "w", "work", &[]), "ssh:first", t0).give_up());
        for n in 0..others {
            let client = format!("ssh:c{n}");
            let at = t0 + Duration::from_millis(10);
            drop(waiting(&leases, spec_of(200 + n, "x", "work", &[]), &client, at).give_up());
        }
        // From a client already counted, so it adds no name of its own.
        let lane = waiting(&leases, spec_of(102, "l", "lane", &[]), "ssh:c0", later);
        let again = waiting(&leases, spec_of(101, "w", "work", &[]), "ssh:first", later);
        assert_eq!(
            first_served(&leases, &held, again, lane, later),
            aged,
            "{others} other clients"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renewal_that_comes_early_writes_nothing() {
    let dir = TempDir::new();
    let running = start(&config(&dir, "", DOCKER)).await;
    let mut conn = lease_conn(&running).await;
    conn.send(&json!({"id": 1, "body": acquire(100, "p1", "k1", "work", 0)}))
        .await
        .unwrap();
    let g = granted(&mut conn, 1).await;
    let path = dir.join("state/leases.json");
    let before = std::fs::read(&path).unwrap();
    assert!(matches!(
        renew(&mut conn, 2, &g, g.token.as_str()).await.body,
        ResponseBody::Renewed { .. }
    ));
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "the file was not rewritten"
    );
    // Past an eighth of the TTL it is renewed, and written.
    tokio::time::sleep(Duration::from_millis(1400)).await;
    assert!(matches!(
        renew(&mut conn, 3, &g, g.token.as_str()).await.body,
        ResponseBody::Renewed { .. }
    ));
    assert_ne!(std::fs::read(&path).unwrap(), before);
    running.shutdown().await;
}

/// This test's own process as a holder on this device, and a lease of the docker slot for it.
#[cfg(target_os = "linux")]
async fn local_lease(running: &Running) -> (Connection<UnixStream>, Grant) {
    let pid = std::process::id();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let start_ticks: u64 = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap();
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let mut body = acquire(pid, "p1", "k1", "work", 0);
    body["holder"]["start_ticks"] = json!(start_ticks);
    body["holder"]["boot_id"] = json!(boot.trim());
    let mut conn = lease_conn(running).await;
    conn.send(&json!({"id": 1, "body": body})).await.unwrap();
    let g = granted(&mut conn, 1).await;
    (conn, g)
}

#[cfg(target_os = "linux")]
fn with_group(g: &Grant, group: u32) -> Value {
    json!({"op": "lease_renew", "lease": g.lease, "token": g.token.as_str(), "group": group})
}

/// A command that leads a process group of its own, a child of this test's process.
#[cfg(target_os = "linux")]
fn command_group(script: &str) -> std::process::Child {
    use std::os::unix::process::CommandExt as _;
    std::process::Command::new("/bin/sh")
        .args(["-c", script])
        .process_group(0)
        .spawn()
        .unwrap()
}

#[cfg(target_os = "linux")]
async fn held_now(conn: &mut Connection<UnixStream>) -> (u64, Value) {
    let listed = list(conn).await;
    (
        listed["resources"][0]["held"].as_u64().unwrap(),
        listed["leases"].clone(),
    )
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_group_the_holders_command_leads_is_recorded_and_only_once() {
    let dir = TempDir::new();
    let running = start(&config(&dir, "", DOCKER)).await;
    let (mut conn, g) = local_lease(&running).await;
    // Init's group, and so every process this user may signal, and fleetd's own.
    for group in [
        1,
        rustix::process::getpgrp()
            .as_raw_nonzero()
            .get()
            .unsigned_abs(),
    ] {
        let resp = ask(&mut conn, 2, with_group(&g, group)).await;
        assert_eq!(error_code(&resp.body), "forbidden", "group {group}");
    }
    // A live group that is not the holder's: a session leader whose parent has gone.
    let out = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "(setsid sleep 60 </dev/null >/dev/null 2>&1 & echo $!)",
        ])
        .output()
        .unwrap();
    let stranger: u32 = String::from_utf8(out.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let resp = ask(&mut conn, 3, with_group(&g, stranger)).await;
    assert_eq!(error_code(&resp.body), "forbidden", "an unrelated group");
    let _ = rustix::process::kill_process(
        rustix::process::Pid::from_raw(i32::try_from(stranger).unwrap()).unwrap(),
        rustix::process::Signal::KILL,
    );
    // The holder's own command's group, once; then no other.
    let mut mine = command_group("exec sleep 60");
    let mut other = command_group("exec sleep 60");
    let resp = ask(&mut conn, 4, with_group(&g, mine.id())).await;
    assert!(
        matches!(resp.body, ResponseBody::Renewed { .. }),
        "{:?}",
        resp.body
    );
    let resp = ask(&mut conn, 5, with_group(&g, mine.id())).await;
    assert!(
        matches!(resp.body, ResponseBody::Renewed { .. }),
        "{:?}",
        resp.body
    );
    let resp = ask(&mut conn, 6, with_group(&g, other.id())).await;
    assert_eq!(error_code(&resp.body), "forbidden", "a second group");
    for c in [&mut mine, &mut other] {
        c.kill().unwrap();
        c.wait().unwrap();
    }
    running.shutdown().await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_slot_is_listed_and_lasts_at_most_one_ttl_past_the_expiry() {
    let dir = TempDir::new();
    let running = start(&config(&dir, "", DOCKER)).await;
    let (mut conn, g) = local_lease(&running).await;
    let mut cmd = command_group("exec sleep 60");
    tokio::time::sleep(Duration::from_millis(1400)).await;
    assert!(matches!(
        ask(&mut conn, 2, with_group(&g, cmd.id())).await.body,
        ResponseBody::Renewed { .. }
    ));
    // Past its expiry the command still runs: the slot is kept, and listed so.
    tokio::time::sleep(Duration::from_millis(11_000)).await;
    let (held, leases) = held_now(&mut conn).await;
    assert_eq!(held, 1);
    assert_eq!(leases[0]["kept"], true, "{leases}");
    let resp = ask(&mut conn, 3, acquire(101, "p2", "k2", "work", 0)).await;
    assert_eq!(error_code(&resp.body), "busy");
    // One TTL past the expiry it frees, though the command runs on.
    tokio::time::sleep(Duration::from_millis(10_000)).await;
    assert_eq!(held_now(&mut conn).await.0, 0);
    cmd.kill().unwrap();
    cmd.wait().unwrap();
    running.shutdown().await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_slot_honours_max_hold_s_and_follows_the_group_past_its_leader() {
    let dir = TempDir::new();
    let short = DOCKER.replace("slots = 1", "slots = 1\nmax_hold_s = 5");
    let running = start(&config(&dir, "", &short)).await;
    let (mut conn, g) = local_lease(&running).await;
    let mut cmd = command_group("exec sleep 60");
    tokio::time::sleep(Duration::from_millis(1400)).await;
    assert!(matches!(
        ask(&mut conn, 2, with_group(&g, cmd.id())).await.body,
        ResponseBody::Renewed { .. }
    ));
    // The lease expires 10 s after the grant, past its max_hold_s: nothing keeps it then.
    tokio::time::sleep(Duration::from_millis(11_000)).await;
    assert_eq!(
        held_now(&mut conn).await.0,
        0,
        "max_hold_s bounds a kept slot"
    );
    cmd.kill().unwrap();
    cmd.wait().unwrap();
    running.shutdown().await;

    // A leader that exits, its group living on in a child: the slot is kept on the group's word.
    let dir = TempDir::new();
    let running = start(&config(&dir, "", DOCKER)).await;
    let (mut conn, g) = local_lease(&running).await;
    let marker = dir.join("child.pid");
    let script = format!("sleep 60 & echo $! > {}; sleep 2", marker.display());
    let mut leader = command_group(&script);
    tokio::time::sleep(Duration::from_millis(1400)).await;
    assert!(matches!(
        ask(&mut conn, 2, with_group(&g, leader.id())).await.body,
        ResponseBody::Renewed { .. }
    ));
    leader.wait().unwrap();
    tokio::time::sleep(Duration::from_millis(10_000)).await;
    assert_eq!(
        held_now(&mut conn).await.0,
        1,
        "its group runs without its leader"
    );
    let child: i32 = std::fs::read_to_string(&marker)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _ = rustix::process::kill_process(
        rustix::process::Pid::from_raw(child).unwrap(),
        rustix::process::Signal::KILL,
    );
    let mut held = 1;
    for _ in 0..30 {
        held = held_now(&mut conn).await.0;
        if held == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(held, 0, "once the group is gone the slot frees");
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leases_file_that_is_not_fleetds_alone_or_names_a_lease_twice_is_refused() {
    let write = |dir: &TempDir, text: &str, mode: u32| {
        std::fs::create_dir_all(dir.join("state")).unwrap();
        std::fs::set_permissions(dir.join("state"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let path = dir.join("state/leases.json");
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let dir = TempDir::new();
    write(
        &dir,
        r#"{"generations": {}, "leases": [], "written_at": 0}"#,
        0o644,
    );
    let e = starts(&dir).await.unwrap_err();
    assert!(e.contains("mode 0600"), "{e}");
    assert!(!e.contains("move it aside"), "{e}");

    let dir = TempDir::new();
    let lease = json!({"lease": "l-1-00", "resource": "dock0", "slot": 0, "generation": 1,
        "token": "0".repeat(32), "holder": {"boot_id": "b", "pid": 2, "start_ticks": 1, "project": "p"},
        "client": "unix", "key": "k", "holder_hash": "0".repeat(16), "left_ms": 1000,
        "hold_left_ms": 1000, "ttl_s": 4, "group": null});
    let twice = json!({"generations": {}, "leases": [lease.clone(), lease], "written_at": 0});
    write(&dir, &twice.to_string(), 0o600);
    let e = starts(&dir).await.unwrap_err();
    assert!(e.contains("twice"), "{e}");

    let dir = TempDir::new();
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::set_permissions(dir.join("state"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        dir.join("elsewhere.json"),
        r#"{"generations": {}, "leases": [], "written_at": 0}"#,
    )
    .unwrap();
    std::os::unix::fs::symlink(dir.join("elsewhere.json"), dir.join("state/leases.json")).unwrap();
    assert!(starts(&dir).await.is_err(), "a symlink is not followed");
}

async fn starts(dir: &TempDir) -> Result<(), String> {
    let cfg = Config::parse(&config(dir, "", DOCKER)).unwrap();
    match fleetd::server::start(cfg, None).await {
        Ok(running) => {
            running.shutdown().await;
            Ok(())
        }
        Err(e) => Err(format!("{e:#}")),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_generation_that_would_overflow_refuses_the_grant() {
    let dir = TempDir::new();
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::set_permissions(dir.join("state"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.join("state/leases.json");
    let full = json!({"generations": {"dock0": u64::MAX}, "leases": [], "written_at": 0});
    std::fs::write(&path, full.to_string()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let running = start(&config(&dir, "", DOCKER)).await;
    let mut conn = lease_conn(&running).await;
    let resp = ask(&mut conn, 1, acquire(100, "p1", "k1", "work", 0)).await;
    assert_eq!(error_code(&resp.body), "internal");
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_resources_the_leases_file_is_neither_written_nor_read() {
    let dir = TempDir::new();
    let running = start(&base_config(&dir)).await;
    let mut conn = lease_conn(&running).await;
    list(&mut conn).await;
    running.shutdown().await;
    let path = dir.join("state/leases.json");
    assert!(
        !path.exists(),
        "a device that leases nothing writes no leases file"
    );
    // A file it cannot read does not stop it either.
    std::fs::write(&path, b"{not json").unwrap();
    let running = start(&base_config(&dir)).await;
    running.shutdown().await;
    assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resource_left_out_for_a_restart_keeps_its_generation() {
    let dir = TempDir::new();
    let both = DOCKER.to_owned() + "\n[resources.b0]\nkind = \"build\"\n";
    let running = start(&config(&dir, "", &both)).await;
    let mut conn = lease_conn(&running).await;
    for n in 1..=3 {
        conn.send(&json!({"id": n, "body": acquire(100, "p1", &format!("k{n}"), "work", 0)}))
            .await
            .unwrap();
        let g = granted(&mut conn, n).await;
        release(&mut conn, 10 + n, &g).await;
    }
    running.shutdown().await;
    // A restart without dock0, then one with it again.
    let running = start(&config(&dir, "", "\n[resources.b0]\nkind = \"build\"\n")).await;
    running.shutdown().await;
    let running = start(&config(&dir, "", &both)).await;
    let mut conn = lease_conn(&running).await;
    conn.send(&json!({"id": 1, "body": acquire(100, "p1", "k9", "work", 0)}))
        .await
        .unwrap();
    assert_eq!(granted(&mut conn, 1).await.generation, 4);
    running.shutdown().await;
}
