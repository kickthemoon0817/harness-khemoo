//! `harness host`: one launcher for every project of a host, and the seats they share.
//!
//! `HARNESS_PROJECTS_DIR` names a folder of projects: each subdirectory holding a harness.env is an
//! instance of its own, with its own state (`<project>/state` unless its harness.env names one).
//! The folder's `host.env` holds what belongs to the host rather than to any project: each
//! project's weight, the host's pause and each seat's cap and share. It is read through the one
//! loader (`crate::config`), never sourced, and never from a project's harness.env or the
//! environment, so neither a project nor anything that sets the caller's environment can weigh
//! itself up. The folder's `state/` is the host's own state: its launcher's lock and log.
//!
//! The seats' counts are never stored: every project's slot files are scanned each time, so a
//! count is never stale and a missed firing costs nothing. With `HARNESS_PROJECTS_DIR` unset, the
//! instance is the host: the seat keys come from its harness.env and only its own state counts.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use crate::config::{Config, Lookup, read_keys};

/// The host's config file, in the projects folder.
pub const HOST_FILE: &str = "host.env";
/// The host's own state, in the projects folder; no project may take its name.
pub const HOST_STATE: &str = "state";
/// How long a reading of a seat shared across hosts stays fresh unless `USAGE_SHARED_MAX_AGE`
/// says otherwise: another host's ticks move it unseen.
const SHARED_MAX_AGE_S: u64 = 600;
/// A projects folder holds a handful; more is a mistake, not a host.
const MAX_PROJECTS: usize = 256;
/// What `split` reads of its plans.
const PLANS_LIMIT: u64 = 1 << 20;

/// `HARNESS_PROJECTS_DIR`, when this host serves a folder of projects. A relative one is refused:
/// read from another directory it would name another folder, whose projects' ticks the seats
/// would then not count.
pub fn projects_dir(env: Lookup) -> Result<Option<PathBuf>, String> {
    match env("HARNESS_PROJECTS_DIR").map(PathBuf::from) {
        Some(dir) if dir.is_relative() => Err(format!(
            "HARNESS_PROJECTS_DIR '{}' is not an absolute path",
            dir.display()
        )),
        dir => Ok(dir),
    }
}

/// Refuses `HARNESS_INSTANCE_DIR` naming the projects folder itself: an instance keeps its state
/// in its own `state/`, which in the folder is the host's.
pub fn refuse_folder_as_instance(env: Lookup) -> Result<(), String> {
    let (Some(dir), Some(instance)) = (env("HARNESS_PROJECTS_DIR"), env("HARNESS_INSTANCE_DIR"))
    else {
        return Ok(());
    };
    if same_dir(Path::new(&dir), Path::new(&instance)) {
        return Err(format!(
            "HARNESS_INSTANCE_DIR names the projects folder {dir} itself, whose state/ is the \
             host's: name one project's folder, such as {}",
            Path::new(&dir).join("<project>").display()
        ));
    }
    Ok(())
}

/// True when `a` and `b` name one directory: their canonical paths are equal, or their absolute
/// paths are once `.` and `..` are resolved and a trailing separator dropped. The second catches
/// what canonicalizing misses on Windows, where it may fail or give one of the two a `\\?\`
/// prefix; there names are compared without case, as its file systems compare them.
fn same_dir(a: &Path, b: &Path) -> bool {
    let lexical = |path: &Path| {
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let mut resolved = PathBuf::new();
        for component in absolute.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    resolved.pop();
                }
                other => resolved.push(other),
            }
        }
        let text = resolved.to_string_lossy().into_owned();
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text
        }
    };
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
        || lexical(a) == lexical(b)
}

/// A host setting: from host.env when this host serves a projects folder, else the instance's
/// own (the caller's environment, as its harness.env fills it).
pub fn setting(env: Lookup, key: &str) -> Result<Option<String>, String> {
    Ok(match projects_dir(env)? {
        Some(dir) => read_keys(&dir.join(HOST_FILE), |name| name == key)
            .remove(key)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
        None => env(key),
    })
}

/// A project name: 1 to 32 of a-z, 0-9, `_` and `-`, starting with a letter or a digit.
pub fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=32).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_' || *byte == b'-'
        })
        && name != HOST_STATE
}

/// A name as a setting's name carries it: `-` cannot appear there, so it reads `_`.
pub fn key_name(name: &str) -> String {
    name.replace('-', "_")
}

/// One project of the folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Project {
    pub name: String,
    pub dir: PathBuf,
    pub state: PathBuf,
}

/// A projects folder's projects, and those refused because their names read as one key.
#[derive(Debug, Default)]
pub struct Folder {
    pub projects: Vec<Project>,
    /// `web-app` and `web_app` both weigh by `PROJECT_WEIGHT_web_app`: neither is served, though
    /// their ticks still count toward the seats.
    pub refused: Vec<Project>,
}

