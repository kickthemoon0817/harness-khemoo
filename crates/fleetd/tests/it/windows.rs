//! fleetd on Windows, with Windows' own programs for agents: the named pipe, a dispatch through
//! the gate into a Job Object, a cancel and a timeout ending everything the agent started, the
//! sandbox's environment, a batch file's arguments, the private state directory, a local
//! holder's lease, the ssh relay, and a job's runner.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use fleet_proto::{Connection, Family, Response, ResponseBody, Role, SessionState};
use fleetd::config::Config;
use fleetd::server::Running;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};

static NEXT: AtomicU32 = AtomicU32::new(0);

/// A directory removed on drop, by its long name: Windows hands out the short one for `%TEMP%`.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let base = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let base = PathBuf::from(base.to_str().unwrap().trim_start_matches(r"\\?\"));
        let path = base.join(format!(
            "fdw{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn join(&self, p: &str) -> PathBuf {
        self.0.join(p)
    }

    fn mkdir(&self, p: &str) -> PathBuf {
        let path = self.join(p);
        std::fs::create_dir_all(&path).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn system32(exe: &str) -> String {
    format!(r"{}\System32\{exe}", std::env::var("SystemRoot").unwrap())
}

/// A config for `dir` on a pipe of its own, with a short kill grace.
fn config(dir: &TempDir, rest: &str) -> String {
    format!(
        "device = \"dev-w\"\nstate_dir = '{}'\nkill_grace_s = 1\n\n[unix]\nsocket = '\\\\.\\pipe\\fleetd-it-{}-{}'\n{rest}",
        dir.join("state").display(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
    )
}

/// An adapter `name` running `exe` with `args`, rooted at `root`.
fn adapter(name: &str, exe: &str, args: &[&str], root: &Path, extra: &str) -> String {
    format!(
        "\n[adapters.{name}]\nexe = '{exe}'\nargs = {}\nworkdir_roots = ['{}']\nmatch_exe = [\"fleetd-test-none\"]\n{extra}\n",
        serde_json::to_string(args).unwrap(),
        root.display()
    )
}

async fn start(toml: &str) -> Running {
    let mut cfg = Config::parse(toml).unwrap();
    cfg.gate = PathBuf::from(env!("CARGO_BIN_EXE_fleetd"));
    let tls = fleetd::tls::load(&cfg).unwrap();
    fleetd::server::start(cfg, tls).await.unwrap()
}

async fn connect(running: &Running, role: Role) -> Connection<fleet_win::pipe::Stream> {
    let pipe = fleet_win::pipe::connect(running.socket().to_str().unwrap())
        .await
        .unwrap();
    let mut conn = Connection::new(pipe);
    assert_eq!(conn.client_hello(role).await.unwrap().role, role);
    conn
}

async fn next<T: AsyncRead + AsyncWrite + Unpin>(conn: &mut Connection<T>) -> Response {
    tokio::time::timeout(Duration::from_secs(60), conn.recv::<Response>())
        .await
        .expect("no response within 60s")
        .unwrap()
        .expect("connection closed")
}

async fn ask<T: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<T>,
    id: u64,
    body: Value,
) -> ResponseBody {
    conn.send(&json!({"id": id, "body": body})).await.unwrap();
    loop {
        let resp = next(conn).await;
        if resp.id == id {
            return resp.body;
        }
    }
}

async fn dispatch<T: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<T>,
    spec: Value,
) -> Result<String, ResponseBody> {
    let mut body = json!({"op": "dispatch"});
    body.as_object_mut()
        .unwrap()
        .extend(spec.as_object().unwrap().clone());
    match ask(conn, 1, body).await {
        ResponseBody::Dispatched { session } => Ok(session.into_string()),
        other => Err(other),
    }
}

/// A session's whole output and its end, over `wait`.
async fn wait<T: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<T>,
    session: &str,
) -> (String, SessionState) {
    conn.send(&json!({"id": 9, "body": {"op": "wait", "session": session}}))
        .await
        .unwrap();
    let mut out = String::new();
    loop {
        let resp = next(conn).await;
        match resp.body {
            ResponseBody::Event { data } => out.push_str(&data),
            ResponseBody::End { state } => return (out, state),
            other => panic!("unexpected frame in a stream: {other:?}"),
        }
    }
}

