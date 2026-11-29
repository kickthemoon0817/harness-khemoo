//! The `fleet` binary against a real fleetd on Windows: over the named pipe, and over TLS on
//! loopback with keys `fleet pki` made private by their DACL.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let base = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let base = PathBuf::from(base.to_str().unwrap().trim_start_matches(r"\\?\"));
        let path = base.join(format!(
            "fw{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn join(&self, p: &str) -> PathBuf {
        self.0.join(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// fleetd's binary, built with the profile under test; see tests/e2e.rs.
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
            .find_map(|v| v["executable"].as_str().map(PathBuf::from))
            .expect("cargo reported no fleetd executable")
    })
}

fn findstr() -> String {
    format!(
        r"{}\System32\findstr.exe",
        std::env::var("SystemRoot").unwrap()
    )
}

/// A running fleetd on a pipe of its own, killed on drop, with an adapter `echo` that prints
/// its prompt back.
struct Daemon {
    pipe: String,
    tls_port: Option<u16>,
    work: PathBuf,
    _child: Child,
}

impl Daemon {
    async fn start(dir: &TempDir, tls: &str) -> Self {
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let pipe = format!(
            r"\\.\pipe\fleet-it-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let toml = format!(
            "device = \"dev-a\"\nstate_dir = '{}'\n\n[unix]\nsocket = '{pipe}'\n{tls}\n\
             [adapters.echo]\nexe = '{}'\nargs = [\"/r\", \".\"]\nworkdir_roots = ['{}']\n\
             match_exe = [\"fleet-it-none\"]\n",
            dir.join("state").display(),
            findstr(),
            work.display()
        );
        let config = dir.join("fleetd.toml");
        std::fs::write(&config, toml).unwrap();
        let mut child = Command::new(fleetd_bin())
            .arg("--config")
            .arg(&config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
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
        let tls_port = line
            .split_once("tls=Some(")
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(addr, _)| addr.rsplit_once(':').unwrap().1.parse().unwrap());
        Self {
            pipe,
            tls_port,
            work,
            _child: child,
        }
    }
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

async fn fleet(dir: &TempDir, registry: &str, args: &[&str], stdin: &[u8]) -> Run {
    let config = dir.join("fleet.toml");
    std::fs::write(&config, registry).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_fleet"))
        .arg("--config")
        .arg(&config)
        .args(args)
        .env_remove("FLEET_CONFIG")
        .env_remove("HARNESS_INSTANCE_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(stdin).await.unwrap();
    drop(input);
    let out = tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .expect("fleet did not finish")
        .unwrap();
    Run {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_and_a_waited_dispatch_over_the_pipe() {
    let dir = TempDir::new();
    let daemon = Daemon::start(&dir, "").await;
    let registry = format!(
        "[devices.here]\ntransport = \"local\"\nsocket = '{}'\n",
        daemon.pipe
    );
    let status = fleet(&dir, &registry, &["status", "--json"], b"").await;
    assert_eq!(status.code, 0, "{}", status.stderr);
    let doc: Value = serde_json::from_str(&status.stdout).unwrap();
    let device = &doc["devices"][0]["status"]["device"];
    assert_eq!(device["platform"]["family"], "windows", "{doc}");

    let workdir = daemon.work.display().to_string();
    let run = fleet(
        &dir,
        &registry,
        &[
            "dispatch",
            "--device",
            "here",
            "--adapter",
            "echo",
            "--workdir",
            &workdir,
            "--wait",
        ],
        b"hello from the hub\n",
    )
    .await;
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stdout.contains("hello from the hub"), "{}", run.stdout);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pipe_that_is_not_a_fleetd_s_is_unreachable() {
    let dir = TempDir::new();
    let registry = format!(
        "[devices.here]\ntransport = \"local\"\nsocket = '\\\\.\\pipe\\fleet-it-nobody-{}'\n",
        std::process::id()
    );
    let status = fleet(&dir, &registry, &["status", "--json"], b"").await;
    assert_eq!(status.code, 1, "{}", status.stdout);
    let doc: Value = serde_json::from_str(&status.stdout).unwrap();
    assert_eq!(doc["devices"][0]["error"]["code"], "unreachable", "{doc}");
    let bad = fleet(
        &dir,
        "[devices.here]\ntransport = \"local\"\nsocket = 'C:\\fleetd.sock'\n",
        &["status"],
        b"",
    )
    .await;
    assert_eq!(bad.code, 2, "{}", bad.stderr);
    assert!(bad.stderr.contains("must name a pipe"), "{}", bad.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tls_on_loopback_with_keys_pki_made_private() {
    let dir = TempDir::new();
    let pki = dir.join("pki");
    let pki_s = pki.display().to_string();
    for args in [
        vec!["pki", "init", "--dir", &pki_s],
        vec![
            "pki",
            "issue-server",
            "dev-a",
            "--ip",
            "127.0.0.1",
            "--dir",
            &pki_s,
        ],
        vec![
            "pki",
            "issue-client",
            "hub",
            "--role",
            "monitor",
            "--dir",
            &pki_s,
        ],
    ] {
        let run = fleet(&dir, "", &args, b"").await;
        assert_eq!(run.code, 0, "{args:?}: {}", run.stderr);
    }
    for key in ["ca.key", "dev-a.key", "hub.key"] {
        let file = std::fs::File::open(pki.join(key)).unwrap();
        assert_eq!(fleet_win::acl::not_private(&file).unwrap(), None, "{key}");
    }
    let tls = format!(
        "\n[tls]\nlisten = \"127.0.0.1:0\"\nca = '{}'\ncert = '{}'\nkey = '{}'\n",
        pki.join("ca.pem").display(),
        pki.join("dev-a.pem").display(),
        pki.join("dev-a.key").display()
    );
    let daemon = Daemon::start(&dir, &tls).await;
    let registry = format!(
        "[devices.dev-a]\ntransport = \"tls\"\naddress = \"127.0.0.1:{}\"\nca = '{}'\ncert = '{}'\nkey = '{}'\n",
        daemon.tls_port.expect("fleetd listens on tls"),
        pki.join("ca.pem").display(),
        pki.join("hub.pem").display(),
        pki.join("hub.key").display()
    );
    let status = fleet(&dir, &registry, &["status", "--json"], b"").await;
    assert_eq!(status.code, 0, "{}", status.stderr);
    let doc: Value = serde_json::from_str(&status.stdout).unwrap();
    assert_eq!(
        doc["devices"][0]["status"]["device"]["platform"]["family"], "windows",
        "{doc}"
    );

    // A key the Users group may read is refused, as a key with group bits is on Unix.
    let granted = std::process::Command::new(format!(
        r"{}\System32\icacls.exe",
        std::env::var("SystemRoot").unwrap()
    ))
    .arg(pki.join("hub.key"))
    .args(["/grant", "*S-1-5-32-545:R"])
    .output()
    .unwrap();
    assert!(granted.status.success(), "{granted:?}");
    let refused = fleet(&dir, &registry, &["status"], b"").await;
    assert_eq!(refused.code, 2, "{}", refused.stderr);
    assert!(
        refused.stderr.contains("S-1-5-32-545"),
        "{}",
        refused.stderr
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pki_writes_no_key_into_a_directory_others_may_use() {
    let dir = TempDir::new();
    let pki = dir.join("shared");
    std::fs::create_dir(&pki).unwrap();
    let granted = std::process::Command::new(format!(
        r"{}\System32\icacls.exe",
        std::env::var("SystemRoot").unwrap()
    ))
    .arg(&pki)
    .args(["/grant", "*S-1-5-32-545:(OI)(CI)R"])
    .output()
    .unwrap();
    assert!(granted.status.success(), "{granted:?}");
    let run = fleet(
        &dir,
        "",
        &["pki", "init", "--dir", pki.to_str().unwrap()],
        b"",
    )
    .await;
    assert_ne!(run.code, 0);
    assert!(run.stderr.contains("S-1-5-32-545"), "{}", run.stderr);
    assert!(!pki.join("ca.key").exists(), "no key was written");
}