/// The projects of `dir`, by name: each subdirectory with a valid name that holds a harness.env.
/// A project's state is what its harness.env names, else its own `state/`.
pub fn projects(dir: &Path, home: &Path, env: Lookup) -> Folder {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Folder::default();
    };
    let user_home = env("HOME");
    let mut found: Vec<Project> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            let path = entry.path();
            (valid_name(&name) && path.is_dir() && path.join("harness.env").is_file())
                .then_some((name, path))
        })
        .take(MAX_PROJECTS)
        .map(|(name, path)| {
            let instance = path.display().to_string();
            let folder = dir.display().to_string();
            let user_home = user_home.clone();
            let lookup = move |key: &str| match key {
                "HARNESS_INSTANCE_DIR" => Some(instance.clone()),
                "HARNESS_PROJECTS_DIR" => Some(folder.clone()),
                "HOME" => user_home.clone(),
                _ => None,
            };
            let state = Config::load_in(home, lookup, |key| key == "HARNESS_STATE").state();
            Project {
                name,
                dir: path,
                state,
            }
        })
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    let keys: Vec<String> = found.iter().map(|p| key_name(&p.name)).collect();
    let (refused, projects) = found.into_iter().partition(|project: &Project| {
        let key = key_name(&project.name);
        keys.iter().filter(|other| **other == key).count() > 1
    });
    Folder { projects, refused }
}

/// `HARNESS_HOME`, else this binary's checkout.
fn home_of(env: Lookup) -> Option<PathBuf> {
    env("HARNESS_HOME")
        .map(PathBuf::from)
        .or_else(crate::home::harness_home)
}

/// The state directories whose ticks count toward this host's seats: every project's, `own` among
/// them, or `own` alone without a projects folder. Two projects that name one state count once.
pub fn states(env: Lookup, own: &Path) -> Result<Vec<PathBuf>, String> {
    Ok(named_states(env, own)?
        .into_iter()
        .map(|(_, state)| state)
        .collect())
}

/// [`states`], each with the name of the project of the folder it is, `own` too when it is one.
pub fn named_states(env: Lookup, own: &Path) -> Result<Vec<(Option<String>, PathBuf)>, String> {
    let mut all = vec![(None, own.to_path_buf())];
    if let (Some(dir), Some(home)) = (projects_dir(env)?, home_of(env)) {
        let folder = projects(&dir, &home, env);
        all.extend(
            folder
                .projects
                .into_iter()
                .chain(folder.refused)
                .map(|p| (Some(p.name), p.state)),
        );
    }
    let mut kept: Vec<(PathBuf, Option<String>, PathBuf)> = Vec::new();
    for (name, state) in all {
        let real = state.canonicalize().unwrap_or_else(|_| state.clone());
        match kept.iter_mut().find(|(seen, _, _)| *seen == real) {
            Some((_, known, _)) => {
                if known.is_none() {
                    *known = name;
                }
            }
            None => kept.push((real, name, state)),
        }
    }
    Ok(kept
        .into_iter()
        .map(|(_, name, state)| (name, state))
        .collect())
}

/// A positive decimal read exactly, `num / 10^scale`: a share or a weight, compared and applied
/// without rounding, so `0.29` of 100 is 29.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decimal {
    num: u64,
    scale: u32,
}

impl Decimal {
    /// Up to 9 whole digits and 6 decimals.
    pub fn parse(text: &str) -> Option<Self> {
        let (whole, fraction) = match text.split_once('.') {
            Some((whole, fraction)) => (whole, Some(fraction)),
            None => (text, None),
        };
        let digits = |s: &str, most: usize| {
            !s.is_empty() && s.len() <= most && s.bytes().all(|b| b.is_ascii_digit())
        };
        if !digits(whole, 9) || fraction.is_some_and(|fraction| !digits(fraction, 6)) {
            return None;
        }
        let fraction = fraction.unwrap_or_default();
        let scale = u32::try_from(fraction.len()).ok()?;
        Some(Self {
            num: format!("{whole}{fraction}").parse().ok()?,
            scale,
        })
    }

    fn denominator(self) -> u128 {
        10_u128.pow(self.scale)
    }

    fn is_zero(self) -> bool {
        self.num == 0
    }

    /// `floor(n × self)`.
    pub fn of(self, n: u32) -> u32 {
        u32::try_from(u128::from(n) * u128::from(self.num) / self.denominator()).unwrap_or(u32::MAX)
    }

    /// Whether this is above 1.
    fn above_one(self) -> bool {
        u128::from(self.num) > self.denominator()
    }
}

impl std::fmt::Display for Decimal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let denominator = self.denominator();
        let whole = u128::from(self.num) / denominator;
        if self.scale == 0 {
            return write!(f, "{whole}");
        }
        let fraction = u128::from(self.num) % denominator;
        write!(f, "{whole}.{fraction:0width$}", width = self.scale as usize)
    }
}

/// `running_a / weight_a` against `running_b / weight_b`, exactly.
fn by_load(running_a: u32, weight_a: Decimal, running_b: u32, weight_b: Decimal) -> Ordering {
    let a = u128::from(running_a) * u128::from(weight_b.num) * weight_a.denominator();
    let b = u128::from(running_b) * u128::from(weight_a.num) * weight_b.denominator();
    a.cmp(&b)
}

