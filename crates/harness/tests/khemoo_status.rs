//! `khemoo status --json` and `khemoo mcp` run as the built binary on a projects folder with a live
//! slot, a claim and accounts, with secrets planted where a careless reader would pick them up.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use harness::supervisor::{iso_of, now_s};
use serde_json::{Value, json};

const KHEMOO: &str = env!("CARGO_BIN_EXE_khemoo");

/// Text that must never reach either output.
const SECRETS: [&str; 5] = [
    "owner@example.com",
    "Acme Corporation",
    "sk-ant-oat01-SECRET",
    "Rotate the signing key",
    "ERROR gh: HTTP 401",
];

/// A scratch folder: a projects folder of two projects, `api` running a live tick on
/// `claude@work` with issue 42 claimed, and an accounts root holding that account.
struct Host(PathBuf);

impl Host {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("khemoo-status-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let projects = root.join("projects");
        for project in ["api", "web"] {
            std::fs::create_dir_all(projects.join(project).join("state/locks")).unwrap();
            std::fs::write(projects.join(project).join("harness.env"), "").unwrap();
        }
        std::fs::write(projects.join("host.env"), "").unwrap();
        let api = projects.join("api/state");
        private_dir(&root.join("agents/claude/claude-work"));
        std::fs::write(
            root.join("agents/claude/claude-work/.credentials.json"),
            r#"{"claudeAiOauth": {"accessToken": "sk-ant-oat01-SECRET"}, "email": "owner@example.com"}"#,
        )
        .unwrap();
        let now = now_s();
        std::fs::create_dir_all(api.join("accounts")).unwrap();
        std::fs::write(
            api.join("accounts/claude@work.json"),
            json!({
                "state": "signed_in",
                "method": "claude.ai",
                "expires_at": iso_of(now + 3 * 86_400 + 3_600),
                "plan": "max",
                "checked_at": now,
                "email": "owner@example.com",
                "organization": "Acme Corporation",
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(api.join("held"), "Rotate the signing key\n").unwrap();
        std::fs::create_dir_all(api.join("logs")).unwrap();
        std::fs::write(
            api.join("logs/allocator.log"),
            "20261201T000000Z claude@work=1[five_hour:10%] pool=1 room=1 busy=0 claimable=4 -> spawning 1\n\
             20261201T000100Z ERROR gh: HTTP 401 for owner@example.com\n",
        )
        .unwrap();
        std::fs::write(projects.join("web/state/paused"), "").unwrap();
        // This test's own process stands for the live tick.
        let pid = std::process::id();
        let identity = harness::process::identity(pid).unwrap();
        std::fs::write(
            api.join("locks/slot1.tick"),
            format!(
                "{pid} {} {} claude@work claude-opus-5-5 work\n",
                identity.start, identity.boot
            ),
        )
        .unwrap();
        std::fs::write(
            api.join("locks/claim.42"),
            format!("42 {pid} {}\n", iso_of(now)),
        )
        .unwrap();
        Self(root)
    }

    /// khemoo with an environment of this folder's alone, so no real account or state is read.
    fn khemoo(&self, args: &[&str]) -> Command {
        let mut command = Command::new(KHEMOO);
        command.args(args).env_clear();
        for kept in ["PATH", "SystemRoot", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(kept) {
                command.env(kept, value);
            }
        }
        let projects = self.0.join("projects");
        command
            .env("HOME", &self.0)
            .env("USERPROFILE", &self.0)
            .env("HARNESS_HOME", self.0.join("checkout"))
            .env("HARNESS_INSTANCE_DIR", projects.join("api"))
            .env("HARNESS_PROJECTS_DIR", &projects)
            .env("AGENT_ACCOUNTS_DIR", self.0.join("agents"))
            .env("USAGE_SOURCE_agy", "none");
        command
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn private_dir(path: &Path) {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .unwrap();
}

#[cfg(not(unix))]
fn private_dir(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
}

fn assert_clean(text: &str, root: &Path) {
    for secret in SECRETS {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    assert!(!text.contains("credentials"), "{text}");
    let root = root.display().to_string();
    assert!(!text.contains(&root), "a path leaked: {text}");
    let escaped = serde_json::to_string(&root).unwrap();
    assert!(
        !text.contains(escaped.trim_matches('"')),
        "a path leaked: {text}"
    );
}

/// What `khemoo status --json` gives of the host, checked against the folder's state.
fn check_status(status: &Value) {
    assert_eq!(status["unreadable"], json!([]), "{status}");
    assert_eq!(status["projects"], 2);
    let running = status["running"].as_array().unwrap();
    assert_eq!(running.len(), 1, "{status}");
    let run = &running[0];
    assert_eq!(run["project"], "api");
    assert_eq!(run["slot"], 1);
    assert_eq!(run["kind"], "work");
    assert_eq!(run["agent"], "claude@work");
    assert_eq!(run["model"], "claude-opus-5-5");
    assert_eq!(run["issue"], 42);
    assert!(run["running_s"].is_u64());
    let accounts: Vec<&str> = status["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|account| account["account"].as_str().unwrap())
        .collect();
    assert_eq!(accounts, ["claude@work", "agy@default"]);
    let work = &status["accounts"][0];
    for field in [
        "account",
        "state",
        "days_left",
        "plan",
        "reading",
        "windows",
        "cap",
        "checked_at",
        "read_at",
    ] {
        assert!(work.get(field).is_some(), "{field} in {work}");
    }
    assert_eq!(work.as_object().unwrap().len(), 9, "{work}");
    // Windows reads a folder's ACL, which a temporary folder's may fail: the kept check counts only
    // where the folder passes.
    if cfg!(unix) {
        assert_eq!(work["state"], "ending", "{work}");
        assert_eq!(work["days_left"], 3);
        assert_eq!(work["plan"], "max");
        assert!(work["checked_at"].is_string(), "{work}");
    } else {
        assert!(
            ["ending", "busy"].contains(&work["state"].as_str().unwrap()),
            "{work}"
        );
    }
    let mut queue = status["queue"].clone();
    let age = queue[0].as_object_mut().unwrap().remove("age_s").unwrap();
    assert!(age.as_u64().unwrap() > 0, "{age}");
    assert_eq!(
        queue,
        json!([
            {
                "project": "api",
                "paused_by_file": false,
                "held": true,
                "last_logged_claimable": 4,
                "logged_at": "2026-12-01T00:00:00Z",
            },
            {
                "project": "web",
                "paused_by_file": true,
                "held": false,
                "last_logged_claimable": null,
                "logged_at": null,
                "age_s": null,
            },
        ])
    );
}

#[test]
fn status_json_shows_the_projects_runs_accounts_and_queues_and_nothing_else() {
    let host = Host::new("json");
    let output = host.khemoo(&["status", "--json"]).output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let status: Value = serde_json::from_str(&stdout).unwrap();
    check_status(&status);
    assert_clean(&stdout, &host.0);
    assert!(
        output.stderr.is_empty(),
        "no path on stderr unless --why asks: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let told = host.khemoo(&["status", "--why"]).output().unwrap();
    let stderr = String::from_utf8(told.stderr).unwrap();
    assert!(stderr.starts_with("khemoo: "), "{stderr}");
    let lines = host.khemoo(&["status"]).output().unwrap();
    let text = String::from_utf8(lines.stdout).unwrap();
    assert!(
        text.contains("api slot 1 (work): claude@work claude-opus-5-5, "),
        "{text}"
    );
    assert!(
        text.contains("api: 4 claimable at the last start, 2026-12-01T00:00:00Z ("),
        "{text}"
    );
    assert!(
        text.contains("web: no start logged, paused by file"),
        "{text}"
    );
    assert_clean(&text, &host.0);
}

#[test]
fn mcp_answers_the_handshake_and_each_tool_and_survives_bad_input() {
    let host = Host::new("mcp");
    let mut child = host
        .khemoo(&["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let call = |id: u32, name: &str| {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": {} },
        })
        .to_string()
    };
    let mut input = [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" },
            },
        })
        .to_string(),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string(),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }).to_string(),
        call(3, "harness_status"),
        call(4, "harness_running"),
        call(5, "harness_accounts"),
        "{\"jsonrpc\": \"2.0\", \"id\": 6, \"method\": ".to_owned(),
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": "harness_status", "arguments": { "path": "/etc/passwd" } },
        })
        .to_string(),
        "x".repeat(1 << 20),
        json!({ "jsonrpc": "2.0", "id": 8, "method": "ping" }).to_string(),
    ]
    .join("\n");
    input.push('\n');
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let output = child.wait_with_output().unwrap();
    writer.join().unwrap().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let replies: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let ids: Vec<Value> = replies.iter().map(|reply| reply["id"].clone()).collect();
    assert_eq!(
        ids,
        [
            json!(1),
            json!(2),
            json!(3),
            json!(4),
            json!(5),
            Value::Null,
            json!(7),
            Value::Null,
            json!(8)
        ],
        "{stdout}"
    );
    for reply in &replies {
        assert_eq!(reply["jsonrpc"], "2.0");
    }
    let init = &replies[0]["result"];
    assert_eq!(init["protocolVersion"], "2025-06-18");
    assert_eq!(init["serverInfo"]["name"], "khemoo");
    assert_eq!(init["capabilities"], json!({ "tools": {} }));
    let tools: Vec<&str> = replies[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        tools,
        ["harness_status", "harness_running", "harness_accounts"]
    );
    let all = &replies[2]["result"];
    assert_eq!(all["isError"], false);
    let text: Value = serde_json::from_str(all["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, all["structuredContent"]);
    check_status(&all["structuredContent"]);
    let running = &replies[3]["result"]["structuredContent"];
    assert_eq!(running["running"], all["structuredContent"]["running"]);
    assert_eq!(running["unreadable"], false);
    assert!(running.get("accounts").is_none());
    let accounts = &replies[4]["result"]["structuredContent"];
    assert_eq!(accounts["accounts"], all["structuredContent"]["accounts"]);
    assert!(accounts.get("running").is_none());
    assert_eq!(replies[5]["error"]["code"], -32700);
    assert_eq!(replies[6]["result"]["isError"], true);
    assert!(replies[6]["result"].get("structuredContent").is_none());
    assert_eq!(replies[7]["error"]["code"], -32600);
    assert_eq!(replies[8]["result"], json!({}));
    assert_clean(&stdout, &host.0);
    assert!(
        output.stderr.is_empty(),
        "nothing on stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