fn error_code(body: &ResponseBody) -> &'static str {
    match body {
        ResponseBody::Error(e) => e.code.as_str(),
        other => panic!("expected an error, got {other:?}"),
    }
}

async fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_over_the_pipe_reports_a_windows_device() {
    let dir = TempDir::new();
    let running = start(&config(&dir, "")).await;
    let mut conn = connect(&running, Role::Monitor).await;
    let ResponseBody::Status(report) = ask(&mut conn, 1, json!({"op": "status"})).await else {
        panic!("expected a status");
    };
    let platform = report.device.platform.expect("a platform record");
    assert_eq!(platform.family, Family::Windows);
    assert!(!platform.capabilities.procfs);
    assert!(
        fleet_win::acl::dir_not_private(&dir.join("state"))
            .unwrap()
            .is_none(),
        "fleetd made its state directory private"
    );
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dispatch_reaches_its_agent_through_the_gate_with_the_prompt_whole() {
    let dir = TempDir::new();
    let root = dir.mkdir("work");
    // findstr prints each line of its stdin that matches: here, every one.
    let echo = adapter("echo", &system32("findstr.exe"), &["/r", "."], &root, "");
    let running = start(&config(&dir, &echo)).await;
    let mut conn = connect(&running, Role::Dispatch).await;
    let session = dispatch(
        &mut conn,
        json!({"adapter": "echo", "workdir": root.display().to_string(),
               "prompt": "first line\nsecond line\n"}),
    )
    .await
    .unwrap();
    let (out, state) = wait(&mut conn, &session).await;
    assert_eq!(state, SessionState::Exited { code: 0 });
    let lines: Vec<&str> = out.lines().map(str::trim_end).collect();
    assert_eq!(lines, ["first line", "second line"], "{out:?}");
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_agent_gets_the_sandbox_environment_only() {
    let dir = TempDir::new();
    let root = dir.mkdir("work");
    let env = adapter(
        "env",
        &system32("cmd.exe"),
        &["/d", "/c", "set"],
        &root,
        "env = { FLEET_TEST_STATIC = \"yes\" }",
    );
    let running = start(&config(&dir, &env)).await;
    let mut conn = connect(&running, Role::Dispatch).await;
    let session = dispatch(
        &mut conn,
        json!({"adapter": "env", "workdir": root.display().to_string(), "prompt": "x"}),
    )
    .await
    .unwrap();
    let (out, state) = wait(&mut conn, &session).await;
    assert_eq!(state, SessionState::Exited { code: 0 });
    let names: Vec<String> = out
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, _)| k.to_ascii_uppercase())
        .collect();
    for want in [
        "PATH",
        "SYSTEMROOT",
        "FLEET_SESSION",
        "FLEET_ADAPTER",
        "FLEET_TEST_STATIC",
        "NODEFAULTCURRENTDIRECTORYINEXEPATH",
    ] {
        assert!(names.iter().any(|n| n == want), "{want} missing: {out}");
    }
    // Set in this process's environment, which the agent's is cleared of.
    for absent in ["USERNAME", "COMPUTERNAME", "CARGO"] {
        assert!(!names.iter().any(|n| n == absent), "{absent} leaked: {out}");
    }
    running.shutdown().await;
}

/// An agent, cmd, that starts a child of its own, ping, which runs for two minutes.
fn spawner(root: &Path, extra: &str) -> String {
    adapter(
        "spawner",
        &system32("cmd.exe"),
        &["/d", "/c", "ping -n 120 127.0.0.1 >NUL"],
        root,
        extra,
    )
}

/// The session's pid, its gate's.
async fn pid_of<T: AsyncRead + AsyncWrite + Unpin>(conn: &mut Connection<T>, session: &str) -> u32 {
    let ResponseBody::Sessions { sessions, .. } = ask(conn, 3, json!({"op": "sessions"})).await
    else {
        panic!("expected sessions");
    };
    sessions
        .iter()
        .find(|s| s.id.as_str() == session)
        .and_then(|s| s.pid)
        .expect("the session runs")
}

