//! The collector, the page and the server against a scratch harness home with a fake resource
//! status command, queue count and gh, and the dashboard with none of the instance's optional
//! sources configured.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser as _;
use serde_json::{Value, json};

use super::collector::{Collector, Config, FLEET_OUTPUT_MAX_BYTES, Source, lock};
use super::github::GitHubClient;
use super::queue::QueueLabels;
use super::render;
use super::server::Server;
use super::testkit::{
    FIXTURES, FLEET_FIXTURES, TempDir, fixture_text, fleet_fixture_text, write_script,
};
use super::{App, Args, ENV_KEYS, env_path};

pub const FAKE_TOKEN: &str = "ghp_FAKEtokenFAKEtokenFAKEtoken0123456789";
pub const PINNED_EPOCH: f64 = 1_795_657_200.0;
const ACCESS_TOKEN: &str = "test-access-token-0123456789";

fn pinned() -> Box<dyn Fn() -> f64 + Send + Sync> {
    Box::new(|| PINNED_EPOCH)
}

fn strings(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

fn kill_group(child: &mut Child) {
    if let Some(pid) = i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        rustix::process::kill_process_group(pid, rustix::process::Signal::KILL).ok();
    }
    child.kill().ok();
    child.wait().ok();
}

/// A scratch harness home: state files from the fixtures, a fake resource status command, queue
/// count and gh, an instance harness.env holding a fake token and every optional source, and
/// fake ticks, run queues and build locks on demand.
pub struct FixtureHarness {
    _directory: TempDir,
    pub home: PathBuf,
    pub state: PathBuf,
    pub calls_log: PathBuf,
    pub ticks: Vec<Child>,
    helpers: Vec<Child>,
}

impl Drop for FixtureHarness {
    fn drop(&mut self) {
        for child in self.ticks.iter_mut().chain(self.helpers.iter_mut()) {
            kill_group(child);
        }
    }
}

impl FixtureHarness {
    pub fn new() -> Self {
        let directory = TempDir::new();
        let home = directory.path().join("harness");
        let state = home.join("state");
        for sub in ["bin", "libexec", "instance", "evidence", "buildlocks"] {
            std::fs::create_dir_all(home.join(sub)).ok();
        }
        for sub in ["locks", "logs", "model-cooldown"] {
            std::fs::create_dir_all(state.join(sub)).ok();
        }
        for (from, to) in [
            ("host_health.tsv", state.join("host_health.tsv")),
            ("host_health.streaks", state.join("host_health.streaks")),
            ("stalls.log", state.join("stalls.log")),
            ("allocator.log", state.join("logs/allocator.log")),
        ] {
            std::fs::copy(FIXTURES.join(from), to).ok();
        }
        write_usage_cache(&home.join("usage-cache.json"), 64, 52);
        std::fs::write(
            state.join("tick-model"),
            "claude-opus-5-5 claude-sonnet-5-2\n",
        )
        .ok();
        std::fs::write(state.join("model-cooldown/claude:claude-sonnet-5-2"), "").ok();
        std::fs::write(
            state.join("locks/claim.2501"),
            format!("2501 {} 2026-11-26T01:10:00Z\n", std::process::id()),
        )
        .ok();
        let calls_log = home.join("calls.log");
        let fixtures = FIXTURES.display();
        let (home_text, calls) = (home.display().to_string(), calls_log.display().to_string());
        std::fs::write(
            home.join("instance/harness.env"),
            format!(
                "# fixture\nTARGET_REPO=/nowhere\nWORKTREE_ROOT={home_text}/trees\nexport GH_TOKEN=\"{FAKE_TOKEN}\"\n\
                 GH_REPO=example/repo   # the target\nISSUE_LABEL=ai:plan\nFIRST_LABEL=ai:first\nLOW_LABEL=\"ai:low\"\n\
                 LANE_LABEL=ai:lane\nLANE_MODEL=claude-sonnet-5-2\nDASHBOARD_TITLE=\"Fixture <b>harness</b>\"\n\
                 RESOURCE_STATUS_CMD=\"'{home_text}/bin/resource-status' status\"\nDEVICE_PROBE_CMD=\"cat '{fixtures}/device_probe.txt'\"\n\
                 QUEUE_DEPTH_CMD=$HARNESS_HOME/bin/claimable\n\
                 RUN_QUEUE_GLOB={home_text}/evidence/*/runs*\nRUN_QUEUE_HOLDER=run_queue.sh\nRUN_QUEUE_STOP_WORDS=\"STOP YIELD NO-LEASE\"\n\
                 BUILD_LOCK_DIR={home_text}/buildlocks\nBUILD_LOCK_LOCAL=dev-build.lock\nBUILD_LOCK_REMOTE=dev-build-remote-{{name}}.lock\n\
                 BUILD_LOCK_NAMES=\"ci@worker-a.local=wa ci@192.0.2.6=laptop\"\nOTHER_SECRET=do-not-read\n"
            ),
        )
        .ok();
        write_script(
            &home.join("bin/resource-status"),
            &format!(
                "#!/usr/bin/env bash\necho \"resource-status $*\" >> \"{calls}\"\n\
                 if [ -s \"{home_text}/lease_override.txt\" ]; then cat \"{home_text}/lease_override.txt\"\n\
                 else cat \"{fixtures}/lease_status.txt\"; fi\n"
            ),
        );
        write_script(
            &home.join("bin/claimable"),
            &format!(
                "#!/usr/bin/env bash\necho \"claimable $* label=$ISSUE_LABEL token=${{GH_TOKEN:+set}} repo=$GH_REPO\" >> \"{calls}\"\n\
                 [ -e \"{home_text}/claimable-fail\" ] && {{ echo \"boom $GH_TOKEN\" >&2; exit 3; }}\necho 2\n"
            ),
        );
        write_script(
            &home.join("bin/crontab"),
            &format!(
                "#!/usr/bin/env bash\n[ -e \"{home_text}/cron-off\" ] && {{ echo \"# */2 * * * * {home_text}/bin/tick.sh\"; exit 0; }}\n\
                 echo \"*/2 * * * * {home_text}/bin/tick.sh\"\n"
            ),
        );
        write_script(&home.join("bin/gh"), &fake_gh(&calls, &home_text));
        Self {
            home,
            state,
            calls_log,
            ticks: Vec::new(),
            helpers: Vec::new(),
            _directory: directory,
        }
    }

    pub fn gh(&self) -> String {
        self.home.join("bin/gh").display().to_string()
    }

    /// A config reading this home, with its data dir inside it.
    pub fn config(&self) -> Config {
        let home = &self.home;
        let path = |relative: &str| home.join(relative).display().to_string();
        let mut config = Config::new(home.clone(), home.join("dashboard-data"));
        config.repo = Some("example/repo".to_owned());
        config.labels = QueueLabels {
            queue: "ai:plan".to_owned(),
            lane: "ai:lane".to_owned(),
            ..QueueLabels::default()
        };
        config.usage_cache = home.join("usage-cache.json");
        config.remote_interval_s = 0.0;
        config.crontab_command = vec![path("bin/crontab")];
        config.resource_status_command = vec![path("bin/resource-status"), "status".to_owned()];
        config.device_probe_command = vec![
            "cat".to_owned(),
            FIXTURES.join("device_probe.txt").display().to_string(),
        ];
        config.queue_depth_command = vec![path("bin/claimable")];
        config.worktree_root = path("trees");
        config.run_queue_glob = format!("{}/evidence/*/runs*", home.display());
        "run_queue.sh".clone_into(&mut config.run_queue_holder);
        config.run_queue_stop_words = strings(&["STOP", "YIELD", "NO-LEASE"]);
        config.build_lock_dir = home.join("buildlocks");
        "dev-build.lock".clone_into(&mut config.build_lock_local);
        "dev-build-remote-{name}.lock".clone_into(&mut config.build_lock_remote);
        config.build_lock_names = vec![
            ("ci@worker-a.local".to_owned(), "wa".to_owned()),
            ("ci@192.0.2.6".to_owned(), "laptop".to_owned()),
        ];
        config
    }

    pub fn collector_with(
        &self,
        config: Config,
        clock: Box<dyn Fn() -> f64 + Send + Sync>,
    ) -> Collector {
        let github = GitHubClient::new("example/repo", Some(FAKE_TOKEN), &self.gh()).ok();
        Collector::new(config, github, clock)
    }

    pub fn collector(&self) -> Collector {
        self.collector_with(self.config(), pinned())
    }