/// What the host config adds to one seat's cap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SeatLimits {
    /// `SEAT_SHARE_<seat>`: the fraction of the computed cap this host may use, for a seat other
    /// hosts use too.
    pub share: Option<Decimal>,
    /// `SEAT_CAP_<seat>`: the most ticks this host's projects run on it together.
    pub cap: Option<u32>,
    /// How old a reading of a shared seat may be.
    pub max_age_s: Option<u64>,
}

impl SeatLimits {
    /// The cap the usage windows give, bounded by the share and the host cap.
    pub fn bound(&self, cap: u32) -> u32 {
        let shared = self.share.map_or(cap, |share| share.of(cap));
        self.cap.map_or(shared, |host| shared.min(host))
    }
}

/// The seat's part of a setting's name: `claude`, or `claude_work` for `claude@work`.
pub fn seat_key(agent: &str, account: Option<&str>) -> String {
    match account {
        Some(account) => format!("{agent}_{}", key_name(account)),
        None => agent.to_owned(),
    }
}

/// The host's limits on seat `agent` (`@account`).
pub fn seat_limits(env: Lookup, agent: &str, account: Option<&str>) -> Result<SeatLimits, String> {
    let seat = seat_key(agent, account);
    let share_key = format!("SEAT_SHARE_{seat}");
    let share = match setting(env, &share_key)? {
        Some(text) => Some(
            Decimal::parse(&text)
                .filter(|share| !share.is_zero() && !share.above_one())
                .ok_or_else(|| {
                    format!("{share_key}: '{text}' is not a fraction above 0, at most 1")
                })?,
        ),
        None => None,
    };
    let cap_key = format!("SEAT_CAP_{seat}");
    let cap = match setting(env, &cap_key)? {
        Some(text) => Some(
            text.parse()
                .map_err(|_| format!("{cap_key}: '{text}' is not a whole number"))?,
        ),
        None => None,
    };
    let max_age_s = match (share, setting(env, "USAGE_SHARED_MAX_AGE")?) {
        (None, _) => None,
        (Some(_), None) => Some(SHARED_MAX_AGE_S),
        (Some(_), Some(text)) => Some(text.parse().map_err(|_| {
            format!("USAGE_SHARED_MAX_AGE: '{text}' is not a whole number of seconds")
        })?),
    };
    Ok(SeatLimits {
        share,
        cap,
        max_age_s,
    })
}

/// What one project's launcher offers the split: how many more ticks it could start now, the
/// width its runners use, and each seat its next tick could run on, in its pick order, with that
/// seat's cap as it reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub project: String,
    pub spawn: u32,
    pub width: u32,
    pub seats: Vec<(String, u32)>,
}

