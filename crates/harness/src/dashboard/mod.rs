//! `harness dashboard`: serves the harness status dashboard on 127.0.0.1: machines, live ticks,
//! the issue queue, landings and health signals, plus the instance's resource slots, run queues,
//! build lanes and fleet's devices and agent sessions when it configures them, as an
//! auto-refreshing page (`/`) and as JSON (`/api/state`).
//!
//! The config file is `$HARNESS_ENV`, else `$HARNESS_INSTANCE_DIR/harness.env` (default `<harness
//! home>/instance`). From it the dashboard reads only the keys [`wanted_key`] names; `GH_TOKEN` reaches `gh` through
//! its environment and is never shown. A panel whose key is unset is left off the page.
//! `HARNESS_STATE`, `USAGE_CACHE` and `WORKTREE_ROOT` in the environment win over the file's. An empty
//! `GH_REPO` is derived from `TARGET_REPO`'s origin by lib/instance.sh, as the scripts derive it.
//! Otherwise the file is never evaluated: a command key may name `$HARNESS_HOME`,
//! `$HARNESS_INSTANCE_DIR` and `$HARNESS_BIN`, a path key `$HOME` too, and no other `$` text is
//! expanded. bin/dashboard.sh starts this detached.

mod buildlocks;
mod collector;
pub(crate) mod command;
pub(crate) mod files;
mod fleet;
mod flow;
mod flowtrack;
mod github;
mod models;
mod panels;
mod parsers;
mod procs;
mod queue;
pub(crate) mod redact;
mod render;
mod runqueue;
mod server;
mod shlex;
mod snapshot;
#[cfg(test)]
pub(crate) mod testkit;
// The dashboard's tests run its commands through sh.
#[cfg(all(test, unix))]
mod tests;
pub(crate) mod text;
mod views;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

pub use crate::config::env_path;
use crate::config::{self, derived_repo, expand_user, harness_bin, instance_dir};
use collector::{Collector, Config, wall_clock};
use github::GitHubClient;
use queue::QueueLabels;
use server::Server;

/// harness.env's label keys and the label each sets.
const LABEL_KEYS: [(&str, &str); 8] = [
    ("ISSUE_LABEL", "queue"),
    ("WIP_LABEL", "wip"),
    ("SIGNOFF_LABEL", "signoff"),
    ("OPERATOR_LABEL", "operator"),
    ("READY_LABEL", "ready"),
    ("LANE_LABEL", "lane"),
    ("FIRST_LABEL", "first"),
    ("LOW_LABEL", "low"),
];

/// The keys read from harness.env besides [`USAGE_KEYS`] and [`USAGE_PREFIXES`].
pub const ENV_KEYS: [&str; 33] = [
    "GH_TOKEN",
    "GH_REPO",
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
    "ISSUE_LABEL",
    "WIP_LABEL",
    "SIGNOFF_LABEL",
    "OPERATOR_LABEL",
    "READY_LABEL",
    "LANE_LABEL",
    "FIRST_LABEL",
    "LOW_LABEL",
    "NET_CHECK",
];

/// The model list and pool keys the usage windows are weighed with, as `harness usage` reads them.
pub const USAGE_KEYS: [&str; 5] = [
    "TICK_MODELS",
    "TICK_AGENT",
    "MAX_SLOTS",
    "TICK_WIDTH",
    "MODEL_COOLDOWN_S",
];
/// Every key with one of these prefixes is a usage, agent, seat or supervisor setting.
pub const USAGE_PREFIXES: [&str; 4] = ["USAGE_", "AGENT_", "SEAT_", "SUPERVISOR"];

/// True for a key the dashboard reads from harness.env.
pub fn wanted_key(key: &str) -> bool {
    ENV_KEYS.contains(&key)
        || USAGE_KEYS.contains(&key)
        || USAGE_PREFIXES.iter().any(|prefix| key.starts_with(prefix))
}

const URL_FILE_NAME: &str = "dashboard.url";

