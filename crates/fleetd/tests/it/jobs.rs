//! Jobs: a runner's fixed work in a checkout of the job's commit, under a lease fleetd takes
//! for it; and the quiet role, which keeps excluded work off a device for a bounded while.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use fleet_proto::{Connection, Grant, JobPhase, ResponseBody, Role, SessionState};
use fleetd::server::Running;
use serde_json::{Value, json};
use tokio::net::UnixStream;

use crate::support::{TempDir, base_config, connect, error_code, next, start};

/// A repository with one commit holding `run.sh`, which prints its argument, the card it was
/// given and the job's checkout, and leaves an artifact. Returns the repository and the commit.
fn repo(dir: &TempDir, script: &str) -> (PathBuf, String) {
    let repo = dir.mkdir("src");
    let git = |args: &[&str]| {
        let out = Command::new(git_path())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"]);
    std::fs::write(repo.join("run.sh"), script).unwrap();
    git(&["add", "run.sh"]);
    git(&["commit", "-q", "-m", "one"]);
    let commit = git(&["rev-parse", "HEAD"]);
    (repo, commit)
}

const SCRIPT: &str = "echo \"arm=$1 card=$CUDA_VISIBLE_DEVICES gen=$FLEET_LEASE_GEN\"\n\
                      pwd\n\
                      printf done > \"$FLEET_JOB_ARTIFACTS/result.txt\"\n\
                      ln -s /etc/hosts \"$FLEET_JOB_ARTIFACTS/escape.txt\"\n\
                      exit 3\n";

fn git_path() -> PathBuf {
    std::env::var_os("PATH")
        .and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("git"))
                .find(|g| g.is_file())
        })
        .expect("git on PATH")
}

fn runner(name: &str, kind: &str, repo: &Path, root: &Path, extra: &str) -> String {
    format!(
        "\n[runners.{name}]\nkind = \"{kind}\"\nexe = \"/bin/sh\"\nargs = [\"run.sh\", \"{{arm}}\"]\n\
         params = [\"arm\"]\nrepo = \"{}\"\nworkdir_root = \"{}\"\ngit = \"{}\"\n{extra}\n",
        repo.display(),
        root.display(),
        git_path().display()
    )
}

const GPU: &str = r#"
[resources.gpu0]
kind = "gpu"
grant_env = { CUDA_VISIBLE_DEVICES = "{slot}" }
"#;

fn config(dir: &TempDir, rest: &str) -> String {
    format!(
        "{}\n[leases]\nttl_s = 20\nkeepalive_s = 1\n{rest}",
        base_config(dir)
    )
}

fn holder(pid: u32) -> Value {
    json!({"boot_id": "elsewhere", "pid": pid, "start_ticks": 1, "project": "p1", "issue": 7})
}