impl Plan {
    /// `<project> <spawn> <width> [<seat>=<cap>]...`.
    pub fn parse(line: &str) -> Result<Self, String> {
        let mut words = line.split_whitespace();
        let fail = || format!("'{line}' is not `<project> <spawn> <width> <seat>=<cap>...`");
        let project = words
            .next()
            .filter(|name| valid_name(name))
            .ok_or_else(fail)?;
        let spawn = words.next().and_then(|n| n.parse().ok()).ok_or_else(fail)?;
        let width = words.next().and_then(|n| n.parse().ok()).ok_or_else(fail)?;
        let seats = words
            .map(|word| {
                let (seat, cap) = word.split_once('=')?;
                crate::usage::split_key(seat).ok()?;
                Some((seat.to_owned(), cap.parse().ok()?))
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(fail)?;
        Ok(Self {
            project: project.to_owned(),
            spawn,
            width,
            seats,
        })
    }
}

/// One tick the split gives: its project and the seat it is expected to run on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub project: String,
    pub width: u32,
    pub seat: String,
}

/// Gives up to `limit` ticks, one at a time: each to the project with the lowest `running /
/// weight` that still offers one and lists a seat with room, ties broken by `pick(n)` (an index
/// below n). A seat has room in a project while the host's ticks on it, every project's, are
/// fewer than that project's cap for it. Live ticks are the only memory: nothing carries over
/// from one firing to the next.
fn split(
    plans: &[Plan],
    weights: &HashMap<String, Decimal>,
    running: &HashMap<String, u32>,
    seats_running: &HashMap<String, u32>,
    limit: u32,
    pick: &mut dyn FnMut(usize) -> usize,
) -> Vec<Grant> {
    let one = Decimal { num: 1, scale: 0 };
    let mut left: Vec<u32> = plans.iter().map(|plan| plan.spawn).collect();
    let mut running = running.clone();
    let mut seats_running = seats_running.clone();
    let mut grants = Vec::new();
    while grants.len() < limit as usize {
        let open: Vec<(usize, &str)> = plans
            .iter()
            .enumerate()
            .filter(|(i, plan)| {
                left[*i] > 0 && !weights.get(&plan.project).copied().unwrap_or(one).is_zero()
            })
            .filter_map(|(i, plan)| {
                plan.seats
                    .iter()
                    .find(|(seat, cap)| seats_running.get(seat).copied().unwrap_or(0) < *cap)
                    .map(|(seat, _)| (i, seat.as_str()))
            })
            .collect();
        let load = |i: usize| {
            let project = &plans[i].project;
            (
                running.get(project).copied().unwrap_or(0),
                weights.get(project).copied().unwrap_or(one),
            )
        };
        let Some(&(first, _)) = open.iter().min_by(|a, b| {
            let ((ra, wa), (rb, wb)) = (load(a.0), load(b.0));
            by_load(ra, wa, rb, wb)
        }) else {
            break;
        };
        let (rf, wf) = load(first);
        let tied: Vec<(usize, &str)> = open
            .iter()
            .copied()
            .filter(|(i, _)| {
                let (r, w) = load(*i);
                by_load(r, w, rf, wf) == Ordering::Equal
            })
            .collect();
        let (index, seat) = tied[pick(tied.len()).min(tied.len() - 1)];
        let plan = &plans[index];
        left[index] -= 1;
        *running.entry(plan.project.clone()).or_default() += 1;
        *seats_running.entry(seat.to_owned()).or_default() += 1;
        grants.push(Grant {
            project: plan.project.clone(),
            width: plan.width,
            seat: seat.to_owned(),
        });
    }
    grants
}

/// Each project's weight, `PROJECT_WEIGHT_<project>` (a `-` of its name written `_`), 1 unless
/// set; 0 gives it no tick. A weight that does not read is reported and gives none either.
pub(crate) fn weights(dir: &Path, projects: &[Project]) -> (HashMap<String, Decimal>, Vec<String>) {
    let mut weights = HashMap::new();
    let mut errors = Vec::new();
    for project in projects {
        let key = format!("PROJECT_WEIGHT_{}", key_name(&project.name));
        let weight = match host_value(dir, &key) {
            None => Decimal { num: 1, scale: 0 },
            Some(text) => Decimal::parse(&text).unwrap_or_else(|| {
                errors.push(format!(
                    "{key}: '{text}' is not a number; {} gets no tick",
                    project.name
                ));
                Decimal { num: 0, scale: 0 }
            }),
        };
        weights.insert(project.name.clone(), weight);
    }
    (weights, errors)
}

/// The host's pause: `HOST_PAUSED=1` in host.env.
pub(crate) fn paused(dir: &Path) -> bool {
    host_value(dir, "HOST_PAUSED").as_deref() == Some("1")
}

/// host.env's value of `key` in the projects folder `dir`.
fn host_value(dir: &Path, key: &str) -> Option<String> {
    read_keys(&dir.join(HOST_FILE), |name| name == key)
        .remove(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// A plan's seats, each at most what the host allows it: the width, the host's cap and its share
/// of the width, so a project cannot claim more of a seat than host.env gives the host.
fn bounded(env: Lookup, mut plan: Plan) -> Result<Plan, String> {
    for (seat, cap) in &mut plan.seats {
        let (agent, account) = crate::usage::split_key(seat)?;
        let limits = seat_limits(env, &agent, account.as_deref())?;
        let most = limits
            .share
            .map_or(plan.width, |share| share.of(plan.width));
        *cap = limits.cap.unwrap_or(u32::MAX).min(most).min(*cap);
    }
    Ok(plan)
}

/// One random index below `n`, from the OS: a tie never favours the project listed first.
fn random_below(n: usize) -> usize {
    let mut bytes = [0_u8; 8];
    if getrandom::getrandom(&mut bytes).is_err() || n == 0 {
        return 0;
    }
    usize::try_from(u64::from_le_bytes(bytes) % n as u64).unwrap_or(0)
}

#[derive(clap::Args)]
#[command(
    args_conflicts_with_subcommands = true,
    after_help = "\
Reads HARNESS_PROJECTS_DIR, its projects (each subdirectory holding a harness.env) and its
host.env: PROJECT_WEIGHT_<project>, HOST_PAUSED, SEAT_CAP_<seat>, SEAT_SHARE_<seat>,
USAGE_SHARED_MAX_AGE and STAGGER_SECONDS, a seat written agent or agent_account. With no
subcommand, prints the host: its folder, pause, projects with their weights and live ticks, and the
seat settings host.env sets."
)]
pub struct Args {
    #[command(subcommand)]
    command: Option<Sub>,
}

#[derive(clap::Subcommand)]
enum Sub {
    /// Print each project, `<name> <dir>` a line.
    Projects,
    /// Exit 0 while host.env pauses the host, 1 otherwise.
    Paused,
    /// Print host.env's value of KEY; exit 1 when it sets none.
    Setting { key: String },
    /// Read the projects' plans on stdin, `<project> <spawn> <width> <seat>=<cap>...` a line,
    /// and print the ticks to start, `<project> <width> <seat>` a line, in order.
    Split {
        /// The most ticks to give.
        #[arg(long, default_value_t = u32::MAX)]
        limit: u32,
    },
}

pub fn run(args: &Args) -> ExitCode {
    let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let dir = match projects_dir(&env) {
        Ok(Some(dir)) => dir,
        Ok(None) => {
            eprintln!(
                "harness host: HARNESS_PROJECTS_DIR is not set: this host serves one instance"
            );
            return ExitCode::from(2);
        }
        Err(message) => {
            eprintln!("harness host: {message}");
            return ExitCode::from(2);
        }
    };
    if let Err(message) = refuse_folder_as_instance(&env) {
        eprintln!("harness host: {message}");
        return ExitCode::from(2);
    }
    let Some(home) = home_of(&env) else {
        eprintln!("harness host: no harness home: set HARNESS_HOME");
        return ExitCode::from(2);
    };
    let folder = projects(&dir, &home, &env);
    for project in &folder.refused {
        eprintln!(
            "harness host: {} is not served: another project's name reads as the same key, {}",
            project.name,
            key_name(&project.name)
        );
    }
    match &args.command {
        Some(Sub::Projects) => {
            for project in &folder.projects {
                println!("{} {}", project.name, project.dir.display());
            }
            ExitCode::SUCCESS
        }
        Some(Sub::Paused) => ExitCode::from(u8::from(!paused(&dir))),
        Some(Sub::Setting { key }) => match host_value(&dir, key) {
            Some(value) => {
                println!("{value}");
                ExitCode::SUCCESS
            }
            None => ExitCode::from(1),
        },
        Some(Sub::Split { limit }) => split_command(&env, &dir, &folder, *limit),
        None => {
            show(&dir, &folder);
            ExitCode::SUCCESS
        }
    }
}

/// Each project's live ticks (the supervisor's aside: it claims nothing) and the host's ticks on
/// each seat, the supervisor's included, from every project's slot files.
pub(crate) fn live(folder: &Folder) -> (HashMap<String, u32>, HashMap<String, u32>) {
    let mut running = HashMap::new();
    let mut seats = HashMap::new();
    let mut counted: Vec<PathBuf> = Vec::new();
    for project in folder.projects.iter().chain(&folder.refused) {
        let ticks = crate::ticks::scan(&project.state.to_string_lossy()).unwrap_or_default();
        let work = ticks
            .iter()
            .filter(|tick| tick.kind != crate::ticks::Kind::Supervisor)
            .count();
        running.insert(
            project.name.clone(),
            u32::try_from(work).unwrap_or(u32::MAX),
        );
        let real = project
            .state
            .canonicalize()
            .unwrap_or_else(|_| project.state.clone());
        if counted.contains(&real) {
            continue;
        }
        counted.push(real);
        for tick in &ticks {
            *seats.entry(tick.key()).or_default() += 1;
        }
    }
    (running, seats)
}

fn split_command(env: Lookup, dir: &Path, folder: &Folder, limit: u32) -> ExitCode {
    let projects = &folder.projects;
    let mut text = String::new();
    if let Err(error) = std::io::stdin().take(PLANS_LIMIT).read_to_string(&mut text) {
        eprintln!("harness host split: stdin: {error}");
        return ExitCode::from(2);
    }
    let mut plans = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        match Plan::parse(line).and_then(|plan| bounded(env, plan)) {
            Ok(plan) if projects.iter().any(|p| p.name == plan.project) => plans.push(plan),
            Ok(plan) => eprintln!("harness host split: {} is no project here", plan.project),
            Err(message) => eprintln!("harness host split: {message}"),
        }
    }
    if paused(dir) {
        return ExitCode::SUCCESS;
    }
    let (weights, errors) = weights(dir, projects);
    for error in errors {
        eprintln!("harness host split: {error}");
    }
    let (running, seats) = live(folder);
    for grant in split(&plans, &weights, &running, &seats, limit, &mut random_below) {
        println!("{} {} {}", grant.project, grant.width, grant.seat);
    }
    ExitCode::SUCCESS
}