    pub fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(&self.calls_log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Starts a process that looks like a harness tick: argv[0] `claude`, argv[1] `-p`, stdout to
    /// a tick log, a slot lock open, and one tool shell child wrapping its command as Claude Code
    /// does. The tool shell sleeps before its `eval`, so the command is only carried in its argv,
    /// never run: it may be any text, quoting that does not parse included.
    #[cfg(target_os = "linux")]
    pub fn start_fake_tick(&mut self, issue: i64, slot: i64, tool_command: &str) -> i64 {
        self.start_marked_tick(
            issue,
            slot,
            tool_command,
            "claude",
            "claude-opus-5-5",
            "work",
        )
    }

    /// A fake tick as the runner starts one: recorded in its slot's `locks/slot<n>.tick`, with the
    /// slot lock open and `HARNESS_TICK` describing it to its own tool shells.
    #[cfg(target_os = "linux")]
    pub fn start_marked_tick(
        &mut self,
        issue: i64,
        slot: i64,
        tool_command: &str,
        agent: &str,
        model: &str,
        kind: &str,
    ) -> i64 {
        use std::os::unix::process::CommandExt as _;
        let escaped = tool_command.replace('\'', "'\"'\"'");
        let tool_argument = self.home.join(format!("tool_argument_{slot}.txt"));
        std::fs::write(
            &tool_argument,
            format!("true && sleep 30 && eval '{escaped}' < /dev/null && pwd -P >| /dev/null"),
        )
        .ok();
        let script = self.home.join(format!("fake_tick_{slot}.sh"));
        std::fs::write(
            &script,
            format!("bash -c \"$(cat '{}')\" &\nwait\n", tool_argument.display()),
        )
        .ok();
        let lock = self.state.join(format!("locks/slot{slot}.lock"));
        let log = self
            .state
            .join(format!("logs/tick-20261126T013000Z-slot{slot}.log"));
        let child = Command::new("bash")
            .args([
                "-c",
                "exec 9>\"$1\" >\"$2\"; exec -a \"$4\" bash \"$3\"",
                "_",
            ])
            .arg(&lock)
            .arg(&log)
            .arg(&script)
            .arg(agent)
            .env(
                "HARNESS_TICK",
                format!(
                    "state={} slot={slot} agent={agent} model={model} kind={kind}",
                    self.state.display()
                ),
            )
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("bash starts");
        let pid = i64::from(child.id());
        self.ticks.push(child);
        std::fs::write(
            self.state.join(format!("locks/slot{slot}.tick")),
            format!(
                "{pid} {} {} {agent} {model} {kind}\n",
                start_ticks(pid),
                boot_id()
            ),
        )
        .ok();
        std::fs::write(
            self.state.join(format!("locks/claim.{issue}")),
            format!("{issue} {pid} 2026-11-26T01:30:00Z\n"),
        )
        .ok();
        std::fs::write(
            self.state.join("locks/claim.2001"),
            format!("2001 {pid} 2026-11-25T01:00:00Z\n"),
        )
        .ok();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let children = Command::new("ps")
                .args(["-o", "args=", "--ppid", &pid.to_string()])
                .output()
                .map(|output| output.stdout)
                .unwrap_or_default();
            if String::from_utf8_lossy(&children).contains("eval '") {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        pid
    }

    /// Writes a run folder and starts a process that looks like its `run_queue.sh` holder;
    /// `{pid}` in the queue log stands for the holder's pid.
    #[cfg(target_os = "linux")]
    pub fn start_fake_queue(
        &mut self,
        issue: i64,
        runs: &str,
        status: &str,
        queue_log: &str,
    ) -> i64 {
        use std::os::unix::process::CommandExt as _;
        let script = self.home.join("bin/run_queue.sh");
        std::fs::write(&script, "sleep 30\n").ok();
        let holder = Command::new("bash")
            .arg(&script)
            .process_group(0)
            .spawn()
            .expect("bash starts");
        let pid = i64::from(holder.id());
        self.helpers.push(holder);
        let folder = self
            .home
            .join(format!("evidence/2026-11-26-{issue}-fixture/{runs}"));
        std::fs::create_dir_all(&folder).ok();
        std::fs::write(folder.join("status"), status).ok();
        std::fs::write(
            folder.join("queue.log"),
            queue_log.replace("{pid}", &pid.to_string()),
        )
        .ok();
        pid
    }

    /// Takes a build lock as a build does (pid and tree written into it) and starts a waiter in
    /// another tree.
    #[cfg(target_os = "linux")]
    pub fn hold_build_lock(
        &mut self,
        name: &str,
        holder_issue: i64,
        waiter_issue: i64,
    ) -> (i64, i64) {
        use std::os::unix::process::CommandExt as _;
        let lock = self
            .home
            .join(format!("buildlocks/dev-build-remote-{name}.lock"));
        let holder = Command::new("bash")
            .args(["-c", "exec 8>\"$1\"; flock 8; sleep 30", "_"])
            .arg(&lock)
            .process_group(0)
            .spawn()
            .expect("bash starts");
        let holder_pid = i64::from(holder.id());
        self.helpers.push(holder);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !lock.exists() {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(200));
        std::fs::write(
            &lock,
            format!(
                "pid {holder_pid}, {}/trees/app-{holder_issue}, app\n",
                self.home.display()
            ),
        )
        .ok();
        let tree = self.home.join(format!("trees/app-{waiter_issue}"));
        std::fs::create_dir_all(&tree).ok();
        let waiter = Command::new("flock")
            .arg(&lock)
            .args(["sleep", "30"])
            .current_dir(&tree)
            .process_group(0)
            .spawn()
            .expect("flock starts");
        let waiter_pid = i64::from(waiter.id());
        self.helpers.push(waiter);
        while Instant::now() < deadline {
            let listing = Command::new("lslocks")
                .args(["-n", "-o", "PID,MODE,PATH"])
                .output()
                .map(|output| output.stdout)
                .unwrap_or_default();
            let listing = String::from_utf8_lossy(&listing);
            if listing.lines().any(|line| {
                line.split_whitespace().next() == Some(&waiter_pid.to_string())
                    && line.contains('*')
            }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        (holder_pid, waiter_pid)
    }
}

/// A claude usage cache read now, with these window percentages.
fn write_usage_cache(path: &Path, five_hour: u32, weekly: u32) {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    std::fs::write(
        path,
        format!(r#"{{"timestamp":{now_ms},"data":{{"fiveHourPercent":{five_hour},"fiveHourResetsAt":"2026-11-26T04:00:00Z","weeklyPercent":{weekly}}}}}"#),
    )
    .ok();
}

/// A fake gh answering the dashboard's read-only queries from the fixtures, logging each call:
/// example/api's from `api/`, example/broken's never, every other repository's from the rest.
fn fake_gh(calls: &str, home: &str) -> String {
    let fixtures = FIXTURES.display();
    format!(
        r#"#!/usr/bin/env bash
fixtures="{fixtures}"
printf 'gh %s\n' "$(printf '%s\0' "$@" | jq -Rsc 'split("\u0000")[:-1]')" >> "{calls}"
[ "${{GH_TOKEN:-}}" = "{FAKE_TOKEN}" ] || {{ echo "no token" >&2; exit 4; }}
query=""; closed=""; first=""; search_issues=""; repo=repo
for argument in "$@"; do
    case "$argument" in
        query=*) query=${{argument#query=}} ;;
        *"is:issue is:closed"*) closed=1 ;;
        label=ai:first) first=1 ;;
        search/issues) search_issues=1 ;;
    esac
    case "$argument" in
        name=api|*repo:example/api\ *) repo=api ;;
        name=broken|*repo:example/broken\ *) repo=broken ;;
    esac
done
if [ -e "{home}/gh-fail" ] || [ -e "{home}/gh-fail-$repo" ] || [ "$repo" = broken ]; then
    echo "HTTP 401: Bad credentials for token $GH_TOKEN" >&2; exit 1
fi
[ "$repo" = api ] && fixtures="$fixtures/api"
if [ -n "$search_issues" ]; then
    echo '{{"items": [{{"number": 2490}}]}}'
elif [[ "$query" == *"issues("* ]]; then
    name=issues.json; [ -n "$first" ] && name=issues_first.json
    jq -c '{{data: {{repository: {{issues: {{totalCount: length, pageInfo: {{hasNextPage: false, endCursor: null}}, nodes: .}}}}}}}}' "$fixtures/$name"
elif [[ "$query" == *"pullRequests("* ]]; then
    jq -c '{{data: {{repository: {{pullRequests: {{nodes: .}}}}}}}}' "$fixtures/pulls.json"
elif [[ "$query" == *"search("* && -n "$closed" ]]; then
    jq -c '{{data: {{search: {{issueCount: length, nodes: .}}}}}}' "$fixtures/closed.json"
elif [[ "$query" == *"search("* ]]; then
    jq -c '{{data: {{search: {{issueCount: length, nodes: .}}}}}}' "$fixtures/merged.json"
elif [[ "$query" == *"issueOrPullRequest"* ]]; then
    numbers=$(printf '%s' "$query" | grep -o 'n[0-9]*: issueOrPullRequest' | tr -dc '0-9 \n')
    jq -nc --argjson states "$(cat "$fixtures/states.json")" '{{data: {{repository: ($ARGS.positional | map({{key: ("n" + .), value: (if $states[.] then {{state: $states[.]}} else null end)}}) | from_entries)}}}}' --args $numbers
else
    echo "unexpected call" >&2; exit 2
fi
"#
    )
}

/// A collector on a fixture home with a tick (on Linux), its first local sample, GitHub read and
/// queue count, and the snapshot after them.
struct Loaded {
    harness: FixtureHarness,
    collector: Collector,
    snapshot: Value,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    tick_pid: Option<i64>,
}

fn loaded() -> Loaded {
    #[allow(unused_mut)]
    let mut harness = FixtureHarness::new();
    #[cfg(target_os = "linux")]
    let tick_pid = Some(harness.start_fake_tick(2464, 3, "sleep 30"));
    #[cfg(not(target_os = "linux"))]
    let tick_pid = None;
    let collector = harness.collector();
    collector.refresh_local_sample_in_place();
    collector.refresh_github_in_place();
    collector.refresh_claimable_in_place();
    let snapshot = collector.snapshot();
    Loaded {
        harness,
        collector,
        snapshot,
        tick_pid,
    }
}

fn page(snapshot: &Value) -> String {
    render::render(snapshot, 30, "")
}

fn source_error(snapshot: &Value, name: &str) -> Value {
    snapshot["sources"][name]["error"].clone()
}

#[test]
fn publisher_keeps_its_own_cadence_whatever_the_source_intervals() {
    let harness = FixtureHarness::new();
    let mut config = harness.config();
    config.local_interval_s = 0.0;
    config.github_interval_s = 0.0;
    config.claimable_interval_s = 3600.0;
    let collector = Arc::new(harness.collector_with(config, pinned()));
    let published = Arc::new(Mutex::new(0));
    let counter = Arc::clone(&published);
    collector
        .start(Some(Box::new(move || *lock(&counter) += 1)), 1.0)
        .expect("starts");
    let deadline = Instant::now() + Duration::from_secs(5);
    while *lock(&published) < 3 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    collector.stop();
    assert!(*lock(&published) >= 3);
}

#[test]
fn a_refresh_that_panics_is_stored_as_the_failure_and_the_loop_goes_on() {
    let loaded = loaded();
    let calls = Mutex::new(0);
    let collector = &loaded.collector;
    collector.run_periodically(Source::Github, 0.01, &|| {
        let mut count = lock(&calls);
        *count += 1;
        if *count >= 3 {
            collector.ask_stop();
        }
        drop(count);
        panic!("boom");
    });
    assert_eq!(*lock(&calls), 3);
    let github = &collector.snapshot()["sources"]["github"];
    assert_eq!(github["error"], "panic: boom");
    let logged = lock(&collector.logged).clone();
    assert_eq!(logged.len(), 3);
    assert!(
        logged
            .iter()
            .all(|line| line == "Dashboard refresh of github failed: boom"),
        "{logged:?}"
    );
    assert!(!github["fetched_at"].is_null());
}

#[cfg(target_os = "linux")]
#[test]
fn every_panel_has_data() {
    let loaded = loaded();
    let snapshot = &loaded.snapshot;
    let pulls: Vec<(Value, Value, Value)> = snapshot["pulls"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|pull| {
            (
                pull["number"].clone(),
                pull["draft"].clone(),
                pull["checks"].clone(),
            )
        })
        .collect();
    assert_eq!(
        pulls,
        [
            (json!(2512), json!(false), json!("SUCCESS")),
            (json!(2511), json!(true), json!("PENDING")),
            (json!(2509), json!(false), json!("FAILURE")),
            (json!(2507), json!(false), json!(null)),
        ]
    );
    let keys: Vec<&str> = snapshot["machines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|machine| machine["key"].as_str())
        .collect();
    assert_eq!(keys, ["local", "ci@worker-a.local", "ci@192.0.2.6"]);
    let worker = &snapshot["machines"][1];
    assert_eq!(
        (&worker["status"], &worker["upload_mb_s"], &worker["load1"]),
        (&json!("ok"), &json!(64.1), &json!(5.5))
    );
    assert_eq!(worker["gpu"]["util_pct"], 63.0);
    assert_eq!(
        worker["history"]["gpu_util"].as_array().map(Vec::len),
        Some(3)
    );
    assert_eq!(
        worker["slots"].as_array().map(|slots| slots
            .iter()
            .map(|slot| slot["slot"].clone())
            .collect::<Vec<_>>()),
        Some(vec![json!(4), json!(5)])
    );
    let demoted = &snapshot["machines"][2];
    assert_eq!(demoted["status"], "down");
    assert!(
        demoted["signals"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|signal| signal["text"] == "moved last (3 bad probes)")
    );
    assert_eq!(demoted["history"]["down"], json!([1_795_656_961.0]));
    assert_eq!(
        snapshot["machines"][0]["card_note"],
        "harness off (left to its owner)"
    );
    assert_eq!(snapshot["machines"][0]["gpu"]["name"], "Example Device");
    assert_eq!(
        snapshot["machines"][0]["gpu_processes"],
        json!([{"pid": 4242, "used_mb": 512.0, "name": "python3", "container": null}])
    );
    let mut local_keys: Vec<&String> = snapshot["machines"][0]
        .as_object()
        .map(|map| map.keys().collect())
        .unwrap_or_default();
    local_keys.sort();
    assert_eq!(
        local_keys,
        [
            "age_s",
            "card_note",
            "connect_s",
            "containers",
            "gpu",
            "gpu_processes",
            "history",
            "key",
            "kind",
            "load1",
            "mem_total_mb",
            "mem_used_mb",
            "name",
            "nproc",
            "probe_error",
            "sampled_at",
            "signals",
            "slot_count",
            "slots",
            "status",
            "streak",
            "upload_mb_s",
        ]
    );
    let mut remote_keys: Vec<&String> = snapshot["machines"][1]
        .as_object()
        .map(|map| map.keys().collect())
        .unwrap_or_default();
    remote_keys.sort();
    assert_eq!(
        remote_keys,
        [
            "age_s",
            "card_note",
            "connect_s",
            "containers",
            "gpu",
            "gpu_processes",
            "history",
            "key",
            "kind",
            "load1",
            "mem_total_mb",
            "mem_used_mb",
            "name",
            "nproc",
            "preferred_rank",
            "probe_age_s",
            "probe_error",
            "probe_stale",
            "probed_at",
            "sampled_at",
            "signals",
            "slot_count",
            "slots",
            "status",
            "streak",
            "upload_mb_s",
            "upload_timed_out",
        ]
    );

    let leases = &snapshot["leases"];
    assert_eq!(leases["available"], true);
    assert_eq!(leases["slots"].as_array().map(Vec::len), Some(7));
    assert_eq!(leases["whole_card_holds"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        (
            &leases["whole_card_holds"][0]["issue"],
            &leases["whole_card_holds"][0]["slots"]
        ),
        (&json!(2490), &json!([4, 5]))
    );
    assert_eq!(leases["operator_priority"], json!(["2490", "2488"]));
    assert_eq!(leases["device"]["issue"], 2466);
    assert_eq!(leases["waits"].as_array().map(Vec::len), Some(2));

    assert_eq!(snapshot["ticks"].as_array().map(Vec::len), Some(1));
    let tick = &snapshot["ticks"][0];
    assert_eq!(tick["pid"].as_i64(), loaded.tick_pid);
    assert_eq!(
        (&tick["issue"], &tick["issue_source"], &tick["slot"]),
        (&json!(2464), &json!("claim"), &json!(3))
    );
    assert_eq!(
        tick["title"],
        "feat: give each region of material a persistent rest state"
    );

    let queue = &snapshot["queue"];
    assert_eq!(queue["counts"]["running"], 1);
    assert_eq!(queue["claimable_count"], 3);
    let mut held: Vec<i64> = queue["groups"]["held"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|issue| issue["number"].as_i64())
        .collect();
    held.sort_unstable();
    assert_eq!(held, [2503, 2504]);
    let listed: Vec<i64> = queue["groups"]
        .as_object()
        .into_iter()
        .flat_map(|groups| groups.values())
        .flat_map(|issues| issues.as_array().into_iter().flatten())
        .filter_map(|issue| issue["number"].as_i64())
        .collect();
    assert!(!listed.contains(&2600));
    assert_eq!(
        (
            &queue["claimable_sh"]["value"],
            &queue["claimable_sh"]["unverified"]
        ),
        (&json!(2), &json!(false))
    );
    assert_eq!(
        queue["allocator_claimable"],
        json!({"value": "2", "at": "2026-11-26T01:32:06Z", "unverified": false})
    );
    assert_eq!(snapshot["harness"]["waiting_count"], 3);
    assert_eq!(
        snapshot["harness"]["waiting_count_from_failing_read"],
        false
    );
    assert!(queue["error"].is_null());
    let landings: Vec<i64> = snapshot["landings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|pull| pull["number"].as_i64())
        .collect();
    assert_eq!(landings, [2496, 2499]);

    assert_eq!(
        snapshot["health"]["stalls"].as_array().map(Vec::len),
        Some(4)
    );
    assert_eq!(
        snapshot["health"]["allocator"]
            .as_array()
            .and_then(|lines| lines.last())
            .map(|line| line["kind"].clone()),
        Some(json!("chain"))
    );
    let usage = &snapshot["usage"];
    assert_eq!(usage["agents"].as_array().map(Vec::len), Some(1));
    let claude = &usage["agents"][0];
    assert_eq!(
        (&claude["agent"], &claude["reading"]["state"]),
        (&json!("claude"), &json!("fresh"))
    );
    let windows: Vec<(Value, Value, Value)> = claude["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|window| {
            (
                window["name"].clone(),
                window["used_pct"].clone(),
                window["cap"].clone(),
            )
        })
        .collect();
    assert_eq!(
        windows,
        [
            (json!("five_hour"), json!(64.0), json!(4)),
            (json!("weekly"), json!(52.0), json!(8))
        ]
    );
    assert_eq!(
        (&claude["cap"], &usage["pool_cap"], &usage["width"]),
        (&json!(4), &json!(4), &json!(8))
    );
    let harness = &snapshot["harness"];
    assert_eq!(harness["last_allowed"], 10);
    assert_eq!(
        harness["tick_models"],
        json!(["claude:claude-opus-5-5", "claude:claude-sonnet-5-2"])
    );
    let cooling = harness["cooling_models"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(cooling.len(), 1);
    assert_eq!(
        (
            &cooling[0]["entry"],
            &cooling[0]["agent"],
            &cooling[0]["label"]
        ),
        (
            &json!("claude:claude-sonnet-5-2"),
            &json!("claude"),
            &json!("claude Sonnet 5.2")
        )
    );
    assert!(
        cooling[0]["remaining_s"]
            .as_i64()
            .is_some_and(|remaining| remaining > 0)
    );
    assert_eq!(harness["work_waiting"], true);
}

#[test]
fn calls_are_read_only() {
    let loaded = loaded();
    let calls = loaded.harness.calls();
    assert!(!calls.is_empty());
    for call in calls {
        if call.starts_with("resource-status") {
            assert_eq!(call, "resource-status status");
        } else if let Some(arguments) = call.strip_prefix("gh ") {
            let arguments: Vec<String> = serde_json::from_str(arguments).expect("logged argv");
            assert_eq!(arguments[0], "api");
            let query = arguments
                .iter()
                .find(|argument| argument.starts_with("query="))
                .cloned()
                .unwrap_or_default();
            assert!(!query.contains("mutation"));
            if arguments[1] != "graphql" {
                assert_eq!(arguments[1..3], ["-X", "GET"]);
            }
        } else {
            assert_eq!(call, "claimable  label=ai:plan token=set repo=example/repo");
        }
    }
    let locks = std::fs::read_dir(loaded.harness.state.join("locks"))
        .into_iter()
        .flatten()
        .flatten();
    assert!(
        !locks
            .into_iter()
            .any(|entry| entry.file_name().to_string_lossy().starts_with("dashboard"))
    );
    assert!(
        loaded
            .harness
            .home
            .join("dashboard-data/local_history.tsv")
            .exists()
    );
}

#[test]
fn the_default_queue_count_is_the_harness_binarys_claimable() {
    let harness = FixtureHarness::new();
    let bin = harness.home.join("bin/fake-harness");
    write_script(
        &bin,
        &format!(
            "#!/usr/bin/env bash\necho \"harness $* label=$ISSUE_LABEL\" >> \"{}\"\necho 4\n",
            harness.calls_log.display()
        ),
    );
    let mut config = harness.config();
    config.queue_depth_command = Vec::new();
    config.harness_bin = bin.display().to_string();
    let collector = harness.collector_with(config, pinned());
    collector.refresh_claimable_in_place();
    assert_eq!(
        lock(&collector.results)
            .claimable_sh
            .as_ref()
            .and_then(|slot| slot.data),
        Some(4)
    );
    assert!(
        harness
            .calls()
            .contains(&"harness claimable label=ai:plan".to_owned())
    );
}

#[test]
fn page_renders_every_panel_and_escapes() {
    let loaded = loaded();
    let page = page(&loaded.snapshot);
    let mut expected = vec![
        "Harness status",
        "<meta http-equiv=\"refresh\" content=\"30;url=/",
        r#"<button class="pin" type="button" aria-pressed="true" aria-label="Keep the sidebar open" title="Keep the sidebar open" hidden>"#,
        "ci@worker-a.local",
        "moved last (3 bad probes)",
        "Resource slots and leases",
        "whole device",
        "operator priority",
        "Running ticks",
        "Claimable",
        "from this read (ai:plan)",
        "from this read (ai:plan)</span><span>queue count 2",
        "held back by the first-before-low gate: 2",
        "#2503",
        "Waiting on the operator",
        "Waiting for sign-off",
        "#2200",
        "Landings",
        r#"Pull requests</span> <span class="sub"><a href="https://github.com/example/repo" target="_blank" rel="noopener noreferrer">example/repo</a></span> <span class="sub">4 open</span>"#,
        "<span class=\"pill serious\"><i></i>changes requested</span>",
        "<span class=\"pill critical\"><i></i>failing</span>",
        "<span class=\"pill idle\"><i></i>draft</span>",
        "<span class=\"chip\">fork</span>",
        "#2499",
        "Stalls",
        "lock_wait",
        "Allocator",
        "spawn",
        "usage",
        "<svg",
        "polyline",
        "prefers-color-scheme:dark",
        "work waiting",
    ];
    if cfg!(target_os = "linux") {
        expected.extend(["#2464", "Opus 5.5"]);
    }
    for text in expected {
        assert!(page.contains(text), "{text}");
    }
    assert!(!page.contains("<script>alert(1)</script>"));
    assert!(page.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert_eq!(page.matches("<script").count(), 1);
    assert!(page.contains("<script defer src=\"/dashboard.js"));
    for table in page.split("<table").skip(1) {
        let table = table.split("</table>").next().unwrap_or_default();
        assert!(
            table.contains(r#"<th scope="col">"#),
            "a table names its columns: {table}"
        );
    }
    assert!(!page.contains("<th>"));
    for meter in page.split(r#"<span class="meter"#).skip(1) {
        let tag = meter.split('>').next().unwrap_or_default();
        assert!(
            tag.contains(r#"role="meter""#) || tag.contains(r#"aria-hidden="true""#),
            "a meter reads as one: {tag}"
        );
    }
}

#[test]
fn no_token_in_page_or_json() {
    let loaded = loaded();
    assert!(!loaded.snapshot.to_string().contains(FAKE_TOKEN));
    assert!(!page(&loaded.snapshot).contains(FAKE_TOKEN));
    assert!(!format!("{:?}", loaded.collector.github).contains(FAKE_TOKEN));
    assert!(!format!("{:?}", loaded.collector.config).contains(FAKE_TOKEN));
}

#[test]
fn gh_failure_is_redacted_and_keeps_the_last_read() {
    let loaded = loaded();
    std::fs::write(loaded.harness.home.join("gh-fail"), "").ok();
    std::fs::write(loaded.harness.home.join("claimable-fail"), "").ok();
    loaded.collector.refresh_github_in_place();
    loaded.collector.refresh_claimable_in_place();
    let snapshot = loaded.collector.snapshot();
    let error = snapshot["queue"]["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("Bad credentials for token [redacted]"),
        "{error}"
    );
    let claimable_error = snapshot["queue"]["claimable_sh"]["error"]
        .as_str()
        .unwrap_or_default();
    assert!(
        claimable_error.contains("boom [redacted]"),
        "{claimable_error}"
    );
    assert_eq!(
        snapshot["queue"]["counts"],
        loaded.snapshot["queue"]["counts"]
    );
    assert_eq!(snapshot["queue"]["claimable_sh"]["value"], 2);
    assert!(!snapshot.to_string().contains(FAKE_TOKEN));
    assert!(!page(&snapshot).contains(FAKE_TOKEN));
}

#[test]
fn paused_by_file_or_commented_cron_line_stops_the_work_waiting_signal() {
    let loaded = loaded();
    std::fs::write(loaded.harness.home.join("cron-off"), "").ok();
    loaded.collector.refresh_local_sample_in_place();
    let harness = loaded.collector.snapshot()["harness"].clone();
    assert_eq!(
        (&harness["paused"], &harness["paused_reason"]),
        (&json!(true), &json!("no active bin/tick.sh cron line"))
    );
    assert_eq!(harness["work_waiting"], false);
    std::fs::remove_file(loaded.harness.home.join("cron-off")).ok();
    std::fs::write(loaded.harness.state.join("paused"), "").ok();
    loaded.collector.refresh_local_sample_in_place();
    let harness = loaded.collector.snapshot()["harness"].clone();
    assert_eq!(
        (&harness["paused"], &harness["paused_reason"]),
        (&json!(true), &json!("state/paused present"))
    );
}

#[cfg(target_os = "linux")]
#[test]
fn counts_taken_while_the_own_read_fails_are_unverified() {
    let mut harness = FixtureHarness::new();
    harness.start_fake_tick(2464, 3, "sleep 30");
    let clock = Arc::new(Mutex::new(1_795_656_600.0));
    let reading = Arc::clone(&clock);
    let collector = harness.collector_with(harness.config(), Box::new(move || *lock(&reading)));
    collector.refresh_github_in_place();
    *lock(&clock) = 1_795_656_900.0;
    std::fs::write(harness.home.join("gh-fail"), "").ok();
    collector.refresh_github_in_place();
    *lock(&clock) = 1_795_657_000.0;
    collector.refresh_claimable_in_place();
    let snapshot = collector.snapshot();
    let queue = &snapshot["queue"];
    assert_eq!(queue["allocator_claimable"]["unverified"], true);
    assert_eq!(queue["claimable_sh"]["unverified"], true);
    assert_eq!(snapshot["harness"]["waiting_count"], 3);
    assert_eq!(snapshot["harness"]["waiting_count_from_failing_read"], true);
    let unverified: HashMap<String, Value> = snapshot["health"]["allocator"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|line| {
            (
                line["time"].as_str().unwrap_or_default().to_owned(),
                line["claimable_unverified"].clone(),
            )
        })
        .collect();
    assert_eq!(unverified["2026-11-26T01:32:06Z"], true);
    assert_eq!(unverified["2026-11-26T01:00:13Z"], false);
    assert_eq!(
        queue["github_outages"],
        json!([{"from": "2026-11-26T01:30:00Z", "to": null}])
    );
    let rendered = page(&snapshot);
    assert!(rendered.contains("claimable unverified"));
    assert!(rendered.contains("at the last good read"));

    std::fs::remove_file(harness.home.join("gh-fail")).ok();
    *lock(&clock) = 1_795_657_200.0;
    collector.refresh_github_in_place();
    *lock(&clock) = 1_795_657_260.0;
    collector.refresh_claimable_in_place();
    let snapshot = collector.snapshot();
    assert_eq!(snapshot["queue"]["allocator_claimable"]["unverified"], true);
    assert_eq!(snapshot["queue"]["claimable_sh"]["unverified"], false);
    assert_eq!(
        snapshot["harness"]["waiting_count_from_failing_read"],
        false
    );
    assert_eq!(
        snapshot["queue"]["github_outages"],
        json!([{"from": "2026-11-26T01:30:00Z", "to": "2026-11-26T01:40:00Z"}])
    );
}

#[test]
fn the_queue_count_reads_the_claims_of_the_dashboards_state() {
    let harness = FixtureHarness::new();
    let state = harness.home.join("projects/web/state");
    let seen = harness.home.join("count-state");
    let count = harness.home.join("bin/count");
    write_script(
        &count,
        &format!(
            "#!/usr/bin/env bash\nprintf '%s' \"$HARNESS_STATE\" > '{}'\necho 2\n",
            seen.display()
        ),
    );
    let mut config = harness.config();
    config.harness_state = Some(state.clone());
    config.queue_depth_command = vec![count.display().to_string()];
    harness
        .collector_with(config, pinned())
        .refresh_claimable_in_place();
    assert_eq!(
        std::fs::read_to_string(&seen).unwrap_or_default(),
        state.display().to_string()
    );
}

#[test]
fn claimable_has_no_count_until_github_is_read() {
    let harness = FixtureHarness::new();
    let collector = harness.collector();
    let unread = collector.snapshot();
    assert!(unread["harness"]["waiting_count"].is_null());
    std::fs::write(harness.home.join("gh-fail"), "").ok();
    collector.refresh_github_in_place();
    let failed = collector.snapshot();
    assert!(failed["harness"]["waiting_count"].is_null());
    let rendered = page(&failed);
    assert!(rendered.contains("GitHub not read yet"));
    assert!(!rendered.contains("at the last good read"));

    std::fs::remove_file(harness.home.join("gh-fail")).ok();
    collector.refresh_github_in_place();
    assert!(collector.snapshot()["harness"]["waiting_count"].is_u64());
}

#[test]
fn restart_serves_the_saved_github_read() {
    let loaded = loaded();
    let restarted = loaded.harness.collector();
    restarted.load_github_cache_in_place();
    let snapshot = restarted.snapshot();
    assert_eq!(
        snapshot["queue"]["counts"]["claimable"],
        loaded.snapshot["queue"]["counts"]["claimable"]
    );
    if cfg!(target_os = "linux") {
        assert_eq!(snapshot["queue"]["counts"]["claimable"], 3);
    }
    assert_eq!(
        snapshot["queue"]["age_s"], 0,
        "{}",
        loaded.snapshot["queue"]["error"]
    );
    assert!(snapshot["queue"]["error"].is_null());
}

#[test]
fn local_history_survives_a_restart() {
    let loaded = loaded();
    let restarted = loaded.harness.collector();
    restarted.load_local_history_in_place();
    let history = lock(&restarted.history);
    assert_eq!(history.len(), 1);
    assert_eq!(history[0][0], Some(PINNED_EPOCH));
}

#[test]
fn a_remote_machine_charts_memory_from_its_probes() {
    use super::collector::Slot;
    use super::models::MachineProbe;
    let harness = FixtureHarness::new();
    let collector = harness.collector();
    let host = "ci@worker-a.local";
    let probe = |used: f64, total: Option<f64>| MachineProbe {
        mem_used_mb: Some(used),
        mem_total_mb: total,
        ..MachineProbe::default()
    };
    let round = |epoch: f64, slot: Slot<MachineProbe>| {
        collector.store_remote_probes_in_place(
            HashMap::from([(host.to_owned(), slot)]),
            epoch,
            None,
        );
    };
    let old = PINNED_EPOCH - 7.0 * 3600.0;
    round(old, Slot::fresh(probe(1.0, Some(2.0)), old, None));
    round(
        PINNED_EPOCH - 240.0,
        Slot::fresh(probe(8192.0, Some(32768.0)), PINNED_EPOCH - 240.0, None),
    );
    round(
        PINNED_EPOCH - 120.0,
        Slot::fresh(probe(9000.0, None), PINNED_EPOCH - 120.0, None),
    );
    let mut failed = Slot::fresh(probe(1.0, Some(1.0)), PINNED_EPOCH - 60.0, None);
    failed.error = Some("ssh exited 255".to_owned());
    round(PINNED_EPOCH - 60.0, failed);
    round(
        PINNED_EPOCH,
        Slot::fresh(probe(16384.0, Some(32768.0)), PINNED_EPOCH, None),
    );
    let snapshot = collector.snapshot();
    let remote = snapshot["machines"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|machine| machine["key"] == host)
        .expect("the remote machine");
    assert_eq!(
        remote["history"]["mem_pct"],
        json!([[PINNED_EPOCH - 240.0, 25.0], [PINNED_EPOCH, 50.0]])
    );
    let card = page(&snapshot);
    assert!(
        card.contains(r#"<span class="v"><b>50%</b><br>peak 50%</span>"#),
        "{card}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn finds_a_live_tick_with_slot_log_issue_and_tool_call() {
    use super::parsers::parse_claim;
    use super::procs::ProcessScanner;
    let mut harness = FixtureHarness::new();
    let pid = harness.start_fake_tick(2464, 3, "sleep 30");
    let scanner = ProcessScanner::new(&harness.state);
    let processes = scanner.scan_processes().expect("/proc reads");
    let candidates = scanner
        .find_ticks(&processes, super::collector::wall_clock())
        .expect("/proc reads");
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate.process.pid)
            .collect::<Vec<_>>(),
        [pid]
    );
    assert_eq!(candidates[0].slot, Some(3));
    assert_eq!(
        candidates[0].log.as_deref(),
        Some("tick-20261126T013000Z-slot3.log")
    );
    let claims: Vec<_> = ["claim.2464", "claim.2001"]
        .iter()
        .filter_map(|name| {
            parse_claim(
                name,
                &std::fs::read_to_string(harness.state.join("locks").join(name))
                    .unwrap_or_default(),
            )
        })
        .collect();
    let ticks = ProcessScanner::describe_ticks(
        &candidates,
        &processes,
        &claims,
        &[],
        &HashMap::new(),
        super::collector::wall_clock(),
    );
    assert_eq!(ticks.len(), 1);
    let tick = &ticks[0];
    assert_eq!(
        (tick.issue, tick.issue_source.as_deref()),
        (Some(2464), Some("claim"))
    );
    assert_eq!(
        (
            tick.model.as_str(),
            tick.model_label.as_str(),
            tick.kind.as_str()
        ),
        ("claude-opus-5-5", "Opus 5.5", "work")
    );
    assert_eq!(tick.doing.as_deref(), Some("sleep 30"));
    assert_eq!(tick.tool_shells, 1);
    assert!(tick.age_s >= 0);
}

#[cfg(target_os = "linux")]
#[test]
fn ignores_claude_p_outside_the_harness() {
    use super::procs::ProcessScanner;
    use std::os::unix::process::CommandExt as _;
    let harness = FixtureHarness::new();
    let mut process = Command::new("bash")
        .args([
            "-c",
            "exec -a claude bash -p -c 'sleep 30; :' x other --model m",
        ])
        .stdout(Stdio::null())
        .process_group(0)
        .spawn()
        .expect("bash starts");
    std::thread::sleep(Duration::from_millis(200));
    let scanner = ProcessScanner::new(&harness.state);
    let ticks = scanner
        .find_ticks(
            &scanner.scan_processes().expect("/proc reads"),
            super::collector::wall_clock(),
        )
        .expect("/proc reads");
    kill_group(&mut process);
    assert!(ticks.is_empty());
}

/// Field 22 of `/proc/<pid>/stat`, as the runner records it in a slot file.
#[cfg(target_os = "linux")]
fn start_ticks(pid: i64) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    stat.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().nth(19)?.parse().ok())
        .unwrap_or_default()
}

/// This boot's id, as the runner records it in a slot file.
#[cfg(target_os = "linux")]
fn boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// Whether lslocks runs and sees the locks of this namespace: some containers show none.
#[cfg(target_os = "linux")]
fn has_lslocks() -> bool {
    let directory = TempDir::new();
    let lock = directory.path().join("probe.lock");
    // Locked the way a build locks: some overlay filesystems keep such a lock out of /proc/locks.
    let Ok(mut holder) = Command::new("bash")
        .args(["-c", "exec 8>\"$1\"; flock 8; sleep 5", "_"])
        .arg(&lock)
        .spawn()
    else {
        return false;
    };
    let pid = holder.id().to_string();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut seen = false;
    while !seen && Instant::now() < deadline {
        let listing = Command::new("lslocks")
            .args(["-n", "-o", "PID"])
            .output()
            .map(|output| output.stdout)
            .unwrap_or_default();
        seen = String::from_utf8_lossy(&listing)
            .split_whitespace()
            .any(|listed| listed == pid);
        std::thread::sleep(Duration::from_millis(50));
    }
    holder.kill().ok();
    holder.wait().ok();
    seen
}

#[cfg(target_os = "linux")]
#[test]
fn reads_a_live_holder_and_waiter() {
    use super::buildlocks::BuildLockReader;
    use super::procs::ProcessScanner;
    if !has_lslocks() {
        eprintln!("SKIP: lslocks cannot see this namespace's locks");
        return;
    }
    let mut harness = FixtureHarness::new();
    let (holder_pid, waiter_pid) = harness.hold_build_lock("wa", 2495, 2388);
    let scanner = ProcessScanner::new(&harness.state);
    let reader = BuildLockReader {
        lock_names: [("ci@worker-a.local".to_owned(), "wa".to_owned())].into(),
        lock_dir: harness.home.join("buildlocks"),
        local_file: "dev-build.lock".to_owned(),
        remote_file: "dev-build-remote-{name}.lock".to_owned(),
        timeout: Duration::from_secs(5),
        worktree_root: harness.home.join("trees").display().to_string(),
    };
    let lanes = reader
        .read_lanes(
            &strings(&["ci@worker-a.local", "ci@192.0.2.6"]),
            &scanner.scan_processes().expect("/proc reads"),
            &HashMap::new(),
        )
        .expect("lslocks runs");
    let by_host: HashMap<&str, &super::models::BuildLane> = lanes
        .iter()
        .map(|lane| (lane.host.as_str(), lane))
        .collect();
    let mut hosts: Vec<&str> = by_host.keys().copied().collect();
    hosts.sort_unstable();
    assert_eq!(hosts, ["ci@192.0.2.6", "ci@worker-a.local", "local"]);
    let wa = by_host["ci@worker-a.local"];
    assert_eq!(
        wa.holder.as_ref().map(|holder| (holder.pid, holder.issue)),
        Some((holder_pid, Some(2495)))
    );
    assert_eq!(
        wa.waiters
            .iter()
            .map(|waiter| (waiter.pid, waiter.issue))
            .collect::<Vec<_>>(),
        [(waiter_pid, Some(2388))]
    );
    assert!(by_host["local"].holder.is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn the_collector_builds_a_live_flow_and_the_page_draws_it() {
    let mut harness = FixtureHarness::new();
    if !has_lslocks() {
        eprintln!("SKIP: lslocks cannot see this namespace's locks");
        return;
    }
    let tick_pid = harness.start_fake_tick(2464, 3, "sleep 30");
    let running = std::fs::read_to_string(FIXTURES.join("runqueues/running/status"))
        .unwrap_or_default()
        .replace("ci@192.0.2.60", "ci@192.0.2.6");
    harness.start_fake_queue(
        2502,
        "runs-render",
        &running,
        "holder {pid} start 2026-11-26T01:20:00Z queue=/q want=any deadline=1\n",
    );
    harness.start_fake_queue(
        2504,
        "runs",
        "",
        "holder {pid} start 2026-11-26T01:20:00Z queue=/q want=ci@192.0.2.6 deadline=1\n2026-11-26T01:30:00Z BUSY slot limit 2/2\n",
    );
    harness.hold_build_lock("wa", 2495, 2388);
    let clock = Arc::new(Mutex::new(PINNED_EPOCH));
    let reading = Arc::clone(&clock);
    // The run folders were written now; the window is measured from the collector's clock.
    let mut config = harness.config();
    config.run_queue_window_s = f64::MAX;
    let collector = harness.collector_with(config, Box::new(move || *lock(&reading)));
    collector.refresh_github_in_place();
    let first = collector.snapshot();
    let cards: HashMap<i64, Value> = first["flow"]["cards"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|card| Some((card["issue"].as_i64()?, card.clone())))
        .collect();
    assert_eq!(cards[&2464]["column"], "claimed");
    assert_eq!(
        (&cards[&2502]["column"], &cards[&2502]["label"]),
        (
            &json!("running"),
            &json!("running RS6-on-s1323-render on laptop")
        )
    );
    assert_eq!(cards[&2504]["column"], "waiting_device");
    assert_eq!(cards[&2490]["label"], "holding wa");
    assert_eq!(cards[&2495]["column"], "compiling");
    assert_eq!(cards[&2388]["label"], "waiting for the wa compile lane");
    assert_eq!(cards[&2492]["column"], "done");
    assert!(source_error(&first, "activity").is_null());

    std::fs::remove_file(harness.state.join("locks/claim.2464")).ok();
    kill_group(&mut harness.ticks[0]);
    *lock(&clock) += 30.0;
    let second = collector.snapshot();
    assert!(
        !second["ticks"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|tick| tick["pid"] == tick_pid)
    );
    let moved = second["flow"]["cards"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|card| card["issue"] == 2464)
        .cloned()
        .unwrap_or_default();
    assert_eq!(moved["column"], "waiting");
    assert_eq!(moved["moved"], true);
    assert_eq!(second["flow"]["transitions"][0]["issue"], 2464);

    let rendered = render::render(&second, 30, "access");
    for text in [
        "class=\"flow-canvas\"",
        "class=\"fdev",
        "laptop",
        "compile: #2495, 1 waiting",
        "class=\"fcard waiting moved\"",
        "--dx:",
        "<path class=\"fedge device holds",
        "class=\"fedge compile waits",
        "Waiting for a device",
        "#2464</b> claimed →",
        "&lt;script&gt;alert(1)&lt;/script&gt;",
    ] {
        assert!(rendered.contains(text), "{text}");
    }
    assert_eq!(rendered.matches("<script").count(), 1);
    assert!(!format!("{rendered}{second}").contains(FAKE_TOKEN));
}

#[cfg(target_os = "linux")]
#[test]
fn no_secret_reaches_the_json_or_the_page() {
    use std::os::unix::process::CommandExt as _;
    let shapes: Vec<Value> =
        serde_json::from_str(&fixture_text("secret_shapes.json")).expect("fixture");
    let mut harness = FixtureHarness::new();
    let texts: Vec<String> = shapes
        .iter()
        .map(|shape| shape["text"].as_str().unwrap_or_default().to_owned())
        .collect();
    let tool_command = format!(
        "GH_TOKEN=ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789 bash -c 'sleep 30' x {}",
        texts.join(" ")
    );
    let tick_pid = harness.start_fake_tick(2464, 3, &tool_command);
    let holder_script = harness.home.join("holder.sh");
    std::fs::write(&holder_script, "sleep 30\n").ok();
    let words: Vec<String> = texts
        .iter()
        .flat_map(|text| super::shlex::split(text).unwrap_or_default())
        .collect();
    let holder = Command::new("bash")
        .arg(&holder_script)
        .args(&words)
        .process_group(0)
        .spawn()
        .expect("bash starts");
    let flagged = Command::new("bash")
        .arg(&holder_script)
        .args(["--token", "flag-value-2", "--issue", "7"])
        .process_group(0)
        .spawn()
        .expect("bash starts");
    let lease = fixture_text("lease_status.txt")
        .replace(
            "slot 4 HELD 2490 432188",
            &format!("slot 4 HELD 2490 {}", holder.id()),
        )
        .replace(
            "slot 5 HELD 2490 432188",
            &format!("slot 5 HELD 2490 {}", flagged.id()),
        );
    harness.helpers.push(holder);
    harness.helpers.push(flagged);
    std::fs::write(harness.home.join("lease_override.txt"), lease).ok();
    std::thread::sleep(Duration::from_millis(200));

    let collector = harness.collector();
    collector.refresh_github_in_place();
    let snapshot = collector.snapshot();
    let snapshot_json = snapshot.to_string();
    let rendered = render::render(&snapshot, 30, "access");
    let tick = snapshot["ticks"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|tick| tick["pid"] == tick_pid)
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        tick["doing"],
        "bash -c 'sleep 30' x GH_TOKEN=[redacted] \u{2026}"
    );
    let slots: HashMap<i64, Value> = snapshot["leases"]["slots"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|slot| Some((slot["slot"].as_i64()?, slot.clone())))
        .collect();
    assert_eq!(
        slots[&5]["holder_kind"],
        "holder.sh --token [redacted] \u{2026}"
    );
    assert!(
        slots[&4]["holder_kind"]
            .as_str()
            .unwrap_or_default()
            .starts_with("holder.sh ")
    );
    let stall = &snapshot["health"]["stalls"][0];
    let detail = stall["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("https://[redacted]@example.com/r.git"),
        "{detail}"
    );
    assert!(detail.contains("GH_TOKEN=[redacted]"), "{detail}");
    let mut secrets: Vec<String> = shapes
        .iter()
        .map(|shape| shape["secret"].as_str().unwrap_or_default().to_owned())
        .collect();
    secrets.extend(strings(&[
        "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789",
        "stall-pass-1",
        "stall-token-1",
        "flag-value-2",
    ]));
    for secret in secrets {
        assert!(!snapshot_json.contains(&secret), "{secret}");
        assert!(!rendered.contains(&render::escape(&secret)), "{secret}");
        assert!(!rendered.contains(&secret), "{secret}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn no_quoting_bypass_reaches_the_json_or_the_page() {
    let shapes: Vec<Value> =
        serde_json::from_str(&fixture_text("bypass_shapes.json")).expect("fixture");
    let mut harness = FixtureHarness::new();
    let mut pid_by_shape = HashMap::new();
    for (index, shape) in shapes.iter().enumerate() {
        let index = i64::try_from(index).unwrap_or_default();
        let pid = harness.start_fake_tick(
            3000 + index,
            index + 1,
            shape["command"].as_str().unwrap_or_default(),
        );
        pid_by_shape.insert(shape["shape"].as_str().unwrap_or_default().to_owned(), pid);
    }
    let kept: Vec<Value> =
        serde_json::from_str(&fixture_text("kept_shapes.json")).expect("fixture");
    let mut stalls = std::fs::OpenOptions::new()
        .append(true)
        .open(harness.state.join("stalls.log"))
        .expect("stalls.log");
    for item in &kept {
        writeln!(
            stalls,
            "2026-11-26T01:30:00Z STALL note local {}",
            item["text"].as_str().unwrap_or_default()
        )
        .ok();
    }
    drop(stalls);
    let collector = Arc::new(harness.collector());
    let snapshot = collector.snapshot();
    let snapshot_json = snapshot.to_string();
    let rendered = render::render(&snapshot, 30, "access");
    let server = Server::new(
        Arc::clone(&collector),
        30,
        &[FAKE_TOKEN.to_owned()],
        "access".to_owned(),
        1,
    );
    server.publish_snapshot(snapshot.clone());
    let manifest =
        String::from_utf8_lossy(&server.route("/api/sections").expect("index").plain).into_owned();
    let index: serde_json::Map<String, Value> =
        serde_json::from_str(&manifest).expect("index JSON");
    let mut surface = manifest.clone();
    for digest in index.values() {
        let fragment = server
            .route(&format!(
                "/api/sections/{}",
                digest.as_str().unwrap_or_default()
            ))
            .expect("fragment");
        surface.push_str(&String::from_utf8_lossy(&fragment.plain));
    }
    let surface = unescape(&surface);
    assert!(surface.contains(super::redact::MASK));
    for item in &kept {
        assert!(
            surface.contains(item["kept"].as_str().unwrap_or_default()),
            "{}",
            item["kept"]
        );
    }
    let doing_by_pid: HashMap<i64, String> = snapshot["ticks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tick| Some((tick["pid"].as_i64()?, tick["doing"].as_str()?.to_owned())))
        .collect();
    for shape in &shapes {
        let doing = &doing_by_pid[&pid_by_shape[shape["shape"].as_str().unwrap_or_default()]];
        assert!(!doing.is_empty());
        for secret in shape["secrets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            for (surface_name, text) in [
                ("doing", doing.as_str()),
                ("json", &snapshot_json),
                ("page", &rendered),
                ("sections", &surface),
            ] {
                assert!(
                    !text.contains(secret),
                    "{}: {secret} in {surface_name}",
                    shape["shape"]
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&amp;", "&")
}

#[test]
fn the_device_probe_runs_as_an_argv_here_and_quoted_over_ssh() {
    let directory = TempDir::new();
    std::fs::create_dir_all(directory.path().join("state")).ok();
    let mut config = Config::new(
        directory.path().to_path_buf(),
        directory.path().join("data"),
    );
    config.remote_interval_s = 0.0;
    config.crontab_command = strings(&["true"]);
    let argv = strings(&["printf", "%s %s\\n", "GPU X, 5, 10, 20;", "$(id)"]);
    config.device_probe_command.clone_from(&argv);
    let collector = Collector::new(config, None, pinned());
    assert_eq!(collector.run_device_probe(), "GPU X, 5, 10, 20; $(id)\n");
    assert!(
        collector
            .remote_probe_script
            .contains(&super::shlex::join(&argv))
    );
    assert!(!collector.remote_probe_script.contains("sh -c"));
}

#[test]
fn the_queue_count_runs_queue_depth_cmd_when_set() {
    let harness = FixtureHarness::new();
    let counter = harness.home.join("instance/count");
    write_script(
        &counter,
        &format!(
            "#!/usr/bin/env bash\necho \"count label=$ISSUE_LABEL\" >> \"{}\"\necho 5\n",
            harness.calls_log.display()
        ),
    );
    let mut config = harness.config();
    config.queue_depth_command = vec![counter.display().to_string()];
    let collector = harness.collector_with(config, pinned());
    collector.refresh_claimable_in_place();
    assert_eq!(
        lock(&collector.results)
            .claimable_sh
            .as_ref()
            .and_then(|slot| slot.data),
        Some(5)
    );
    assert!(harness.calls().contains(&"count label=ai:plan".to_owned()));
    assert!(
        !harness
            .calls()
            .iter()
            .any(|call| call.starts_with("claimable"))
    );
}

#[test]
fn the_collector_reads_no_optional_source_and_the_page_leaves_their_panels_out() {
    let directory = TempDir::new();
    let home = directory.path();
    std::fs::create_dir_all(home.join("state/logs")).ok();
    let mut config = Config::new(home.to_path_buf(), home.join("data"));
    config.remote_interval_s = 0.0;
    config.usage_cache = home.join("usage-cache.json");
    config.crontab_command = strings(&["true"]);
    let collector = Collector::new(config, None, pinned());
    collector.refresh_local_sample_in_place();
    collector.refresh_remote_probes_in_place();
    let snapshot = collector.snapshot();
    let commands: Vec<String> = lock(&collector.recorded)
        .iter()
        .map(|argv| argv[0].clone())
        // macOS reads load and memory through these, having no /proc; they are not sources.
        .filter(|program| !["/usr/sbin/sysctl", "/usr/bin/vm_stat"].contains(&program.as_str()))
        .collect();
    assert!(snapshot["leases"].is_null());
    assert!(snapshot["health"]["stalls"].is_null());
    let mut sources: Vec<&String> = snapshot["sources"]
        .as_object()
        .map(|map| map.keys().collect())
        .unwrap_or_default();
    sources.sort();
    assert_eq!(
        sources,
        [
            "claimable_sh",
            "github",
            "local",
            "paused",
            "procs",
            "remote"
        ]
    );
    assert_eq!(snapshot["flow"]["lanes"], json!([]));
    let columns: Vec<&str> = snapshot["flow"]["columns"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|column| column["key"].as_str())
        .collect();
    assert_eq!(columns, ["waiting", "claimed", "landing", "held", "done"]);
    assert_eq!(snapshot["machines"].as_array().map(Vec::len), Some(1));
    assert!(snapshot["machines"][0]["gpu"].is_null());
    assert!(snapshot["flow"]["devices"][0]["holders"].is_null());
    assert!(snapshot["flow"]["devices"][0]["compile"].is_null());
    assert_eq!(commands, ["docker", "true"]);
    for name in ["local", "paused", "remote"] {
        assert!(source_error(&snapshot, name).is_null(), "{name}");
    }
    let rendered = page(&snapshot);
    assert!(snapshot["fleet"].is_null());
    for absent in [
        "Resource slots",
        "Stalls",
        "<span class=\"k\">Device</span>",
        "lease:",
        "<th scope=\"col\">Leases",
        "compile lane",
        "▾",
        "no slot held",
        "\"grid split\"",
        "Agent sessions",
        "id=\"projects\"",
        "href=\"#leases\"",
        "id=\"jobs\"",
        "Fleet leases",
    ] {
        assert!(!rendered.contains(absent), "{absent}");
    }
    for key in [
        "hold",
        "failed_ticks",
        "release",
        "projects",
        "fleet_leases",
        "jobs",
    ] {
        assert!(snapshot.get(key).is_none(), "{key}");
    }
    assert!(rendered.contains("<title>Harness status</title>"));
}

/// The arguments of `harness dashboard`, parsed as the command line parses them.
#[derive(clap::Parser)]
struct Cli {
    #[command(flatten)]
    args: Args,
}

fn args(words: &[&str]) -> Args {
    Cli::parse_from(std::iter::once("dashboard").chain(words.iter().copied())).args
}

/// An environment of only these variables.
fn environment(variables: &[(&str, String)]) -> impl Fn(&str) -> Option<String> + use<> {
    let variables: HashMap<String, String> = variables
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect();
    move |name: &str| {
        variables
            .get(name)
            .filter(|value| !value.is_empty())
            .cloned()
    }
}

fn config_of(home: &Path, variables: &[(&str, String)]) -> Config {
    App::new(
        &args(&["--harness-home", &home.display().to_string()]),
        &environment(variables),
    )
    .expect("config reads")
    .config
}

#[test]
fn harness_env_wins_over_the_instance_dir() {
    let directory = TempDir::new();
    let other = directory.path().join("other.env");
    let instance = FIXTURES.join("instance");
    let with_instance = environment(&[("HARNESS_INSTANCE_DIR", instance.display().to_string())]);
    assert_eq!(
        env_path(directory.path(), &with_instance),
        instance.join("harness.env")
    );
    let with_env = environment(&[
        ("HARNESS_INSTANCE_DIR", instance.display().to_string()),
        ("HARNESS_ENV", other.display().to_string()),
    ]);
    assert_eq!(env_path(directory.path(), &with_env), other);
    assert_eq!(
        env_path(directory.path(), &environment(&[])),
        directory.path().join("instance/harness.env")
    );
}

#[test]
fn labels_come_from_the_env_file_and_the_flag_overrides_the_queue_label() {
    let harness = FixtureHarness::new();
    let home = harness.home.display().to_string();
    let data = harness.home.join("data").display().to_string();
    let base = ["--harness-home", home.as_str(), "--data-dir", data.as_str()];
    let config = App::new(&args(&base), &environment(&[]))
        .expect("config reads")
        .config;
    let labels = &config.labels;
    assert_eq!(
        (
            labels.queue.as_str(),
            labels.first.as_str(),
            labels.low.as_str(),
            labels.wip.as_str(),
            labels.lane.as_str()
        ),
        ("ai:plan", "ai:first", "ai:low", "ai:wip", "ai:lane")
    );
    assert_eq!(
        (config.title.as_str(), config.lane_model.as_str()),
        ("Fixture <b>harness</b>", "claude-sonnet-5-2")
    );
    assert_eq!(
        config.resource_status_command,
        [
            harness
                .home
                .join("bin/resource-status")
                .display()
                .to_string(),
            "status".to_owned()
        ]
    );
    assert_eq!(
        config.queue_depth_command,
        [harness.home.join("bin/claimable").display().to_string()]
    );
    assert_eq!(config.run_queue_stop_words, ["STOP", "YIELD", "NO-LEASE"]);
    assert_eq!(
        (
            config.build_lock_dir.clone(),
            config.build_lock_local.as_str(),
            config.build_lock_remote.as_str()
        ),
        (
            harness.home.join("buildlocks"),
            "dev-build.lock",
            "dev-build-remote-{name}.lock"
        )
    );
    assert_eq!(
        config.build_lock_names,
        [
            ("ci@worker-a.local".to_owned(), "wa".to_owned()),
            ("ci@192.0.2.6".to_owned(), "laptop".to_owned())
        ]
    );
    let mut overridden = base.to_vec();
    overridden.extend(["--queue-label", "ai"]);
    assert_eq!(
        App::new(&args(&overridden), &environment(&[]))
            .expect("config reads")
            .config
            .labels
            .queue,
        "ai"
    );
    let mut keys = ENV_KEYS.to_vec();
    keys.sort_unstable();
    let mut expected = vec![
        "GH_TOKEN",
        "GH_REPO",
        "ISSUE_LABEL",
        "WIP_LABEL",
        "SIGNOFF_LABEL",
        "OPERATOR_LABEL",
        "READY_LABEL",
        "LANE_LABEL",
        "FIRST_LABEL",
        "LOW_LABEL",
        "LANE_MODEL",
        "DASHBOARD_TITLE",
        "RESOURCE_STATUS_CMD",
        "DEVICE_PROBE_CMD",
        "QUEUE_DEPTH_CMD",
        "HARNESS_STATE",
        "HARNESS_BIN",
        "USAGE_CACHE",
        "WORKTREE_ROOT",
        "RUN_QUEUE_GLOB",
        "RUN_QUEUE_HOLDER",
        "RUN_QUEUE_STOP_WORDS",
        "RUN_QUEUE_LOG",
        "BUILD_LOCK_DIR",
        "BUILD_LOCK_LOCAL",
        "BUILD_LOCK_REMOTE",
        "BUILD_LOCK_NAMES",
        "FLEET_STATUS_CMD",
        "FLEET_RECORDS_CMD",
        "FLEET_LEASES_CMD",
        "FLEET_JOBS_CMD",
        "FLEET_CONFIG",
        "NET_CHECK",
    ];
    expected.sort_unstable();
    assert_eq!(keys, expected);
}

#[test]
fn an_empty_gh_repo_is_derived_through_instance_lib() {
    let directory = TempDir::new();
    let root = directory.path();
    // The harness home's library serves when the test binary sits outside its checkout.
    std::fs::create_dir_all(root.join("lib")).ok();
    std::fs::copy(
        super::testkit::REPO_ROOT.join("lib/instance.sh"),
        root.join("lib/instance.sh"),
    )
    .ok();
    let target = root.join("target-repo");
    let git = |arguments: &[&str]| {
        Command::new("git")
            .args(arguments)
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    assert!(git(&["init", "-q", &target.display().to_string()]));
    assert!(git(&[
        "-C",
        &target.display().to_string(),
        "remote",
        "add",
        "origin",
        "https://github.com/derived-org/derived-repo.git"
    ]));
    std::fs::create_dir_all(root.join("instance")).ok();
    std::fs::write(
        root.join("instance/harness.env"),
        format!(
            "TARGET_REPO={}\nWORKTREE_ROOT={}/trees\n",
            target.display(),
            root.display()
        ),
    )
    .ok();
    let config = config_of(root, &[("HOME", std::env::var("HOME").unwrap_or_default())]);
    assert_eq!(config.repo.as_deref(), Some("derived-org/derived-repo"));
}

#[test]
fn commands_expand_only_the_harness_placeholders() {
    let harness = FixtureHarness::new();
    let env_file = harness.home.join("instance/harness.env");
    let mut text = std::fs::read_to_string(&env_file).unwrap_or_default();
    text.push_str(concat!(
        "RESOURCE_STATUS_CMD=\"$HARNESS_HOME/bin/resource-status status '$HOME' \\$PATH\"\n",
        "DEVICE_PROBE_CMD=\"${HARNESS_INSTANCE_DIR}/bin/probe --name=$HARNESS_HOMEX\"\n",
        "QUEUE_DEPTH_CMD=$HARNESS_INSTANCE_DIR/bin/count\n",
        "FLEET_STATUS_CMD=\"fleet --config '$HARNESS_INSTANCE_DIR/fleet.toml' status --json\"\n",
    ));
    std::fs::write(&env_file, text).ok();
    let instance = harness.home.join("instance");
    let config = config_of(
        &harness.home,
        &[("HARNESS_INSTANCE_DIR", instance.display().to_string())],
    );
    let path = |relative: &str| harness.home.join(relative).display().to_string();
    assert_eq!(
        config.resource_status_command,
        [
            path("bin/resource-status"),
            "status".to_owned(),
            "$HOME".to_owned(),
            "$PATH".to_owned()
        ]
    );
    assert_eq!(
        config.device_probe_command,
        [
            path("instance/bin/probe"),
            "--name=$HARNESS_HOMEX".to_owned()
        ]
    );
    assert_eq!(config.queue_depth_command, [path("instance/bin/count")]);
    assert_eq!(
        config.fleet_status_command,
        [
            "fleet".to_owned(),
            "--config".to_owned(),
            path("instance/fleet.toml"),
            "status".to_owned(),
            "--json".to_owned()
        ]
    );
    assert_eq!(config.worktree_root, path("trees"));
    assert_eq!(config.run_queue_log, "queue.log");
}

#[test]
fn harness_bin_expands_as_lib_instance_sh_resolves_it() {
    let harness = FixtureHarness::new();
    let env_file = harness.home.join("instance/harness.env");
    let original = std::fs::read_to_string(&env_file).unwrap_or_default();
    std::fs::write(&env_file, format!("{original}QUEUE_DEPTH_CMD=\"$HARNESS_BIN claimable\"\nFLEET_STATUS_CMD=${{HARNESS_BIN}}x\n")).ok();
    let from_environment = config_of(
        &harness.home,
        &[("HARNESS_BIN", "/opt/h/harness".to_owned())],
    );
    assert_eq!(
        from_environment.queue_depth_command,
        ["/opt/h/harness", "claimable"]
    );
    assert_eq!(from_environment.fleet_status_command, ["/opt/h/harnessx"]);
    assert_eq!(from_environment.harness_bin, "/opt/h/harness");
    let from_path = config_of(&harness.home, &[]);
    assert_eq!(from_path.queue_depth_command, ["harness", "claimable"]);
    let release = harness.home.join("target/release/harness");
    std::fs::create_dir_all(harness.home.join("target/release")).ok();
    write_script(&release, "#!/bin/sh\n");
    let from_checkout = config_of(&harness.home, &[]);
    assert_eq!(
        from_checkout.queue_depth_command,
        [release.display().to_string(), "claimable".to_owned()]
    );
    assert_eq!(from_checkout.harness_bin, release.display().to_string());
    std::fs::write(&env_file, format!("{original}HARNESS_BIN=$HARNESS_HOME/bin/own\nQUEUE_DEPTH_CMD=\"$HARNESS_BIN claimable\"\n")).ok();
    let from_file = config_of(
        &harness.home,
        &[("HARNESS_BIN", "/opt/h/harness".to_owned())],
    );
    assert_eq!(
        from_file.queue_depth_command,
        [
            harness.home.join("bin/own").display().to_string(),
            "claimable".to_owned()
        ]
    );
    assert_eq!(
        from_file.harness_bin,
        harness.home.join("bin/own").display().to_string()
    );
}

#[test]
fn fleet_runs_with_the_instance_a_tick_gives_it() {
    let harness = FixtureHarness::new();
    let instance: Vec<(String, String)> = vec![
        (
            "HARNESS_HOME".to_owned(),
            harness.home.display().to_string(),
        ),
        (
            "HARNESS_INSTANCE_DIR".to_owned(),
            harness.home.join("instance").display().to_string(),
        ),
    ];
    assert_eq!(config_of(&harness.home, &[]).fleet_environment, instance);
    let env_file = harness.home.join("instance/harness.env");
    let text = std::fs::read_to_string(&env_file).unwrap_or_default();
    std::fs::write(
        &env_file,
        format!("{text}FLEET_CONFIG=$HARNESS_INSTANCE_DIR/fleets/lab.toml\n"),
    )
    .ok();
    let mut expected = instance;
    expected.push((
        "FLEET_CONFIG".to_owned(),
        harness
            .home
            .join("instance/fleets/lab.toml")
            .display()
            .to_string(),
    ));
    assert_eq!(config_of(&harness.home, &[]).fleet_environment, expected);
}

#[test]
fn state_and_usage_cache_come_from_the_env_file_and_the_environment_wins() {
    let harness = FixtureHarness::new();
    let env_file = harness.home.join("instance/harness.env");
    let text = std::fs::read_to_string(&env_file).unwrap_or_default();
    std::fs::write(&env_file, format!("{text}HARNESS_STATE=$HARNESS_HOME/other-state\nUSAGE_CACHE=$HOME/usage.json\nRUN_QUEUE_LOG=custom.log\n")).ok();
    let home_dir = "/home/someone".to_owned();
    let config = config_of(&harness.home, &[("HOME", home_dir.clone())]);
    assert_eq!(config.state_dir(), harness.home.join("other-state"));
    assert_eq!(config.data_dir, harness.home.join("other-state/dashboard"));
    assert_eq!(
        config.usage_cache,
        PathBuf::from(format!("{home_dir}/usage.json"))
    );
    assert_eq!(config.run_queue_log, "custom.log");
    let config = config_of(
        &harness.home,
        &[
            ("HOME", home_dir),
            ("HARNESS_STATE", harness.state.display().to_string()),
            (
                "USAGE_CACHE",
                harness.home.join("usage-cache.json").display().to_string(),
            ),
        ],
    );
    assert_eq!(
        (config.state_dir(), config.usage_cache),
        (harness.state.clone(), harness.home.join("usage-cache.json"))
    );
    assert_eq!(config.data_dir, harness.state.join("dashboard"));
}

/// A fleet collector whose command prints the fixture document and the exit status named in
/// files the test rewrites.
struct FleetFixture {
    directory: TempDir,
    collector: Collector,
}

const SECRET_TOKEN: &str = "ghp_FLEETsecretFLEETsecretFLEETsecret0123";
const SECRET_KEY: &str = "sk-FLEETsecretFLEETsecretFLEET01";

impl FleetFixture {
    fn new() -> Self {
        let directory = TempDir::new();
        let home = directory.path();
        std::fs::create_dir_all(home.join("state/logs")).ok();
        std::fs::copy(FLEET_FIXTURES.join("status.json"), home.join("fleet.json")).ok();
        std::fs::write(home.join("fleet.rc"), "0").ok();
        let script = "cat \"$1\"; printf 'fleet: dev-b: unreachable: ssh exited 255' >&2; exit \"$(cat \"$2\")\"";
        let command = vec![
            "bash".to_owned(),
            "-c".to_owned(),
            script.to_owned(),
            "_".to_owned(),
            home.join("fleet.json").display().to_string(),
            home.join("fleet.rc").display().to_string(),
        ];
        let collector = Self::collector(home, command, 45.0, "/srv/work");
        Self {
            directory,
            collector,
        }
    }

    fn collector(
        home: &Path,
        command: Vec<String>,
        timeout_s: f64,
        worktree_root: &str,
    ) -> Collector {
        let mut config = Config::new(home.to_path_buf(), home.join("data"));
        config.remote_interval_s = 0.0;
        config.usage_cache = home.join("usage-cache.json");
        config.crontab_command = strings(&["true"]);
        worktree_root.clone_into(&mut config.worktree_root);
        config.fleet_status_command = command;
        config.fleet_timeout_s = timeout_s;
        Collector::new(config, None, pinned())
    }

    fn running(&self, script: &str, timeout_s: f64) -> Collector {
        let command = vec![
            "bash".to_owned(),
            "-c".to_owned(),
            script.to_owned(),
            "_".to_owned(),
            self.document().display().to_string(),
        ];
        Self::collector(self.directory.path(), command, timeout_s, "")
    }

    fn document(&self) -> PathBuf {
        self.directory.path().join("fleet.json")
    }

    fn read(&self, document: Option<&str>, exit_code: i32) -> Value {
        if let Some(document) = document {
            std::fs::write(self.document(), document).ok();
        }
        std::fs::write(
            self.directory.path().join("fleet.rc"),
            exit_code.to_string(),
        )
        .ok();
        self.collector.refresh_fleet_in_place();
        self.collector.snapshot()
    }
}

fn status_document() -> Value {
    serde_json::from_str(&fleet_fixture_text("status.json")).expect("fixture")
}

#[test]
fn both_fleet_panels_render_from_the_command() {
    let fleet = FleetFixture::new();
    let snapshot = fleet.read(None, 0);
    let view = &snapshot["fleet"];
    assert_eq!(view["available"], true);
    assert!(view["error"].is_null());
    let sessions: Vec<(Value, Value, Value)> = view["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|session| {
            (
                session["issue"].clone(),
                session["issue_source"].clone(),
                session["age_s"].clone(),
            )
        })
        .collect();
    assert_eq!(
        sessions,
        [
            (json!(42), json!("label"), json!(1200)),
            (json!(77), json!("worktree"), json!(7200)),
            (json!(null), json!(""), json!(3600))
        ]
    );
    assert_eq!(snapshot["sources"]["fleet"]["interval_s"], 30.0);
    let rendered = page(&snapshot);
    for present in [
        "<h2 id=\"devices-h\">Devices <span class=\"sub\">1 of 2 reachable",
        "dev-a.example.com",
        "claude 1/2",
        "aider watch only",
        "Example GPU 50%",
        "16.0 / 64.0 GB",
        "unreachable: ssh exited 255",
        "<h2 id=\"sessions-h\">Agent sessions <span class=\"sub\">2 running",
        "pid 4242",
        "#42",
        "#77",
        "d-1795640000-9f8e7d6c",
        "exited 3",
        "/srv/work/app-77/sub",
    ] {
        assert!(rendered.contains(present), "{present}");
    }
}

#[test]
fn each_device_shows_its_family_and_arch() {
    let fleet = FleetFixture::new();
    let mut document = status_document();
    // dev-a's fleetd predates the platform record: only its arch is known.
    let rendered = page(&fleet.read(Some(&document.to_string()), 0));
    assert!(rendered.contains(
        "<span>dev-a.example.com</span><span>Ubuntu 24.04</span><span>x86_64</span></span></div>"
    ));
    document["devices"][0]["status"]["device"]["arch"] = json!("aarch64");
    document["devices"][0]["status"]["device"]["platform"] = json!({
        "family": "macos", "arch": "aarch64", "capabilities": {"procfs": false, "flock": false,
        "lslocks": false, "setsid": false, "gnu_stat": false, "gnu_date": false,
        "timeout": "gtimeout", "pgrep": true}});
    let snapshot = fleet.read(Some(&document.to_string()), 0);
    assert_eq!(snapshot["fleet"]["devices"][0]["family"], "macos");
    assert!(
        page(&snapshot)
            .contains("<span>Ubuntu 24.04</span><span>macos aarch64</span></span></div>")
    );

    document["devices"][0]["status"]["device"]["platform"] = json!({"family": 7});
    let error = fleet.read(Some(&document.to_string()), 0)["fleet"]["error"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        error.contains("device.platform.family is not a str"),
        "{error}"
    );
}

#[test]
fn device_strings_are_redacted_and_escaped() {
    let fleet = FleetFixture::new();
    let mut document = status_document();
    document["devices"][0]["status"]["device"]["hostname"] = json!("<script>alert(1)</script>");
    document["devices"][0]["status"]["device"]["arch"] = json!(format!("<b>{SECRET_TOKEN}"));
    document["devices"][0]["status"]["device"]["platform"] =
        json!({"family": format!("<i>{SECRET_KEY}")});
    document["devices"][0]["sessions"][0]["cwd"] = json!(format!("/srv/work/{SECRET_TOKEN}"));
    document["devices"][0]["sessions"][1]["summary"] =
        json!(format!("aider --api-key={SECRET_KEY}"));
    let snapshot = fleet.read(Some(&document.to_string()), 0);
    let rendered = page(&snapshot);
    for surface in [snapshot.to_string(), rendered.clone()] {
        assert!(!surface.contains(SECRET_TOKEN));
        assert!(!surface.contains(SECRET_KEY));
    }
    assert!(!rendered.contains("<script>alert"));
    assert!(rendered.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(
        rendered.contains("&lt;i&gt;[redacted] &lt;b&gt;[redacted]"),
        "{rendered}"
    );
    assert!(rendered.contains("/srv/work/[redacted]"));
}

#[test]
fn a_device_cut_off_by_the_local_network_is_not_blamed() {
    let mut fleet = FleetFixture::new();
    let net_rc = fleet.directory.path().join("net.rc");
    let mut collector_config = fleet.collector.config.clone();
    collector_config.net_command = vec![
        "bash".to_owned(),
        "-c".to_owned(),
        // Only with harness.env's NET_CHECK can it answer 1.
        "[ \"$NET_CHECK\" = route ] || exit 3; exit \"$(cat \"$1\")\"".to_owned(),
        "_".to_owned(),
        net_rc.display().to_string(),
    ];
    collector_config.net_environment = vec![("NET_CHECK".to_owned(), "route".to_owned())];
    fleet.collector = Collector::new(collector_config, None, pinned());

    std::fs::write(&net_rc, "1").ok();
    let snapshot = fleet.read(None, 1);
    assert_eq!(snapshot["fleet"]["local_network_down"], true);
    let rendered = page(&snapshot);
    assert!(
        rendered.contains("unreachable (local network)"),
        "{rendered}"
    );
    assert!(!rendered.contains(r#"<span class="pill critical"><i></i>unreachable</span>"#));

    // Up, or a check that fails some other way: the device itself is unreachable.
    for rc in ["0", "2"] {
        std::fs::write(&net_rc, rc).ok();
        let snapshot = fleet.read(None, 1);
        assert_eq!(
            snapshot["fleet"]["local_network_down"], false,
            "net exit {rc}"
        );
        assert!(
            page(&snapshot).contains(r#"<span class="pill critical"><i></i>unreachable</span>"#)
        );
    }

    // Every device answered: the network is never checked.
    let mut document = status_document();
    document["devices"].as_array_mut().unwrap().truncate(1);
    std::fs::write(&net_rc, "1").ok();
    let before = lock(&fleet.collector.recorded).len();
    let snapshot = fleet.read(Some(&document.to_string()), 0);
    assert_eq!(snapshot["fleet"]["local_network_down"], false);
    let commands = lock(&fleet.collector.recorded)[before..].to_vec();
    assert!(
        commands
            .iter()
            .all(|argv| !argv.contains(&net_rc.display().to_string())),
        "{commands:?}"
    );
}

fn assert_source_error_keeps_the_last_read(snapshot: &Value, expected: &str) {
    let view = &snapshot["fleet"];
    let error = view["error"].as_str().unwrap_or_default();
    assert!(error.contains(expected), "{expected} not in {error}");
    assert_eq!(view["error"], snapshot["sources"]["fleet"]["error"]);
    assert_eq!(
        view["devices"].as_array().map(Vec::len),
        Some(2),
        "the last good read stays"
    );
}

#[test]
fn a_bad_version_or_bad_json_is_a_source_error_that_keeps_the_last_read() {
    let fleet = FleetFixture::new();
    fleet.read(None, 0);
    let mut version_two = status_document();
    version_two["version"] = json!(2);
    let mut soon = status_document();
    soon["generated_at"] = json!("soon");
    for (text, exit_code, expected) in [
        (version_two.to_string(), 0, "version 2, expected 1"),
        ("not json".to_owned(), 0, "fleet exit 0"),
        (String::new(), 2, "fleet exit 2"),
        (soon.to_string(), 0, "generated_at"),
    ] {
        let snapshot = fleet.read(Some(&text), exit_code);
        assert_source_error_keeps_the_last_read(&snapshot, expected);
        assert!(page(&snapshot).contains("last read failed"));
    }
    let mut broken = status_document();
    broken["devices"][0]["sessions"][0]["state"] =
        json!({"kind": format!("paused {SECRET_TOKEN}")});
    let error = fleet.read(Some(&broken.to_string()), 0)["fleet"]["error"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(error.contains("state.kind"), "{error}");
    assert!(!error.contains(SECRET_TOKEN));
    broken["devices"][0]["sessions"][0]["state"] = json!({"kind": "running"});
    let text = broken
        .to_string()
        .replace("\"cpu_percent\":25.5", "\"cpu_percent\":NaN");
    assert!(
        fleet.read(Some(&text), 0)["fleet"]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("fleet exit 0")
    );
}

#[test]
fn numbers_outside_fleets_range_are_a_source_error() {
    let fleet = FleetFixture::new();
    fleet.read(None, 0);
    let huge = "1".to_owned() + &"0".repeat(400);
    let cases: [(&[&str], String, &str); 7] = [
        (
            &["status", "metrics", "load"],
            format!("[{huge}, 0, 0]"),
            "out of range",
        ),
        (
            &["status", "metrics", "load"],
            "[-1, 0, 0]".to_owned(),
            "load is not three numbers",
        ),
        (
            &["status", "metrics", "cpu_percent"],
            "1e301".to_owned(),
            "cpu_percent",
        ),
        (
            &["status", "metrics", "cpu_percent"],
            "9223372036854775808".to_owned(),
            "cpu_percent",
        ),
        (&["status", "device", "cpus"], huge.clone(), "out of range"),
        (
            &["status", "metrics", "cpu_percent"],
            "100000000000000000000".to_owned(),
            "cpu_percent",
        ),
        (
            &["status", "metrics", "cpu_percent"],
            "1e20".to_owned(),
            "cpu_percent",
        ),
    ];
    for (keys, value, expected) in cases {
        let mut document = status_document();
        let mut target = &mut document["devices"][0];
        for key in &keys[..keys.len() - 1] {
            target = &mut target[*key];
        }
        target[keys[keys.len() - 1]] = json!("PLACEHOLDER");
        let text = document.to_string().replace("\"PLACEHOLDER\"", &value);
        assert!(super::fleet::parse(&text).is_err(), "{keys:?}");
        let snapshot = fleet.read(Some(&text), 0);
        assert_source_error_keeps_the_last_read(&snapshot, expected);
    }
}

#[test]
fn output_past_the_cap_kills_fleet_and_is_a_source_error() {
    let fleet = FleetFixture::new();
    let collector = fleet.running(
        "yes xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
        30.0,
    );
    let started = Instant::now();
    collector.refresh_fleet_in_place();
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "killed at the cap, not at the timeout"
    );
    let error = collector.snapshot()["fleet"]["error"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        error.contains(&format!("output passed {FLEET_OUTPUT_MAX_BYTES} bytes")),
        "{error}"
    );
}

#[test]
fn a_fleet_that_hangs_is_stopped_at_the_timeout() {
    let fleet = FleetFixture::new();
    let collector = fleet.running("sleep 30", 0.5);
    let started = Instant::now();
    collector.refresh_fleet_in_place();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(
        collector.snapshot()["fleet"]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("TimeoutExpired")
    );
}

#[test]
fn an_issue_label_that_is_not_a_short_ascii_number_is_a_source_error() {
    let fleet = FleetFixture::new();
    fleet.read(None, 0);
    let mut document = status_document();
    for label in [
        "\u{b2}".to_owned(),
        "9".repeat(5000),
        "1234567890".to_owned(),
    ] {
        document["devices"][0]["sessions"][0]["labels"] = json!({"issue": label});
        let snapshot = fleet.read(Some(&document.to_string()), 0);
        assert!(
            snapshot["fleet"]["error"]
                .as_str()
                .unwrap_or_default()
                .contains("labels.issue is not an issue number")
        );
        assert_eq!(
            snapshot["fleet"]["sessions"][0]["issue"], 42,
            "the last good read stays"
        );
        page(&snapshot);
    }
}

#[test]
fn a_partial_result_shows_each_device_error() {
    let fleet = FleetFixture::new();
    let snapshot = fleet.read(None, 1);
    assert!(snapshot["fleet"]["error"].is_null());
    let errors: Vec<Value> = snapshot["fleet"]["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|device| device["error"].clone())
        .collect();
    assert_eq!(errors, [json!(null), json!("unreachable: ssh exited 255")]);
    let snapshot = fleet.read(Some(&fleet_fixture_text("sessions.json")), 1);
    let view = &snapshot["fleet"];
    assert!(view["devices"].is_null());
    assert_eq!(view["errors"], json!(["dev-b: timeout: no answer in 30s"]));
    let sessions: Vec<(Value, Value)> = view["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|session| (session["adapter"].clone(), session["issue"].clone()))
        .collect();
    assert_eq!(sessions, [(json!("codex"), json!(7))]);
    let rendered = page(&snapshot);
    assert!(!rendered.contains("id=\"devices-h\""));
    assert!(rendered.contains("dev-b: timeout: no answer in 30s"));
    assert!(rendered.contains("dev-a: more sessions than one answer holds"));
}

/// The dashboard's server on a free port for one test, published once, with a known access
/// token.
struct Served {
    harness: FixtureHarness,
    server: Arc<Server>,
    port: u16,
}

fn serve(harness: FixtureHarness) -> Served {
    let home = harness.home.display().to_string();
    let data = harness.home.join("data").display().to_string();
    let gh = harness.gh();
    let usage = harness.home.join("usage-cache.json").display().to_string();
    let arguments = args(&[
        "--harness-home",
        &home,
        "--data-dir",
        &data,
        "--port",
        "0",
        "--gh",
        &gh,
        "--usage-cache",
        &usage,
        "--remote-interval",
        "0",
    ]);
    let app = App::new(&arguments, &environment(&[])).expect("config reads");
    assert_eq!(app.config.repo.as_deref(), Some("example/repo"));
    let collector = Arc::new(app.collector(&gh).expect("collector"));
    collector.refresh_github_in_place();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binds");
    let port = listener
        .local_addr()
        .map(|address| address.port())
        .unwrap_or_default();
    let server = Arc::new(Server::new(
        collector,
        30,
        std::slice::from_ref(&app.github_token),
        ACCESS_TOKEN.to_owned(),
        port,
    ));
    server.publish_in_place();
    listener.set_nonblocking(true).ok();
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("listener");
            serving.serve(listener, std::future::pending()).await;
        });
    });
    Served {
        harness,
        server,
        port,
    }
}

struct Reply {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
}

/// One GET with a chosen Host header, or none.
fn request(port: u16, path: &str, host: Option<&str>, headers: &[(&str, &str)]) -> Reply {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connects");
    stream.set_read_timeout(Some(Duration::from_secs(30))).ok();
    let mut text = format!("GET {path} HTTP/1.1\r\n");
    if let Some(host) = host {
        write!(text, "Host: {host}\r\n").ok();
    }
    for (name, value) in headers {
        write!(text, "{name}: {value}\r\n").ok();
    }
    text.push_str("Connection: close\r\n\r\n");
    stream.write_all(text.as_bytes()).expect("sends");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).ok();
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut body = raw.get(split + 4..).unwrap_or_default().to_vec();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let headers: HashMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_lowercase(), value.trim().to_owned()))
        .collect();
    if !body.is_empty()
        && headers
            .get("content-encoding")
            .is_some_and(|coding| coding == "gzip")
    {
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(body.as_slice())
            .read_to_end(&mut decoded)
            .ok();
        body = decoded;
    }
    Reply {
        status,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

#[test]
fn serves_page_json_and_health_on_loopback_without_the_github_token() {
    let served = serve(FixtureHarness::new());
    let port = served.port;
    assert_eq!(
        served.server.url(),
        format!("http://127.0.0.1:{port}/?t={ACCESS_TOKEN}")
    );
    let host = format!("127.0.0.1:{port}");
    let health = request(
        port,
        &format!("/healthz?t={ACCESS_TOKEN}"),
        Some(&host),
        &[],
    );
    assert_eq!((health.status, health.body.as_str()), (200, "ok\n"));
    let page = request(port, &format!("/?t={ACCESS_TOKEN}"), Some(&host), &[]);
    assert_eq!(
        (page.status, page.headers["content-type"].as_str()),
        (200, "text/html; charset=utf-8")
    );
    let state = request(
        port,
        &format!("/api/state?t={ACCESS_TOKEN}"),
        Some(&format!("localhost:{port}")),
        &[],
    );
    assert_eq!(state.status, 200);
    let snapshot: Value = serde_json::from_str(&state.body).expect("JSON");
    assert_eq!(
        request(
            port,
            &format!("/instance/harness.env?t={ACCESS_TOKEN}"),
            Some(&host),
            &[]
        )
        .status,
        404
    );
    let page = page.body;
    assert!(page.contains("<title>Fixture &lt;b&gt;harness&lt;/b&gt;</title>"));
    assert!(page.contains(r#"<h1>Fixture &lt;b&gt;harness&lt;/b&gt; <span class="repo"><a href="https://github.com/example/repo""#));
    assert!(
        page.contains(r#"<label class="zone" data-keep hidden><span class="zone-name"></span><select class="tz" aria-label="Time zone"></select></label>"#)
    );
    assert!(page.contains("lane: Sonnet 5.2 for ai:lane"));
    assert!(page.contains(&format!("content=\"30;url=/?t={ACCESS_TOKEN}\"")));
    assert!(page.contains(&format!("href=\"/api/state?t={ACCESS_TOKEN}\"")));
    assert!(!state.body.contains(ACCESS_TOKEN));
    assert_eq!(snapshot["repo"], "example/repo");
    // The JSON's object keys come sorted: the map serde_json keeps is ordered by key.
    let top: Vec<&String> = snapshot
        .as_object()
        .map(|map| map.keys().collect())
        .unwrap_or_default();
    assert!(state.body.starts_with(&format!("{{\"{}\":", top[0])));
    let mut sorted = top.clone();
    sorted.sort();
    assert_eq!(top, sorted);
    let counts = &snapshot["queue"]["counts"];
    if cfg!(target_os = "linux") {
        assert_eq!(
            counts["running"].as_i64().unwrap_or_default()
                + counts["claimable"].as_i64().unwrap_or_default(),
            4
        );
    }
    assert!(!page.contains(FAKE_TOKEN));
    assert!(!state.body.contains(FAKE_TOKEN));
    assert_eq!(
        served.server.scrub(&format!("x {FAKE_TOKEN} y")),
        "x [redacted] y"
    );
}

#[test]
fn refuses_a_foreign_host_and_a_missing_or_wrong_access_token() {
    let served = serve(FixtureHarness::new());
    let port = served.port;
    let good = format!("?t={ACCESS_TOKEN}");
    let hosts = [
        Some("attacker.example".to_owned()),
        Some(format!("attacker.example:{port}")),
        Some(format!("127.0.0.1:{}", port.wrapping_add(1))),
        Some("127.0.0.1".to_owned()),
        Some(format!("0.0.0.0:{port}")),
        Some(String::new()),
        None,
    ];
    for host in &hosts {
        for path in [
            "/healthz".to_owned(),
            format!("/{good}"),
            format!("/api/state{good}"),
        ] {
            let reply = request(port, &path, host.as_deref(), &[]);
            assert_eq!(reply.status, 421, "{host:?} {path}");
            assert!(!reply.body.contains("Harness status"));
        }
    }
    let host = format!("127.0.0.1:{port}");
    for path in [
        "/".to_owned(),
        "/api/state".to_owned(),
        "/?t=".to_owned(),
        "/api/state?t=wrong".to_owned(),
        format!("/?x={ACCESS_TOKEN}"),
        format!("/api/state?t={ACCESS_TOKEN}x"),
    ] {
        let reply = request(port, &path, Some(&host), &[]);
        assert_eq!(reply.status, 403, "{path}");
        assert!(!reply.body.contains("repo"));
    }
    assert_eq!(
        request(
            port,
            &format!("/{good}"),
            Some(&format!("LOCALHOST:{port}")),
            &[]
        )
        .status,
        200
    );
}

#[test]
fn every_response_carries_the_security_headers() {
    let served = serve(FixtureHarness::new());
    let port = served.port;
    let host = format!("127.0.0.1:{port}");
    for (path, host, expected) in [
        (format!("/?t={ACCESS_TOKEN}"), host.clone(), 200),
        (format!("/api/state?t={ACCESS_TOKEN}"), host.clone(), 200),
        ("/".to_owned(), host.clone(), 403),
        ("/".to_owned(), "evil.example".to_owned(), 421),
        (format!("/missing?t={ACCESS_TOKEN}"), host, 404),
    ] {
        let reply = request(port, &path, Some(&host), &[]);
        assert_eq!(reply.status, expected, "{path}");
        assert_eq!(reply.headers["cross-origin-resource-policy"], "same-origin");
        assert_eq!(reply.headers["x-content-type-options"], "nosniff");
        assert_eq!(reply.headers["referrer-policy"], "no-referrer");
        let policy = &reply.headers["content-security-policy"];
        assert!(policy.contains("default-src 'none'"));
        assert!(policy.contains("frame-ancestors 'none'"));
        assert!(!policy.contains("http"));
        assert!(!policy.contains('*'));
    }
}

#[test]
fn conditional_get_and_gzip_variants() {
    let served = serve(FixtureHarness::new());
    let port = served.port;
    let host = format!("127.0.0.1:{port}");
    let query = format!("?t={ACCESS_TOKEN}");
    let published = request(port, &format!("/api/state{query}"), Some(&host), &[]).body;
    // Every source fails from here on: a GET that collected would show it.
    std::fs::write(served.harness.home.join("gh-fail"), "").ok();
    std::fs::remove_file(served.harness.home.join("bin/resource-status")).ok();
    std::fs::remove_file(served.harness.home.join("usage-cache.json")).ok();
    for path in ["/", "/api/state", "/api/sections", "/dashboard.js"] {
        let plain = request(port, &format!("{path}{query}"), Some(&host), &[]);
        assert_eq!(plain.status, 200);
        assert_eq!(
            plain.headers["etag"],
            format!("\"{}\"", super::text::sha256_hex(plain.body.as_bytes()))
        );
        let zipped = request(
            port,
            &format!("{path}{query}"),
            Some(&host),
            &[
                ("Accept-Encoding", "br, gzip;q=0.8"),
                ("If-None-Match", &plain.headers["etag"]),
            ],
        );
        assert_eq!(
            (
                zipped.status,
                zipped.body.as_str(),
                zipped.headers["content-encoding"].as_str()
            ),
            (200, plain.body.as_str(), "gzip")
        );
        assert_ne!(plain.headers["etag"], zipped.headers["etag"]);
        assert!(
            zipped.headers["content-length"]
                .parse::<usize>()
                .unwrap_or(usize::MAX)
                < plain.body.len()
        );
        let unchanged = request(
            port,
            &format!("{path}{query}"),
            Some(&host),
            &[
                ("Accept-Encoding", "gzip"),
                (
                    "If-None-Match",
                    &format!("\"old\", W/{}", zipped.headers["etag"]),
                ),
            ],
        );
        assert_eq!(
            (
                unchanged.status,
                unchanged.body.as_str(),
                &unchanged.headers["etag"]
            ),
            (304, "", &zipped.headers["etag"])
        );
        assert_eq!(unchanged.headers["cache-control"], "private, no-cache");
        assert_eq!(unchanged.headers["vary"], "Accept-Encoding");
    }
    for accepted in ["br", "gzip;q=0, *;q=1", "gzip;q=0.4, identity;q=1"] {
        let reply = request(
            port,
            &format!("/api/state{query}"),
            Some(&host),
            &[("Accept-Encoding", accepted)],
        );
        assert_eq!(reply.status, 200);
        assert!(
            !reply.headers.contains_key("content-encoding"),
            "{accepted}"
        );
    }
    assert_eq!(
        request(port, &format!("/api/state{query}"), Some(&host), &[]).body,
        published
    );
}

#[test]
fn sections_track_content_and_require_the_token() {
    let served = serve(FixtureHarness::new());
    let port = served.port;
    let host = format!("127.0.0.1:{port}");
    let query = format!("?t={ACCESS_TOKEN}");
    let index = request(port, &format!("/api/sections{query}"), Some(&host), &[]);
    let before: serde_json::Map<String, Value> =
        serde_json::from_str(&index.body).expect("index JSON");
    let fragment = format!(
        "/api/sections/{}",
        before["ticks"].as_str().unwrap_or_default()
    );
    for path in [
        "/healthz",
        "/dashboard.js",
        "/api/sections",
        fragment.as_str(),
    ] {
        for credential in ["", "?t=wrong"] {
            assert_eq!(
                request(
                    port,
                    &format!("{path}{credential}"),
                    Some(&host),
                    &[("If-None-Match", "*")]
                )
                .status,
                403
            );
        }
        assert_eq!(
            request(
                port,
                &format!("{path}{query}"),
                Some("foreign.example"),
                &[]
            )
            .status,
            421
        );
    }
    let page = request(port, &format!("/{query}"), Some(&host), &[]).body;
    assert!(page.contains(&format!(
        "<noscript><meta http-equiv=\"refresh\" content=\"30;url=/{query}\"></noscript>"
    )));
    assert!(page.contains(&format!(
        "data-section=\"ticks\" data-version=\"{}\"",
        before["ticks"].as_str().unwrap_or_default()
    )));
    let body = request(port, &format!("{fragment}{query}"), Some(&host), &[]);
    assert_eq!(body.status, 200);
    assert!(body.body.contains("Running ticks"));
    assert!(!body.body.contains("<style"));
    assert_eq!(
        super::text::sha256_hex(body.body.as_bytes()),
        before["ticks"].as_str().unwrap_or_default()
    );
    // The index lists the machines in the page's order, which a sorted map would lose.
    let state: Value =
        serde_json::from_str(&request(port, &format!("/api/state{query}"), Some(&host), &[]).body)
            .expect("state JSON");
    let expected: Vec<String> = state["machines"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|machine| {
            format!(
                "machine-{}",
                super::text::sha256_hex(machine["key"].as_str().unwrap_or_default().as_bytes())
            )
        })
        .collect();
    let mut listed: Vec<(usize, String)> = expected
        .iter()
        .filter_map(|name| Some((index.body.find(&format!("\"{name}\""))?, name.clone())))
        .collect();
    listed.sort();
    assert_eq!(
        listed.into_iter().map(|(_, name)| name).collect::<Vec<_>>(),
        expected
    );
    assert!(expected.len() >= 2);

    let mut snapshot: Value =
        serde_json::from_str(&request(port, &format!("/api/state{query}"), Some(&host), &[]).body)
            .expect("state JSON");
    snapshot["harness"]["paused"] = json!(true);
    snapshot["harness"]["paused_reason"] = json!(format!("different reason {FAKE_TOKEN}"));
    served.server.publish_snapshot(snapshot);
    let changed = request(
        port,
        &format!("/api/sections{query}"),
        Some(&host),
        &[("If-None-Match", &index.headers["etag"])],
    );
    let after: serde_json::Map<String, Value> =
        serde_json::from_str(&changed.body).expect("index JSON");
    assert_eq!(changed.status, 200);
    let differing: Vec<&String> = before
        .keys()
        .filter(|name| before[*name] != after[*name])
        .collect();
    assert_eq!(differing, ["attention", "masthead", "nav"]);
    let section = |name: &str| {
        request(
            port,
            &format!(
                "/api/sections/{}{query}",
                after[name].as_str().unwrap_or_default()
            ),
            Some(&host),
            &[],
        )
        .body
    };
    let masthead = section("masthead");
    assert!(masthead.contains(r#"<span class="pill warning state"><i></i>Paused</span>"#));
    assert!(!masthead.contains("different reason"));
    let attention = section("attention");
    assert!(attention.contains("different reason [redacted]"));
    assert!(!attention.contains(FAKE_TOKEN));
}

#[test]
fn a_pid_maps_only_to_an_issue_the_tick_account_claimed_it_on() {
    let harness = FixtureHarness::new();
    let gh = harness.home.join("bin/gh-claims");
    // Issue 5 holds a stranger's copy of the claim line, issue 6 the tick account's own.
    write_script(
        &gh,
        r#"#!/usr/bin/env bash
case "$*" in
  *search/issues*) echo '{"items": [{"number": 4, "pull_request": {}}, {"number": 5}, {"number": 6}]}' ;;
  "issue view 5 "*|"issue view 6 "*)
    own=false; [ "$3" = 6 ] && [ ! -e "${0%/*}/no-own" ] && own=true
    jq -nc --argjson own "$own" '[{author: {login: "someone"}, viewerDidAuthor: $own,
      body: "Claimed.

<details><summary>Harness trace</summary>

harness tick 2026-12-01T00:00:00Z pid 4321 claiming
</details>"}]' ;;
  *) exit 2 ;;
esac
"#,
    );
    let github = GitHubClient::new("example/repo", Some(FAKE_TOKEN), &gh.display().to_string())
        .expect("a client");
    assert_eq!(github.find_issue_for_pid(4321).expect("a lookup"), Some(6));
    std::fs::write(harness.home.join("bin/no-own"), "").expect("a marker");
    assert_eq!(github.find_issue_for_pid(4321).expect("a lookup"), None);
}

#[test]
fn a_token_cut_by_an_error_message_leaves_no_part_behind() {
    let harness = FixtureHarness::new();
    let gh = harness.home.join("bin/gh-straddle");
    let padding = "x".repeat(290);
    write_script(
        &gh,
        &format!("#!/usr/bin/env bash\necho \"{padding} $GH_TOKEN\" >&2\nexit 1\n"),
    );
    let counter = harness.home.join("bin/count-straddle");
    write_script(
        &counter,
        &format!(
            "#!/usr/bin/env bash\necho \"$GH_TOKEN {}\" >&2\nexit 3\n",
            "y".repeat(190)
        ),
    );
    let mut config = harness.config();
    config.queue_depth_command = vec![counter.display().to_string()];
    let github =
        GitHubClient::new("example/repo", Some(FAKE_TOKEN), &gh.display().to_string()).ok();
    let collector = Collector::new(config, github, pinned());
    collector.refresh_github_in_place();
    collector.refresh_claimable_in_place();
    let snapshot = collector.snapshot();
    for error in [
        &snapshot["queue"]["error"],
        &snapshot["queue"]["claimable_sh"]["error"],
    ] {
        let error = error.as_str().unwrap_or_default();
        assert!(!error.is_empty());
        for fragment in ["ghp_", "FAKEtoken", "0123456789"] {
            assert!(!error.contains(fragment), "{fragment} in {error}");
        }
    }
}

#[test]
fn a_symlinked_state_directory_reads_as_its_target() {
    let directory = TempDir::new();
    let home = directory.path().join("home");
    let real = directory.path().join("real-state");
    std::fs::create_dir_all(&home).ok();
    std::fs::create_dir_all(&real).ok();
    std::os::unix::fs::symlink(&real, home.join("state")).ok();
    let config = config_of(&home, &[]);
    assert_eq!(config.state_dir(), real);
    assert_eq!(config.data_dir, real.join("dashboard"));
}

#[test]
fn harness_bin_from_the_env_file_expands_home_and_a_tilde() {
    let harness = FixtureHarness::new();
    let env_file = harness.home.join("instance/harness.env");
    let original = std::fs::read_to_string(&env_file).unwrap_or_default();
    for (line, expected) in [
        ("HARNESS_BIN=$HOME/bin/harness", "/home/someone/bin/harness"),
        ("HARNESS_BIN=~/bin/harness", "/home/someone/bin/harness"),
    ] {
        std::fs::write(
            &env_file,
            format!("{original}{line}\nQUEUE_DEPTH_CMD=\"$HARNESS_BIN claimable\"\n"),
        )
        .ok();
        let config = config_of(&harness.home, &[("HOME", "/home/someone".to_owned())]);
        assert_eq!(config.harness_bin, expected, "{line}");
        assert_eq!(
            config.queue_depth_command,
            [expected, "claimable"],
            "{line}"
        );
    }
}

#[test]
fn the_last_of_a_repeated_option_wins() {
    let parsed = args(&[
        "--port",
        "1",
        "--port",
        "2",
        "--refresh",
        "5",
        "--refresh",
        "7",
    ]);
    assert_eq!((parsed.port, parsed.refresh), (Some(2), 7));
}

#[test]
fn a_host_that_reads_as_an_ssh_option_is_refused() {
    let harness = FixtureHarness::new();
    let collector = harness.collector();
    let error = collector
        .probe_host("-oProxyCommand=touch /tmp/x", "true")
        .err()
        .unwrap_or_default();
    assert!(error.contains("refusing host"), "{error}");
}

#[test]
fn the_server_listens_on_loopback_only() {
    let listener = super::bind_loopback(0).expect("binds");
    let address = listener.local_addr().expect("an address");
    assert!(address.ip().is_loopback());
    assert_eq!(
        address.ip(),
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    );
}

#[test]
fn every_agents_windows_are_weighed_into_the_pool() {
    let harness = FixtureHarness::new();
    let sessions = harness.home.join("codex/sessions/2026/11/28");
    std::fs::create_dir_all(&sessions).ok();
    let resets = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
        + 86_400;
    std::fs::write(
        sessions.join("rollout-2026-11-28T00-00-00-x.jsonl"),
        format!(
            "{}\n",
            json!({"type": "event_msg", "payload": {"type": "token_count", "rate_limits": {
                "primary": {"used_percent": 82.0, "window_minutes": 10080, "resets_at": resets}, "secondary": null}}})
        ),
    )
    .ok();
    std::fs::remove_file(harness.state.join("tick-model")).ok();
    let mut config = harness.config();
    config.usage_settings = vec![
        (
            "TICK_MODELS".to_owned(),
            "claude:claude-opus-5-5 codex:gpt-5.5 agy:model-flash".to_owned(),
        ),
        ("MAX_SLOTS".to_owned(), "6".to_owned()),
        ("USAGE_SOURCE_agy".to_owned(), "none".to_owned()),
        (
            "USAGE_SOURCE_codex".to_owned(),
            format!(
                "codex-sessions:{}",
                harness.home.join("codex/sessions").display()
            ),
        ),
    ];
    let collector = harness.collector_with(config, pinned());
    let snapshot = collector.snapshot();
    let usage = &snapshot["usage"];
    let agents: Vec<(Value, Value, Value)> = usage["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|agent| {
            (
                agent["agent"].clone(),
                agent["reading"]["state"].clone(),
                agent["cap"].clone(),
            )
        })
        .collect();
    assert_eq!(
        agents,
        [
            (json!("claude"), json!("fresh"), json!(3)),
            (json!("codex"), json!("fresh"), json!(3)),
            (json!("agy"), json!("unmetered"), json!(6)),
        ]
    );
    assert_eq!(usage["agents"][1]["windows"][0]["name"], "primary");
    assert_eq!(
        (&usage["pool_cap"], &usage["width"]),
        (&json!(6), &json!(6))
    );
    assert_eq!(
        snapshot["harness"]["tick_models"],
        json!(["claude:claude-opus-5-5", "codex:gpt-5.5", "agy:model-flash"])
    );
    let rendered = page(&snapshot);
    let figure_of = |agent: &str| {
        rendered
            .split(&format!(
                r#"<span class="k">{}{agent}</span>"#,
                render::agent_mark(agent)
            ))
            .nth(1)
            .and_then(|rest| rest.split(r#"<div class="figure"#).next())
            .unwrap_or_default()
    };
    let windows = |figure: &str| {
        figure
            .split(r#"<span class="w">"#)
            .skip(1)
            .filter_map(|rest| rest.split('<').next())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(windows(figure_of("claude")), ["5-hour", "Weekly"]);
    assert_eq!(windows(figure_of("codex")), ["Weekly"]);
    let row_of = |agent: &str| {
        rendered
            .find(&format!(
                r#"<div class="figures"><div class="figure usage"><span class="k">{}{agent}</span>"#,
                render::agent_mark(agent)
            ))
            .unwrap_or_else(|| panic!("{agent} starts no row of its own"))
    };
    let pool = rendered
        .find(r#"<span class="k">Pool</span>"#)
        .unwrap_or_default();
    assert!(pool < row_of("claude") && row_of("claude") < row_of("codex"));
    for text in [
        "unmetered",
        r#"<span class="k">Pool</span><span class="v num">6</span><span class="note">at most, of 6; room for 6</span>"#,
        "codex gpt-5.5",
    ] {
        assert!(rendered.contains(text), "{text}");
    }
    let figure = rendered
        .split("<span class=\"v num\">82%</span>")
        .nth(1)
        .and_then(|rest| rest.split("</div>").next())
        .unwrap_or_default();
    assert!(
        figure.contains(">cap 3 ") || figure.contains(">cap 3<"),
        "{figure}"
    );
}

#[test]
fn a_missing_reading_shows_as_unreadable_and_allows_nothing() {
    let harness = FixtureHarness::new();
    std::fs::remove_file(harness.home.join("usage-cache.json")).ok();
    let snapshot = harness.collector().snapshot();
    let claude = &snapshot["usage"]["agents"][0];
    assert_eq!(claude["reading"]["state"], "unreadable");
    assert_eq!(
        (&claude["cap"], &snapshot["usage"]["pool_cap"]),
        (&json!(0), &json!(0))
    );
    assert_eq!(snapshot["harness"]["work_waiting"], false);
    assert!(page(&snapshot).contains("unreadable: "));
}

#[cfg(target_os = "linux")]
#[test]
fn marked_ticks_of_any_agent_show_with_their_kind() {
    use std::os::unix::process::CommandExt as _;
    let mut harness = FixtureHarness::new();
    let work = harness.start_marked_tick(2464, 1, "sleep 30", "claude", "claude-opus-5-5", "work");
    let lane = harness.start_marked_tick(2490, 2, "sleep 30", "codex", "gpt-5.5", "lane");
    let landing = harness.start_marked_tick(2201, 3, "sleep 30", "agy", "model-flash", "landing");
    // Not ticks: a process carrying this state directory's marker that no slot file records, and
    // one whose slot file records a start time it does not have, as a reused pid would.
    let unrecorded = Command::new("sleep")
        .arg("30")
        .env(
            "HARNESS_TICK",
            format!(
                "state={} slot=5 agent=claude model=m kind=work",
                harness.state.display()
            ),
        )
        .process_group(0)
        .spawn()
        .expect("sleep starts");
    let reused = Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .expect("sleep starts");
    std::fs::write(
        harness.state.join("locks/slot4.tick"),
        format!(
            "{} {} {} claude m work\n",
            reused.id(),
            start_ticks(i64::from(reused.id())) + 1,
            boot_id()
        ),
    )
    .expect("the slot file writes");
    let decoys = [i64::from(unrecorded.id()), i64::from(reused.id())];
    harness.helpers.push(unrecorded);
    harness.helpers.push(reused);
    std::thread::sleep(Duration::from_millis(200));
    let collector = harness.collector();
    collector.refresh_github_in_place();
    let snapshot = collector.snapshot();
    let ticks: HashMap<i64, (Value, Value, Value, Value)> = snapshot["ticks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tick| {
            Some((
                tick["pid"].as_i64()?,
                (
                    tick["agent"].clone(),
                    tick["kind"].clone(),
                    tick["slot"].clone(),
                    tick["issue"].clone(),
                ),
            ))
        })
        .collect();
    assert_eq!(ticks.len(), 3, "{ticks:?}");
    assert_eq!(
        ticks[&work],
        (json!("claude"), json!("work"), json!(1), json!(2464))
    );
    assert_eq!(
        ticks[&lane],
        (json!("codex"), json!("lane"), json!(2), json!(2490))
    );
    assert_eq!(
        ticks[&landing],
        (json!("agy"), json!("landing"), json!(3), json!(2201))
    );
    for decoy in decoys {
        assert!(!ticks.contains_key(&decoy));
    }
    let cards: HashMap<i64, Value> = snapshot["flow"]["cards"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|card| Some((card["issue"].as_i64()?, card.clone())))
        .collect();
    assert_eq!(cards[&2201]["column"], "landing");
    assert!(
        cards[&2464]["chips"]
            .as_array()
            .is_some_and(|chips| chips.contains(&json!("claude Opus 5.5")))
    );
    let rendered = page(&snapshot);
    for text in [
        "codex gpt-5.5 lane",
        "agy model-flash landing",
        "claude Opus 5.5",
    ] {
        assert!(rendered.contains(text), "{text}");
    }
}

#[test]
fn the_model_list_and_usage_keys_come_from_the_env_file_expanded() {
    let harness = FixtureHarness::new();
    let env_file = harness.home.join("instance/harness.env");
    let text = std::fs::read_to_string(&env_file).unwrap_or_default();
    std::fs::write(
        &env_file,
        format!(
            "{text}TICK_MODELS=\"claude:claude-opus-5-5 codex:gpt-5.5\"\nTICK_AGENT=claude\nMAX_SLOTS=4\nTICK_WIDTH=3\n\
             MODEL_COOLDOWN_S=600\nUSAGE_SOURCE_codex=codex-sessions:$HOME/codex\nUSAGE_STEPS_SHORT=\"50 60 70\"\n\
             AGENT_FLAGS_codex=--full-auto\nUNRELATED=1\n"
        ),
    )
    .ok();
    let config = config_of(&harness.home, &[("HOME", "/home/someone".to_owned())]);
    let settings: HashMap<&str, &str> = config
        .usage_settings
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    assert_eq!(
        settings["TICK_MODELS"],
        "claude:claude-opus-5-5 codex:gpt-5.5"
    );
    assert_eq!(
        settings["USAGE_SOURCE_codex"],
        "codex-sessions:/home/someone/codex"
    );
    assert_eq!(settings["USAGE_STEPS_SHORT"], "50 60 70");
    assert_eq!(settings["AGENT_FLAGS_codex"], "--full-auto");
    assert_eq!(
        (
            settings["MAX_SLOTS"],
            settings["TICK_WIDTH"],
            settings["LANE_MODEL"]
        ),
        ("4", "3", "claude-sonnet-5-2")
    );
    assert!(!settings.contains_key("UNRELATED"));
    assert!((config.model_cooldown_s - 600.0).abs() < f64::EPSILON);
    for key in [
        "USAGE_FETCH_codex",
        "AGENT_BIN_agy",
        "TICK_MODELS",
        "MODEL_COOLDOWN_S",
        "GH_TOKEN",
    ] {
        assert!(super::wanted_key(key), "{key}");
    }
    assert!(!super::wanted_key("OTHER_SECRET"));
}

#[test]
fn the_supervisor_panel_shows_the_directive_its_runs_and_log_and_is_left_out_while_off() {
    let directory = TempDir::new();
    let home = directory.path();
    let state = home.join("state");
    std::fs::create_dir_all(state.join("logs")).ok();
    let mut config = Config::new(home.to_path_buf(), home.join("data"));
    config.remote_interval_s = 0.0;
    config.crontab_command = strings(&["true"]);
    config.usage_settings = vec![("TICK_MODELS".to_owned(), "claude:opus codex:gpt".to_owned())];
    let collector = Collector::new(config.clone(), None, pinned());
    let snapshot = collector.snapshot();
    assert!(snapshot.get("supervisor").is_none());
    let off = render::sections(&snapshot, ACCESS_TOKEN);
    assert!(
        off.iter()
            .any(|(name, body)| name == "supervisor" && body.is_empty())
    );

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let now = PINNED_EPOCH as u64;
    let at = |offset: u64| crate::supervisor::iso_of(now + offset);
    let directive = json!({
        "version": 1, "reason": "one vendor <b>at a time</b>", "applied_at": at(0), "expires_at": at(3600),
        "width": 2, "models": ["codex:gpt"],
        "stop": [{"pid": 4242, "reason": "loops on #7", "start": 1, "named_at": at(0), "due_at": at(1200)}]
    });
    std::fs::write(state.join("directive.json"), directive.to_string()).ok();
    std::fs::create_dir_all(state.join("supervisor")).ok();
    std::fs::write(
        state.join("supervisor/runs.log"),
        format!("{} exit=0 duration=40s reason=first\n", at(0)),
    )
    .ok();
    std::fs::write(
        state.join("logs/directive.log"),
        format!("{} apply: one vendor at a time\n", at(0)),
    )
    .ok();
    config
        .usage_settings
        .push(("SUPERVISOR".to_owned(), "1".to_owned()));
    let collector = Collector::new(config, None, pinned());
    let snapshot = collector.snapshot();
    let view = &snapshot["supervisor"];
    assert_eq!(view["enabled"], true);
    assert_eq!(view["directive"]["status"], "active");
    assert_eq!(view["directive"]["stops"][0]["sent"], false);
    assert_eq!(view["runs"].as_array().map(Vec::len), Some(1));
    let sections = render::sections(&snapshot, ACCESS_TOKEN);
    let panel = &sections
        .iter()
        .find(|(name, _)| name == "supervisor")
        .map(|(_, body)| body.clone())
        .unwrap_or_default();
    assert!(
        panel.contains(
            "<h2 id=\"supervisor-h\">Supervisor <span class=\"sub\">on, next due between"
        )
    );
    assert!(panel.contains("one vendor &lt;b&gt;at a time&lt;/b&gt;"));
    assert!(panel.contains("width=2 models=codex:gpt"));
    assert!(panel.contains("pid 4242</td><td>pending loops on #7"));
    assert!(panel.contains("exit=0 duration=40s reason=first"));
    assert!(panel.contains("apply: one vendor at a time"));
}

#[test]
fn accounts_show_their_sign_in_and_count_on_their_own() {
    let harness = FixtureHarness::new();
    let root = harness.home.join("agent-accounts");
    for name in ["work", "home", "bare"] {
        let dir = root.join("claude").join(format!("claude-{name}"));
        std::fs::create_dir_all(&dir).ok();
        write_usage_cache(&dir.join("usage-cache.json"), 10, 20);
    }
    std::fs::create_dir_all(root.join("agy/agy-studio")).ok();
    std::fs::create_dir_all(harness.state.join("accounts")).ok();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let ends = crate::supervisor::iso_of(PINNED_EPOCH as u64 + 2 * 86_400);
    std::fs::write(
        harness.state.join("accounts/claude@work.json"),
        json!({"state": "signed_in", "method": "claude.ai", "expires_at": ends, "checked_at": now})
            .to_string(),
    )
    .ok();
    std::fs::write(
        harness.state.join("accounts/claude@home.json"),
        json!({"state": "signed_out", "method": null, "expires_at": null, "checked_at": now})
            .to_string(),
    )
    .ok();
    std::fs::remove_file(harness.state.join("tick-model")).ok();
    let mut config = harness.config();
    config.usage_settings = vec![
        (
            "TICK_MODELS".to_owned(),
            "claude@work:claude-opus-5-5 claude@home:claude-opus-5-5".to_owned(),
        ),
        ("MAX_SLOTS".to_owned(), "4".to_owned()),
        ("AGENT_ACCOUNTS_DIR".to_owned(), root.display().to_string()),
        ("USAGE_FETCH_claude_work".to_owned(), "/no-fetch".to_owned()),
        ("USAGE_FETCH_claude_home".to_owned(), "/no-fetch".to_owned()),
        // No agy here, whatever the host running the test has: agy reads none, which a
        // marker-named agy@studio still lists, its sign-in unknown.
        ("AGENT_BIN_agy".to_owned(), "agy".to_owned()),
        ("PATH".to_owned(), "/nonexistent".to_owned()),
    ];
    let snapshot = harness.collector_with(config, pinned()).snapshot();
    let caps: Vec<(Value, Value, Value)> = snapshot["usage"]["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|agent| {
            (
                agent["account"].clone(),
                agent["cap"].clone(),
                agent["sign_in"]["state"].clone(),
            )
        })
        .collect();
    assert_eq!(
        caps,
        [
            (json!("work"), json!(4), json!("signed_in")),
            (json!("home"), json!(0), json!("signed_out")),
        ]
    );
    assert_eq!(snapshot["usage"]["pool_cap"], 4);
    let listed: Vec<(Value, Value, Value)> = snapshot["accounts"]["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|account| {
            (
                account["account"].clone(),
                account["state"].clone(),
                account["days_left"].clone(),
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            (json!("home"), json!("signed-out"), json!(null)),
            (json!("work"), json!("ending"), json!(2)),
            (json!("bare"), json!("no-reading"), json!(null)),
            (json!("studio"), json!("unknown"), json!(null))
        ],
        "worst first"
    );
    let rendered = page(&snapshot);
    for text in [
        r##"<span class="k"><svg class="mark" aria-hidden="true"><use href="#mark-claude"/></svg>claude@<wbr>work</span><div class="uses"><div><span class="w">5-hour</span>"##,
        "Accounts",
        "signed in (claude.ai)",
        "ends in 2 days",
        "sign-in ending</span><span class=\"what\">claude@work in 2 days",
        "khemoo accounts login claude@home",
        "</svg>agy@<wbr>studio</td>",
        "signed out",
    ] {
        assert!(rendered.contains(text), "{text}");
    }
}

#[test]
fn the_collector_checks_each_sign_in_again_once_its_check_is_five_minutes_old() {
    let harness = FixtureHarness::new();
    let root = harness.home.join("agent-accounts");
    std::fs::create_dir_all(root.join("claude/claude-work")).ok();
    let asked = harness.home.join("asked");
    let claude = harness.home.join("fake-claude");
    crate::accounts::tests::write_executable(
        &claude,
        &format!(
            "#!/bin/sh\necho \"$CLAUDE_CONFIG_DIR ${{ANTHROPIC_API_KEY:-unset}}\" >> '{}'\necho '{{\"loggedIn\": false}}'\n",
            asked.display()
        ),
    );
    let mut config = harness.config();
    config.usage_settings = vec![
        ("AGENT_ACCOUNTS_DIR".to_owned(), root.display().to_string()),
        ("AGENT_BIN_claude".to_owned(), claude.display().to_string()),
    ];
    let clock = Arc::new(Mutex::new(PINNED_EPOCH));
    let reading = Arc::clone(&clock);
    let collector = harness.collector_with(config, Box::new(move || *lock(&reading)));
    let asks = || {
        std::fs::read_to_string(&asked)
            .unwrap_or_default()
            .lines()
            .count()
    };
    // A refresh passes over an account while the accounts' lock is held, as a child another test
    // thread forked may hold it for a moment: a refresh that must ask is repeated until it has.
    let refresh_until = |count: usize| {
        for _ in 0..200 {
            collector.refresh_accounts_in_place();
            if asks() >= count {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let _ = collector.snapshot();
    assert_eq!(asks(), 0, "a page never asks a CLI");
    refresh_until(1);
    assert_eq!(asks(), 1);
    *lock(&clock) = PINNED_EPOCH + 299.0;
    collector.refresh_accounts_in_place();
    assert_eq!(asks(), 1, "a check under five minutes old holds");
    *lock(&clock) = PINNED_EPOCH + 300.0;
    refresh_until(2);
    assert_eq!(asks(), 2, "five minutes on, it is asked again");
    assert_eq!(
        std::fs::read_to_string(&asked)
            .unwrap_or_default()
            .lines()
            .next(),
        Some(format!("{} unset", root.join("claude/claude-work").display()).as_str()),
        "asked with the account's folder and no credential variable"
    );
    let held = crate::accounts::tests::held(&harness.state);
    *lock(&clock) = PINNED_EPOCH + 900.0;
    collector.refresh_accounts_in_place();
    assert_eq!(
        asks(),
        2,
        "while a launcher holds the lock it is the one asking"
    );
    drop(held);
    let snapshot = collector.snapshot();
    assert_eq!(
        snapshot["accounts"]["accounts"][0]["sign_in"]["state"],
        "signed_out"
    );
    assert_eq!(snapshot["sources"]["accounts"]["interval_s"], 60.0);
    assert_eq!(snapshot["sources"]["accounts"]["error"], Value::Null);
}

/// The account of `snapshot`'s Accounts view named `key`.
fn account_of<'a>(snapshot: &'a Value, key: &str) -> &'a Value {
    snapshot["accounts"]["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|account| {
            format!(
                "{}@{}",
                account["agent"].as_str().unwrap_or_default(),
                account["account"].as_str().unwrap_or_default()
            ) == key
        })
        .unwrap_or_else(|| panic!("{key} is not listed: {}", snapshot["accounts"]))
}

const CODEX_LIMITS: &str = r#"{"id":2,"result":{"ordinaryUsageAllowed":true,"rateLimits":{"primary":{"usedPercent":20,"windowDurationMins":300,"resetsAt":FIVE_HOUR},"secondary":{"usedPercent":35,"windowDurationMins":10080,"resetsAt":WEEKLY}},"accountId":"acct-SECRET"}}"#;
const AGY_QUOTA: &str = r#"{"status":"SUCCESS","command":{"data":{"groups":[{"buckets":[{"id":"gemini-weekly","window":"weekly","remaining_fraction":0.9,"reset_time":"WEEKLY"},{"id":"gemini-5h","window":"5h","remaining_fraction":0.4}]},{"buckets":[{"id":"3p-weekly","window":"weekly","remaining_fraction":1},{"id":"3p-5h","window":"5h","remaining_fraction":1}]}]}}}"#;

/// Unix seconds `seconds` from now. A reading's reset is set from now: a fixed time passes, and
/// a window past its reset reads as unused.
fn from_now(seconds: u64) -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
        + seconds
}

#[test]
fn the_collector_fetches_each_accounts_and_agys_reading_and_a_page_only_reads_them() {
    let harness = FixtureHarness::new();
    let root = harness.home.join("agent-accounts");
    std::fs::create_dir_all(root.join("codex/codex-work")).ok();
    let ran = harness.home.join("ran");
    let codex = harness.home.join("fake-codex");
    let limits = CODEX_LIMITS
        .replace("FIVE_HOUR", &from_now(3 * 3600).to_string())
        .replace("WEEKLY", &from_now(6 * 86_400).to_string());
    #[allow(clippy::cast_precision_loss)]
    let quota = AGY_QUOTA.replace("WEEKLY", &super::text::iso(from_now(6 * 86_400) as f64));
    crate::accounts::tests::write_executable(
        &codex,
        &format!(
            "#!/bin/sh\necho \"codex $1\" >> '{}'\nif [ \"$1\" = app-server ]; then read -r a; read -r b; read -r c; echo '{limits}'; exec sleep 30; fi\necho 'Logged in using ChatGPT'\n",
            ran.display()
        ),
    );
    let agy = harness.home.join("fake-agy");
    crate::accounts::tests::write_executable(
        &agy,
        &format!(
            "#!/bin/sh\necho \"agy $1\" >> '{}'\necho '{quota}'\n",
            ran.display()
        ),
    );
    let mut config = harness.config();
    config.usage_settings = vec![
        ("AGENT_ACCOUNTS_DIR".to_owned(), root.display().to_string()),
        ("AGENT_BIN_codex".to_owned(), codex.display().to_string()),
        ("AGENT_BIN_agy".to_owned(), agy.display().to_string()),
    ];
    let collector = harness.collector_with(config, pinned());
    let snapshot = collector.snapshot();
    assert!(!ran.exists(), "a page never asks a CLI");
    for key in ["codex@work", "agy@default"] {
        let reading = &account_of(&snapshot, key)["reading"];
        assert_eq!(
            (&reading["state"], &reading["detail"]),
            (&json!("unreadable"), &json!("no reading yet")),
            "{key}"
        );
    }
    collector.refresh_accounts_in_place();
    let asked = std::fs::read_to_string(&ran).unwrap_or_default();
    assert!(
        asked.contains("codex app-server") && asked.contains("agy usage"),
        "{asked}"
    );
    let snapshot = collector.snapshot();
    let used = |key: &str| -> Vec<(String, f64)> {
        account_of(&snapshot, key)["windows"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|window| {
                (
                    window["name"].as_str().unwrap_or_default().to_owned(),
                    window["used_pct"].as_f64().unwrap_or(-1.0),
                )
            })
            .collect()
    };
    assert_eq!(
        used("codex@work"),
        [("five_hour".to_owned(), 20.0), ("weekly".to_owned(), 35.0)]
    );
    assert_eq!(
        used("agy@default"),
        [
            ("gemini_weekly".to_owned(), 10.0),
            ("gemini_five_hour".to_owned(), 60.0),
            ("other_weekly".to_owned(), 0.0),
            ("other_five_hour".to_owned(), 0.0)
        ]
    );
    assert!(!snapshot.to_string().contains("acct-SECRET"));
    assert_eq!(snapshot["sources"]["accounts"]["error"], Value::Null);
}

#[test]
fn a_host_without_agy_lists_no_agy_account() {
    let harness = FixtureHarness::new();
    let root = harness.home.join("agent-accounts");
    std::fs::create_dir_all(root.join("codex/codex-work")).ok();
    let mut config = harness.config();
    config.usage_settings = vec![
        ("AGENT_ACCOUNTS_DIR".to_owned(), root.display().to_string()),
        ("AGENT_BIN_agy".to_owned(), "agy".to_owned()),
        ("PATH".to_owned(), "/nonexistent".to_owned()),
    ];
    let snapshot = harness.collector_with(config, pinned()).snapshot();
    let agents: Vec<&str> = snapshot["accounts"]["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|account| account["agent"].as_str())
        .collect();
    assert_eq!(agents, ["codex"]);
}

#[test]
fn a_sign_in_check_that_cannot_take_the_lock_shows_why_in_the_sources() {
    let harness = FixtureHarness::new();
    let root = harness.home.join("agent-accounts");
    std::fs::create_dir_all(root.join("claude/claude-work")).ok();
    let elsewhere = harness.home.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).ok();
    std::os::unix::fs::symlink(&elsewhere, harness.state.join("accounts")).ok();
    let mut config = harness.config();
    config.usage_settings = vec![
        ("AGENT_ACCOUNTS_DIR".to_owned(), root.display().to_string()),
        (
            "AGENT_BIN_claude".to_owned(),
            "/nonexistent/claude".to_owned(),
        ),
    ];
    let collector = harness.collector_with(config, pinned());
    collector.refresh_accounts_in_place();
    let snapshot = collector.snapshot();
    let error = snapshot["sources"]["accounts"]["error"].clone();
    assert!(
        error
            .as_str()
            .is_some_and(|error| error.contains("symlink")),
        "{error}"
    );
    assert!(
        page(&snapshot).contains("<tr><td>accounts</td>"),
        "the Sources footer lists it"
    );
}

#[test]
fn accounts_off_leave_the_snapshot_and_the_page_as_they_were() {
    let harness = FixtureHarness::new();
    let snapshot = harness.collector().snapshot();
    assert!(snapshot.get("accounts").is_none());
    assert!(snapshot["sources"].get("accounts").is_none());
    let rendered = page(&snapshot);
    assert!(!rendered.contains("data-section=\"accounts\""));
    assert!(!rendered.contains("id=\"accounts-h\""));
}

/// A collector over a bare home, with no optional source: the host views' tests add theirs.
fn bare_collector(home: &Path, edit: impl FnOnce(&mut Config)) -> Collector {
    std::fs::create_dir_all(home.join("state/logs")).ok();
    let mut config = Config::new(home.to_path_buf(), home.join("data"));
    config.remote_interval_s = 0.0;
    config.usage_cache = home.join("usage-cache.json");
    config.crontab_command = strings(&["true"]);
    edit(&mut config);
    Collector::new(config, None, pinned())
}

#[test]
fn the_overview_reads_the_hold_the_failed_slots_and_the_release_from_state() {
    let directory = TempDir::new();
    let home = directory.path();
    let logs = home.join("state/logs");
    std::fs::create_dir_all(&logs).ok();
    std::fs::write(home.join("state/held"), "the <b>farm</b> is down\n").ok();
    let trailer =
        |rc: i32| format!("work...\n[tick.sh] exit={rc} duration=42s agent=claude model=opus\n");
    for (name, text) in [
        ("tick-20261126T000000Z-slot1.log", trailer(0)),
        ("tick-20261126T010000Z-slot1.log", trailer(1)),
        ("tick-20261126T003000Z-slot2.log", trailer(1)),
        ("tick-20261126T013000Z-slot2.log", trailer(0)),
        ("tick-20261126T003000Z-slot3.log", trailer(2)),
        (
            "tick-20261126T013500Z-slot3.log",
            "still running\n".to_owned(),
        ),
        ("tick-20261120T003000Z-slot4.log", trailer(1)),
        ("tick-20261126T010\u{e9}0Z-slot5.log", trailer(1)),
    ] {
        std::fs::write(logs.join(name), text).ok();
    }
    std::fs::create_dir_all(home.join("state/release")).ok();
    std::fs::write(
        home.join("state/release/last.json"),
        r#"{"at":1795657000,"cap":3,"implementing":2,"held":[{"issue":44,"reason":"<script>x</script> cannot be read"}]}"#,
    )
    .ok();
    let snapshot = bare_collector(home, |_| {}).snapshot();
    assert_eq!(snapshot["hold"], "the <b>farm</b> is down");
    let failed = snapshot["failed_ticks"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0]["slot"], "1");
    assert_eq!(failed[0]["exit"], 1);
    assert_eq!(failed[0]["duration_s"], 42);
    assert_eq!(snapshot["release"]["cap"], 3);
    assert_eq!(snapshot["release"]["queued"], 1);
    assert_eq!(snapshot["release"]["held"][0]["issue"], 44);
    let rendered = page(&snapshot);
    for text in [
        "held</span><span class=\"what\">the &lt;b&gt;farm&lt;/b&gt; is down",
        "tick failed</span><span class=\"what\">slot 1 exited 1",
        "release holds</span><span class=\"what\">#44 &lt;script&gt;x&lt;/script&gt; cannot be read",
    ] {
        assert!(rendered.contains(text), "{text}");
    }
    assert!(!rendered.contains("<script>x"));
    // The launcher removes the kept reason once the hook stops holding.
    std::fs::remove_file(home.join("state/held")).ok();
    assert!(
        bare_collector(home, |_| {})
            .snapshot()
            .get("hold")
            .is_none()
    );
}

#[test]
fn projects_show_each_ones_weight_ticks_pause_hold_counts_and_release() {
    let directory = TempDir::new();
    let folder = directory.path().join("projects");
    for name in ["web", "api"] {
        std::fs::create_dir_all(folder.join(name).join("state/logs")).ok();
        std::fs::write(folder.join(name).join("harness.env"), "").ok();
    }
    std::fs::write(
        folder.join("host.env"),
        "PROJECT_WEIGHT_web=2\nHOST_PAUSED=1\n",
    )
    .ok();
    std::fs::write(folder.join("api/state/paused"), "").ok();
    std::fs::write(
        folder.join("web/state/logs/allocator.log"),
        "20261126T010000Z usage=ok allowed=2 busy=0 claimable=5 young=0\n",
    )
    .ok();
    std::fs::create_dir_all(folder.join("web/state/release")).ok();
    std::fs::write(
        folder.join("web/state/release/last.json"),
        r#"{"at":1795657000,"cap":2,"implementing":2,"held":[{"issue":41,"reason":"waits on #39"}]}"#,
    )
    .ok();
    let web = folder.join("web");
    let collector = bare_collector(&web, |config| {
        config.harness_state = Some(web.join("state"));
        config.projects_dir = Some(folder.display().to_string());
    });
    let snapshot = collector.snapshot();
    let view = &snapshot["projects"];
    assert_eq!(view["paused"], true);
    let names: Vec<&str> = view["projects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|project| project["name"].as_str())
        .collect();
    assert_eq!(names, ["api", "web"]);
    let (api, web) = (&view["projects"][0], &view["projects"][1]);
    assert_eq!(
        (api["paused"].clone(), api["own"].clone()),
        (json!(true), json!(false))
    );
    assert_eq!(api["weight"], "1");
    assert_eq!(web["weight"], "2");
    assert_eq!(web["own"], true);
    assert_eq!(web["claimable"], 5);
    assert_eq!(web["release"]["held"][0]["reason"], "waits on #39");
    let rendered = page(&snapshot);
    assert!(rendered.contains("href=\"#projects\""));
    assert!(rendered.contains("<li><b>#41</b> waits on #39</li>"));
    assert!(rendered.contains("host paused</span>"));
}

/// The issue numbers of a queue group, each with its project and repository.
fn tagged_numbers(snapshot: &Value, group: &str) -> Vec<(i64, String, String)> {
    snapshot["queue"]["groups"][group]
        .as_array()
        .into_iter()
        .flatten()
        .map(|issue| {
            (
                issue["number"].as_i64().unwrap_or_default(),
                issue["project"].as_str().unwrap_or("-").to_owned(),
                issue["repo"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

#[test]
fn without_a_projects_folder_every_item_carries_the_repository_and_the_page_is_as_it_was() {
    let Loaded { snapshot, .. } = loaded();
    let projects = snapshot["queue"]["projects"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(projects.len(), 1, "{projects:?}");
    assert_eq!(projects[0]["project"], Value::Null);
    assert_eq!(projects[0]["repo"], "example/repo");
    assert_eq!(projects[0]["own"], true);
    for group in ["claimable", "operator", "other"] {
        let numbers = tagged_numbers(&snapshot, group);
        assert!(!numbers.is_empty(), "{group}");
        assert!(
            numbers
                .iter()
                .all(|(_, project, repo)| project == "-" && repo == "example/repo"),
            "{numbers:?}"
        );
    }
    for key in ["landings", "pulls"] {
        for item in snapshot[key].as_array().into_iter().flatten() {
            assert_eq!(
                (&item["project"], &item["repo"]),
                (&Value::Null, &json!("example/repo"))
            );
        }
    }
    for card in snapshot["flow"]["cards"].as_array().into_iter().flatten() {
        assert_eq!(card["repo"], "example/repo");
    }
    let rendered = page(&snapshot);
    assert!(rendered.contains(r#"<tr data-project=""><td title="#));
    assert!(!rendered.contains(r#"data-project="web""#));
    assert!(!rendered.contains(" projects</span>"));
    assert!(rendered.contains(r#"<a href="https://github.com/example/repo""#));
}

#[test]
fn the_dashboard_refuses_the_projects_folder_as_its_instance() {
    let harness = FixtureHarness::new();
    let folder = harness.home.join("projects");
    std::fs::create_dir_all(folder.join("web")).ok();
    let home = harness.home.display().to_string();
    let arguments = args(&["--harness-home", &home]);
    let folder_text = folder.display().to_string();
    let refused = App::new(
        &arguments,
        &environment(&[
            ("HARNESS_PROJECTS_DIR", folder_text.clone()),
            ("HARNESS_INSTANCE_DIR", format!("{folder_text}/")),
        ]),
    )
    .err()
    .unwrap_or_default();
    assert!(refused.contains("name one project's folder"), "{refused}");
    assert!(
        App::new(
            &arguments,
            &environment(&[
                ("HARNESS_PROJECTS_DIR", folder_text.clone()),
                (
                    "HARNESS_INSTANCE_DIR",
                    folder.join("web").display().to_string()
                ),
            ]),
        )
        .is_ok()
    );
}

#[test]
fn the_own_project_in_its_projects_folder_is_listed_and_read_once() {
    let harness = FixtureHarness::new();
    let folder = harness.home.join("projects");
    for (name, repo) in [("web", "example/repo"), ("api", "example/api")] {
        std::fs::create_dir_all(folder.join(name).join("state/locks")).ok();
        std::fs::write(
            folder.join(name).join("harness.env"),
            format!("GH_REPO={repo}\n"),
        )
        .ok();
    }
    std::fs::write(folder.join("host.env"), "").ok();
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let home = harness.home.display().to_string();
    let data = harness.home.join("data").display().to_string();
    let usage = harness.home.join("usage-cache.json").display().to_string();
    let arguments = args(&[
        "--harness-home",
        &home,
        "--data-dir",
        &data,
        "--usage-cache",
        &usage,
        "--remote-interval",
        "0",
    ]);
    let started = [
        ("HARNESS_PROJECTS_DIR", folder.display().to_string()),
        (
            "HARNESS_INSTANCE_DIR",
            folder.join("web").display().to_string(),
        ),
    ];
    // As documented, its state is the project's; with the environment's HARNESS_STATE elsewhere,
    // the instance directory still names its own project.
    let mut elsewhere = started.to_vec();
    elsewhere.push(("HARNESS_STATE", harness.state.display().to_string()));
    for (variables, state) in [
        (started.to_vec(), folder.join("web/state")),
        (elsewhere, harness.state.clone()),
    ] {
        std::fs::write(&harness.calls_log, "").ok();
        let mut config = App::new(&arguments, &environment(&variables))
            .expect("config reads")
            .config;
        assert_eq!(real(&config.state_dir()), real(&state));
        config.crontab_command = vec![harness.home.join("bin/crontab").display().to_string()];
        let collector = harness.collector_with(config, pinned());
        collector.refresh_github_in_place();
        let snapshot = collector.snapshot();

        let summary: Vec<(String, String, bool)> = snapshot["queue"]["projects"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|project| {
                (
                    project["project"].as_str().unwrap_or_default().to_owned(),
                    project["repo"].as_str().unwrap_or_default().to_owned(),
                    project["own"] == true,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("api".to_owned(), "example/api".to_owned(), false),
                ("web".to_owned(), "example/repo".to_owned(), true),
            ]
        );
        let panel: Vec<(Value, Value)> = snapshot["projects"]["projects"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|project| (project["name"].clone(), project["own"].clone()))
            .collect();
        assert_eq!(
            panel,
            [(json!("api"), json!(false)), (json!("web"), json!(true))]
        );
        for key in ["pulls", "landings"] {
            let mut items: Vec<(i64, String)> = snapshot[key]
                .as_array()
                .into_iter()
                .flatten()
                .map(|item| {
                    (
                        item["number"].as_i64().unwrap_or_default(),
                        item["project"].as_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect();
            assert!(items.iter().any(|(_, project)| project == "web"), "{key}");
            assert!(items.iter().any(|(_, project)| project == "api"), "{key}");
            let listed = items.len();
            items.sort();
            items.dedup();
            assert_eq!(items.len(), listed, "{key} lists an item twice");
        }
        let own_pull_reads = harness
            .calls()
            .iter()
            .filter(|call| call.contains("pullRequests(") && call.contains("\"name=repo\""))
            .count();
        assert_eq!(own_pull_reads, 1);
        let rendered = page(&snapshot);
        assert!(rendered.contains(r#"<span class="sub">2 projects</span>"#));
    }
}

#[test]
fn of_two_projects_sharing_a_state_the_own_is_the_instance_directorys() {
    let harness = FixtureHarness::new();
    let folder = harness.home.join("projects");
    // api sorts first, so a state match alone would take it for the own.
    for (name, repo) in [("api", "example/api"), ("web", "example/repo")] {
        std::fs::create_dir_all(folder.join(name)).ok();
        std::fs::write(
            folder.join(name).join("harness.env"),
            format!(
                "HARNESS_STATE={}\nGH_REPO={repo}\n",
                harness.state.display()
            ),
        )
        .ok();
    }
    std::fs::write(folder.join("host.env"), "").ok();
    let home = harness.home.display().to_string();
    let usage = harness.home.join("usage-cache.json").display().to_string();
    let mut config = App::new(
        &args(&["--harness-home", &home, "--usage-cache", &usage]),
        &environment(&[
            ("HARNESS_PROJECTS_DIR", folder.display().to_string()),
            (
                "HARNESS_INSTANCE_DIR",
                folder.join("web").display().to_string(),
            ),
        ]),
    )
    .expect("config reads")
    .config;
    config.crontab_command = vec![harness.home.join("bin/crontab").display().to_string()];
    let collector = harness.collector_with(config, pinned());
    collector.refresh_github_in_place();
    let snapshot = collector.snapshot();
    let listed = |key: &str, name: &str| -> Vec<(Value, Value)> {
        snapshot[key]["projects"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|project| (project[name].clone(), project["own"].clone()))
            .collect()
    };
    let expected = [(json!("api"), json!(false)), (json!("web"), json!(true))];
    assert_eq!(listed("queue", "project"), expected);
    assert_eq!(listed("projects", "name"), expected);
    assert_eq!(snapshot["queue"]["projects"][0]["repo"], "example/api");
    let pull_reads = |name: &str| {
        harness
            .calls()
            .iter()
            .filter(|call| call.contains("pullRequests(") && call.contains(name))
            .count()
    };
    assert_eq!(
        (pull_reads("\"name=repo\""), pull_reads("\"name=api\"")),
        (1, 1)
    );
}

#[test]
fn a_projects_folder_reads_every_projects_github_in_turn_and_one_failing_keeps_the_rest() {
    let harness = FixtureHarness::new();
    let folder = harness.home.join("projects");
    for (name, env) in [
        (
            "web",
            format!(
                "HARNESS_STATE={}\nGH_REPO=example/repo\n",
                harness.state.display()
            ),
        ),
        (
            "api",
            "GH_REPO=example/api\nOPERATOR_LABEL=ai:operator\n".to_owned(),
        ),
        ("broken", "GH_REPO=example/broken\n".to_owned()),
    ] {
        std::fs::create_dir_all(folder.join(name).join("state/locks")).ok();
        std::fs::write(folder.join(name).join("harness.env"), env).ok();
    }
    std::fs::write(folder.join("host.env"), "").ok();
    // A live claim in api's own state, on api's #42 only: web's claims never hold api's issues.
    std::fs::write(
        folder.join("api/state/locks/claim.42"),
        format!("42 {} 2026-11-26T01:30:00Z\n", std::process::id()),
    )
    .ok();
    let mut config = harness.config();
    config.projects_dir = Some(folder.display().to_string());
    let collector = harness.collector_with(config, pinned());
    // Its own project every refresh, the others one a refresh in turn: api first, broken next.
    collector.refresh_github_in_place();
    let first = collector.snapshot();
    let first_projects = first["queue"]["projects"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(first_projects[0]["error"], Value::Null);
    assert!(
        first_projects[0]["fetched_at"].is_string(),
        "api is read first"
    );
    assert_eq!(
        first_projects[1]["error"],
        Value::Null,
        "broken waits its turn"
    );
    assert!(
        first_projects[1]["fetched_at"].is_null(),
        "broken waits its turn"
    );
    collector.refresh_github_in_place();
    let snapshot = collector.snapshot();

    assert_eq!(source_error(&snapshot, "github"), Value::Null);
    let projects = snapshot["queue"]["projects"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let summary: Vec<(&str, &str, bool)> = projects
        .iter()
        .map(|project| {
            (
                project["project"].as_str().unwrap_or_default(),
                project["repo"].as_str().unwrap_or_default(),
                project["own"] == true,
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("api", "example/api", false),
            ("broken", "example/broken", false),
            ("web", "example/repo", true),
        ]
    );
    assert_eq!(projects[0]["error"], Value::Null);
    let broken = projects[1]["error"].as_str().unwrap_or_default();
    assert!(broken.contains("Bad credentials"), "{broken}");
    assert!(!broken.contains(FAKE_TOKEN), "{broken}");
    assert_eq!(projects[2]["error"], Value::Null);

    let api = |number: i64| (number, "api".to_owned(), "example/api".to_owned());
    assert!(tagged_numbers(&snapshot, "claimable").contains(&api(41)));
    assert!(tagged_numbers(&snapshot, "operator").contains(&api(2464)));
    // Only Linux's process table tells the claimant is alive.
    if cfg!(target_os = "linux") {
        let claimed = snapshot["queue"]["groups"]["other"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|issue| issue["project"] == "api" && issue["number"] == 42)
            .cloned()
            .unwrap_or_default();
        assert!(
            claimed["reason"]
                .as_str()
                .is_some_and(|reason| reason.starts_with("claimed by live pid")),
            "{claimed}"
        );
    } else {
        assert!(tagged_numbers(&snapshot, "claimable").contains(&api(42)));
    }
    let web_operator: Vec<_> = tagged_numbers(&snapshot, "operator")
        .into_iter()
        .filter(|(_, project, _)| project == "web")
        .collect();
    assert!(!web_operator.is_empty());
    assert!(
        web_operator
            .iter()
            .all(|(_, _, repo)| repo == "example/repo")
    );
    for (group, count) in snapshot["queue"]["counts"]
        .as_object()
        .into_iter()
        .flatten()
    {
        let by_project: u64 = projects
            .iter()
            .filter_map(|project| project["counts"][group].as_u64())
            .sum();
        assert_eq!(count.as_u64(), Some(by_project), "{group}");
    }
    let tags = |key: &str| -> Vec<(i64, String)> {
        snapshot[key]
            .as_array()
            .into_iter()
            .flatten()
            .map(|item| {
                (
                    item["number"].as_i64().unwrap_or_default(),
                    item["project"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect()
    };
    assert!(tags("landings").contains(&(40, "api".to_owned())));
    assert!(tags("landings").contains(&(2499, "web".to_owned())));
    assert!(tags("pulls").contains(&(43, "api".to_owned())));
    assert!(tags("pulls").contains(&(2512, "web".to_owned())));
    let cards = snapshot["flow"]["cards"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(!cards.is_empty());
    assert!(cards.iter().all(|card| card["project"] == "web"));

    let rendered = page(&snapshot);
    for text in [
        r#"<tr data-project="api"><td title="feat: page the search results"><span class="sub">api</span> "#,
        r#"<tr data-project="web"><td title="#,
        r#"<span class="sub">3 projects</span>"#,
        "docs: name the &lt;api&gt; limits",
        r#"data-key="issue-2464" data-project="web""#,
    ] {
        assert!(rendered.contains(text), "{text}");
    }
    assert!(!rendered.contains("<api>"));

    // api's next read fails: it keeps its last read, with the error, and web's is fresh.
    std::fs::write(harness.home.join("gh-fail-api"), "").ok();
    collector.refresh_github_in_place();
    let snapshot = collector.snapshot();
    assert_eq!(source_error(&snapshot, "github"), Value::Null);
    let api_view = &snapshot["queue"]["projects"][0];
    assert!(
        api_view["error"]
            .as_str()
            .is_some_and(|error| error.contains("Bad credentials"))
    );
    assert!(!api_view["fetched_at"].is_null());
    assert!(tagged_numbers(&snapshot, "claimable").contains(&api(41)));

    // The own project's read failing is the source's failure, and no other project is read that
    // time: each keeps its last read, error and all, until its turn comes with the own read back.
    let api_fetched = api_view["fetched_at"].clone();
    std::fs::remove_file(harness.home.join("gh-fail-api")).ok();
    std::fs::write(harness.home.join("gh-fail-repo"), "").ok();
    collector.refresh_github_in_place();
    let snapshot = collector.snapshot();
    assert!(
        source_error(&snapshot, "github")
            .as_str()
            .is_some_and(|error| error.contains("Bad credentials"))
    );
    assert_eq!(snapshot["queue"]["projects"][0]["fetched_at"], api_fetched);
    assert!(
        snapshot["queue"]["projects"][0]["error"]
            .as_str()
            .is_some_and(|error| error.contains("Bad credentials"))
    );
    assert!(tagged_numbers(&snapshot, "claimable").contains(&api(41)));
    assert!(
        !tagged_numbers(&snapshot, "operator")
            .iter()
            .all(|(_, project, _)| project == "api")
    );
}

#[test]
fn fleet_leases_and_jobs_come_from_their_commands_and_the_job_files_without_their_tokens() {
    let directory = TempDir::new();
    let home = directory.path();
    let leases = json!({"version": 1, "generated_at": 1_795_657_200_u64, "devices": [
        {"name": "dev-a", "ok": true, "error": null,
         "resources": [{"name": "gpu0", "kind": "gpu", "slots": 1, "held": 1, "waiting": 2, "labels": {}, "max_hold_s": 600}],
         "leases": [{"resource": "gpu0", "slot": 0, "expires_at": 1_795_657_290_u64, "holder": "0011223344556677",
                     "project": "web", "issue": 41}]},
        {"name": "dev-b", "ok": false, "error": {"code": "unreachable", "message": "<img src=x>"}, "resources": [], "leases": []}]});
    let jobs = json!({"version": 1, "generated_at": 1_795_657_200_u64, "devices": [
        {"name": "dev-a", "ok": true, "error": null, "jobs": [
            {"job": "j-1-aaaa", "runner": "bench", "phase": "ended", "holder": "0011223344556677", "project": "web",
             "issue": 41, "submitted_at": 1_795_650_000_u64, "started_at": 1_795_650_030_u64, "ended_at": 1_795_650_630_u64,
             "state": {"kind": "failed", "message": "<b>disk</b> full"}, "record": {"wait_s": 30, "run_s": 600, "resource": "gpu0", "slot": 0}},
            {"job": "j-2-bbbb", "runner": "bench", "phase": "queued", "holder": "0011223344556677",
             "submitted_at": 1_795_657_000_u64, "started_at": null, "ended_at": null, "state": null, "record": null}]}]});
    for (name, document) in [("leases.json", &leases), ("jobs.json", &jobs)] {
        std::fs::write(home.join(name), document.to_string()).ok();
    }
    let jobs_dir = home.join("state/jobs");
    std::fs::create_dir_all(&jobs_dir).ok();
    std::fs::write(
        jobs_dir.join("h-1795650000-0123456789abcdef.json"),
        json!({"id": "h-1795650000-0123456789abcdef", "device": "dev-a", "job": "j-1-aaaa",
               "token": "SECRET-holder-token-0123", "runner": "bench", "submitted_at": 1_795_650_000_u64,
               "holder": {"project": "web", "issue": 41}})
        .to_string(),
    )
    .ok();
    std::fs::write(jobs_dir.join("h-1795650000-0123456789abcdef.recorded"), "").ok();
    let collector = bare_collector(home, |config| {
        config.fleet_leases_command = vec![
            "cat".to_owned(),
            home.join("leases.json").display().to_string(),
        ];
        config.fleet_jobs_command = vec![
            "cat".to_owned(),
            home.join("jobs.json").display().to_string(),
        ];
    });
    collector.refresh_fleet_leases_in_place();
    collector.refresh_fleet_jobs_in_place();
    let snapshot = collector.snapshot();
    assert!(!snapshot.to_string().contains("SECRET-holder-token"));
    let lease = &snapshot["fleet_leases"]["devices"][0]["leases"][0];
    assert_eq!(
        (lease["project"].clone(), lease["expires_in_s"].clone()),
        (json!("web"), json!(90))
    );
    assert_eq!(
        snapshot["fleet_leases"]["devices"][1]["error"],
        "unreachable: <img src=x>"
    );
    let rows = snapshot["jobs"]["jobs"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0]["id"], "h-1795650000-0123456789abcdef");
    assert_eq!(rows[0]["here"], true);
    assert_eq!(rows[0]["collected"], true);
    assert_eq!(rows[0]["phase"], "ended");
    assert_eq!(rows[0]["state"], "failed: <b>disk</b> full");
    assert_eq!(
        (rows[0]["wait_s"].clone(), rows[0]["run_s"].clone()),
        (json!(30), json!(600))
    );
    assert_eq!(
        (rows[1]["id"].clone(), rows[1]["here"].clone()),
        (json!("j-2-bbbb"), json!(false))
    );
    assert_eq!(rows[1]["wait_s"], 200, "a queued job has waited until now");
    for name in ["fleet_leases", "fleet_jobs"] {
        assert!(source_error(&snapshot, name).is_null(), "{name}");
    }
    let rendered = page(&snapshot);
    for text in [
        "Fleet leases",
        "web #41",
        "unreachable: &lt;img src=x&gt;",
        "failed: &lt;b&gt;disk&lt;/b&gt; full",
        "href=\"#jobs\"",
    ] {
        assert!(rendered.contains(text), "{text}");
    }
    assert!(!rendered.contains("<img src=x>") && !rendered.contains("<b>disk"));
}

#[test]
fn a_slot_retrying_after_a_failed_attempt_or_running_a_tick_is_no_failed_tick() {
    let directory = TempDir::new();
    let home = directory.path();
    let logs = home.join("state/logs");
    std::fs::create_dir_all(&logs).ok();
    std::fs::write(
        logs.join("tick-20261126T010000Z-slot1.log"),
        "limit hit\n[tick.sh] exit=1 duration=20s agent=claude model=opus\nretry on codex: working...\n",
    )
    .ok();
    std::fs::write(
        logs.join("tick-20261126T010000Z-slot2.log"),
        "[tick.sh] exit=1 duration=20s agent=claude model=opus\n\n",
    )
    .ok();
    let collector = bare_collector(home, |_| {});
    assert_eq!(collector.snapshot()["failed_ticks"][0]["slot"], "2");
    let slots = |live: &[i64]| -> Vec<Value> {
        collector
            .failed_ticks(PINNED_EPOCH, live)
            .iter()
            .map(|tick| tick["slot"].clone())
            .collect()
    };
    assert_eq!(slots(&[]), [json!("2")], "a retry runs on slot 1");
    assert!(slots(&[2]).is_empty(), "slot 2 runs a tick again");
}

#[test]
fn the_queue_offers_a_project_filter_only_over_several_projects() {
    let mut mock: Value = serde_json::from_str(&fixture_text("mock.json")).expect("the mock reads");
    let filter = r#"<nav class="filter" data-keep aria-label="Project" hidden></nav>"#;
    let page = render::render(&mock, 30, "");
    assert!(page.contains(filter));
    assert!(page.contains(r#"data-project="web""#) && page.contains(r#"data-project="api""#));
    mock["queue"]["projects"]
        .as_array_mut()
        .expect("projects")
        .truncate(1);
    assert!(!render::render(&mock, 30, "").contains(filter));
}

#[test]
fn a_snapshot_file_is_served_as_of_now_and_a_broken_one_keeps_the_last_page() {
    let served = serve(FixtureHarness::new());
    let port = served.port;
    let host = format!("127.0.0.1:{port}");
    let query = format!("?t={ACCESS_TOKEN}");
    let directory = TempDir::new();
    let file = directory.path().join("mock.json");
    let mut mock: Value = serde_json::from_str(&fixture_text("mock.json")).expect("the mock reads");
    mock["generated_at"] = json!("2000-01-01T00:00:00Z");
    std::fs::write(&file, mock.to_string()).ok();
    super::publish_file(&served.server, &file).expect("publishes");
    let state: Value =
        serde_json::from_str(&request(port, &format!("/api/state{query}"), Some(&host), &[]).body)
            .expect("state JSON");
    assert_eq!(state["repo"], mock["repo"]);
    assert_eq!(state["pulls"], mock["pulls"]);
    assert_ne!(state["generated_at"], "2000-01-01T00:00:00Z");
    let page = request(port, &format!("/{query}"), Some(&host), &[]).body;
    assert!(page.contains("Pull requests"));

    std::fs::write(&file, "{ not json").ok();
    assert!(super::publish_file(&served.server, &file).is_err());
    let after: Value =
        serde_json::from_str(&request(port, &format!("/api/state{query}"), Some(&host), &[]).body)
            .expect("state JSON");
    assert_eq!(after["pulls"], mock["pulls"]);
}

#[test]
fn compile_lanes_and_cards_outside_the_rotation_are_shown_with_a_note() {
    let harness = FixtureHarness::new();
    // worker-a is a card left out of the harness-only list; lane-b is a compile lane, no card.
    let lease = fixture_text("lease_status.txt").replace(
        "harness ticks: ci@192.0.2.6 ci@worker-a.local only",
        "harness ticks: ci@192.0.2.6 only",
    );
    std::fs::write(harness.home.join("lease_override.txt"), lease).ok();
    std::fs::create_dir_all(harness.state.join("locks")).ok();
    std::fs::write(
        harness.state.join("locks/cpu-lanes"),
        "ci@lane-b.local\n\n# a comment\n",
    )
    .ok();

    let collector = harness.collector();
    let snapshot = collector.snapshot();
    let notes: HashMap<String, String> = snapshot["machines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|machine| machine["kind"] == "remote")
        .map(|machine| {
            (
                machine["name"].as_str().unwrap_or_default().to_owned(),
                machine["card_note"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    assert_eq!(notes["ci@192.0.2.6"], "");
    assert_eq!(
        notes["ci@worker-a.local"],
        "outside harness rotation (reserved or not yet in use)"
    );
    assert_eq!(notes["ci@lane-b.local"], "compile lane: no kit runs");
    assert_eq!(notes.len(), 3, "{notes:?}");
    let lane = snapshot["machines"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|machine| machine["name"] == "ci@lane-b.local")
        .cloned()
        .unwrap_or_default();
    assert!(
        lane["signals"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|signal| !signal["text"].as_str().unwrap_or_default().contains("idle")),
        "{lane}"
    );
    let rendered = page(&snapshot);
    assert!(rendered.contains("compile lane: no kit runs"));
    assert!(rendered.contains("outside harness rotation (reserved or not yet in use)"));
}

#[test]
fn a_lane_the_flow_diagram_draws_carries_its_note() {
    let harness = FixtureHarness::new();
    std::fs::create_dir_all(harness.state.join("locks")).ok();
    std::fs::write(harness.state.join("locks/cpu-lanes"), "ci@lane-b.local\n").ok();
    let snapshot = harness.collector().snapshot();
    let lane = snapshot["flow"]["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|device| device["key"] == "ci@lane-b.local")
        .cloned()
        .unwrap_or_default();
    assert_eq!(lane["note"], "compile lane: no kit runs", "{lane}");
    assert_eq!(lane["idle_with_queue"], false);
}