fn submit(runner: &str, commit: &str, arm: &str, key: &str) -> Value {
    json!({"op": "job_submit", "runner": runner, "params": {"arm": arm}, "commit": commit,
           "deadline": now() + 600, "holder": holder(100), "priority": "work", "key": key})
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

async fn ask(conn: &mut Connection<UnixStream>, id: u64, body: Value) -> ResponseBody {
    conn.send(&json!({"id": id, "body": body})).await.unwrap();
    let resp = next(conn).await;
    assert_eq!(resp.id, id);
    resp.body
}

async fn submitted(conn: &mut Connection<UnixStream>, id: u64, body: Value) -> (String, String) {
    match ask(conn, id, body).await {
        ResponseBody::Submitted { job, token } => (job.into_string(), token.as_str().to_owned()),
        other => panic!("expected submitted, got {other:?}"),
    }
}

/// A job's whole `job_wait` stream: its output, its artifacts, and its end.
async fn wait_job(
    conn: &mut Connection<UnixStream>,
    id: u64,
    job: &str,
) -> (String, Vec<(String, String)>, fleet_proto::JobEnd) {
    conn.send(&json!({"id": id, "body": {"op": "job_wait", "job": job}}))
        .await
        .unwrap();
    let (mut out, mut artifacts) = (String::new(), Vec::new());
    loop {
        let resp = tokio::time::timeout(
            Duration::from_secs(60),
            conn.recv::<fleet_proto::Response>(),
        )
        .await
        .expect("the job did not end")
        .unwrap()
        .unwrap();
        if resp.id != id {
            continue;
        }
        match resp.body {
            ResponseBody::Event { data } => out.push_str(&data),
            ResponseBody::Artifact(a) => artifacts.push((a.name.into_string(), a.data)),
            ResponseBody::JobEnd(end) => return (out, artifacts, end),
            other => panic!("unexpected frame {other:?}"),
        }
    }
}

async fn status(conn: &mut Connection<UnixStream>, id: u64, job: &str) -> fleet_proto::JobInfo {
    match ask(conn, id, json!({"op": "job_status", "job": job})).await {
        ResponseBody::Job(info) => info,
        other => panic!("expected a job, got {other:?}"),
    }
}

async fn lease_conn(running: &Running) -> Connection<UnixStream> {
    let (conn, role) = connect(running, Role::Lease).await;
    assert_eq!(role, Role::Lease);
    conn
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_runs_its_commit_under_a_lease_and_reports_its_output_artifacts_and_record() {
    let dir = TempDir::new();
    let (src, commit) = repo(&dir, SCRIPT);
    let root = dir.mkdir("jobs");
    let running = start(&config(
        &dir,
        &format!("{GPU}{}", runner("arm", "gpu", &src, &root, "")),
    ))
    .await;
    let mut conn = lease_conn(&running).await;
    let (job, _) = submitted(&mut conn, 1, submit("arm", &commit, "identity-3", "k1")).await;
    assert!(job.starts_with("j-"), "{job}");
    let (out, artifacts, end) = wait_job(&mut conn, 2, &job).await;
    assert!(out.contains("arm=identity-3 card=0 gen=1"), "{out}");
    let checkout = root.canonicalize().unwrap().join("arm").join(&job);
    assert!(out.contains(&checkout.display().to_string()), "{out}");
    assert_eq!(end.state, SessionState::Exited { code: 3 });
    assert_eq!((end.record.resource.as_str(), end.record.slot), ("gpu0", 0));
    // The symlink a job left is never followed.
    assert_eq!(
        artifacts,
        [("result.txt".to_owned(), "ZG9uZQ==".to_owned())]
    );
    assert!(
        !checkout.exists(),
        "the checkout is removed once the job ends"
    );

    let info = status(&mut conn, 3, &job).await;
    assert_eq!(info.phase, JobPhase::Ended);
    assert_eq!(info.issue, Some(7));
    assert!(info.record.is_some());
    // The slot is free again: the lease went with the job.
    let listed = ask(&mut conn, 4, json!({"op": "leases"})).await;
    let ResponseBody::Leases { resources, leases } = listed else {
        panic!()
    };
    assert_eq!((resources[0].held, leases.len()), (0, 0));
    // A monitor sees the job without its project or issue.
    let (mut monitor, _) = connect(&running, Role::Monitor).await;
    let ResponseBody::Jobs { jobs } = ask(&mut monitor, 1, json!({"op": "jobs"})).await else {
        panic!()
    };
    assert_eq!(
        (jobs.len(), jobs[0].project.as_ref(), jobs[0].issue),
        (1, None, None)
    );
    let refused = ask(&mut monitor, 2, submit("arm", &commit, "x", "k9")).await;
    assert_eq!(error_code(&refused), "unauthorized");
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parameters_are_only_the_runners_own_and_cannot_read_as_options_or_paths_out() {
    let dir = TempDir::new();
    let (src, commit) = repo(&dir, SCRIPT);
    let root = dir.mkdir("jobs");
    let running = start(&config(
        &dir,
        &format!("{GPU}{}", runner("arm", "gpu", &src, &root, "")),
    ))
    .await;
    let mut conn = lease_conn(&running).await;
    for (i, arm) in [
        "-rf",
        "../../etc",
        "/etc/passwd",
        "a b",
        "x;rm",
        "a/../../b",
    ]
    .into_iter()
    .enumerate()
    {
        let body = submit("arm", &commit, arm, &format!("bad{i}"));
        assert_eq!(
            error_code(&ask(&mut conn, 1, body).await),
            "bad_request",
            "{arm}"
        );
    }
    let mut extra = submit("arm", &commit, "ok", "extra");
    extra["params"]["shell"] = json!("1");
    assert_eq!(error_code(&ask(&mut conn, 2, extra).await), "bad_request");
    let mut missing = submit("arm", &commit, "ok", "missing");
    missing["params"] = json!({});
    assert_eq!(error_code(&ask(&mut conn, 3, missing).await), "bad_request");
    let mut past = submit("arm", &commit, "ok", "past");
    past["deadline"] = json!(1);
    assert_eq!(error_code(&ask(&mut conn, 4, past).await), "bad_request");
    let unknown = submit("nope", &commit, "ok", "unknown");
    assert_eq!(error_code(&ask(&mut conn, 5, unknown).await), "not_found");
    // A ref that is not a full commit id never decodes.
    let mut short = submit("arm", &commit, "ok", "short");
    short["commit"] = json!("HEAD");
    conn.send(&json!({"id": 6, "body": short})).await.unwrap();
    let resp = next(&mut conn).await;
    assert_eq!((resp.id, error_code(&resp.body)), (0, "bad_request"));
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retried_submit_gets_its_job_back_and_another_client_cannot_name_it() {
    let dir = TempDir::new();
    let (src, commit) = repo(&dir, "sleep 1\n");
    let root = dir.mkdir("jobs");
    let running = start(&config(
        &dir,
        &format!("{GPU}{}", runner("arm", "gpu", &src, &root, "")),
    ))
    .await;
    let mut conn = lease_conn(&running).await;
    let first = submitted(&mut conn, 1, submit("arm", &commit, "a", "k1")).await;
    let again = submitted(&mut conn, 2, submit("arm", &commit, "a", "k1")).await;
    assert_eq!(first, again);
    let mut other = Connection::new(UnixStream::connect(running.socket()).await.unwrap());
    other
        .client_hello_as(fleet_proto::Hello {
            protocol_version: fleet_proto::PROTOCOL_VERSION,
            role: Role::Lease,
            revision: fleet_proto::PROTOCOL_REVISION,
            client: Some("other".parse().unwrap()),
        })
        .await
        .unwrap();
    let stolen = ask(&mut other, 1, submit("arm", &commit, "a", "k1")).await;
    assert_eq!(error_code(&stolen), "forbidden");
    // A tick's acquire cannot name the job's lease by its key.
    let acquire = json!({"op": "lease_acquire", "kind": "gpu", "holder": holder(100),
                         "priority": "work", "key": first.0});
    assert_eq!(error_code(&ask(&mut conn, 3, acquire).await), "forbidden");
    let wrong = json!({"op": "job_cancel", "job": first.0, "token": "0".repeat(32)});
    assert_eq!(error_code(&ask(&mut conn, 4, wrong).await), "not_found");
    let (_, _, end) = wait_job(&mut conn, 5, &first.0).await;
    assert_eq!(end.state, SessionState::Exited { code: 0 });
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jobs_queue_for_the_slot_in_order_and_a_queued_one_can_be_cancelled_or_run_out() {
    let dir = TempDir::new();
    let (src, commit) = repo(&dir, "sleep 2\necho ran $1\n");
    let root = dir.mkdir("jobs");
    let running = start(&config(
        &dir,
        &format!("{GPU}{}", runner("arm", "gpu", &src, &root, "")),
    ))
    .await;
    let mut conn = lease_conn(&running).await;
    let (a, _) = submitted(&mut conn, 1, submit("arm", &commit, "a", "ka")).await;
    let (b, _) = submitted(&mut conn, 2, submit("arm", &commit, "b", "kb")).await;
    let (c, c_token) = submitted(&mut conn, 3, submit("arm", &commit, "c", "kc")).await;
    let mut short = submit("arm", &commit, "d", "kd");
    short["deadline"] = json!(now() + 1);
    let (d, _) = submitted(&mut conn, 4, short).await;
    assert_eq!(status(&mut conn, 5, &b).await.phase, JobPhase::Queued);
    let cancel = json!({"op": "job_cancel", "job": c, "token": c_token});
    assert!(matches!(
        ask(&mut conn, 6, cancel).await,
        ResponseBody::JobCancelled { .. }
    ));

    let (_, _, end_a) = wait_job(&mut conn, 7, &a).await;
    let (out_b, _, end_b) = wait_job(&mut conn, 8, &b).await;
    assert!(out_b.contains("ran b"), "{out_b}");
    assert_eq!(end_a.state, SessionState::Exited { code: 0 });
    assert_eq!(end_b.state, SessionState::Exited { code: 0 });
    assert!(
        end_b.record.wait_s >= 1,
        "b waited for a: {:?}",
        end_b.record
    );
    let (_, _, end_c) = wait_job(&mut conn, 9, &c).await;
    assert_eq!(end_c.state, SessionState::Cancelled {});
    assert_eq!(end_c.record.run_s, 0);
    let info_d = status(&mut conn, 10, &d).await;
    assert_eq!(info_d.phase, JobPhase::Ended);
    assert!(
        matches!(&info_d.state, Some(SessionState::Failed { message }) if message.contains("deadline")),
        "{:?}",
        info_d.state
    );
    assert_eq!(info_d.started_at, None);
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_job_is_cancelled_and_times_out_with_its_group() {
    let dir = TempDir::new();
    let (src, commit) = repo(
        &dir,
        "sleep 30 &\necho $! > \"$FLEET_JOB_ARTIFACTS/pid\"\nsleep 30\n",
    );
    let root = dir.mkdir("jobs");
    let toml = format!(
        "{GPU}{}{}",
        runner("arm", "gpu", &src, &root, ""),
        runner("short", "gpu", &src, &root, "timeout_s = 2")
    );
    let running = start(&config(&dir, &toml)).await;
    let mut conn = lease_conn(&running).await;
    let (job, token) = submitted(&mut conn, 1, submit("arm", &commit, "a", "k1")).await;
    crate::support::eventually("the job runs", || {
        root.join("arm").join(&job).join("run.sh").exists()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let cancel = json!({"op": "job_cancel", "job": job, "token": token});
    assert!(matches!(
        ask(&mut conn, 2, cancel).await,
        ResponseBody::JobCancelled { .. }
    ));
    let (_, artifacts, end) = wait_job(&mut conn, 3, &job).await;
    assert_eq!(end.state, SessionState::Cancelled {});
    let (_, pid) = artifacts
        .iter()
        .find(|(n, _)| n == "pid")
        .expect("pid artifact");
    let pid: i32 = String::from_utf8(decode(pid))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    crate::support::eventually("the job's helper is gone", || !crate::support::alive(pid)).await;

    let (late, _) = submitted(&mut conn, 4, submit("short", &commit, "a", "k2")).await;
    let (_, _, end) = wait_job(&mut conn, 5, &late).await;
    assert_eq!(end.state, SessionState::TimedOut {});
    running.shutdown().await;
}

fn decode(b64: &str) -> Vec<u8> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bits = 0u32;
    let mut n = 0;
    let mut out = Vec::new();
    for c in b64.bytes().filter(|&c| c != b'=') {
        let v = u32::try_from(ALPHABET.iter().position(|&a| a == c).unwrap()).unwrap();
        bits = (bits << 6) | v;
        n += 6;
        if n >= 8 {
            n -= 8;
            out.push(u8::try_from((bits >> n) & 0xff).unwrap());
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checkout_neither_recurses_into_submodules_nor_survives_a_missing_commit() {
    let dir = TempDir::new();
    let (src, _) = repo(&dir, "ls -A sub\n");
    let sub = dir.mkdir("subsrc");
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "s",
        ],
    ] {
        assert!(
            Command::new(git_path())
                .args(args)
                .current_dir(&sub)
                .status()
                .unwrap()
                .success()
        );
    }
    let git = |args: &[&str]| {
        let out = Command::new(git_path())
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "protocol.file.allow=always",
            ])
            .args(args)
            .current_dir(&src)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["submodule", "add", "-q", &sub.display().to_string(), "sub"]);
    git(&["commit", "-q", "-m", "with a submodule"]);
    let commit = git(&["rev-parse", "HEAD"]);
    let root = dir.mkdir("jobs");
    let running = start(&config(
        &dir,
        &format!("{GPU}{}", runner("arm", "gpu", &src, &root, "")),
    ))
    .await;
    let mut conn = lease_conn(&running).await;
    let (job, _) = submitted(&mut conn, 1, submit("arm", &commit, "a", "k1")).await;
    let (out, _, end) = wait_job(&mut conn, 2, &job).await;
    assert_eq!(end.state, SessionState::Exited { code: 0 });
    assert!(!out.contains(".git"), "the submodule stayed empty: {out}");

    let missing = "0123456789abcdef0123456789abcdef01234567";
    let (job, _) = submitted(&mut conn, 3, submit("arm", missing, "a", "k2")).await;
    let (_, _, end) = wait_job(&mut conn, 4, &job).await;
    assert!(
        matches!(&end.state, SessionState::Failed { message } if message.contains("no branch")),
        "{:?}",
        end.state
    );
    running.shutdown().await;
}

// ---- the quiet role ----

const QUIET: &str = r#"
[resources.build0]
kind = "build"
slots = 2

[resources.quiet]
kind = "quiet"
quiet_wait_s = 2
"#;

fn acquire(kind: &str, pid: u32, key: &str, wait_s: u64) -> Value {
    json!({"op": "lease_acquire", "kind": kind, "holder": holder(pid), "priority": "work",
           "key": key, "wait_s": wait_s})
}

async fn granted(conn: &mut Connection<UnixStream>, id: u64) -> Result<Grant, String> {
    loop {
        let resp = next(conn).await;
        if resp.id != id {
            continue;
        }
        match resp.body {
            ResponseBody::Waiting {} => {}
            ResponseBody::Granted(g) => return Ok(g),
            ResponseBody::Error(e) => return Err(e.code.as_str().to_owned()),
            other => panic!("unexpected {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quiet_lease_waits_for_running_builds_and_keeps_new_ones_off_the_device() {
    let dir = TempDir::new();
    let running = start(&config(&dir, QUIET)).await;
    let mut conn = lease_conn(&running).await;
    conn.send(&json!({"id": 1, "body": acquire("build", 100, "b1", 0)}))
        .await
        .unwrap();
    let build = granted(&mut conn, 1).await.unwrap();
    // A build waiting for a slot of its own is sent elsewhere once a quiet lease waits.
    let mut tick = lease_conn(&running).await;
    tick.send(&json!({"id": 1, "body": acquire("quiet", 101, "q1", 60)}))
        .await
        .unwrap();
    let mut other = lease_conn(&running).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    other
        .send(&json!({"id": 1, "body": acquire("build", 102, "b2", 60)}))
        .await
        .unwrap();
    assert_eq!(granted(&mut other, 1).await.unwrap_err(), "busy");
    let release =
        json!({"op": "lease_release", "lease": build.lease, "token": build.token.as_str()});
    conn.send(&json!({"id": 2, "body": release})).await.unwrap();
    let quiet = granted(&mut tick, 1).await.unwrap();
    assert_eq!(quiet.resource.as_str(), "quiet");
    // While it is held, a build is busy at once, whatever it would wait.
    other
        .send(&json!({"id": 2, "body": acquire("build", 102, "b3", 60)}))
        .await
        .unwrap();
    assert_eq!(granted(&mut other, 2).await.unwrap_err(), "busy");
    let release =
        json!({"op": "lease_release", "lease": quiet.lease, "token": quiet.token.as_str()});
    tick.send(&json!({"id": 2, "body": release})).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    other
        .send(&json!({"id": 3, "body": acquire("build", 102, "b4", 0)}))
        .await
        .unwrap();
    assert!(granted(&mut other, 3).await.is_ok());
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quiet_waiter_is_turned_away_at_quiet_wait_s_and_the_build_it_held_back_runs() {
    let dir = TempDir::new();
    let (src, commit) = repo(&dir, "echo built\n");
    let root = dir.mkdir("jobs");
    let toml = format!("{QUIET}{}", runner("make", "build", &src, &root, ""));
    let running = start(&config(&dir, &toml)).await;
    let mut conn = lease_conn(&running).await;
    conn.send(&json!({"id": 1, "body": acquire("build", 100, "b1", 0)}))
        .await
        .unwrap();
    let _build = granted(&mut conn, 1).await.unwrap();
    let mut tick = lease_conn(&running).await;
    let asked = Instant::now();
    tick.send(&json!({"id": 1, "body": acquire("quiet", 101, "q1", 600)}))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    // A build job queues behind the quiet waiter, though a slot is free.
    let (job, _) = submitted(&mut conn, 2, submit("make", &commit, "x", "j1")).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(status(&mut conn, 3, &job).await.phase, JobPhase::Queued);
    assert_eq!(granted(&mut tick, 1).await.unwrap_err(), "busy");
    let waited = asked.elapsed();
    assert!(
        waited >= Duration::from_secs(2) && waited < Duration::from_secs(10),
        "{waited:?}"
    );
    let (out, _, end) = wait_job(&mut conn, 4, &job).await;
    assert_eq!(end.state, SessionState::Exited { code: 0 }, "{out}");
    // Asked again at once, as the hub places a wait again, it neither waits nor holds builds
    // back: the bound is the holder's, not the request's.
    tick.send(&json!({"id": 2, "body": acquire("quiet", 101, "q2", 600)}))
        .await
        .unwrap();
    assert_eq!(granted(&mut tick, 2).await.unwrap_err(), "busy");
    conn.send(&json!({"id": 5, "body": acquire("build", 103, "b2", 0)}))
        .await
        .unwrap();
    assert!(
        granted(&mut conn, 5).await.is_ok(),
        "a build still gets its slot"
    );
    running.shutdown().await;
}

// ---- records ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn records_sample_each_resource_with_its_card_and_the_runner_holding_it() {
    let dir = TempDir::new();
    let (src, commit) = repo(&dir, "sleep 3\n");
    let root = dir.mkdir("jobs");
    let probe = dir.script("probe.sh", "echo '0, Card, 75, 1000, 500, 60'\n");
    let toml = format!(
        "[metrics]\nsample_interval_s = 1\ngpu_probe = [\"/bin/sh\", \"{}\"]\n{}\ngpu = 0\n{}",
        probe.display(),
        GPU,
        runner("arm", "gpu", &src, &root, "")
    );
    let running = start(&config(&dir, &toml)).await;
    let mut conn = lease_conn(&running).await;
    let since = now();
    let (job, _) = submitted(&mut conn, 1, submit("arm", &commit, "a", "k1")).await;
    let (_, _, end) = wait_job(&mut conn, 2, &job).await;
    assert_eq!(end.state, SessionState::Exited { code: 0 });
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let (mut monitor, _) = connect(&running, Role::Monitor).await;
    let ResponseBody::Records { samples } =
        ask(&mut monitor, 1, json!({"op": "records", "since": since})).await
    else {
        panic!()
    };
    assert!(samples.len() >= 3, "{samples:?}");
    assert!(samples.windows(2).all(|w| w[0].at <= w[1].at));
    assert!(
        samples
            .iter()
            .all(|s| s.resource.as_str() == "gpu0" && s.at >= since)
    );
    assert!(
        samples.iter().any(|s| s.util_percent == Some(75.0)),
        "{samples:?}"
    );
    let busy: Vec<_> = samples.iter().filter(|s| s.busy_slots == 1).collect();
    assert!(!busy.is_empty(), "{samples:?}");
    assert!(busy.iter().all(|s| s.holders.len() == 1));
    assert!(
        busy.iter()
            .any(|s| s.runners.iter().any(|r| r.as_str() == "arm"))
    );
    assert!(samples.last().unwrap().busy_slots == 0);
    let ResponseBody::Records { samples: none } = ask(
        &mut monitor,
        2,
        json!({"op": "records", "since": now() + 100}),
    )
    .await
    else {
        panic!()
    };
    assert!(none.is_empty());
    running.shutdown().await;
}

/// Starts a slow job, then stops fleetd under it: the job's checkout and its runner's pid.
async fn left_running(
    toml: &str,
    dir: &TempDir,
    root: &Path,
    commit: &str,
    key: &str,
) -> (PathBuf, i32) {
    let running = start(toml).await;
    let mut conn = lease_conn(&running).await;
    let (job, _) = submitted(&mut conn, 1, submit("arm", commit, "a", key)).await;
    let pid_file = dir.join(&format!("state/jobs/{job}/artifacts/pid"));
    crate::support::eventually("the job runs", || pid_file.exists()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let pid = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    drop(conn);
    running.shutdown().await;
    (root.canonicalize().unwrap().join("arm").join(job), pid)
}

/// The held slots of the only resource, and the state of `job`, after a start of `toml`.
async fn after_restart(toml: &str, job: &str) -> (u32, Option<SessionState>) {
    let running = start(toml).await;
    let mut conn = lease_conn(&running).await;
    let info = status(&mut conn, 1, job).await;
    let ResponseBody::Leases { resources, .. } = ask(&mut conn, 2, json!({"op": "leases"})).await
    else {
        panic!()
    };
    drop(conn);
    running.shutdown().await;
    (resources[0].held, info.state)
}

fn kill(pid: i32) {
    let _ = rustix::process::kill_process(
        rustix::process::Pid::from_raw(pid).unwrap(),
        rustix::process::Signal::KILL,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_stops_a_running_job_gives_its_slot_back_and_fails_it() {
    let dir = TempDir::new();
    let (src, commit) = repo(
        &dir,
        "echo $$ > \"$FLEET_JOB_ARTIFACTS/pid\"\nexec sleep 60\n",
    );
    let root = dir.mkdir("jobs");
    let toml = config(
        &dir,
        &format!("{GPU}{}", runner("arm", "gpu", &src, &root, "")),
    );
    let (checkout, pid) = left_running(&toml, &dir, &root, &commit, "k1").await;
    let job = checkout.file_name().unwrap().to_str().unwrap().to_owned();
    let (held, state) = after_restart(&toml, &job).await;
    assert!(
        matches!(&state, Some(SessionState::Failed { message }) if message.contains("restarted")),
        "{state:?}"
    );
    if cfg!(target_os = "linux") {
        assert!(!crate::support::alive(pid), "the job's runner was stopped");
        assert_eq!(held, 0, "and its slot freed");
        assert!(!checkout.exists(), "and its checkout removed");
    } else {
        // Without /proc nothing confirms the group is the runner's: it is not signalled, and
        // keeps its slot and its checkout until a later start finds it gone.
        assert!(
            crate::support::alive(pid),
            "an unconfirmed group is left alone"
        );
        assert_eq!(held, 1);
        assert!(checkout.exists());
        kill(pid);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(after_restart(&toml, &job).await.0, 0);
        assert!(!checkout.exists());
    }

    // A record from another boot names a group that may no longer be the runner's.
    let (checkout, pid) = left_running(&toml, &dir, &root, &commit, "k2").await;
    let job = checkout.file_name().unwrap().to_str().unwrap().to_owned();
    let record = dir.join(&format!("state/jobs/{job}/job.json"));
    let mut rec: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    rec["boot"] = json!("another-boot");
    std::fs::write(&record, serde_json::to_vec(&rec).unwrap()).unwrap();
    let (held, _) = after_restart(&toml, &job).await;
    assert!(
        crate::support::alive(pid),
        "a group from another boot is not signalled"
    );
    assert_eq!(held, 1, "an unconfirmed live group keeps its slot");
    assert!(checkout.exists(), "and its checkout");
    kill(pid);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        after_restart(&toml, &job).await.0,
        0,
        "freed once it is gone"
    );
    assert!(!checkout.exists());
}