/// A repeated option takes its last value: bin/dashboard.sh passes its own `--port` before the
/// caller's options.
#[derive(clap::Args, Debug, Clone)]
#[command(args_override_self = true)]
pub struct Args {
    /// Harness checkout to read (default: `$HARNESS_HOME`, else this binary's checkout).
    #[arg(long)]
    harness_home: Option<PathBuf>,
    /// Port on 127.0.0.1; 0 picks a free one (default: `$DASHBOARD_PORT`, else 8787).
    #[arg(long)]
    port: Option<u16>,
    /// The dashboard's own history and cache (default: `$DASHBOARD_DATA_DIR`, else <state>/dashboard).
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// owner/name; default `GH_REPO` from harness.env.
    #[arg(long)]
    repo: Option<String>,
    /// The label the queue count counts (default: `ISSUE_LABEL` from harness.env, else ai).
    #[arg(long)]
    queue_label: Option<String>,
    /// Label of every issue the queue panels list.
    #[arg(long, default_value = "ai")]
    all_label: String,
    /// Claude's usage cache (default: `$USAGE_CACHE`, else `USAGE_CACHE` from harness.env, else ~/.claude/usage-cache.json).
    #[arg(long)]
    usage_cache: Option<PathBuf>,
    /// gh executable.
    #[arg(long, default_value = "gh")]
    gh: String,
    /// Snapshot and page refresh interval, seconds.
    #[arg(long, default_value_t = 30)]
    refresh: u64,
    /// Sparkline window, hours.
    #[arg(long, default_value_t = 6.0)]
    history_hours: f64,
    /// How often to read GitHub, seconds.
    #[arg(long, default_value_t = 60.0)]
    github_interval: f64,
    /// How often to sample this host, seconds.
    #[arg(long, default_value_t = 30.0)]
    local_interval: f64,
    /// Read-only ssh probe of each remote host, seconds; 0 turns it off.
    #[arg(long, default_value_t = 120.0)]
    remote_interval: f64,
    /// How often to run `QUEUE_DEPTH_CMD`, else `harness claimable`, seconds; 0 turns it off.
    #[arg(long, default_value_t = 300.0)]
    claimable_interval: f64,
    /// How often to run `FLEET_STATUS_CMD`, when it is set, seconds.
    #[arg(long, default_value_t = 30.0)]
    fleet_interval: f64,
    /// How often to run `FLEET_RECORDS_CMD`, when it is set, seconds.
    #[arg(long, default_value_t = 300.0)]
    records_interval: f64,
    /// How long a closed issue stays as done, hours.
    #[arg(long, default_value_t = 6.0)]
    done_hours: f64,
    /// Print one JSON snapshot and exit.
    #[arg(long)]
    once: bool,
    /// Print the data directory this start would use and exit.
    #[arg(long)]
    print_data_dir: bool,
    /// Serve the snapshot in this JSON file, read again on every refresh, in place of collecting
    /// one: a fixed page to work on the dashboard's look against.
    #[arg(long, value_name = "FILE")]
    snapshot: Option<PathBuf>,
}

/// The process environment, a variable that is unset or empty reading as none, as the scripts'
/// `${NAME:-…}` reads it. The config is built from such a lookup, so it can be built from another.
pub use crate::config::{Lookup, env_nonempty};

