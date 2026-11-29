//! The `fleet` binary against real fleetd daemons, over the local, tls and ssh transports.
// Unix sockets and /bin/sh fakes throughout; tests/windows.rs covers Windows.
#![cfg(unix)]

mod common;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use common::{FakeSsh, Pki, Run, TempDir, fake_ssh, make_pki, run_fleet, write_config};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, ChildStderr, Command};

/// The agent every daemon runs. Its prompt's first line says what to do: `exit N` prints
/// its prompt to stdout and a line to stderr and exits N; `sleep` records its pid and
/// sleeps until it is killed.
const AGENT: &str = r#"cat > prompt.txt
read -r cmd arg < prompt.txt
case "$cmd" in
  sleep) echo $$ > agent.pid; exec sleep 60 ;;
  exit) printf 'agent read: %s\n' "$(cat prompt.txt)"; echo 'agent stderr' >&2; exit "$arg" ;;
esac
exit 99
"#;

/// fleetd's binary. Cargo hands a test only its own package's binaries, so this builds
/// fleetd with the profile under test; cargo makes that a no-op when the build is fresh.
fn fleetd_bin() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml");
        let mut cmd = std::process::Command::new(env!("CARGO"));
        cmd.args([
            "build", "--quiet", "--locked", "-p", "fleetd", "--bin", "fleetd",
        ])
        .args(["--message-format", "json-render-diagnostics"])
        .arg("--manifest-path")
        .arg(manifest)
        .stderr(Stdio::inherit());
        if !cfg!(debug_assertions) {
            cmd.arg("--release");
        }
        let out = cmd.output().expect("running cargo");
        assert!(out.status.success(), "building fleetd failed");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|v| v["reason"] == "compiler-artifact" && v["target"]["name"] == "fleetd")
            // The library shares the name; only the binary has an executable.
            .find_map(|v| v["executable"].as_str().map(PathBuf::from))
            .expect("cargo reported no fleetd executable")
    })
}

/// A running fleetd, killed on drop.
struct Daemon {
    config: PathBuf,
    socket: PathBuf,
    tls_port: Option<u16>,
    work: PathBuf,
    child: Child,
}

impl Daemon {
    /// Starts fleetd as `device` in `dir` with one adapter, `agent`, running [`AGENT`] at
    /// most `max_concurrent` at a time. `tls` adds a `[tls]` table on a loopback port,
    /// refusing `revoked` serials.
    async fn start(
        dir: &Path,
        device: &str,
        max_concurrent: u32,
        tls: Option<(&Pki, &[&str])>,
    ) -> Self {
        Self::start_with(dir, device, max_concurrent, tls, "", fleetd_bin()).await
    }