/// The ping a [`spawner`] agent under `gate` started, two generations down, with its creation
/// time. Windows records a parent as a bare pid, which a process started after that parent
/// ended may hold, so an unrelated process that outlived its parent can look like the gate's
/// grandchild, and no job ends it. Only a ping counts, and only through parents that started no
/// later than their children.
async fn grandchild_of(gate: u32) -> (u32, u64) {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    let mut found = None;
    eventually("the agent's child", || {
        let mut sys = System::new();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing(),
        );
        let parent_of = |pid: Pid| {
            let child = sys.process(pid)?;
            let parent = child.parent()?;
            (sys.process(parent)?.start_time() <= child.start_time()).then_some(parent)
        };
        found = sys
            .processes()
            .iter()
            .filter(|(_, p)| p.name().eq_ignore_ascii_case("ping.exe"))
            .find(|(pid, _)| {
                parent_of(**pid)
                    .and_then(parent_of)
                    .is_some_and(|g| g.as_u32() == gate)
            })
            .map(|(pid, p)| (pid.as_u32(), p.start_time()));
        found.is_some()
    })
    .await;
    found.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_ends_everything_the_agent_started() {
    let dir = TempDir::new();
    let root = dir.mkdir("work");
    let running = start(&config(&dir, &spawner(&root, ""))).await;
    let mut conn = connect(&running, Role::Dispatch).await;
    let session = dispatch(
        &mut conn,
        json!({"adapter": "spawner", "workdir": root.display().to_string(), "prompt": "x"}),
    )
    .await
    .unwrap();
    let (child, start) = grandchild_of(pid_of(&mut conn, &session).await).await;
    assert!(
        fleet_win::identity::alive(child, start),
        "the agent's child runs"
    );
    let body = ask(&mut conn, 2, json!({"op": "cancel", "session": session})).await;
    assert!(matches!(body, ResponseBody::Cancelled { .. }), "{body:?}");
    let (_, state) = wait(&mut conn, &session).await;
    assert_eq!(state, SessionState::Cancelled {});
    eventually("the agent's child to end with its job", || {
        !fleet_win::identity::alive(child, start)
    })
    .await;
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timeout_ends_the_job() {
    let dir = TempDir::new();
    let root = dir.mkdir("work");
    let running = start(&config(&dir, &spawner(&root, "timeout_s = 5"))).await;
    let mut conn = connect(&running, Role::Dispatch).await;
    let session = dispatch(
        &mut conn,
        json!({"adapter": "spawner", "workdir": root.display().to_string(), "prompt": "x"}),
    )
    .await
    .unwrap();
    let (child, start) = grandchild_of(pid_of(&mut conn, &session).await).await;
    let (_, state) = wait(&mut conn, &session).await;
    assert_eq!(state, SessionState::TimedOut {});
    eventually("the agent's child to end with its job", || {
        !fleet_win::identity::alive(child, start)
    })
    .await;
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_file_never_gets_a_workdir_cmd_would_read_as_its_own() {
    let dir = TempDir::new();
    let root = dir.mkdir("work");
    let plain = dir.mkdir(r"work\plain dir");
    let amp = dir.mkdir(r"work\a&calc");
    let script = dir.join("agent.cmd");
    std::fs::write(&script, "@echo arg=%~1\r\n").unwrap();
    let shim = adapter("shim", script.to_str().unwrap(), &["{workdir}"], &root, "");
    let running = start(&config(&dir, &shim)).await;
    let mut conn = connect(&running, Role::Dispatch).await;
    let session = dispatch(
        &mut conn,
        json!({"adapter": "shim", "workdir": plain.display().to_string(), "prompt": "x"}),
    )
    .await
    .unwrap();
    let (out, state) = wait(&mut conn, &session).await;
    assert_eq!(state, SessionState::Exited { code: 0 });
    assert!(out.contains(&format!("arg={}", plain.display())), "{out}");
    let refused = dispatch(
        &mut conn,
        json!({"adapter": "shim", "workdir": amp.display().to_string(), "prompt": "x"}),
    )
    .await
    .unwrap_err();
    assert_eq!(error_code(&refused), "forbidden");
    running.shutdown().await;

    let fixed = adapter("shim", script.to_str().unwrap(), &["100%"], &root, "");
    let err = Config::parse(&config(&dir, &fixed))
        .unwrap_err()
        .to_string();
    assert!(err.contains("adapters.shim.args"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workdir_must_be_absolute_on_this_device() {
    let dir = TempDir::new();
    let root = dir.mkdir("work");
    let echo = adapter("echo", &system32("findstr.exe"), &["/r", "."], &root, "");
    let running = start(&config(&dir, &echo)).await;
    let mut conn = connect(&running, Role::Dispatch).await;
    // `/work` is absolute on the wire, and relative to the current drive here.
    let refused = dispatch(
        &mut conn,
        json!({"adapter": "echo", "workdir": "/work", "prompt": "x"}),
    )
    .await
    .unwrap_err();
    assert_eq!(error_code(&refused), "bad_request");
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_state_dir_others_may_open_is_refused() {
    let dir = TempDir::new();
    let state = dir.mkdir("state");
    let granted = Command::new(system32("icacls.exe"))
        .arg(&state)
        .args(["/grant", "*S-1-5-32-545:(OI)(CI)R"])
        .output()
        .unwrap();
    assert!(granted.status.success(), "{granted:?}");
    let cfg = Config::parse(&config(&dir, "")).unwrap();
    let err = match fleetd::server::start(cfg, None).await {
        Ok(_) => panic!("fleetd started on a state directory the Users group may read"),
        Err(e) => format!("{e:#}"),
    };
    assert!(err.contains("S-1-5-32-545"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_fleetd_on_the_same_pipe_does_not_start() {
    let dir = TempDir::new();
    let toml = config(&dir, "");
    let running = start(&toml).await;
    let other = TempDir::new();
    let mut cfg = Config::parse(&config(&other, "")).unwrap();
    cfg.unix.socket = running.socket().to_owned();
    let err = match fleetd::server::start(cfg, None).await {
        Ok(_) => panic!("two fleetds shared a pipe"),
        Err(e) => format!("{e:#}"),
    };
    assert!(err.contains("the pipe exists"), "{err}");
    running.shutdown().await;
}

fn holder(boot: &str, pid: u32, start: u64) -> Value {
    json!({"boot_id": boot, "pid": pid, "start_ticks": start, "project": "p1", "issue": 7})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cpu_lease_is_for_a_live_holder_on_this_device_only() {
    let dir = TempDir::new();
    let running = start(&config(&dir, "\n[resources.cpu0]\nkind = \"cpu\"\n")).await;
    let mut conn = connect(&running, Role::Lease).await;
    // The boot is a secret of fleetd's state, which only a process of its user can read.
    let kept = dir.join(r"state\boot");
    let file = std::fs::File::open(&kept).unwrap();
    assert_eq!(fleet_win::acl::not_private(&file).unwrap(), None);
    let text = std::fs::read_to_string(&kept).unwrap();
    let boot = format!("epoch-{}", text.split_whitespace().nth(1).unwrap());
    let me = std::process::id();
    let created = fleet_win::identity::start_time(me).unwrap();
    let acquire = |holder: Value, key: &str| {
        json!({"op": "lease_acquire", "kind": "cpu", "holder": holder, "priority": "work",
               "key": key})
    };
    let granted = ask(&mut conn, 1, acquire(holder(&boot, me, created), "k1")).await;
    assert!(matches!(granted, ResponseBody::Granted(_)), "{granted:?}");
    // The same pid, another creation time: another process.
    let impostor = ask(&mut conn, 2, acquire(holder(&boot, me, created + 1), "k2")).await;
    assert_eq!(error_code(&impostor), "forbidden");
    let elsewhere = ask(
        &mut conn,
        3,
        acquire(holder("elsewhere", me, created), "k3"),
    )
    .await;
    assert_eq!(error_code(&elsewhere), "forbidden");
    // What a client elsewhere could know of this machine names no holder here.
    let host = sysinfo::System::host_name().unwrap().to_ascii_lowercase();
    let guessed = ask(
        &mut conn,
        4,
        acquire(holder(&format!("epoch-{host}"), me, created), "k4"),
    )
    .await;
    assert_eq!(error_code(&guessed), "forbidden");
    drop(conn);
    running.shutdown().await;
    // The same boot keeps its secret across a restart.
    let again = start(&config(&dir, "\n[resources.cpu0]\nkind = \"cpu\"\n")).await;
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), text);
    again.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stdio_relay_reaches_the_daemon_over_the_pipe() {
    let dir = TempDir::new();
    let toml = config(&dir, "");
    let file = dir.join("fleetd.toml");
    std::fs::write(&file, &toml).unwrap();
    let running = start(&toml).await;
    let mut relay = tokio::process::Command::new(env!("CARGO_BIN_EXE_fleetd"))
        .args(["--stdio", "--role", "monitor", "--config"])
        .arg(&file)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let io = tokio::io::join(relay.stdout.take().unwrap(), relay.stdin.take().unwrap());
    let mut conn = Connection::new(io);
    assert_eq!(
        conn.client_hello(Role::Dispatch).await.unwrap().role,
        Role::Monitor
    );
    let body = ask(&mut conn, 1, json!({"op": "status"})).await;
    assert!(matches!(body, ResponseBody::Status(_)), "{body:?}");
    drop(conn);
    let _ = relay.wait().await;
    running.shutdown().await;
}

fn git_path() -> PathBuf {
    std::env::var_os("PATH")
        .and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("git.exe"))
                .find(|g| g.is_file())
        })
        .expect("git on PATH")
}

/// A repository with one commit holding `run.cmd`, which prints its argument, the card it was
/// given and the checkout it runs in, and leaves an artifact.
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
    std::fs::write(repo.join("run.cmd"), script).unwrap();
    git(&["add", "run.cmd"]);
    git(&["commit", "-q", "-m", "one"]);
    let commit = git(&["rev-parse", "HEAD"]);
    (repo, commit)
}

const SCRIPT: &str = "@echo arm=%1 card=%CUDA_VISIBLE_DEVICES% gen=%FLEET_LEASE_GEN%\r\n\
                      @cd\r\n\
                      @echo done> \"%FLEET_JOB_ARTIFACTS%\\result.txt\"\r\n\
                      @exit /b 3\r\n";

/// Marks itself started, then waits two minutes, in a child of its own.
const SLOW: &str = "@echo started> \"%FLEET_JOB_ARTIFACTS%\\started\"\r\n\
                    @ping -n 120 127.0.0.1 >NUL\r\n";

/// A gpu resource and a runner `arm` of `src`'s `run.cmd` under `root`; `extra` adds to the runner.
/// The script is named by its path: a child finds no program in its working directory by name.
fn runner(src: &Path, root: &Path, extra: &str) -> String {
    format!(
        "\n[leases]\nttl_s = 20\n\n[resources.gpu0]\nkind = \"gpu\"\ngrant_env = {{ CUDA_VISIBLE_DEVICES = \"{{slot}}\" }}\n\n\
         [runners.arm]\nkind = \"gpu\"\nexe = '{}'\nargs = [\"/d\", \"/c\", '.\\run.cmd', \"{{arm}}\"]\n\
         params = [\"arm\"]\nrepo = '{}'\nworkdir_root = '{}'\ngit = '{}'\n{extra}\n",
        system32("cmd.exe"),
        src.display(),
        root.display(),
        git_path().display()
    )
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Submits a job of `arm`, and returns its id and token.
async fn submit<T: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<T>,
    commit: &str,
    key: &str,
) -> (String, String) {
    let submitted = ask(
        conn,
        1,
        json!({"op": "job_submit", "runner": "arm", "params": {"arm": "identity-3"},
               "commit": commit, "deadline": now() + 600, "holder": holder("elsewhere", 100, 1),
               "priority": "work", "key": key}),
    )
    .await;
    let ResponseBody::Submitted { job, token } = submitted else {
        panic!("expected submitted, got {submitted:?}");
    };
    (job.into_string(), token.as_str().to_owned())
}

/// A job's `job_wait` stream to its end: the output, the artifacts and the end.
async fn wait_job<T: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<T>,
    job: &str,
) -> (String, Vec<(String, String)>, fleet_proto::JobEnd) {
    conn.send(&json!({"id": 2, "body": {"op": "job_wait", "job": job}}))
        .await
        .unwrap();
    let (mut out, mut artifacts) = (String::new(), Vec::new());
    loop {
        let resp = next(conn).await;
        if resp.id != 2 {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_runs_its_commit_through_the_gate_and_reports_its_output_and_artifact() {
    let dir = TempDir::new();
    let (src, commit) = repo(&dir, SCRIPT);
    let root = dir.mkdir("jobs");
    let running = start(&config(&dir, &runner(&src, &root, ""))).await;
    let mut conn = connect(&running, Role::Lease).await;
    let (job, _) = submit(&mut conn, &commit, "k1").await;
    let (out, artifacts, end) = wait_job(&mut conn, &job).await;
    assert_eq!(end.state, SessionState::Exited { code: 3 }, "{out}");
    assert!(out.contains("arm=identity-3 card=0 gen=1"), "{out}");
    assert!(
        out.contains(job.as_str()),
        "the runner ran in its checkout: {out}"
    );
    let names: Vec<&str> = artifacts.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["result.txt"]);
    // "done\r\n", base64.
    assert_eq!(artifacts[0].1, "ZG9uZQ0K");
    assert!(
        !root.join("arm").join(&job).exists(),
        "the checkout is removed once the job ends"
    );
    running.shutdown().await;
}

/// The checkout of `job`, which Windows cannot remove while a process works in it.
fn checkout(root: &Path, job: &str) -> PathBuf {
    root.join("arm").join(job)
}

async fn started(dir: &TempDir, job: &str) {
    let marker = dir.join(&format!(r"state\jobs\{job}\artifacts\started"));
    eventually("the runner to start", || marker.is_file()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_job_is_cancelled_with_everything_its_runner_started() {
    let dir = TempDir::new();
    let (src, commit) = repo(&dir, SLOW);
    let root = dir.mkdir("jobs");
    let running = start(&config(&dir, &runner(&src, &root, ""))).await;
    let mut conn = connect(&running, Role::Lease).await;
    let (job, token) = submit(&mut conn, &commit, "k1").await;
    started(&dir, &job).await;
    let body = ask(
        &mut conn,
        3,
        json!({"op": "job_cancel", "job": job, "token": token}),
    )
    .await;
    assert!(
        matches!(body, ResponseBody::JobCancelled { .. }),
        "{body:?}"
    );
    let (_, _, end) = wait_job(&mut conn, &job).await;
    assert_eq!(end.state, SessionState::Cancelled {});
    eventually("the checkout, which ping worked in, to go", || {
        !checkout(&root, &job).exists()
    })
    .await;
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_past_its_timeout_ends_with_everything_its_runner_started() {
    let dir = TempDir::new();
    let (src, commit) = repo(&dir, SLOW);
    let root = dir.mkdir("jobs");
    let running = start(&config(&dir, &runner(&src, &root, "timeout_s = 10"))).await;
    let mut conn = connect(&running, Role::Lease).await;
    let (job, _) = submit(&mut conn, &commit, "k1").await;
    let (_, _, end) = wait_job(&mut conn, &job).await;
    assert_eq!(end.state, SessionState::TimedOut {});
    eventually("the checkout, which ping worked in, to go", || {
        !checkout(&root, &job).exists()
    })
    .await;
    running.shutdown().await;
}

/// fleetd itself, at `file`, as a service manager runs it.
fn daemon(file: &Path) -> tokio::process::Child {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_fleetd"))
        .arg("--config")
        .arg(file)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

/// A connection to the fleetd whose pipe is `pipe`, once it serves.
async fn connect_to(pipe: &str, role: Role) -> Connection<fleet_win::pipe::Stream> {
    for _ in 0..300 {
        if let Ok(stream) = fleet_win::pipe::connect(pipe).await {
            let mut conn = Connection::new(stream);
            assert_eq!(conn.client_hello(role).await.unwrap().role, role);
            return conn;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("fleetd did not serve {pipe}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_finds_its_runner_ended_with_fleetd_and_gives_its_slot_back() {
    let dir = TempDir::new();
    let (src, commit) = repo(&dir, SLOW);
    let root = dir.mkdir("jobs");
    let toml = config(&dir, &runner(&src, &root, ""));
    let pipe = Config::parse(&toml).unwrap().unix.socket;
    let pipe = pipe.to_str().unwrap();
    let file = dir.join("fleetd.toml");
    std::fs::write(&file, &toml).unwrap();
    let mut first = daemon(&file);
    let mut conn = connect_to(pipe, Role::Lease).await;
    let (job, _) = submit(&mut conn, &commit, "k1").await;
    started(&dir, &job).await;
    drop(conn);
    // As a crash ends it: its handles close, its jobs' with them.
    first.kill().await.unwrap();
    let _second = daemon(&file);
    let mut conn = connect_to(pipe, Role::Lease).await;
    let ResponseBody::Job(info) = ask(&mut conn, 1, json!({"op": "job_status", "job": job})).await
    else {
        panic!("expected a job");
    };
    assert!(
        matches!(&info.state, Some(SessionState::Failed { message }) if message.contains("restarted")),
        "{info:?}"
    );
    eventually("the checkout to go", || !checkout(&root, &job).exists()).await;
    let mut held = u32::MAX;
    for i in 0..100 {
        let ResponseBody::Leases { resources, .. } =
            ask(&mut conn, 10 + i, json!({"op": "leases"})).await
        else {
            panic!("expected leases");
        };
        held = resources[0].held;
        if held == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(held, 0, "the job's slot was given back");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_followed_log_ends_with_its_session() {
    let dir = TempDir::new();
    let root = dir.mkdir("work");
    let talker = adapter(
        "talker",
        &system32("cmd.exe"),
        &["/d", "/c", "echo one& ping -n 3 127.0.0.1 >NUL& echo two"],
        &root,
        "",
    );
    let running = start(&config(&dir, &talker)).await;
    let mut conn = connect(&running, Role::Dispatch).await;
    let session = dispatch(
        &mut conn,
        json!({"adapter": "talker", "workdir": root.display().to_string(), "prompt": "x"}),
    )
    .await
    .unwrap();
    conn.send(
        &json!({"id": 5, "body": {"op": "logs", "session": session, "lines": 10,
                                         "follow": true}}),
    )
    .await
    .unwrap();
    let mut out = String::new();
    let state = loop {
        let resp = next(&mut conn).await;
        match resp.body {
            ResponseBody::Event { data } => out.push_str(&data),
            ResponseBody::End { state } => break state,
            other => panic!("unexpected frame in a stream: {other:?}"),
        }
    };
    assert_eq!(state, SessionState::Exited { code: 0 });
    assert!(out.contains("one") && out.contains("two"), "{out}");
    running.shutdown().await;
}

/// The first answer a fresh connection gets to a dispatch to `workdir`: a frame that does not
/// decode is answered with id 0, and closes the connection.
async fn refusal(running: &Running, workdir: &str) -> &'static str {
    let mut conn = connect(running, Role::Dispatch).await;
    conn.send(
        &json!({"id": 1, "body": {"op": "dispatch", "adapter": "echo",
                                         "workdir": workdir, "prompt": "x"}}),
    )
    .await
    .unwrap();
    let answer = tokio::time::timeout(Duration::from_secs(5), conn.recv::<Response>())
        .await
        .expect("answered at once, opening nothing over the network")
        .unwrap()
        .unwrap();
    match answer.body {
        ResponseBody::Dispatched { .. } => "dispatched",
        other => error_code(&other),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workdir_is_a_drive_path_in_the_roots_by_its_text_before_anything_opens_it() {
    let dir = TempDir::new();
    let root = dir.mkdir("work");
    let echo = adapter("echo", &system32("findstr.exe"), &["/r", "."], &root, "");
    let running = start(&config(&dir, &echo)).await;
    let root_s = root.display().to_string();
    // 192.0.2.1 is reserved for documentation: a path that reached for it would hang, not answer.
    for share in [
        "//192.0.2.1/share/x",
        r"/\192.0.2.1\share\x",
        "//192.0.2.1@80/x",
        "//./pipe/x",
        r"\\192.0.2.1\share\x",
        r"\\?\C:\x",
        r"\\.\pipe\x",
        "/work",
        "C:work",
    ] {
        assert_eq!(refusal(&running, share).await, "bad_request", "{share}");
    }
    for odd in [r"NUL\x", "a:stream", "trailing."] {
        let path = format!(r"{root_s}\{odd}");
        assert_eq!(refusal(&running, &path).await, "bad_request", "{path}");
    }
    let outside = format!(r"{root_s}\..\elsewhere");
    assert_eq!(refusal(&running, &outside).await, "forbidden");
    // Windows compares names in any case, and so does the check by text.
    let sub = dir.mkdir(r"work\sub");
    let shouted = sub.display().to_string().to_uppercase();
    assert_eq!(refusal(&running, &shouted).await, "dispatched");
    // A link in a root could lead to a share, which Windows would follow: none is.
    let elsewhere = dir.mkdir("elsewhere");
    let link = root.join("link");
    let made = Command::new(system32("cmd.exe"))
        .args(["/d", "/c", "mklink", "/J"])
        .arg(&link)
        .arg(&elsewhere)
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    for through in [link.clone(), link.join(".")] {
        let through = through.display().to_string();
        assert_eq!(refusal(&running, &through).await, "forbidden", "{through}");
    }
    std::fs::remove_dir(&link).unwrap();
    running.shutdown().await;
}