/// A path made absolute, symlinks resolved as far as it exists.
fn resolve(path: &Path) -> PathBuf {
    if let Ok(resolved) = path.canonicalize() {
        return resolved;
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    match (absolute.parent(), absolute.file_name()) {
        (Some(parent), Some(name)) if parent != absolute => resolve(parent).join(name),
        _ => absolute,
    }
}

/// `<user@host>=<name> ...`, each remote host's name in `BUILD_LOCK_REMOTE`; a word without `=` is
/// left out.
fn parse_build_lock_names(text: &str) -> Vec<(String, String)> {
    text.split_whitespace()
        .filter_map(|word| word.split_once('='))
        .filter(|(host, name)| !host.is_empty() && !name.is_empty())
        .map(|(host, name)| (host.to_owned(), name.to_owned()))
        .collect()
}

/// The labels harness.env's label keys set, the defaults for the rest.
fn labels_of(values: &HashMap<String, String>, all_issues: &str) -> QueueLabels {
    let mut labels = QueueLabels {
        all_issues: all_issues.to_owned(),
        ..QueueLabels::default()
    };
    for (key, field) in LABEL_KEYS {
        let Some(label) = values.get(key).filter(|label| !label.is_empty()) else {
            continue;
        };
        let slot = match field {
            "queue" => &mut labels.queue,
            "wip" => &mut labels.wip,
            "signoff" => &mut labels.signoff,
            "operator" => &mut labels.operator,
            "ready" => &mut labels.ready,
            "lane" => &mut labels.lane,
            "first" => &mut labels.first,
            _ => &mut labels.low,
        };
        label.clone_into(slot);
    }
    labels
}

/// A project's repository and labels, read from its harness.env as its own dashboard reads them,
/// with the environment it gets in the projects folder `dir`: `GH_REPO`, else derived from
/// `TARGET_REPO`; empty when neither names one.
fn project_source(
    harness_home: &Path,
    dir: &Path,
    project: &crate::host::Project,
    all_issues: &str,
    lookup: Lookup<'_>,
) -> (String, QueueLabels) {
    let (instance, folder) = (project.dir.display().to_string(), dir.display().to_string());
    let environment = |key: &str| match key {
        "HARNESS_INSTANCE_DIR" => Some(instance.clone()),
        "HARNESS_PROJECTS_DIR" => Some(folder.clone()),
        "HOME" => lookup("HOME"),
        _ => None,
    };
    let values = config::read_keys(&env_path(harness_home, &environment), |key| {
        LABEL_KEYS.iter().any(|(name, _)| *name == key)
    });
    (
        derived_repo(harness_home, &environment),
        labels_of(&values, all_issues),
    )
}

/// The options and the harness.env keys, read into the collector's config and the GitHub token.
pub struct App {
    pub config: Config,
    pub github_token: String,
}

impl App {
    /// Every value no response may carry: harness.env's GitHub token and the environment's.
    pub fn secret_values(&self) -> Vec<String> {
        std::iter::once(self.github_token.clone())
            .chain(github::environment_secrets())
            .filter(|secret| !secret.is_empty())
            .collect()
    }

    pub fn new(args: &Args, lookup: Lookup<'_>) -> Result<Self, String> {
        crate::host::refuse_folder_as_instance(lookup)?;
        let harness_home = args
            .harness_home
            .clone()
            .or_else(|| lookup("HARNESS_HOME").map(PathBuf::from))
            .or_else(crate::home::harness_home)
            .ok_or("no harness home: pass --harness-home or set HARNESS_HOME")?;
        let harness_home = resolve(&harness_home);
        let instance = instance_dir(&harness_home, lookup);
        let values: HashMap<String, String> =
            config::read_keys(&env_path(&harness_home, lookup), wanted_key);
        let value = |key: &str| values.get(key).map_or("", String::as_str);
        let mut command_placeholders = vec![
            ("HARNESS_HOME", harness_home.display().to_string()),
            ("HARNESS_INSTANCE_DIR", instance.display().to_string()),
        ];
        let mut bin_placeholders = command_placeholders.clone();
        bin_placeholders.push(("HOME", lookup("HOME").unwrap_or_default()));
        let bin_text = config::expand(value("HARNESS_BIN"), &bin_placeholders);
        let bin_from_file = if bin_text.is_empty() {
            bin_text
        } else {
            expand_user(&bin_text, lookup).display().to_string()
        };
        let bin = harness_bin(&harness_home, Some(&bin_from_file), lookup);
        let fleet_base = command_placeholders.clone();
        command_placeholders.push(("HARNESS_BIN", bin.clone()));
        let mut path_placeholders = command_placeholders.clone();
        path_placeholders.push(("HOME", lookup("HOME").unwrap_or_default()));
        let path_setting = |key: &str| {
            lookup(key).unwrap_or_else(|| config::expand(value(key), &path_placeholders))
        };
        let command_setting = |key: &str| -> Result<Vec<String>, String> {
            let words = shlex::split(value(key))
                .map_err(|error| format!("{key} does not parse: {error}"))?;
            Ok(words
                .iter()
                .map(|word| config::expand(word, &command_placeholders))
                .collect())
        };
        let state_setting = path_setting("HARNESS_STATE");
        // Where its ticks keep theirs: in a projects folder, the project's own `state/`.
        let state_as_named = if state_setting.is_empty() {
            config::default_state(
                args.harness_home.as_deref().unwrap_or(&harness_home),
                lookup,
            )
        } else {
            expand_user(&state_setting, lookup)
        };
        let harness_state = resolve(&state_as_named);
        // The model list and usage keys, expanded as a path key is, for `harness usage`'s reading.
        let mut usage_settings: Vec<(String, String)> = values
            .iter()
            .filter(|(key, _)| {
                USAGE_KEYS.contains(&key.as_str())
                    || key == &"LANE_MODEL"
                    || USAGE_PREFIXES.iter().any(|prefix| key.starts_with(prefix))
            })
            .filter(|(key, _)| key.as_str() != "USAGE_CACHE")
            .map(|(key, raw)| (key.clone(), config::expand(raw, &path_placeholders)))
            .collect();
        usage_settings.sort();
        let github_token = value("GH_TOKEN").to_owned();
        let repo = args
            .repo
            .clone()
            .filter(|repo| !repo.is_empty())
            .or_else(|| Some(value("GH_REPO").to_owned()).filter(|repo| !repo.is_empty()))
            .or_else(|| lookup("GH_REPO"))
            .or_else(|| Some(derived_repo(&harness_home, lookup)).filter(|repo| !repo.is_empty()));
        let usage_cache = args.usage_cache.clone().unwrap_or_else(|| {
            let setting = path_setting("USAGE_CACHE");
            expand_user(
                if setting.is_empty() {
                    "~/.claude/usage-cache.json"
                } else {
                    &setting
                },
                lookup,
            )
        });
        // What a tick's fleet finds in its environment, so FLEET_STATUS_CMD reads the same fleet.toml.
        let mut fleet_environment: Vec<(String, String)> = fleet_base
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect();
        let fleet_config = path_setting("FLEET_CONFIG");
        if !fleet_config.is_empty() {
            fleet_environment.push(("FLEET_CONFIG".to_owned(), fleet_config));
        }
        let mut labels = labels_of(&values, &args.all_label);
        if let Some(queue_label) = args.queue_label.clone().filter(|label| !label.is_empty()) {
            labels.queue = queue_label;
        }
        let data_dir = args
            .data_dir
            .clone()
            .or_else(|| lookup("DASHBOARD_DATA_DIR").map(PathBuf::from))
            .map_or_else(|| harness_state.join("dashboard"), |dir| resolve(&dir));
        let mut config = Config::new(harness_home, data_dir);
        config.harness_state = Some(harness_state);
        config.instance_dir = resolve(&instance);
        config.projects_dir = lookup("HARNESS_PROJECTS_DIR");
        if let Some((_, seconds)) = usage_settings
            .iter()
            .find(|(key, _)| key == "MODEL_COOLDOWN_S")
        {
            config.model_cooldown_s = seconds
                .trim()
                .parse()
                .map_err(|_| format!("MODEL_COOLDOWN_S: '{seconds}' is not a number"))?;
        }
        config.usage_settings = usage_settings;
        config.repo = repo;
        config.net_command = vec![bin.clone(), "net".to_owned()];
        if !value("NET_CHECK").is_empty() {
            config.net_environment = vec![("NET_CHECK".to_owned(), value("NET_CHECK").to_owned())];
        }
        config.harness_bin = bin;
        config.title = if value("DASHBOARD_TITLE").is_empty() {
            "Harness status".to_owned()
        } else {
            value("DASHBOARD_TITLE").to_owned()
        };
        value("LANE_MODEL").clone_into(&mut config.lane_model);
        config.labels = labels;
        config.usage_cache = usage_cache;
        config.history_hours = args.history_hours;
        config.github_interval_s = args.github_interval;
        config.local_interval_s = args.local_interval;
        config.remote_interval_s = args.remote_interval;
        config.claimable_interval_s = args.claimable_interval;
        config.fleet_interval_s = args.fleet_interval;
        config.records_interval_s = args.records_interval;
        config.resource_status_command = command_setting("RESOURCE_STATUS_CMD")?;
        config.device_probe_command = command_setting("DEVICE_PROBE_CMD")?;
        config.queue_depth_command = command_setting("QUEUE_DEPTH_CMD")?;
        config.fleet_status_command = command_setting("FLEET_STATUS_CMD")?;
        config.fleet_records_command = command_setting("FLEET_RECORDS_CMD")?;
        config.fleet_leases_command = command_setting("FLEET_LEASES_CMD")?;
        config.fleet_jobs_command = command_setting("FLEET_JOBS_CMD")?;
        config.fleet_environment = fleet_environment;
        config.worktree_root = path_setting("WORKTREE_ROOT");
        value("RUN_QUEUE_GLOB").clone_into(&mut config.run_queue_glob);
        config.run_queue_log = if value("RUN_QUEUE_LOG").is_empty() {
            "queue.log".to_owned()
        } else {
            value("RUN_QUEUE_LOG").to_owned()
        };
        value("RUN_QUEUE_HOLDER").clone_into(&mut config.run_queue_holder);
        config.run_queue_stop_words = value("RUN_QUEUE_STOP_WORDS")
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        config.build_lock_dir = PathBuf::from(if value("BUILD_LOCK_DIR").is_empty() {
            "/tmp"
        } else {
            value("BUILD_LOCK_DIR")
        });
        value("BUILD_LOCK_LOCAL").clone_into(&mut config.build_lock_local);
        value("BUILD_LOCK_REMOTE").clone_into(&mut config.build_lock_remote);
        config.build_lock_names = parse_build_lock_names(value("BUILD_LOCK_NAMES"));
        config.done_window_s = args.done_hours * 3600.0;
        Ok(Self {
            config,
            github_token,
        })
    }

    pub fn collector(&self, gh: &str) -> Result<Collector, String> {
        let github = match &self.config.repo {
            Some(repo) => Some(GitHubClient::new(repo, Some(&self.github_token), gh)?),
            None => None,
        };
        Ok(Collector::new(
            self.config.clone(),
            github,
            Box::new(wall_clock),
        ))
    }
}

/// Runs the dashboard: prints the data directory, one snapshot, or serves until SIGINT or SIGTERM.
pub fn run(args: &Args) -> ExitCode {
    match run_app(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("harness dashboard: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run_app(args: &Args) -> Result<(), String> {
    let app = App::new(args, &env_nonempty)?;
    if args.print_data_dir {
        println!("{}", app.config.data_dir.display());
        return Ok(());
    }
    let collector = app.collector(&args.gh)?;
    if args.once {
        files::prepare_private_dir(&collector.config.data_dir)?;
        collector.refresh_local_sample_in_place();
        if collector.config.remote_interval_s > 0.0 {
            collector.refresh_remote_probes_in_place();
        }
        collector.refresh_github_in_place();
        if collector.config.claimable_interval_s > 0.0 {
            collector.refresh_claimable_in_place();
        }
        if !collector.config.fleet_status_command.is_empty() {
            collector.refresh_fleet_in_place();
        }
        if !collector.config.fleet_records_command.is_empty() {
            collector.refresh_records_in_place();
        }
        if !collector.config.fleet_leases_command.is_empty() {
            collector.refresh_fleet_leases_in_place();
        }
        if !collector.config.fleet_jobs_command.is_empty() {
            collector.refresh_fleet_jobs_in_place();
        }
        if collector.usage_setting("AGENT_ACCOUNTS_DIR").is_some() {
            collector.refresh_accounts_in_place();
        }
        let mut body = pretty(&collector.snapshot());
        for secret in app.secret_values() {
            body = body.replace(&secret, "[redacted]");
        }
        println!("{body}");
        return Ok(());
    }
    let port = match args.port {
        Some(port) => port,
        None => env_nonempty("DASHBOARD_PORT").map_or(Ok(8787), |port| {
            port.parse()
                .map_err(|_| format!("DASHBOARD_PORT {port:?} is not a port"))
        })?,
    };
    serve(
        Arc::new(collector),
        port,
        args.refresh,
        &app.secret_values(),
        args.snapshot.as_deref(),
    )
}

/// Publishes the snapshot a file holds, as of now.
fn publish_file(server: &Server, path: &Path) -> Result<(), String> {
    let text =
        std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut snapshot: serde_json::Value =
        serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |since| since.as_secs_f64());
    snapshot["generated_at"] = serde_json::Value::from(text::iso(now));
    snapshot["generated_epoch"] = serde_json::Value::from(now);
    server.publish_snapshot(snapshot);
    Ok(())
}

/// A listener on 127.0.0.1 only: the dashboard is never reachable from another host.
pub fn bind_loopback(port: u16) -> std::io::Result<std::net::TcpListener> {
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// The snapshot as `--once` prints it: one space an indent level.
fn pretty(value: &serde_json::Value) -> String {
    use serde::Serialize as _;
    let mut output = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(
        &mut output,
        serde_json::ser::PrettyFormatter::with_indent(b" "),
    );
    if value.serialize(&mut serializer).is_err() {
        return value.to_string();
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn serve(
    collector: Arc<Collector>,
    port: u16,
    refresh_s: u64,
    secret_values: &[String],
    snapshot: Option<&Path>,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async move {
        let listener = bind_loopback(port)
            .and_then(tokio::net::TcpListener::from_std)
            .map_err(|error| format!("cannot listen on 127.0.0.1:{port}: {error}"))?;
        let bound = listener
            .local_addr()
            .map_err(|error| error.to_string())?
            .port();
        let token = server::new_access_token()
            .map_err(|error| format!("no random access token: {error}"))?;
        let server = Arc::new(Server::new(
            Arc::clone(&collector),
            refresh_s,
            secret_values,
            token,
            bound,
        ));
        let publisher = Arc::clone(&server);
        #[allow(clippy::cast_precision_loss)]
        let interval = server.refresh_s as f64;
        match snapshot {
            Some(path) => {
                publish_file(&publisher, path)?;
                let path = path.to_owned();
                // An edit to the file shows on the next refresh; one that does not read keeps the
                // last page and says why.
                std::thread::spawn(move || {
                    loop {
                        std::thread::sleep(std::time::Duration::from_secs(publisher.refresh_s));
                        if let Err(error) = publish_file(&publisher, &path) {
                            eprintln!("harness dashboard: {error}");
                        }
                    }
                });
            }
            None => collector.start(
                Some(Box::new(move || publisher.publish_in_place())),
                interval,
            )?,
        }
        let url_path = collector.config.data_dir.join(URL_FILE_NAME);
        files::write_private(&url_path, &format!("{}\n", server.url()))
            .map_err(|error| format!("{}: {error}", url_path.display()))?;
        let config = &collector.config;
        eprintln!(
            "harness dashboard on {} (home {}, data {}, repo {}, queue label {})",
            server.url().replace(&server.access_token, "[token]"),
            config.harness_home.display(),
            config.data_dir.display(),
            config.repo.as_deref().unwrap_or("unset"),
            config.labels.queue
        );
        let shutdown = async {
            #[cfg(unix)]
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            #[cfg(not(unix))]
            let mut terminate: Option<tokio::signal::windows::CtrlBreak> =
                tokio::signal::windows::ctrl_break().ok();
            let terminated = async {
                match terminate.as_mut() {
                    Some(signal) => {
                        signal.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                () = terminated => {}
            }
        };
        Arc::clone(&server).serve(listener, shutdown).await;
        collector.stop();
        std::fs::remove_file(&url_path).ok();
        Ok(())
    })
}

/// What `harness health` builds on: one snapshot taken as `--once` takes it, without the remote
/// probes, fleet and the queue count; the open PRs whose checks fail; and the values no output may
/// carry.
pub struct Local {
    pub snapshot: serde_json::Value,
    pub failing_pulls: Result<Vec<serde_json::Value>, String>,
    pub secrets: Vec<String>,
}

pub fn local_snapshot(lookup: Lookup<'_>) -> Result<Local, String> {
    use clap::{Args as _, FromArgMatches as _};
    let matches = Args::augment_args(clap::Command::new("dashboard"))
        .try_get_matches_from(["dashboard"])
        .map_err(|error| error.to_string())?;
    let args = Args::from_arg_matches(&matches).map_err(|error| error.to_string())?;
    let app = App::new(&args, lookup)?;
    let collector = app.collector(&args.gh)?;
    files::prepare_private_dir(&collector.config.data_dir)?;
    collector.refresh_local_sample_in_place();
    collector.refresh_github_in_place();
    let failing_pulls = match &collector.github {
        Some(github) => github
            .fetch_failing_pulls()
            .map_err(|error| error.0.clone()),
        None => Err("no repository".to_owned()),
    };
    Ok(Local {
        snapshot: collector.snapshot(),
        failing_pulls,
        secrets: app.secret_values(),
    })
}