    /// [`Daemon::start`] with `extra` TOML appended, such as `[resources]`, running the fleetd
    /// at `bin`.
    async fn start_with(
        dir: &Path,
        device: &str,
        max_concurrent: u32,
        tls: Option<(&Pki, &[&str])>,
        extra: &str,
        bin: &Path,
    ) -> Self {
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let agent = dir.join("agent.sh");
        std::fs::write(&agent, AGENT).unwrap();
        let state = dir.join("state");
        let mut toml = format!(
            "device = \"{device}\"\nstate_dir = \"{}\"\nkill_grace_s = 1\n",
            state.display()
        );
        if let Some((pki, revoked)) = tls {
            let _ = write!(
                toml,
                "\n[tls]\nlisten = \"127.0.0.1:0\"\nca = \"{}\"\ncert = \"{}\"\nkey = \"{}\"\n\
                 revoked_serials = {}\n",
                pki.ca.display(),
                pki.server_cert.display(),
                pki.server_key.display(),
                serde_json::to_string(revoked).unwrap(),
            );
        }
        let _ = write!(
            toml,
            "\n[adapters.agent]\nexe = \"/bin/sh\"\nargs = [\"{}\"]\nworkdir_roots = [\"{}\"]\n\
             match_exe = [\"fleet-e2e-none\"]\nmax_concurrent = {max_concurrent}\n",
            agent.display(),
            work.display()
        );
        toml.push_str(extra);
        let config = dir.join("fleetd.toml");
        std::fs::write(&config, toml).unwrap();

        let mut child = Command::new(bin)
            .arg("--config")
            .arg(&config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let tls_port = ready(child.stderr.take().unwrap()).await;
        Self {
            config,
            socket: state.join("fleetd.sock"),
            tls_port,
            work,
            child,
        }
    }

    /// A fresh working directory under the adapter's root.
    fn workdir(&self, name: &str) -> PathBuf {
        let p = self.work.join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}

/// Waits for fleetd's startup line and returns its tls port, if it listens on one. The rest
/// of fleetd's log is drained so it never blocks on a full pipe.
async fn ready(stderr: ChildStderr) -> Option<u16> {
    let mut lines = BufReader::new(stderr).lines();
    let started = async {
        loop {
            let line = lines
                .next_line()
                .await
                .unwrap()
                .expect("fleetd exited before it started");
            if line.contains("fleetd started") {
                return line;
            }
        }
    };
    let line = tokio::time::timeout(Duration::from_secs(60), started)
        .await
        .expect("fleetd did not start");
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    line.split_once("tls=Some(")
        .and_then(|(_, rest)| rest.split_once(')'))
        .map(|(addr, _)| addr.rsplit_once(':').unwrap().1.parse().unwrap())
}

fn local(name: &str, d: &Daemon) -> String {
    format!(
        "[devices.{name}]\ntransport = \"local\"\nsocket = \"{}\"\n",
        d.socket.display()
    )
}

fn tls(name: &str, d: &Daemon, pki: &Pki, client: &str) -> String {
    format!(
        "[devices.{name}]\ntransport = \"tls\"\naddress = \"127.0.0.1:{}\"\nserver_name = \"dev-a\"\n\
         ca = \"{}\"\ncert = \"{}\"\nkey = \"{}\"\n",
        d.tls_port.unwrap(),
        pki.ca.display(),
        pki.dir.join(format!("{client}.pem")).display(),
        pki.dir.join(format!("{client}.key")).display(),
    )
}

fn ssh(name: &str, d: &Daemon) -> String {
    format!(
        "[devices.{name}]\ntransport = \"ssh\"\ntarget = \"dev@{name}\"\nremote_command = {}\n",
        serde_json::to_string(&[
            fleetd_bin().to_str().unwrap(),
            "--stdio",
            "--config",
            d.config.to_str().unwrap(),
        ])
        .unwrap()
    )
}

fn json(run: &Run) -> Value {
    serde_json::from_str(&run.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}\nstderr: {}", run.stdout, run.stderr))
}

fn dispatch<'a>(device: &'a str, workdir: &'a Path, extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec![
        "dispatch",
        "--device",
        device,
        "--adapter",
        "agent",
        "--workdir",
        workdir.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    args
}

/// Issues a client certificate with `fleet pki` and returns the serial it printed.
async fn issue_client(config: &Path, pki: &Pki, name: &str, role: &str) -> String {
    let dir = pki.dir.to_str().unwrap();
    let args = ["pki", "issue-client", name, "--role", role, "--dir", dir];
    let run = run_fleet(config, &args, b"", &[]).await;
    assert_eq!(run.code, 0, "{}", run.stderr);
    run.stdout
        .lines()
        .find_map(|l| l.strip_prefix("serial "))
        .unwrap()
        .to_owned()
}

/// Polls for a file the agent writes.
async fn wait_for_file(path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(s) = std::fs::read_to_string(path)
            && s.ends_with('\n')
        {
            return s;
        }
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The id of the one running session. The agent can start writing before fleetd lists its session,
/// so the list is polled rather than read once.
async fn running_session_id(config: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let running =
            json(&run_fleet(config, &["sessions", "--json", "--running"], b"", &[]).await);
        if let Some(id) = running["sessions"][0]["session"]["id"].as_str() {
            return id.to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "no running session was listed: {running}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// The registry for one daemon reached three ways: `dev-a` over its socket, `tls-a` with
/// the `hub` dispatch certificate, and `ssh-a` through a fake ssh that runs the relay.
async fn three_ways(dir: &TempDir) -> (Daemon, Pki, PathBuf) {
    let pki = make_pki(&dir.join("pki"));
    let d = Daemon::start(&dir.join("a"), "dev-a", 4, Some((&pki, &[]))).await;
    let ssh_path = fake_ssh(dir.path(), FakeSsh::Exec);
    let text = format!(
        "ssh = \"{}\"\n{}{}{}",
        ssh_path.display(),
        local("dev-a", &d),
        tls("tls-a", &d, &pki, "hub"),
        ssh("ssh-a", &d)
    );
    (d, pki, write_config(dir.path(), &text))
}

#[tokio::test(flavor = "multi_thread")]
async fn status_and_sessions_over_every_transport() {
    let dir = TempDir::new();
    let (d, _pki, config) = three_ways(&dir).await;
    let work = d.workdir("s");
    let ran = run_fleet(
        &config,
        &dispatch("dev-a", &work, &["--wait"]),
        b"exit 0\n",
        &[],
    )
    .await;
    assert_eq!(ran.code, 0, "{}", ran.stderr);

    let status = run_fleet(&config, &["status", "--json"], b"", &[]).await;
    assert_eq!(status.code, 0, "{}", status.stderr);
    let doc = json(&status);
    assert_eq!(doc["version"], 1);
    let devices = doc["devices"].as_array().unwrap();
    let seen: Vec<(&str, &str)> = devices
        .iter()
        .map(|d| {
            (
                d["name"].as_str().unwrap(),
                d["transport"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [("dev-a", "local"), ("tls-a", "tls"), ("ssh-a", "ssh")]
    );
    for dev in devices {
        assert_eq!(dev["ok"], true, "{dev}");
        assert_eq!(dev["status"]["device"]["name"], "dev-a");
        let adapter = &dev["status"]["adapters"][0];
        assert_eq!(adapter["name"], "agent");
        assert_eq!(adapter["max_concurrent"], 4);
        assert_eq!(dev["sessions"][0]["state"]["kind"], "exited");
    }

    let sessions = run_fleet(&config, &["sessions", "--json"], b"", &[]).await;
    assert_eq!(sessions.code, 0, "{}", sessions.stderr);
    let doc = json(&sessions);
    let listed: Vec<&str> = doc["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["device"].as_str().unwrap())
        .collect();
    assert_eq!(listed, ["dev-a", "tls-a", "ssh-a"]);
    let ids: Vec<&Value> = doc["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| &s["session"]["id"])
        .collect();
    assert!(ids.iter().all(|id| *id == ids[0]), "{ids:?}");
    assert_eq!(doc["errors"], serde_json::json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn dispatch_wait_streams_the_output_and_exits_with_the_agent_status() {
    let dir = TempDir::new();
    let (d, _pki, config) = three_ways(&dir).await;
    for (i, device) in ["dev-a", "tls-a", "ssh-a"].into_iter().enumerate() {
        let work = d.workdir(&format!("w{i}"));
        let prompt = format!("exit 7\nfix the {device} test\n");
        let run = run_fleet(
            &config,
            &dispatch(device, &work, &["--wait", "--label", "issue=42"]),
            prompt.as_bytes(),
            &[],
        )
        .await;
        assert_eq!(run.code, 7, "{device}: {}", run.stderr);
        assert_eq!(
            std::fs::read_to_string(work.join("prompt.txt")).unwrap(),
            prompt
        );
        assert!(
            run.stdout
                .contains(&format!("agent read: exit 7\nfix the {device} test\n")),
            "{device}: {}",
            run.stdout
        );
        assert!(run.stdout.contains("agent stderr\n"), "{}", run.stdout);
        assert!(
            run.stderr
                .starts_with(&format!("fleet: {device}: session d-")),
            "{}",
            run.stderr
        );
    }
    let sessions = json(
        &run_fleet(
            &config,
            &["sessions", "--json", "--device", "dev-a"],
            b"",
            &[],
        )
        .await,
    );
    let all = sessions["sessions"].as_array().unwrap();
    assert_eq!(all.len(), 3);
    for s in all {
        assert_eq!(s["session"]["labels"]["issue"], "42");
        assert_eq!(
            s["session"]["state"],
            serde_json::json!({"kind": "exited", "code": 7})
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tls_certificates_from_fleet_pki_are_checked_for_role_and_revocation() {
    let dir = TempDir::new();
    let pki = make_pki(&dir.join("pki"));
    let config = dir.join("fleet.toml");
    issue_client(&config, &pki, "mon", "monitor").await;
    let serial = issue_client(&config, &pki, "gone", "dispatch").await;
    // Written the way an operator might paste it: upper case, colons, a leading zero byte.
    let pasted = format!(
        "00:{}",
        serial
            .to_uppercase()
            .as_bytes()
            .chunks(2)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join(":")
    );
    let d = Daemon::start(&dir.join("a"), "dev-a", 1, Some((&pki, &[pasted.as_str()]))).await;
    let text =
        tls("hub", &d, &pki, "hub") + &tls("mon", &d, &pki, "mon") + &tls("gone", &d, &pki, "gone");
    let config = write_config(dir.path(), &text);
    let work = d.workdir("t");

    let status = run_fleet(&config, &["status", "--json", "--device", "mon"], b"", &[]).await;
    assert_eq!(status.code, 0, "{}", status.stderr);
    let refused = run_fleet(&config, &dispatch("mon", &work, &[]), b"exit 0\n", &[]).await;
    assert_eq!(refused.code, 1);
    assert!(
        refused
            .stderr
            .starts_with("fleet: mon: unauthorized: the monitor role does not permit"),
        "{}",
        refused.stderr
    );
    let waited = run_fleet(
        &config,
        &dispatch("mon", &work, &["--wait"]),
        b"exit 0\n",
        &[],
    )
    .await;
    assert_eq!(waited.code, 125, "{}", waited.stderr);

    let revoked = run_fleet(&config, &["status", "--json", "--device", "gone"], b"", &[]).await;
    assert_eq!(revoked.code, 1);
    let dev = &json(&revoked)["devices"][0];
    assert_eq!(dev["ok"], false);
    assert_eq!(dev["error"]["code"], "unauthorized");
    assert_eq!(dev["error"]["message"], "the certificate is revoked");

    let ok = run_fleet(
        &config,
        &dispatch("hub", &work, &["--wait"]),
        b"exit 3\n",
        &[],
    )
    .await;
    assert_eq!(ok.code, 3, "{}", ok.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_kills_the_session_and_ends_the_wait() {
    let dir = TempDir::new();
    let d = Daemon::start(&dir.join("a"), "dev-a", 1, None).await;
    let config = write_config(dir.path(), &local("dev-a", &d));
    let work = d.workdir("c");

    let mut waiting = Command::new(env!("CARGO_BIN_EXE_fleet"))
        .arg("--config")
        .arg(&config)
        .args(dispatch("dev-a", &work, &["--wait"]))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    {
        use tokio::io::AsyncWriteExt as _;
        let mut stdin = waiting.stdin.take().unwrap();
        stdin.write_all(b"sleep\n").await.unwrap();
    }
    let pid = wait_for_file(&work.join("agent.pid")).await;
    assert!(alive(&pid));

    let id = running_session_id(&config).await;
    let cancel = run_fleet(&config, &["cancel", "dev-a", &id, "--json"], b"", &[]).await;
    assert_eq!(cancel.code, 0, "{}", cancel.stderr);
    assert_eq!(
        json(&cancel),
        serde_json::json!({"device": "dev-a", "session": id})
    );

    let status = tokio::time::timeout(Duration::from_secs(20), waiting.wait())
        .await
        .expect("the wait did not end")
        .unwrap();
    assert_eq!(status.code(), Some(130));
    let mut stderr = String::new();
    waiting
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .await
        .unwrap();
    assert_eq!(stderr, format!("fleet: dev-a: session {id}\n"));
    assert!(!alive(&pid), "the agent outlived its cancel");

    let ended = json(&run_fleet(&config, &["sessions", "--json"], b"", &[]).await);
    assert_eq!(
        ended["sessions"][0]["session"]["state"],
        serde_json::json!({"kind": "cancelled"})
    );
    let again = run_fleet(&config, &["cancel", "dev-a", &id], b"", &[]).await;
    assert_eq!(
        again.code, 0,
        "cancelling an ended session succeeds: {}",
        again.stderr
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_places_on_the_device_with_free_capacity() {
    let dir = TempDir::new();
    let a = Daemon::start(&dir.join("a"), "dev-a", 1, None).await;
    let b = Daemon::start(&dir.join("b"), "dev-b", 1, None).await;
    let config = write_config(dir.path(), &(local("dev-a", &a) + &local("dev-b", &b)));
    let first = run_fleet(
        &config,
        &dispatch("dev-a", &a.workdir("one"), &["--json"]),
        b"sleep\n",
        &[],
    )
    .await;
    assert_eq!(first.code, 0, "{}", first.stderr);
    let first = json(&first);

    let placed = run_fleet(
        &config,
        &dispatch("auto", &b.workdir("two"), &["--json"]),
        b"sleep\n",
        &[],
    )
    .await;
    assert_eq!(placed.code, 0, "{}", placed.stderr);
    let placed = json(&placed);
    assert_eq!(placed["device"], "dev-b");

    let full = run_fleet(
        &config,
        &dispatch("auto", &b.workdir("three"), &[]),
        b"sleep\n",
        &[],
    )
    .await;
    assert_eq!(full.code, 1);
    assert!(
        full.stderr
            .starts_with("fleet: busy: every auto device with adapter agent is at capacity"),
        "{}",
        full.stderr
    );

    for done in [&first, &placed] {
        let (device, id) = (
            done["device"].as_str().unwrap(),
            done["session"].as_str().unwrap(),
        );
        let run = run_fleet(&config, &["cancel", device, id], b"", &[]).await;
        assert_eq!(run.code, 0, "{}", run.stderr);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dead_device_leaves_status_partial() {
    let dir = TempDir::new();
    let a = Daemon::start(&dir.join("a"), "dev-a", 1, None).await;
    let dead = format!(
        "[devices.dev-gone]\ntransport = \"local\"\nsocket = \"{}\"\n",
        dir.join("gone.sock").display()
    );
    let config = write_config(dir.path(), &(local("dev-a", &a) + &dead));

    let status = run_fleet(&config, &["status", "--json"], b"", &[]).await;
    assert_eq!(status.code, 1);
    let doc = json(&status);
    assert_eq!(doc["devices"][0]["ok"], true);
    assert_eq!(doc["devices"][0]["status"]["device"]["name"], "dev-a");
    assert_eq!(doc["devices"][1]["ok"], false);
    assert_eq!(doc["devices"][1]["error"]["code"], "unreachable");
    assert!(
        status.stderr.starts_with("fleet: dev-gone: unreachable: "),
        "{}",
        status.stderr
    );

    let sessions = run_fleet(&config, &["sessions", "--json"], b"", &[]).await;
    assert_eq!(sessions.code, 1);
    assert_eq!(json(&sessions)["errors"][0]["device"], "dev-gone");
}

// ---- leases ----

/// One docker slot, a short TTL and keep-alive every second, so fencing shows in seconds. A
/// docker lease may be held from another host, as the tests' made-up holders are.
const SLOT: &str = "\n[leases]\nttl_s = 10\nkeepalive_s = 1\n\n[resources.dock0]\nkind = \"docker\"\n\
                   grant_env = { DOCKER_HOST = \"unix:///run/d{slot}.sock\" }\n";

fn want(pid: u32, key: &str, wait: Duration) -> fleet::lease::Want {
    fleet::lease::Want {
        kind: fleet_proto::ResourceKind::Docker,
        matches: Vec::new(),
        holder: fleet_proto::Holder {
            boot_id: "e2e-boot".parse().unwrap(),
            pid,
            start_ticks: 1,
            project: "proj".parse().unwrap(),
            issue: Some(7),
        },
        priority: fleet_proto::Priority::Work,
        key: key.parse().unwrap(),
        wait,
        quiet_hosts_max: None,
        local: fleet::lease::Locality::default(),
    }
}

fn registry(config: &Path) -> fleet::registry::Registry {
    fleet::registry::Registry::load(config, &|k| std::env::var_os(k)).unwrap()
}

fn sh(dir: &Path, script: &str) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", script]).current_dir(dir);
    cmd
}

fn exit_code(ended: &fleet::lease::Ended) -> Option<i32> {
    match ended {
        fleet::lease::Ended::Exited(s) => s.code(),
        fleet::lease::Ended::Fenced(_) => None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_lives_exactly_as_long_as_its_command() {
    let dir = TempDir::new();
    let d = Daemon::start_with(&dir.join("a"), "dev-a", 1, None, SLOT, fleetd_bin()).await;
    let config = write_config(dir.path(), &local("dev-a", &d));
    let reg = registry(&config);
    let devices: Vec<_> = reg.devices.iter().collect();
    let held = fleet::lease::acquire(&devices, reg.timeouts, &want(100, "k1", Duration::ZERO))
        .await
        .unwrap();
    let script = "echo \"$DOCKER_HOST:$FLEET_LEASE_GEN\" > env.txt; \
                  sleep 30 & echo $! > helper.pid; exit 3";
    let child = fleet::lease::spawn(sh(dir.path(), script), &held).unwrap();
    let ended = held.run(child, reg.timeouts, || {}).await;
    assert_eq!(exit_code(&ended), Some(3), "{ended:?}");
    assert_eq!(
        std::fs::read_to_string(dir.join("env.txt")).unwrap(),
        "unix:///run/d0.sock:1\n"
    );
    let helper = std::fs::read_to_string(dir.join("helper.pid")).unwrap();
    assert!(
        !alive(&helper),
        "what the command left in its group went with it"
    );
    let listed = json(&run_fleet(&config, &["leases", "--json"], b"", &[]).await);
    assert_eq!(listed["devices"][0]["resources"][0]["held"], 0, "{listed}");
}

#[tokio::test(flavor = "multi_thread")]
async fn renewals_failing_for_half_the_ttl_stop_the_command_term_then_kill() {
    let dir = TempDir::new();
    let mut d = Daemon::start_with(&dir.join("a"), "dev-a", 1, None, SLOT, fleetd_bin()).await;
    let config = write_config(dir.path(), &local("dev-a", &d));
    let reg = registry(&config);
    let devices: Vec<_> = reg.devices.iter().collect();
    let asked = tokio::time::Instant::now();
    let held = fleet::lease::acquire(&devices, reg.timeouts, &want(100, "k1", Duration::ZERO))
        .await
        .unwrap();
    // The device goes away: every renewal fails from here on.
    d.child.start_kill().unwrap();
    d.child.wait().await.unwrap();
    // A command that ignores TERM, so only the KILL after the grace ends it.
    let script = "trap '' TERM; echo $$ > cmd.pid; while :; do sleep 0.1; done";
    let child = fleet::lease::spawn(sh(dir.path(), script), &held).unwrap();
    let ended = held.run(child, reg.timeouts, || {}).await;
    let took = asked.elapsed();
    assert!(matches!(ended, fleet::lease::Ended::Fenced(_)), "{ended:?}");
    // TTL/2 after the acquire was sent, then at most TTL/4 of grace: well before the TTL.
    assert!(took >= Duration::from_secs(5), "{took:?}");
    assert!(took < Duration::from_secs(10), "{took:?}");
    let pid = std::fs::read_to_string(dir.join("cmd.pid")).unwrap();
    assert!(!alive(&pid), "the fenced command is gone");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_its_device_has_ended_stops_the_command_at_the_next_renewal() {
    let dir = TempDir::new();
    let d = Daemon::start_with(&dir.join("a"), "dev-a", 1, None, SLOT, fleetd_bin()).await;
    let config = write_config(dir.path(), &local("dev-a", &d));
    let reg = registry(&config);
    let devices: Vec<_> = reg.devices.iter().collect();
    let held = fleet::lease::acquire(&devices, reg.timeouts, &want(100, "k1", Duration::ZERO))
        .await
        .unwrap();
    fleet::lease::release_once(devices[0], &held.grant.lease, &held.grant.token).await;
    let started = Instant::now();
    let child = fleet::lease::spawn(sh(dir.path(), "exec sleep 30"), &held).unwrap();
    let ended = held.run(child, reg.timeouts, || {}).await;
    let fleet::lease::Ended::Fenced(e) = ended else {
        panic!("{ended:?}")
    };
    assert_eq!(e.code, fleet_proto::ErrorCode::Expired);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_device_passes_the_request_on_and_a_wait_runs_out_busy() {
    let dir = TempDir::new();
    let a = Daemon::start_with(&dir.join("a"), "dev-a", 1, None, SLOT, fleetd_bin()).await;
    let b = Daemon::start_with(&dir.join("b"), "dev-b", 1, None, SLOT, fleetd_bin()).await;
    let config = write_config(dir.path(), &(local("dev-a", &a) + &local("dev-b", &b)));
    let reg = registry(&config);
    let devices: Vec<_> = reg.devices.iter().collect();
    let first = fleet::lease::acquire(&devices, reg.timeouts, &want(100, "k1", Duration::ZERO))
        .await
        .unwrap();
    let second = fleet::lease::acquire(&devices, reg.timeouts, &want(101, "k2", Duration::ZERO))
        .await
        .unwrap();
    assert_ne!(first.device.name, second.device.name);
    let started = Instant::now();
    let Err(e) = fleet::lease::acquire(
        &devices,
        reg.timeouts,
        &want(102, "k3", Duration::from_secs(2)),
    )
    .await
    else {
        panic!("a third lease of two slots")
    };
    assert_eq!(e.code, fleet_proto::ErrorCode::Busy);
    assert!(started.elapsed() >= Duration::from_secs(2));
    let doc = json(&run_fleet(&config, &["leases", "--json"], b"", &[]).await);
    for d in 0..2 {
        assert_eq!(doc["devices"][d]["resources"][0]["held"], 1);
        let lease = &doc["devices"][d]["leases"][0];
        assert!(
            lease.get("project").is_none(),
            "a monitor sees no project: {lease}"
        );
    }
    let detail = json(&run_fleet(&config, &["leases", "--json", "--detail"], b"", &[]).await);
    assert_eq!(detail["devices"][0]["leases"][0]["project"], "proj");
    assert_eq!(detail["devices"][0]["leases"][0]["issue"], 7);
}

// ---- mixed versions ----

/// A revision-2 hub against fleetd of revision 0 (before revisions) and 1 (the platform
/// record): everything but leases works as before, and leases go to the device that has them.
/// `FLEET_E2E_LEGACY_FLEETD`, two fleetd binaries built at those revisions separated by `:`,
/// runs it against them; without it, against stand-ins that decode as they did.
#[tokio::test(flavor = "multi_thread")]
async fn a_revision_2_hub_works_with_revision_0_and_1_devices() {
    let dir = TempDir::new();
    let current =
        Daemon::start_with(&dir.join("new"), "dev-new", 1, None, SLOT, fleetd_bin()).await;
    let legacy = std::env::var("FLEET_E2E_LEGACY_FLEETD").ok();
    let mut daemons = Vec::new();
    let mut registry_text = String::new();
    let mut workdirs = Vec::new();
    match &legacy {
        Some(bins) => {
            for (i, bin) in bins.split(':').enumerate() {
                let d = Daemon::start_with(
                    &dir.join(format!("old{i}")),
                    &format!("dev-old{i}"),
                    1,
                    None,
                    "",
                    Path::new(bin),
                )
                .await;
                registry_text += &local(&format!("old{i}"), &d);
                workdirs.push(d.workdir("w"));
                daemons.push(d);
            }
        }
        None => {
            for revision in [0, 1] {
                let socket = dir.join(format!("old{revision}.sock"));
                common::serve_legacy_unix(
                    &socket,
                    revision,
                    std::sync::Arc::new(common::MockDevice::new(&format!("dev-old{revision}"))),
                );
                let _ = write!(
                    registry_text,
                    "[devices.old{revision}]\ntransport = \"local\"\nsocket = \"{}\"\n",
                    socket.display()
                );
                workdirs.push(PathBuf::from("/srv/work/repo"));
            }
        }
    }
    registry_text += &local("new", &current);
    let config = write_config(dir.path(), &registry_text);

    let status = run_fleet(&config, &["status", "--json"], b"", &[]).await;
    assert_eq!(status.code, 0, "{}", status.stderr);
    let doc = json(&status);
    assert!(
        doc["devices"][0]["status"]["device"]
            .get("platform")
            .is_none()
    );
    assert!(doc["devices"][1]["status"]["device"]["platform"].is_object());
    let sessions = run_fleet(&config, &["sessions", "--json"], b"", &[]).await;
    assert_eq!(sessions.code, 0, "{}", sessions.stderr);

    for (i, workdir) in workdirs.iter().enumerate() {
        let name = format!("old{i}");
        let run = run_fleet(
            &config,
            &dispatch(&name, workdir, &["--wait"]),
            b"exit 0\n",
            &[],
        )
        .await;
        assert_eq!(run.code, 0, "{name}: {}", run.stderr);
        let line = run
            .stderr
            .lines()
            .find_map(|l| l.strip_prefix(&format!("fleet: {name}: session ")))
            .unwrap()
            .to_owned();
        let logs = run_fleet(&config, &["logs", &name, &line], b"", &[]).await;
        assert_eq!(logs.code, 0, "{name}: {}", logs.stderr);
        let cancel = run_fleet(&config, &["cancel", &name, &line], b"", &[]).await;
        assert_eq!(cancel.code, 0, "{name}: {}", cancel.stderr);
    }

    let leases = run_fleet(&config, &["leases", "--json"], b"", &[]).await;
    assert_eq!(leases.code, 1, "the old devices have no leases");
    let doc = json(&leases);
    for d in 0..2 {
        assert_eq!(doc["devices"][d]["error"]["code"], "not_supported", "{doc}");
    }
    assert_eq!(doc["devices"][2]["ok"], true);
    // Asking for the lease role, which they cannot decode, they are still told apart cleanly.
    let detail = json(&run_fleet(&config, &["leases", "--json", "--detail"], b"", &[]).await);
    for d in 0..2 {
        assert_eq!(
            detail["devices"][d]["error"]["code"], "not_supported",
            "{detail}"
        );
    }

    let records = json(&run_fleet(&config, &["records", "--json"], b"", &[]).await);
    for d in 0..2 {
        assert_eq!(
            records["devices"][d]["error"]["code"], "not_supported",
            "{records}"
        );
    }
    assert_eq!(records["devices"][2]["ok"], true, "{records}");

    let reg = registry(&config);
    let devices: Vec<_> = reg.devices.iter().collect();
    let held = fleet::lease::acquire(&devices, reg.timeouts, &want(100, "k1", Duration::ZERO))
        .await
        .unwrap();
    assert_eq!(held.device.name.as_str(), "new");
    // A job passes over the devices that have none, and fails cleanly with none to go to.
    let refused = fleet::job::submit(
        &devices,
        reg.timeouts,
        &job_want("arm", &"a".repeat(40), "j1"),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(refused.code.as_str(), "not_supported", "{refused:?}");
    drop(daemons);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_holder_that_checked_for_a_while_refreshes_before_its_command_starts() {
    let dir = TempDir::new();
    let d = Daemon::start_with(&dir.join("a"), "dev-a", 1, None, SLOT, fleetd_bin()).await;
    let config = write_config(dir.path(), &local("dev-a", &d));
    let reg = registry(&config);
    let devices: Vec<_> = reg.devices.iter().collect();
    let mut held = fleet::lease::acquire(&devices, reg.timeouts, &want(100, "k1", Duration::ZERO))
        .await
        .unwrap();
    // Past half the TTL since the grant, as slow post-grant checks would leave it.
    tokio::time::sleep(Duration::from_millis(5500)).await;
    held.refresh(reg.timeouts).await.unwrap();
    let child = fleet::lease::spawn(sh(dir.path(), "sleep 1"), &held).unwrap();
    let ended = held.run(child, reg.timeouts, || {}).await;
    assert_eq!(exit_code(&ended), Some(0), "{ended:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_refused_at_max_hold_s_stops_the_command_at_once() {
    let dir = TempDir::new();
    let short = SLOT.replace("kind = \"docker\"", "kind = \"docker\"\nmax_hold_s = 1");
    let d = Daemon::start_with(&dir.join("a"), "dev-a", 1, None, &short, fleetd_bin()).await;
    let config = write_config(dir.path(), &local("dev-a", &d));
    let reg = registry(&config);
    let devices: Vec<_> = reg.devices.iter().collect();
    let held = fleet::lease::acquire(&devices, reg.timeouts, &want(100, "k1", Duration::ZERO))
        .await
        .unwrap();
    let started = Instant::now();
    let child = fleet::lease::spawn(sh(dir.path(), "exec sleep 30"), &held).unwrap();
    let ended = held.run(child, reg.timeouts, || {}).await;
    let fleet::lease::Ended::Fenced(e) = ended else {
        panic!("{ended:?}")
    };
    assert_eq!(e.code, fleet_proto::ErrorCode::Forbidden);
    assert!(e.message.contains("max_hold_s"), "{}", e.message);
    // At the renewal after the one that named the group, a quarter of the TTL in.
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
}

/// A device that answers a renewal on any connection but the one its lease was granted on,
/// where it reads and never answers: a connection that stalls.
fn stalling_device(socket: &Path) {
    use fleet_proto::{Connection, Request, RequestBody, Response, ResponseBody, Role};
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut conn = Connection::new(stream);
                if conn.server_hello(Role::Dispatch).await.is_err() {
                    return;
                }
                let mut granted_here = false;
                while let Ok(Some(req)) = conn.recv::<Request>().await {
                    let body = match req.body {
                        RequestBody::Leases {} => serde_json::from_value(serde_json::json!({
                            "kind": "leases", "leases": [],
                            "resources": [{"name": "dock0", "kind": "docker", "slots": 1, "held": 0,
                                "waiting": 0, "labels": {}, "max_hold_s": 3600}]}))
                        .unwrap(),
                        RequestBody::LeaseAcquire(_) => {
                            granted_here = true;
                            serde_json::from_value(serde_json::json!({
                                "kind": "granted", "lease": "l-1-ab", "token": "0".repeat(32),
                                "resource": "dock0", "resource_kind": "docker", "slot": 0,
                                "generation": 1, "expires_at": 0, "ttl_s": 10,
                                "env": {"FLEET_LEASE_GEN": "1"}}))
                            .unwrap()
                        }
                        RequestBody::LeaseRenew { lease, .. } if !granted_here => {
                            ResponseBody::Renewed {
                                lease,
                                expires_at: 0,
                                ttl_s: 10,
                            }
                        }
                        // Read and never answered, on the connection it was granted on.
                        RequestBody::LeaseRelease { lease, .. } => ResponseBody::Released { lease },
                        _ => continue,
                    };
                    if conn
                        .send(&Response {
                            id: req.id.get(),
                            body,
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_connection_is_replaced_before_the_fence() {
    let dir = TempDir::new();
    let socket = dir.join("stall.sock");
    stalling_device(&socket);
    let config = write_config(
        dir.path(),
        &format!(
            "[devices.dev-a]\ntransport = \"local\"\nsocket = \"{}\"\n",
            socket.display()
        ),
    );
    let reg = registry(&config);
    let devices: Vec<_> = reg.devices.iter().collect();
    let held = fleet::lease::acquire(&devices, reg.timeouts, &want(100, "k1", Duration::ZERO))
        .await
        .unwrap();
    // Longer than half the 10 s TTL: it lives only if a renewal gets through on a new connection.
    let child = fleet::lease::spawn(sh(dir.path(), "sleep 6"), &held).unwrap();
    let ended = held.run(child, reg.timeouts, || {}).await;
    assert_eq!(exit_code(&ended), Some(0), "{ended:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_device_being_waited_on_passes_the_wait_to_the_next() {
    let dir = TempDir::new();
    let mut a = Daemon::start_with(&dir.join("a"), "dev-a", 1, None, SLOT, fleetd_bin()).await;
    let b = Daemon::start_with(&dir.join("b"), "dev-b", 1, None, SLOT, fleetd_bin()).await;
    let ssh_path = fake_ssh(dir.path(), FakeSsh::Exec);
    // This host's device is waited on first; the ssh one is elsewhere.
    let text = format!(
        "ssh = \"{}\"\n{}{}",
        ssh_path.display(),
        local("dev-a", &a),
        ssh("dev-b", &b)
    );
    let config = write_config(dir.path(), &text);
    let reg = registry(&config);
    let devices: Vec<_> = reg.devices.iter().collect();
    let on_a = fleet::lease::acquire(
        &devices[..1],
        reg.timeouts,
        &want(100, "k1", Duration::ZERO),
    )
    .await
    .unwrap();
    let on_b = fleet::lease::acquire(
        &devices[1..],
        reg.timeouts,
        &want(101, "k2", Duration::ZERO),
    )
    .await
    .unwrap();
    let third = want(102, "k3", Duration::from_secs(20));
    let waiting = fleet::lease::acquire(&devices, reg.timeouts, &third);
    let meanwhile = async {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        a.child.start_kill().unwrap();
        a.child.wait().await.unwrap();
        tokio::time::sleep(Duration::from_millis(1000)).await;
        fleet::lease::release_once(on_b.device, &on_b.grant.lease, &on_b.grant.token).await;
    };
    let (got, ()) = tokio::join!(waiting, meanwhile);
    assert_eq!(got.unwrap().device.name.as_str(), "dev-b");
    drop(on_a);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waiter_placed_again_stays_on_the_device_it_waits_on() {
    let dir = TempDir::new();
    // The holders here never renew; their leases must outlast the test.
    let long = SLOT.replace("ttl_s = 10", "ttl_s = 60");
    let a = Daemon::start_with(&dir.join("a"), "dev-a", 1, None, &long, fleetd_bin()).await;
    let b = Daemon::start_with(&dir.join("b"), "dev-b", 1, None, &long, fleetd_bin()).await;
    let config = write_config(dir.path(), &(local("dev-a", &a) + &local("dev-b", &b)));
    let reg = registry(&config);
    let devices: Vec<_> = reg.devices.iter().collect();
    let held: Vec<_> = hold_each(&devices, &reg).await;
    // An 8 s wait is placed again every 2 s; equal devices are ordered at random each time.
    let third = want(102, "k3", Duration::from_secs(8));
    let waiting = fleet::lease::acquire(&devices, reg.timeouts, &third);
    let watch = async {
        let mut seen = Vec::new();
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            let doc = json(&run_fleet(&config, &["leases", "--json"], b"", &[]).await);
            for d in 0..2 {
                if doc["devices"][d]["resources"][0]["waiting"] == 1 {
                    seen.push(d);
                }
            }
        }
        seen
    };
    let (got, seen) = tokio::join!(waiting, watch);
    let Err(e) = got else {
        panic!("a slot was granted while every one was held")
    };
    assert_eq!(e.code, fleet_proto::ErrorCode::Busy);
    assert!(seen.len() >= 3, "{seen:?}");
    assert!(seen.iter().all(|&d| d == seen[0]), "it moved: {seen:?}");
    drop(held);
}

/// One lease on each device, so every slot is held.
async fn hold_each<'a>(
    devices: &[&'a fleet::registry::Device],
    reg: &fleet::registry::Registry,
) -> Vec<fleet::lease::Held<'a>> {
    let mut held = Vec::new();
    for (n, d) in devices.iter().enumerate() {
        let pid = 100 + u32::try_from(n).unwrap();
        held.push(
            fleet::lease::acquire(
                &[*d],
                reg.timeouts,
                &want(pid, &format!("k{n}"), Duration::ZERO),
            )
            .await
            .unwrap(),
        );
    }
    held
}

// ---- jobs and records ----

fn job_want(runner: &str, commit: &str, key: &str) -> fleet::job::JobWant {
    let w = want(100, key, Duration::ZERO);
    fleet::job::JobWant {
        runner: runner.parse().unwrap(),
        params: fleet_proto::Labels::try_from(std::collections::BTreeMap::from([(
            "arm".to_owned(),
            "identity-1".to_owned(),
        )]))
        .unwrap(),
        commit: commit.parse().unwrap(),
        deadline: now() + 600,
        holder: w.holder,
        priority: w.priority,
        key: w.key,
        kind: fleet_proto::ResourceKind::Gpu,
        matches: Vec::new(),
        quiet_hosts_max: None,
        local: fleet::lease::Locality::default(),
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A repository whose one commit holds `run.sh`, which holds its slot a while, prints its
/// argument and the card it was given, and leaves an artifact.
fn job_repo(dir: &Path) -> (PathBuf, String) {
    let repo = dir.join("src");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join("run.sh"),
        "[ \"$1\" = slow ] && sleep 20\nsleep 2\necho \"ran $1 on card $CUDA_VISIBLE_DEVICES\"\nprintf ok > \"$FLEET_JOB_ARTIFACTS/out.txt\"\n",
    )
    .unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"]);
    git(&["add", "run.sh"]);
    git(&["commit", "-q", "-m", "one"]);
    let commit = git(&["rev-parse", "HEAD"]);
    (repo, commit)
}

fn git_path() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("git"))
        .find(|g| g.is_file())
        .unwrap()
}

fn card_and_runner(repo: &Path, root: &Path) -> String {
    format!(
        "\n[metrics]\nsample_interval_s = 1\n\n[resources.gpu0]\nkind = \"gpu\"\n\
         grant_env = {{ CUDA_VISIBLE_DEVICES = \"{{slot}}\" }}\n\n[runners.arm]\nkind = \"gpu\"\n\
         exe = \"/bin/sh\"\nargs = [\"run.sh\", \"{{arm}}\"]\nparams = [\"arm\"]\nrepo = \"{}\"\n\
         workdir_root = \"{}\"\ngit = \"{}\"\n",
        repo.display(),
        root.display(),
        git_path().display()
    )
}

/// Two issues' jobs run on two cards at once, each placed where a slot was free, and each
/// comes back with its output, its artifact and its record.
#[tokio::test(flavor = "multi_thread")]
async fn two_jobs_go_to_two_free_cards_and_come_back_with_their_results() {
    let dir = TempDir::new();
    let (repo, commit) = job_repo(dir.path());
    let mut daemons = Vec::new();
    let mut text = String::new();
    for name in ["a", "b"] {
        let root = dir.join(format!("jobs-{name}"));
        std::fs::create_dir_all(&root).unwrap();
        let d = Daemon::start_with(
            &dir.join(name),
            &format!("dev-{name}"),
            1,
            None,
            &card_and_runner(&repo, &root),
            fleetd_bin(),
        )
        .await;
        text += &local(name, &d);
        daemons.push(d);
    }
    let config = write_config(dir.path(), &text);
    let reg = registry(&config);
    let devices: Vec<_> = reg.devices.iter().collect();
    let started = std::time::Instant::now();
    let first = fleet::job::submit(&devices, reg.timeouts, &job_want("arm", &commit, "k1"))
        .await
        .unwrap();
    // The first is queued and holds its card, so the second goes to the other.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut second_want = job_want("arm", &commit, "k2");
    second_want.holder.issue = Some(8);
    let second = fleet::job::submit(&devices, reg.timeouts, &second_want)
        .await
        .unwrap();
    assert_ne!(first.device.name, second.device.name);
    let (one, two) = tokio::join!(
        fleet::job::wait(first.device, reg.timeouts, &first.job),
        fleet::job::wait(second.device, reg.timeouts, &second.job)
    );
    let elapsed = started.elapsed();
    for outcome in [one.unwrap(), two.unwrap()] {
        assert!(
            outcome.tail.contains("ran identity-1 on card 0"),
            "{}",
            outcome.tail
        );
        assert_eq!(
            outcome.end.state,
            fleet_proto::SessionState::Exited { code: 0 }
        );
        assert_eq!(outcome.end.record.resource.as_str(), "gpu0");
        assert_eq!(outcome.artifacts.len(), 1);
        assert_eq!(outcome.artifacts[0].1, b"ok");
    }
    assert!(
        elapsed < Duration::from_secs(4),
        "they ran at once: {elapsed:?}"
    );
    let info = fleet::job::status(
        first.device,
        reg.timeouts,
        &first.job,
        fleet_proto::Role::Lease,
    )
    .await
    .unwrap();
    assert_eq!(info.issue, Some(7));

    tokio::time::sleep(Duration::from_millis(1500)).await;
    let run = run_fleet(&config, &["records", "--json", "--hours", "1"], b"", &[]).await;
    assert_eq!(run.code, 0, "{}", run.stderr);
    let doc = json(&run);
    assert_eq!(doc["window_s"], 3600);
    for d in 0..2 {
        let gpu = &doc["devices"][d]["resources"][0];
        assert_eq!(gpu["resource"], "gpu0", "{doc}");
        assert!(gpu["held_s"].as_u64().unwrap() >= 1, "{doc}");
        assert!(gpu["runners"]["arm"].as_u64().unwrap() >= 1, "{doc}");
        assert!(gpu["used_s"].is_null(), "no probe, no card use: {doc}");
    }
    let table = run_fleet(&config, &["records"], b"", &[]).await;
    assert!(table.stdout.contains("gpu0  held"), "{}", table.stdout);
    drop(daemons);
}

/// Two devices with a card and the runner each.
async fn two_cards(dir: &TempDir) -> (Vec<Daemon>, PathBuf, String) {
    let (repo, commit) = job_repo(dir.path());
    let mut daemons = Vec::new();
    let mut text = String::new();
    for name in ["a", "b"] {
        let root = dir.join(format!("jobs-{name}"));
        std::fs::create_dir_all(&root).unwrap();
        let d = Daemon::start_with(
            &dir.join(name),
            &format!("dev-{name}"),
            1,
            None,
            &card_and_runner(&repo, &root),
            fleetd_bin(),
        )
        .await;
        text += &local(name, &d);
        daemons.push(d);
    }
    (daemons, write_config(dir.path(), &text), commit)
}

/// A job queued behind a long one on one device moves to a card that is free on another, and
/// never runs where it was queued.
#[tokio::test(flavor = "multi_thread")]
async fn a_queued_job_moves_to_a_card_that_frees_elsewhere() {
    let dir = TempDir::new();
    let (daemons, config, commit) = two_cards(&dir).await;
    let reg = registry(&config);
    let all: Vec<_> = reg.devices.iter().collect();
    let only_a: Vec<_> = reg
        .devices
        .iter()
        .filter(|d| d.name.as_str() == "a")
        .collect();
    let mut slow = job_want("arm", &commit, "slow");
    slow.params = fleet_proto::Labels::try_from(std::collections::BTreeMap::from([(
        "arm".to_owned(),
        "slow".to_owned(),
    )]))
    .unwrap();
    let long = fleet::job::submit(&only_a, reg.timeouts, &slow)
        .await
        .unwrap();
    let mut queued_want = job_want("arm", &commit, "queued");
    queued_want.holder.issue = Some(8);
    let queued = fleet::job::submit(&only_a, reg.timeouts, &queued_want)
        .await
        .unwrap();
    assert_eq!(queued.device.name.as_str(), "a");
    let started = std::time::Instant::now();
    let moved = fleet::job::replace(
        &all,
        reg.timeouts,
        queued.device,
        &queued.job,
        &queued.token,
        &queued_want,
    )
    .await
    .unwrap()
    .expect("moved to the free card");
    assert!(moved.original_cancelled);
    let moved = moved.copy;
    assert_eq!(moved.device.name.as_str(), "b");
    let outcome = fleet::job::wait(moved.device, reg.timeouts, &moved.job)
        .await
        .unwrap();
    assert_eq!(
        outcome.end.state,
        fleet_proto::SessionState::Exited { code: 0 }
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "it did not wait for the long job"
    );
    let left = fleet::job::status(
        queued.device,
        reg.timeouts,
        &queued.job,
        fleet_proto::Role::Lease,
    )
    .await
    .unwrap();
    assert_eq!(left.state, Some(fleet_proto::SessionState::Cancelled {}));
    assert_eq!(left.started_at, None, "it never ran where it was queued");
    // A running job stays where it is.
    assert!(
        fleet::job::replace(
            &all,
            reg.timeouts,
            long.device,
            &long.job,
            &long.token,
            &slow
        )
        .await
        .unwrap()
        .is_none()
    );
    drop(daemons);
}

/// A quiet runner's job keeps to `QUIET_HOSTS_MAX` as a quiet lease does.
#[tokio::test(flavor = "multi_thread")]
async fn a_quiet_job_keeps_to_the_quiet_hosts_cap() {
    let dir = TempDir::new();
    let (daemons, config, commit) = two_cards(&dir).await;
    let reg = registry(&config);
    let all: Vec<_> = reg.devices.iter().collect();
    let mut want = job_want("arm", &commit, "q");
    want.kind = fleet_proto::ResourceKind::Quiet;
    want.quiet_hosts_max = Some(0);
    let refused = fleet::job::submit(&all, reg.timeouts, &want)
        .await
        .err()
        .unwrap();
    assert_eq!(refused.code.as_str(), "busy", "{refused:?}");
    assert!(
        refused.message.contains("QUIET_HOSTS_MAX"),
        "{}",
        refused.message
    );
    drop(daemons);
}

/// A device with a free card but no runner for the job leaves it where it is, queued and
/// untouched.
#[tokio::test(flavor = "multi_thread")]
async fn a_queued_job_stays_where_it_is_when_the_free_card_has_no_runner() {
    let dir = TempDir::new();
    let (repo, commit) = job_repo(dir.path());
    let root = dir.join("jobs-a");
    std::fs::create_dir_all(&root).unwrap();
    let a = Daemon::start_with(
        &dir.join("a"),
        "dev-a",
        1,
        None,
        &card_and_runner(&repo, &root),
        fleetd_bin(),
    )
    .await;
    let b = Daemon::start_with(
        &dir.join("b"),
        "dev-b",
        1,
        None,
        "\n[resources.gpu0]\nkind = \"gpu\"\n",
        fleetd_bin(),
    )
    .await;
    let config = write_config(dir.path(), &(local("a", &a) + &local("b", &b)));
    let reg = registry(&config);
    let all: Vec<_> = reg.devices.iter().collect();
    let only_a: Vec<_> = reg
        .devices
        .iter()
        .filter(|d| d.name.as_str() == "a")
        .collect();
    let mut slow = job_want("arm", &commit, "slow");
    slow.params = fleet_proto::Labels::try_from(std::collections::BTreeMap::from([(
        "arm".to_owned(),
        "slow".to_owned(),
    )]))
    .unwrap();
    let _long = fleet::job::submit(&only_a, reg.timeouts, &slow)
        .await
        .unwrap();
    let want = job_want("arm", &commit, "queued");
    let queued = fleet::job::submit(&only_a, reg.timeouts, &want)
        .await
        .unwrap();
    let moved = fleet::job::replace(
        &all,
        reg.timeouts,
        queued.device,
        &queued.job,
        &queued.token,
        &want,
    )
    .await
    .unwrap();
    assert!(moved.is_none(), "nowhere to go");
    let info = fleet::job::status(
        queued.device,
        reg.timeouts,
        &queued.job,
        fleet_proto::Role::Lease,
    )
    .await
    .unwrap();
    assert_eq!(
        info.phase,
        fleet_proto::JobPhase::Queued,
        "still queued, never cancelled"
    );
    drop((a, b));
}