fn show(dir: &Path, folder: &Folder) {
    let projects = &folder.projects;
    println!("projects folder: {}", dir.display());
    println!("host config:     {}", dir.join(HOST_FILE).display());
    println!(
        "host pause:      {}",
        if paused(dir) {
            "paused (HOST_PAUSED=1)"
        } else {
            "no"
        }
    );
    let (weights, errors) = weights(dir, projects);
    let (running, seats) = live(folder);
    for project in projects {
        println!(
            "project {}: weight {}, {} running, state {}",
            project.name,
            weights
                .get(&project.name)
                .map_or_else(String::new, ToString::to_string),
            running.get(&project.name).copied().unwrap_or(0),
            project.state.display()
        );
    }
    for error in errors {
        println!("error: {error}");
    }
    let mut keys: Vec<(String, String)> = read_keys(&dir.join(HOST_FILE), |key| {
        key.starts_with("SEAT_CAP_")
            || key.starts_with("SEAT_SHARE_")
            || key == "USAGE_SHARED_MAX_AGE"
    })
    .into_iter()
    .collect();
    keys.sort();
    for (key, value) in keys {
        println!("seat setting:    {key}={value}");
    }
    let mut live: Vec<(String, u32)> = seats.into_iter().collect();
    live.sort();
    for (seat, n) in live {
        println!("seat {seat}: {n} running");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard::testkit::TempDir;

    fn d(text: &str) -> Decimal {
        Decimal::parse(text).unwrap()
    }

    fn plan(project: &str, spawn: u32, seats: &[(&str, u32)]) -> Plan {
        Plan {
            project: project.to_owned(),
            spawn,
            width: 4,
            seats: seats.iter().map(|(s, c)| ((*s).to_owned(), *c)).collect(),
        }
    }

    fn counts(pairs: &[(&str, u32)]) -> HashMap<String, u32> {
        pairs.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect()
    }

    fn weights_of(pairs: &[(&str, &str)]) -> HashMap<String, Decimal> {
        pairs.iter().map(|(k, v)| ((*k).to_owned(), d(v))).collect()
    }

    fn projects_of(grants: &[Grant]) -> Vec<&str> {
        grants.iter().map(|g| g.project.as_str()).collect()
    }

    #[test]
    fn decimals_read_exactly_and_refuse_anything_else() {
        assert_eq!(d("0.29").of(100), 29);
        assert_eq!(d("0.5").of(3), 1);
        assert_eq!(d("1").of(7), 7);
        assert_eq!(d("0.333333").of(3), 0);
        assert_eq!(d("0.7").of(10), 7);
        assert_eq!(d("2.50").to_string(), "2.50");
        for bad in ["", ".5", "5.", "-1", "1e3", "0.1234567", "1,5", " 1", "nan"] {
            assert_eq!(Decimal::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn seat_share_is_a_floor_of_the_computed_cap_and_the_host_cap_bounds_it() {
        let limits = |share: Option<&str>, cap: Option<u32>| SeatLimits {
            share: share.map(d),
            cap,
            max_age_s: None,
        };
        assert_eq!(limits(None, None).bound(4), 4);
        assert_eq!(limits(Some("0.5"), None).bound(4), 2);
        assert_eq!(limits(Some("0.5"), None).bound(3), 1);
        assert_eq!(limits(Some("0.5"), None).bound(1), 0);
        assert_eq!(limits(Some("0.75"), Some(2)).bound(4), 2);
        assert_eq!(limits(None, Some(1)).bound(4), 1);
        assert_eq!(limits(None, Some(5)).bound(0), 0);
    }

    #[test]
    fn seat_settings_come_from_host_env_when_there_is_a_projects_folder() {
        let dir = TempDir::new();
        std::fs::write(
            dir.path().join(HOST_FILE),
            "SEAT_SHARE_claude_my_work=0.5\nSEAT_CAP_codex=2\nUSAGE_SHARED_MAX_AGE=120\nSEAT_SHARE_agy=1.5\n",
        )
        .unwrap();
        let folder = dir.path().display().to_string();
        let env = move |key: &str| match key {
            "HARNESS_PROJECTS_DIR" => Some(folder.clone()),
            "SEAT_CAP_claude_my_work" => Some("1".to_owned()),
            _ => None,
        };
        let work = seat_limits(&env, "claude", Some("my-work")).unwrap();
        assert_eq!(work.share, Some(d("0.5")));
        assert_eq!(work.cap, None, "the environment names no host setting");
        assert_eq!(work.max_age_s, Some(120));
        let codex = seat_limits(&env, "codex", None).unwrap();
        assert_eq!(
            (codex.share, codex.cap, codex.max_age_s),
            (None, Some(2), None)
        );
        assert!(
            seat_limits(&env, "agy", None)
                .unwrap_err()
                .contains("SEAT_SHARE_agy")
        );
        // One instance is its own host: its harness.env, through the environment, sets them.
        let single = |key: &str| (key == "SEAT_SHARE_claude").then(|| "0.25".to_owned());
        let claude = seat_limits(&single, "claude", None).unwrap();
        assert_eq!(
            (claude.share, claude.max_age_s),
            (Some(d("0.25")), Some(SHARED_MAX_AGE_S))
        );
        assert_eq!(
            seat_limits(&|_| None, "claude", None).unwrap(),
            SeatLimits::default()
        );
    }

    #[test]
    fn the_split_follows_running_over_weight() {
        let plans = [
            plan("a", 6, &[("claude", 8)]),
            plan("b", 6, &[("claude", 8)]),
        ];
        let grants = split(
            &plans,
            &weights_of(&[("a", "2"), ("b", "1")]),
            &counts(&[]),
            &counts(&[]),
            6,
            &mut |_| 0,
        );
        let a = grants.iter().filter(|g| g.project == "a").count();
        assert_eq!((a, grants.len() - a), (4, 2), "{grants:?}");
        // Ticks already live count: b runs two, so a gets the next ones until it catches up.
        let grants = split(
            &plans,
            &weights_of(&[]),
            &counts(&[("b", 2)]),
            &counts(&[("claude", 2)]),
            3,
            &mut |_| 0,
        );
        // The third is a tie, 2 against 2, which the pick gives the first of.
        assert_eq!(projects_of(&grants), ["a", "a", "a"]);
    }

    #[test]
    fn a_tie_is_broken_by_the_pick_not_the_order() {
        let plans = [
            plan("a", 1, &[("claude", 4)]),
            plan("b", 1, &[("claude", 4)]),
        ];
        let first = |choice: usize| {
            let mut asked = 0;
            let grants = split(
                &plans,
                &weights_of(&[]),
                &counts(&[]),
                &counts(&[]),
                1,
                &mut |n| {
                    asked = n;
                    choice
                },
            );
            (grants[0].project.clone(), asked)
        };
        assert_eq!(first(0), ("a".to_owned(), 2));
        assert_eq!(first(1), ("b".to_owned(), 2));
        let mut seen = std::collections::HashSet::new();
        for _ in 0..64 {
            let grants = split(
                &plans,
                &weights_of(&[]),
                &counts(&[]),
                &counts(&[]),
                1,
                &mut random_below,
            );
            seen.insert(grants[0].project.clone());
        }
        assert_eq!(seen.len(), 2, "both projects win a tie: {seen:?}");
    }

    #[test]
    fn a_project_without_claimable_work_or_a_listed_seat_with_room_gets_none() {
        let plans = [
            plan("idle", 0, &[("claude", 4)]),
            plan("codex-only", 3, &[("codex", 1)]),
            plan("busy", 3, &[("claude", 4)]),
        ];
        let grants = split(
            &plans,
            &weights_of(&[]),
            &counts(&[]),
            &counts(&[("codex", 1)]),
            10,
            &mut |_| 0,
        );
        assert_eq!(projects_of(&grants), ["busy", "busy", "busy"]);
        // A seat a project does not list is no room of its: claude's room goes to b alone.
        let plans = [
            plan("a", 3, &[("codex", 2)]),
            plan("b", 3, &[("claude", 2)]),
        ];
        let grants = split(
            &plans,
            &weights_of(&[]),
            &counts(&[]),
            &counts(&[]),
            10,
            &mut |_| 0,
        );
        let seats: Vec<(&str, &str)> = grants
            .iter()
            .map(|g| (g.project.as_str(), g.seat.as_str()))
            .collect();
        assert_eq!(
            seats
                .iter()
                .filter(|(p, s)| *p == "a" && *s == "codex")
                .count(),
            2
        );
        assert_eq!(
            seats
                .iter()
                .filter(|(p, s)| *p == "b" && *s == "claude")
                .count(),
            2
        );
        assert_eq!(seats.len(), 4);
        // Weight 0 gives none.
        let grants = split(
            &plans,
            &weights_of(&[("a", "0")]),
            &counts(&[]),
            &counts(&[]),
            10,
            &mut |_| 0,
        );
        assert!(grants.iter().all(|g| g.project == "b"));
    }

    #[test]
    fn two_projects_sharing_a_seat_never_pass_its_cap_together() {
        let plans = [
            plan("a", 4, &[("claude@work", 2), ("codex", 1)]),
            plan("b", 4, &[("claude@work", 2)]),
        ];
        let grants = split(
            &plans,
            &weights_of(&[]),
            &counts(&[("a", 1)]),
            &counts(&[("claude@work", 1)]),
            10,
            &mut |_| 0,
        );
        let on = |seat: &str| grants.iter().filter(|g| g.seat == seat).count();
        assert_eq!(
            on("claude@work"),
            1,
            "one live tick plus one is its cap: {grants:?}"
        );
        assert_eq!(on("codex"), 1);
        assert_eq!(grants.len(), 2);
    }

    #[test]
    fn a_plan_reads_strictly() {
        assert_eq!(
            Plan::parse("web-app 2 4 claude@work=3 codex=1").unwrap(),
            Plan {
                project: "web-app".to_owned(),
                spawn: 2,
                width: 4,
                seats: vec![("claude@work".to_owned(), 3), ("codex".to_owned(), 1)],
            }
        );
        for bad in [
            "",
            "a",
            "a 1",
            "a x 4",
            "a 1 4 claude",
            "a 1 4 claude=x",
            "Bad 1 4",
            "a 1 4 @x=1",
        ] {
            assert!(Plan::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_projects_folder_itself_is_refused_as_an_instance() {
        let dir = TempDir::new();
        let root = dir.path().join("projects");
        std::fs::create_dir_all(root.join("web")).unwrap();
        let folder = root.display().to_string();
        let with = |instance: Option<String>| {
            let folder = folder.clone();
            move |key: &str| match key {
                "HARNESS_PROJECTS_DIR" => Some(folder.clone()),
                "HARNESS_INSTANCE_DIR" => instance.clone(),
                _ => None,
            }
        };
        for same in [
            folder.clone(),
            format!("{folder}/"),
            format!("{folder}/web/.."),
        ] {
            let Err(refused) = refuse_folder_as_instance(&with(Some(same.clone()))) else {
                panic!("{same} is not refused as the projects folder {folder}");
            };
            assert!(
                refused.contains("whose state/ is the host's: name one project's folder"),
                "{same}: {refused}"
            );
        }
        assert!(refuse_folder_as_instance(&with(Some(format!("{folder}/web")))).is_ok());
        assert!(refuse_folder_as_instance(&with(None)).is_ok());
        let no_folder = |key: &str| (key == "HARNESS_INSTANCE_DIR").then(|| folder.clone());
        assert!(refuse_folder_as_instance(&no_folder).is_ok());
        // A folder not made yet cannot be canonicalized: its path still names it.
        let missing = root.join("missing");
        assert!(same_dir(&missing, &missing.join("x").join("..")));
        assert!(same_dir(
            &missing,
            Path::new(&format!("{}/", missing.display()))
        ));
        assert!(!same_dir(&missing, &root.join("other")));
    }

    #[test]
    fn projects_are_the_folders_holding_a_harness_env_and_keep_their_own_state() {
        let dir = TempDir::new();
        let root = dir.path();
        for (name, env) in [
            ("web", Some("")),
            ("api", Some("HARNESS_STATE=/elsewhere/api-state\n")),
            ("docs", None),
            ("state", Some("")),
            ("Bad", Some("")),
            ("web-app", Some("")),
            ("web_app", Some("")),
        ] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            if let Some(text) = env {
                std::fs::write(root.join(name).join("harness.env"), text).unwrap();
            }
        }
        std::fs::write(
            root.join(HOST_FILE),
            "PROJECT_WEIGHT_web=3\nPROJECT_WEIGHT_api=x\n",
        )
        .unwrap();
        let folder = root.display().to_string();
        let env = move |key: &str| (key == "HARNESS_PROJECTS_DIR").then(|| folder.clone());
        let folder = projects(root, Path::new("/harness"), &env);
        let names: Vec<&str> = folder.projects.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["api", "web"]);
        let refused: Vec<&str> = folder.refused.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            refused,
            ["web-app", "web_app"],
            "two names that read as one key"
        );
        assert_eq!(
            folder.projects[0].state,
            PathBuf::from("/elsewhere/api-state")
        );
        assert_eq!(folder.projects[1].state, root.join("web/state"));
        let (weights, errors) = weights(root, &folder.projects);
        assert_eq!(weights.get("web"), Some(&d("3")));
        assert_eq!(weights.get("api"), Some(&d("0")));
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn a_relative_projects_folder_is_refused() {
        let env = |key: &str| (key == "HARNESS_PROJECTS_DIR").then(|| "projects".to_owned());
        assert!(
            projects_dir(&env)
                .unwrap_err()
                .contains("not an absolute path")
        );
        assert!(
            seat_limits(&env, "claude", None).is_err(),
            "no seat is read as unshared"
        );
        assert!(
            states(&env, Path::new("/own")).is_err(),
            "no count leaves its projects out"
        );
        assert_eq!(projects_dir(&|_| None), Ok(None));
    }

    #[test]
    fn a_plan_claims_no_more_of_a_seat_than_the_host_gives() {
        let dir = TempDir::new();
        std::fs::write(
            dir.path().join(HOST_FILE),
            "SEAT_CAP_codex=1\nSEAT_SHARE_claude_work=0.5\n",
        )
        .unwrap();
        let folder = dir.path().display().to_string();
        let env = move |key: &str| (key == "HARNESS_PROJECTS_DIR").then(|| folder.clone());
        let plan = Plan::parse("a 3 4 claude=99 codex=99 claude@work=99 agy=2").unwrap();
        let seats = bounded(&env, plan).unwrap().seats;
        assert_eq!(
            seats,
            [("claude", 4), ("codex", 1), ("claude@work", 2), ("agy", 2)]
                .map(|(s, c)| (s.to_owned(), c))
                .to_vec()
        );
    }

    #[test]
    fn seat_counts_come_from_every_projects_slot_files() {
        let dir = TempDir::new();
        let root = dir.path();
        let boot = crate::process::boot().unwrap();
        let me = std::process::id();
        let start = crate::process::identity(me).unwrap().start;
        for (name, ticks) in [
            (
                "a",
                vec![(1, "claude@work", "work"), (0, "claude@work", "supervisor")],
            ),
            ("b", vec![(1, "claude@work", "work"), (2, "codex", "lane")]),
        ] {
            let locks = root.join(name).join("state/locks");
            std::fs::create_dir_all(&locks).unwrap();
            std::fs::write(root.join(name).join("harness.env"), "").unwrap();
            for (slot, seat, kind) in ticks {
                let file = if slot == 0 {
                    locks.join("supervisor.tick")
                } else {
                    locks.join(format!("slot{slot}.tick"))
                };
                std::fs::write(&file, format!("{me} {start} {boot} {seat} m {kind}\n")).unwrap();
                crate::os::set_owner_only(&file).unwrap();
            }
        }
        let found = projects(root, Path::new("/harness"), &|_| None);
        let (running, seats) = live(&found);

        assert_eq!(running, counts(&[("a", 1), ("b", 2)]));
        assert_eq!(seats, counts(&[("claude@work", 3), ("codex", 1)]));
        let folder = root.display().to_string();
        let env = move |key: &str| match key {
            "HARNESS_PROJECTS_DIR" => Some(folder.clone()),
            "HARNESS_HOME" => Some("/harness".to_owned()),
            _ => None,
        };
        let states = states(&env, &root.join("a/state")).unwrap();
        assert_eq!(states, [root.join("a/state"), root.join("b/state")]);
    }
}
