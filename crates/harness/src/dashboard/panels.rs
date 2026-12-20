//! The overview's attention list and the Projects, Seats, Leases (fleet's) and Jobs panels.
//!
//! As in `render`, every snapshot value is HTML-escaped and every state pairs a shape and a word
//! with its colour.

// The panels are many small fragments; collecting each formatted piece reads clearest.
#![allow(clippy::format_collect)]

use std::fmt::Write as _;

use serde_json::Value;

use super::render::{
    account_key, agent_mark, clock, days_text, duration, e, escape, freshness_pill, issue_link,
    lines, list, many_projects, meter_role, model_order, percent, pill, project_prefix, reset_text,
    s, sample_time, sign_in_ends, t, truthy, usage_level, window_label,
};

/// The most jobs listed queued or running, and the most recent ones.
const JOBS_SHOWN: usize = 50;
const RECENT_SHOWN: usize = 20;

/// One thing the operator should look at now: its level, what it is (HTML), and the view that
/// shows more.
struct Alert {
    level: &'static str,
    label: String,
    text: String,
    view: (&'static str, &'static str),
}

/// A release hold that resolves on its own: a dependency still open, or the cap.
fn waits_by_design(reason: &str) -> bool {
    reason.starts_with("waits on")
}

/// The views that exist on this page, for the alerts' links.
fn has(snapshot: &Value, key: &str) -> bool {
    !snapshot[key].is_null()
}

fn alerts(snapshot: &Value) -> Vec<Alert> {
    let mut alerts = Vec::new();
    for tick in list(&snapshot["failed_ticks"]) {
        let log = if truthy(&tick["log"]) {
            format!(
                r#"; its log is <span class="mono">{}</span>"#,
                e(&tick["log"])
            )
        } else {
            String::new()
        };
        alerts.push(Alert {
            level: "critical",
            label: "tick failed".to_owned(),
            text: format!(
                "slot {} exited {} after {} on {} {}, {}{log}",
                e(&tick["slot"]),
                e(&tick["exit"]),
                duration(&tick["duration_s"]),
                e(&tick["agent"]),
                e(&tick["model"]),
                sample_time(&tick["at"])
            ),
            view: ("logs", "Logs"),
        });
    }
    let harness = &snapshot["harness"];
    if truthy(&harness["paused"]) {
        // How to resume each pause the collector reports; the page itself changes nothing.
        let resume = match s(&harness["paused_reason"]) {
            "state/paused present" => r#": resume with <span class="mono">rm state/paused</span>"#,
            "no active bin/tick.sh cron line" => {
                r#": resume by adding or uncommenting the <span class="mono">bin/tick.sh</span> line in <span class="mono">crontab -e</span>"#
            }
            _ => "",
        };
        alerts.push(Alert {
            level: "warning",
            label: "paused".to_owned(),
            text: format!("{}{resume}", e(&harness["paused_reason"])),
            view: ("ticks", "Ticks"),
        });
    }
    if truthy(&snapshot["hold"]) {
        alerts.push(Alert {
            level: "warning",
            label: "held".to_owned(),
            text: e(&snapshot["hold"]),
            view: ("logs", "Logs"),
        });
    }
    let projects = &snapshot["projects"];
    if truthy(&projects["paused"]) {
        alerts.push(Alert {
            level: "warning",
            label: "host paused".to_owned(),
            text:
                "HOST_PAUSED=1 in host.env: no project starts a tick; resume by removing that line"
                    .to_owned(),
            view: ("projects", "Projects"),
        });
    }
    for project in list(&projects["projects"]) {
        if truthy(&project["own"]) {
            continue;
        }
        if truthy(&project["paused"]) {
            alerts.push(Alert {
                level: "warning",
                label: "paused".to_owned(),
                text: format!(
                    r#"project {}: resume by removing its <span class="mono">state/paused</span>"#,
                    e(&project["name"])
                ),
                view: ("projects", "Projects"),
            });
        }
        if truthy(&project["held"]) {
            alerts.push(Alert {
                level: "warning",
                label: "held".to_owned(),
                text: format!("project {}: {}", e(&project["name"]), e(&project["held"])),
                view: ("projects", "Projects"),
            });
        }
    }
    let accounts_view = if has(snapshot, "accounts") {
        ("accounts", "Accounts")
    } else {
        ("seats", "Seats")
    };
    let seat_name = |entry: &Value| match entry["account"].as_str() {
        Some(account) => format!("{}@{account}", s(&entry["agent"])),
        None => s(&entry["agent"]).to_owned(),
    };
    // An account names the command that signs it in again; a seat whose sign-in the accounts
    // view does not show (accounts off) still shows signed out.
    let mut listed: Vec<String> = Vec::new();
    for account in list(&snapshot["accounts"]["accounts"]) {
        let name = seat_name(account);
        let fix = format!(
            r#": <span class="mono">khemoo accounts login {}</span>"#,
            escape(&name)
        );
        let at = clock(&account["sign_in"]["expires_at"], false);
        let (level, label, what) = match s(&account["state"]) {
            "signed-out" => (
                "critical",
                "signed out",
                format!("{} allows no tick until it signs in again", escape(&name)),
            ),
            "ended" => (
                "critical",
                "sign-in ended",
                format!("{} at {}", escape(&name), escape(&at)),
            ),
            "ending" => (
                "warning",
                "sign-in ending",
                format!(
                    "{} {}, at {}",
                    escape(&name),
                    days_text(account["days_left"].as_i64().unwrap_or_default()),
                    escape(&at)
                ),
            ),
            _ => continue,
        };
        alerts.push(Alert {
            level,
            label: label.to_owned(),
            text: format!("{what}{fix}"),
            view: accounts_view,
        });
        listed.push(name);
    }
    for seat in list(&snapshot["usage"]["agents"]) {
        let name = seat_name(seat);
        if seat["sign_in"]["state"] == "signed_out" && !listed.contains(&name) {
            alerts.push(Alert {
                level: "critical",
                label: "signed out".to_owned(),
                text: format!("{} allows no tick until it signs in again", escape(&name)),
                view: accounts_view,
            });
            listed.push(name);
        }
    }
    let fleet = &snapshot["fleet"];
    let unreachable: Vec<&Value> = list(&fleet["devices"])
        .iter()
        .filter(|device| truthy(&device["error"]))
        .collect();
    if !unreachable.is_empty() && truthy(&fleet["local_network_down"]) {
        alerts.push(Alert {
            level: "warning",
            label: "local network down".to_owned(),
            text: format!("{} devices cannot be asked from here", unreachable.len()),
            view: ("devices", "Devices"),
        });
    } else {
        for device in unreachable {
            alerts.push(Alert {
                level: "critical",
                label: "unreachable".to_owned(),
                text: format!("{}: {}", e(&device["name"]), e(&device["error"])),
                view: ("devices", "Devices"),
            });
        }
    }
    for machine in list(&snapshot["machines"]) {
        if machine["status"] == "down" {
            alerts.push(Alert {
                level: "critical",
                label: "down".to_owned(),
                text: e(&machine["name"]),
                view: ("devices", "Devices"),
            });
        }
    }
    // With a projects folder every project's release shows, this one's among them.
    let releases: Vec<(String, &Value)> = if projects.is_null() {
        vec![(String::new(), &snapshot["release"])]
    } else {
        list(&projects["projects"])
            .iter()
            .map(|project| (format!("{}: ", e(&project["name"])), &project["release"]))
            .collect()
    };
    let release_view = if projects.is_null() {
        ("queue", "Queue")
    } else {
        ("projects", "Projects")
    };
    for (project, release) in releases {
        for hold in list(&release["held"]) {
            let reason = s(&hold["reason"]);
            if waits_by_design(reason) {
                continue;
            }
            alerts.push(Alert {
                level: "warning",
                label: "release holds".to_owned(),
                text: format!("{project}#{} {}", e(&hold["issue"]), escape(reason)),
                view: release_view,
            });
        }
    }
    let many = many_projects(snapshot);
    for issue in list(&snapshot["queue"]["groups"]["operator"]) {
        alerts.push(Alert {
            level: "warning",
            label: "parked".to_owned(),
            text: format!(
                "{}{} {}",
                project_prefix(issue, many),
                issue_link(&issue["number"], &issue["url"]),
                e(&issue["title"])
            ),
            view: ("queue", "Queue"),
        });
    }
    alerts.sort_by_key(|alert| u8::from(alert.level != "critical"));
    alerts
}

/// How many things the attention list holds.
pub fn attention_count(snapshot: &Value) -> usize {
    alerts(snapshot).len()
}

/// What needs the operator now, worst first; a calm line when nothing does.
pub fn attention_panel(snapshot: &Value) -> String {
    let alerts = alerts(snapshot);
    if alerts.is_empty() {
        return concat!(
            r#"<article class="panel attention quiet"><h2 id="attention-h">Attention</h2>"#,
            r#"<p class="calm">"#,
            r#"<span class="pill good"><i></i>Nothing needs you now</span></p></article>"#
        )
        .to_owned();
    }
    let items: String = alerts
        .iter()
        .map(|alert| {
            format!(
                r#"<li>{}<span class="what">{}</span><a href="{}">{}</a></li>"#,
                pill(alert.level, &alert.label),
                alert.text,
                format_args!("#{}", alert.view.0),
                alert.view.1
            )
        })
        .collect();
    format!(
        r#"<article class="panel attention"><h2 id="attention-h">Attention <span class="sub">{} to look at</span></h2><ul class="alerts" aria-labelledby="attention-h">{items}</ul></article>"#,
        alerts.len()
    )
}

/// Each project of the host's folder: its weight against its live work ticks, its pause and hold,
/// its claimable and queued counts, its release cap and each issue the release holds with why.
pub fn projects_panel(snapshot: &Value) -> String {
    let view = &snapshot["projects"];
    if view.is_null() {
        return String::new();
    }
    if truthy(&view["error"]) {
        return format!(
            r#"<article class="panel"><h2>Projects</h2><div class="err">{}</div></article>"#,
            e(&view["error"])
        );
    }
    let projects = list(&view["projects"]);
    let mut rows = String::new();
    let mut held_lists = String::new();
    for project in projects {
        let mut state = Vec::new();
        if truthy(&project["paused"]) {
            state.push(pill("paused", "paused"));
        }
        if truthy(&project["held"]) {
            state.push(pill("warning", &format!("held: {}", s(&project["held"]))));
        }
        if state.is_empty() {
            state.push(pill("running", "serving"));
        }
        let release = &project["release"];
        let dash = || "-".to_owned();
        let queued = if release.is_null() {
            dash()
        } else {
            t(&release["queued"])
        };
        let cap = if release.is_null() {
            dash()
        } else {
            format!("{} of {}", t(&release["implementing"]), t(&release["cap"]))
        };
        let name = if truthy(&project["own"]) {
            format!(
                r#"<b>{}</b> <span class="chip">this dashboard</span>"#,
                e(&project["name"])
            )
        } else {
            format!("<b>{}</b>", e(&project["name"]))
        };
        let weight = if project["weight"].is_null() {
            dash()
        } else {
            e(&project["weight"])
        };
        let claimable = if project["claimable"].is_null() {
            dash()
        } else {
            t(&project["claimable"])
        };
        write!(
            rows,
            r#"<tr><td>{name}</td><td class="num">{} <span class="sub">/ {weight}</span></td><td class="num">{claimable}</td><td class="num">{queued}</td><td class="num">{cap}</td><td>{}</td></tr>"#,
            t(&project["running"]),
            state.join(" ")
        )
        .ok();
        let held = list(&release["held"]);
        if !held.is_empty() {
            let items: String = held
                .iter()
                .map(|hold| {
                    format!(
                        "<li><b>#{}</b> {}</li>",
                        e(&hold["issue"]),
                        e(&hold["reason"])
                    )
                })
                .collect();
            write!(
                held_lists,
                r#"<h3>{} <span class="sub">held by the release, decided {}</span></h3><ul class="list">{items}</ul>"#,
                e(&project["name"]),
                sample_time(&release["at"])
            )
            .ok();
        }
    }
    let table = if rows.is_empty() {
        r#"<div class="empty">no project in the folder</div>"#.to_owned()
    } else {
        format!(
            concat!(
                r#"<table><colgroup><col style="width:26%"><col style="width:120px"><col style="width:90px">"#,
                r#"<col style="width:80px"><col style="width:150px"><col></colgroup>"#,
                "<tr><th scope=\"col\">Project</th><th scope=\"col\">Running / weight</th><th scope=\"col\">Claimable</th><th scope=\"col\">Queued</th>",
                "<th scope=\"col\">Implementing of cap</th><th scope=\"col\">State</th></tr>{}</table>"
            ),
            rows
        )
    };
    let mut notes = String::new();
    if truthy(&view["paused"]) {
        write!(
            notes,
            "<li>{} HOST_PAUSED=1 in host.env: no project starts a tick</li>",
            pill("paused", "host paused")
        )
        .ok();
    }
    for name in list(&view["refused"]) {
        write!(
            notes,
            r#"<li class="err">{} is not served: another project's name reads as the same key</li>"#,
            e(name)
        )
        .ok();
    }
    for error in list(&view["errors"]) {
        write!(notes, r#"<li class="err">{}</li>"#, e(error)).ok();
    }
    let notes = if notes.is_empty() {
        String::new()
    } else {
        format!(r#"<ul class="list">{notes}</ul>"#)
    };
    let running: u64 = projects
        .iter()
        .filter_map(|project| project["running"].as_u64())
        .sum();
    format!(
        r#"<article class="panel"><h2 id="projects-h">Projects <span class="sub">{} on this host, {running} running</span></h2><div class="hscroll" role="region" aria-labelledby="projects-h">{table}</div>{notes}{held_lists}</article>"#,
        projects.len()
    )
}

/// Each agent and account seat: its cap and where it comes from, the host's share and cap of it,
/// its live ticks across the host's projects, whether it cools down, its usage windows and its
/// sign-in.
pub fn seats_panel(snapshot: &Value) -> String {
    let usage = &snapshot["usage"];
    if !truthy(&usage["available"]) {
        return format!(
            r#"<article class="panel"><h2>Seats</h2><div class="err">usage unknown: {}</div></article>"#,
            e(&usage["error"])
        );
    }
    let mut rows = String::new();
    for seat in list(&usage["agents"]) {
        let name = account_key(s(&seat["agent"]), seat["account"].as_str());
        let sign_in = match s(&seat["sign_in"]["state"]) {
            "signed_in" => pill("good", "signed in"),
            "signed_out" => pill("critical", "signed out"),
            "unknown" => pill("idle", "unknown"),
            _ => r#"<span class="sub">-</span>"#.to_owned(),
        };
        // When the seat's sign-in ends is the account check's, read when the accounts source is on.
        let ends = list(&snapshot["accounts"]["accounts"])
            .iter()
            .find(|account| {
                account["agent"] == seat["agent"] && account["account"] == seat["account"]
            })
            .and_then(sign_in_ends);
        let sign_in = lines([sign_in].into_iter().chain(ends));
        let mut limits = Vec::new();
        if !seat["share"].is_null() {
            limits.push(format!("share {}", e(&seat["share"])));
        }
        if !seat["seat_cap"].is_null() {
            limits.push(format!("SEAT_CAP {}", t(&seat["seat_cap"])));
        }
        let limits = if limits.is_empty() {
            r#"<span class="sub">-</span>"#.to_owned()
        } else {
            lines(limits)
        };
        let windows: String = list(&seat["windows"])
            .iter()
            .map(|window| {
                let used = window["used_pct"].as_f64().unwrap_or(0.0);
                let resets = reset_text(&window["resets_at"])
                    .map_or_else(String::new, |at| format!("resets {at}"));
                format!(
                    r#"<div class="window">{}<span class="meter{}"{}><b style="width:{:.0}%"></b></span></div>"#,
                    lines([
                        format!(
                            r#"{} <b class="num">{}</b>"#,
                            escape(&window_label(window)),
                            percent(&window["used_pct"])
                        ),
                        resets
                    ]),
                    usage_level(window),
                    meter_role(
                        &escape(&window_label(window)),
                        used,
                        &percent(&window["used_pct"])
                    ),
                    used.clamp(0.0, 100.0)
                )
            })
            .collect();
        let windows = if windows.is_empty() {
            r#"<span class="sub">none</span>"#.to_owned()
        } else {
            windows
        };
        let cooling = if truthy(&seat["cooling"]) {
            format!(" {}", pill("warning", "cooling"))
        } else {
            String::new()
        };
        write!(
            rows,
            r#"<tr><td>{}<b>{name}</b>{cooling}</td><td class="num">{} <span class="sub">of cap {}</span></td><td>{limits}</td><td>{windows}</td><td>{sign_in}</td><td>{}</td></tr>"#,
            agent_mark(s(&seat["agent"])),
            t(&seat["running"]),
            t(&seat["cap"]),
            freshness_pill(seat)
        )
        .ok();
    }
    let table = if rows.is_empty() {
        r#"<div class="empty">no seat</div>"#.to_owned()
    } else {
        format!(
            concat!(
                r#"<table class="wide"><colgroup><col style="width:18%"><col style="width:96px"><col style="width:120px">"#,
                r#"<col><col style="width:180px"><col style="width:120px"></colgroup>"#,
                "<tr><th scope=\"col\">Seat</th><th scope=\"col\">Running</th><th scope=\"col\">Host limits</th><th scope=\"col\">Usage windows</th>",
                "<th scope=\"col\">Sign-in</th><th scope=\"col\">Reading</th></tr>{}</table>"
            ),
            rows
        )
    };
    format!(
        r#"<article class="panel"><h2 id="seats-h">Seats <span class="sub">pool at most {} of {}, room for {}</span></h2>{}<div class="hscroll" role="region" aria-labelledby="seats-h">{table}</div></article>"#,
        t(&usage["pool_cap"]),
        t(&usage["width"]),
        t(&usage["room"]),
        model_order(&snapshot["harness"])
    )
}

/// A holder's hash, short: enough to tell two apart.
fn short_hash(value: &Value) -> String {
    let hash = s(value);
    escape(hash.get(..12).unwrap_or(hash))
}

/// fleet's resources and the leases on them: each slot's holder, as the command's role shows
/// it, its expiry, whether it is kept past it, and how many wait.
pub fn fleet_leases_panel(snapshot: &Value) -> String {
    let view = &snapshot["fleet_leases"];
    if view.is_null() {
        return String::new();
    }
    let devices = list(&view["devices"]);
    let mut resources = String::new();
    let mut leases = String::new();
    let mut errors = String::new();
    for device in devices {
        if truthy(&device["error"]) {
            write!(
                errors,
                r#"<li class="err">{}: {}</li>"#,
                e(&device["name"]),
                e(&device["error"])
            )
            .ok();
            continue;
        }
        for resource in list(&device["resources"]) {
            let waiting = resource["waiting"].as_u64().unwrap_or(0);
            let waiting = if waiting > 0 {
                pill("warning", &format!("{waiting} waiting"))
            } else {
                r#"<span class="sub">none</span>"#.to_owned()
            };
            write!(
                resources,
                r#"<tr><td>{}</td><td>{}</td><td><span class="chip">{}</span></td><td class="num">{} of {}</td><td>{waiting}</td><td class="num">{}</td></tr>"#,
                e(&device["name"]),
                e(&resource["name"]),
                e(&resource["kind"]),
                t(&resource["held"]),
                t(&resource["slots"]),
                duration(&resource["max_hold_s"])
            )
            .ok();
        }
        for lease in list(&device["leases"]) {
            let who = if lease["project"].is_null() {
                r#"<span class="sub">hidden from this role</span>"#.to_owned()
            } else if lease["issue"].is_null() {
                e(&lease["project"])
            } else {
                format!("{} #{}", e(&lease["project"]), e(&lease["issue"]))
            };
            let expiry = if truthy(&lease["kept"]) {
                pill("info", "kept past its expiry")
            } else {
                format!(
                    r#"<span title="{}">in {}</span>"#,
                    e(&lease["expires_at"]),
                    duration(&lease["expires_in_s"])
                )
            };
            write!(
                leases,
                r#"<tr><td>{}</td><td>{} <span class="sub">slot {}</span></td><td class="mono" title="{}">{}</td><td>{who}</td><td>{expiry}</td></tr>"#,
                e(&device["name"]),
                e(&lease["resource"]),
                t(&lease["slot"]),
                e(&lease["holder"]),
                short_hash(&lease["holder"])
            )
            .ok();
        }
    }
    let resources = if resources.is_empty() {
        r#"<div class="empty">no resource read</div>"#.to_owned()
    } else {
        format!(
            concat!(
                r#"<table><colgroup><col style="width:20%"><col style="width:20%"><col style="width:90px">"#,
                r#"<col style="width:90px"><col><col style="width:90px"></colgroup>"#,
                "<tr><th scope=\"col\">Device</th><th scope=\"col\">Resource</th><th scope=\"col\">Kind</th><th scope=\"col\">Held</th><th scope=\"col\">Waiting</th><th scope=\"col\">Max hold</th></tr>{}</table>"
            ),
            resources
        )
    };
    let leases_table = if leases.is_empty() {
        r#"<div class="empty">no lease held</div>"#.to_owned()
    } else {
        format!(
            concat!(
                r#"<table><colgroup><col style="width:20%"><col style="width:24%"><col style="width:130px">"#,
                r#"<col><col style="width:150px"></colgroup>"#,
                "<tr><th scope=\"col\">Device</th><th scope=\"col\">Resource</th><th scope=\"col\">Holder</th><th scope=\"col\">Project and issue</th><th scope=\"col\">Expires</th></tr>{}</table>"
            ),
            leases
        )
    };
    let errors = if errors.is_empty() {
        String::new()
    } else {
        format!(r#"<ul class="list">{errors}</ul>"#)
    };
    let read = if truthy(&view["error"]) {
        format!(
            r#"<div class="err">last read failed: {}</div>"#,
            e(&view["error"])
        )
    } else {
        format!(
            r#"<div class="note">read {}</div>"#,
            sample_time(&view["fetched_at"])
        )
    };
    let held: usize = devices
        .iter()
        .map(|device| list(&device["leases"]).len())
        .sum();
    format!(
        concat!(
            r#"<article class="panel"><h2 id="fleet-leases-h">Fleet leases <span class="sub">{held} held on {devices} devices</span></h2>"#,
            r#"<div class="hscroll" role="region" aria-labelledby="fleet-leases-h">{resources}"#,
            r#"<h3>Held now</h3>{leases}</div>{errors}{read}</article>"#
        ),
        held = held,
        devices = devices.len(),
        resources = resources,
        leases = leases_table,
        errors = errors,
        read = read,
    )
}

/// One group of jobs as a table.
fn jobs_table(jobs: &[&Value]) -> String {
    if jobs.is_empty() {
        return r#"<div class="empty">none</div>"#.to_owned();
    }
    let rows: String = jobs
        .iter()
        .map(|job| {
            let issue = match (job["project"].as_str(), job["issue"].as_u64()) {
                (Some(project), Some(issue)) => format!("{} #{issue}", escape(project)),
                (Some(project), None) => escape(project),
                (None, Some(issue)) => format!("#{issue}"),
                (None, None) => r#"<span class="sub">-</span>"#.to_owned(),
            };
            let state = match (s(&job["phase"]), job["exit_code"].as_i64()) {
                ("ended", Some(0)) => pill("good", "exited 0"),
                ("ended", _) if !s(&job["state"]).is_empty() => pill("critical", s(&job["state"])),
                ("ended", _) => pill("idle", "collected"),
                ("running", _) => pill("running", "running"),
                ("queued", _) => pill("info", "queued"),
                _ => pill("idle", "not seen by fleet"),
            };
            let from = if truthy(&job["here"]) {
                "this host"
            } else {
                "fleet"
            };
            format!(
                r#"<tr><td class="mono" title="{0}">{0}</td><td>{1} <span class="chip">{from}</span></td><td>{2}</td><td>{issue}</td><td>{state}</td><td class="num">{3}</td><td class="num">{4}</td><td>{5}</td></tr>"#,
                e(&job["id"]),
                e(&job["device"]),
                e(&job["runner"]),
                duration(&job["wait_s"]),
                duration(&job["run_s"]),
                sample_time(&job["submitted_at"])
            )
        })
        .collect();
    format!(
        concat!(
            r#"<table><colgroup><col style="width:20%"><col style="width:17%"><col style="width:12%"><col>"#,
            r#"<col style="width:120px"><col style="width:64px"><col style="width:64px"><col style="width:90px"></colgroup>"#,
            "<tr><th scope=\"col\">Job</th><th scope=\"col\">Device</th><th scope=\"col\">Runner</th><th scope=\"col\">Issue</th><th scope=\"col\">State</th><th scope=\"col\">Wait</th><th scope=\"col\">Run</th><th scope=\"col\">Submitted</th></tr>{}</table>"
        ),
        rows
    )
}

/// This host's jobs and fleet's: queued, running, and the recent ones with their exit, wait and
/// run.
pub fn jobs_panel(snapshot: &Value) -> String {
    let view = &snapshot["jobs"];
    if view.is_null() {
        return String::new();
    }
    let jobs = list(&view["jobs"]);
    let phase = |name: &str| -> Vec<&Value> {
        jobs.iter()
            .filter(|job| s(&job["phase"]) == name)
            .take(JOBS_SHOWN)
            .collect()
    };
    let (queued, running) = (phase("queued"), phase("running"));
    let mut recent: Vec<&Value> = jobs
        .iter()
        .filter(|job| !matches!(s(&job["phase"]), "queued" | "running"))
        .collect();
    recent.sort_by(|a, b| s(&b["submitted_at"]).cmp(s(&a["submitted_at"])));
    recent.truncate(RECENT_SHOWN);
    let mut notes = String::new();
    for error in list(&view["errors"]) {
        write!(notes, r#"<li class="err">{}</li>"#, e(error)).ok();
    }
    let notes = if notes.is_empty() {
        String::new()
    } else {
        format!(r#"<ul class="list">{notes}</ul>"#)
    };
    let read = if !truthy(&view["configured"]) {
        r#"<div class="note">this host's job files only: FLEET_JOBS_CMD is not set</div>"#
            .to_owned()
    } else if truthy(&view["error"]) {
        format!(
            r#"<div class="err">last read failed: {}</div>"#,
            e(&view["error"])
        )
    } else {
        format!(
            r#"<div class="note">fleet read {}</div>"#,
            sample_time(&view["fetched_at"])
        )
    };
    format!(
        concat!(
            r#"<article class="panel"><h2 id="jobs-h">Jobs <span class="sub">{q} queued, {r} running</span></h2>"#,
            r#"<div class="hscroll" role="region" aria-labelledby="jobs-h"><h3>Queued</h3>{queued}"#,
            r#"<h3>Running</h3>{running}<h3>Recent</h3>{recent}</div>{notes}{read}</article>"#
        ),
        q = queued.len(),
        r = running.len(),
        queued = jobs_table(&queued),
        running = jobs_table(&running),
        recent = jobs_table(&recent),
        notes = notes,
        read = read,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HOSTILE: &str = "<img src=x onerror=alert(1)>";

    fn assert_escaped(html: &str) {
        assert!(!html.contains(HOSTILE), "{html}");
        assert!(!html.contains("<script>"), "{html}");
        assert!(
            html.contains("&lt;img src=x onerror=alert(1)&gt;"),
            "{html}"
        );
    }

    /// A snapshot holding one of every case the attention list reports, and one release hold
    /// that resolves on its own.
    fn troubled() -> Value {
        json!({
            "harness": {"paused": true, "paused_reason": "state/paused present"},
            "hold": "the build farm is down",
            "failed_ticks": [{"slot": "2", "exit": 1, "duration_s": 42, "agent": "claude", "model": "opus",
                              "at": "2026-11-29T10:00:00Z", "log": "tick-20261129T100000Z-slot2.log"}],
            "usage": {"available": true, "agents": [
                {"agent": "claude", "account": "work", "sign_in": {"state": "signed_out"}, "windows": [], "cap": 0}]},
            "accounts": {"accounts": [
                {"agent": "claude", "account": "work", "state": "signed-out", "sign_in": {"state": "signed_out"}},
                {"agent": "codex", "account": "home", "sign_in": {"state": "signed_in", "expires_at": "2026-11-30T12:00:00Z"},
                 "state": "ending", "days_left": 1},
                {"agent": "claude", "account": "old", "sign_in": {"state": "signed_in", "expires_at": "2026-11-20T12:00:00Z"},
                 "state": "ended", "days_left": -9},
                {"agent": "claude", "account": "calm", "sign_in": {"state": "signed_in", "expires_at": "2027-01-20T12:00:00Z"},
                 "state": "busy", "days_left": 52, "detail": "slot 2"}]},
            "fleet": {"devices": [{"name": "dev-b", "error": "unreachable: connection refused"}]},
            "machines": [{"name": "builder", "status": "down"}],
            "release": {"held": [{"issue": 44, "reason": "#43's code cannot be read: #43 has several branches"},
                                 {"issue": 45, "reason": "waits on #41"}]},
            "queue": {"groups": {"operator": [{"number": 39, "url": "https://example.com/i/39", "title": "Pick a driver"}]}},
        })
    }

    #[test]
    fn the_attention_list_holds_each_case_and_nothing_that_resolves_itself() {
        let panel = attention_panel(&troubled());
        for text in [
            "tick failed</span><span class=\"what\">slot 2 exited 1 after 42s on claude opus",
            r#"</time>; its log is <span class="mono">tick-20261129T100000Z-slot2.log</span></span>"#,
            "paused</span><span class=\"what\">state/paused present: resume with <span class=\"mono\">rm state/paused</span>",
            "held</span><span class=\"what\">the build farm is down",
            "signed out</span><span class=\"what\">claude@work allows no tick until it signs in again: <span class=\"mono\">khemoo accounts login claude@work</span>",
            "sign-in ending</span><span class=\"what\">codex@home in 1 day, at 11-30 12:00Z: <span class=\"mono\">khemoo accounts login codex@home</span>",
            "sign-in ended</span><span class=\"what\">claude@old at 11-20 12:00Z: <span class=\"mono\">khemoo accounts login claude@old</span>",
            "unreachable</span><span class=\"what\">dev-b: unreachable: connection refused",
            "down</span><span class=\"what\">builder",
            "release holds</span><span class=\"what\">#44 #43&#x27;s code cannot be read",
            "parked</span><span class=\"what\"><svg class=\"mark\" aria-hidden=\"true\"><use href=\"#gh-issue\"/></svg><a href=\"https://example.com/i/39\"",
            r##"<a href="#accounts">Accounts</a>"##,
            "10 to look at",
        ] {
            assert!(panel.contains(text), "{text}\n{panel}");
        }
        assert_eq!(
            panel.matches("signed out</span>").count(),
            1,
            "one seat, listed once"
        );
        assert!(!panel.contains("#45"), "a dependency wait needs nobody");
        assert!(
            !panel.contains("claude@calm"),
            "a busy account needs nobody"
        );
        let worst_last = panel.rfind("pill critical").unwrap_or(0);
        assert!(
            worst_last < panel.find("pill warning").unwrap_or(0),
            "the worst come first"
        );
        assert_eq!(attention_count(&troubled()), 10);
    }

    #[test]
    fn each_pause_says_how_to_resume_it() {
        let mut snapshot = json!({
            "harness": {"paused": true, "paused_reason": "no active bin/tick.sh cron line"},
            "projects": {"paused": true, "projects": [{"name": "api", "own": false, "paused": true}]},
        });
        let panel = attention_panel(&snapshot);
        for text in [
            r#"no active bin/tick.sh cron line: resume by adding or uncommenting the <span class="mono">bin/tick.sh</span> line in <span class="mono">crontab -e</span>"#,
            "no project starts a tick; resume by removing that line",
            r#"project api: resume by removing its <span class="mono">state/paused</span>"#,
        ] {
            assert!(panel.contains(text), "{text}\n{panel}");
        }
        snapshot["harness"]["paused_reason"] = json!("crontab unreadable");
        assert!(
            attention_panel(&snapshot).contains(r#"<span class="what">crontab unreadable</span>"#)
        );
    }

    #[test]
    fn a_device_cut_off_by_the_local_network_is_one_calm_line() {
        let mut snapshot = troubled();
        snapshot["fleet"]["local_network_down"] = json!(true);
        let panel = attention_panel(&snapshot);
        assert!(panel.contains("local network down"));
        assert!(!panel.contains("dev-b"));
    }

    #[test]
    fn nothing_to_look_at_reads_as_such() {
        let panel = attention_panel(&json!({}));
        assert!(panel.contains("Nothing needs you now"), "{panel}");
        assert!(
            panel.starts_with(r#"<article class="panel attention quiet">"#),
            "a calm line follows the figures: {panel}"
        );
        assert!(!attention_panel(&troubled()).contains("quiet"));
        assert_eq!(attention_count(&json!({})), 0);
    }

    #[test]
    fn every_attention_string_is_escaped() {
        let mut snapshot = troubled();
        snapshot["hold"] = json!(HOSTILE);
        snapshot["failed_ticks"][0]["log"] = json!(HOSTILE);
        snapshot["fleet"]["devices"][0]["name"] = json!(HOSTILE);
        snapshot["release"]["held"][0]["reason"] = json!(HOSTILE);
        snapshot["queue"]["groups"]["operator"][0]["url"] = json!("javascript:alert(1)");
        snapshot["accounts"]["accounts"][1]["account"] = json!(HOSTILE);
        snapshot["accounts"]["accounts"][2]["agent"] = json!(HOSTILE);
        let panel = attention_panel(&snapshot);
        assert_escaped(&panel);
        assert!(!panel.contains("javascript:"));
    }

    fn projects_snapshot(name: &str, reason: &str) -> Value {
        json!({"projects": {"error": null, "paused": true, "refused": [name], "errors": ["PROJECT_WEIGHT_x: 'y' is not a number"],
            "projects": [
                {"name": "web", "own": true, "weight": "2", "running": 3, "paused": false, "held": null, "claimable": 4,
                 "release": {"at": "2026-11-29T10:00:00Z", "cap": 3, "implementing": 2, "queued": 2,
                             "held": [{"issue": 41, "reason": reason}, {"issue": 42, "reason": "waits on the cap (2 implementing)"}]}},
                {"name": name, "own": false, "weight": "0.5", "running": 0, "paused": true, "held": reason, "claimable": null,
                 "release": null}]}})
    }

    #[test]
    fn projects_show_weight_running_counts_cap_and_held_issues() {
        let panel = projects_panel(&projects_snapshot("api", "overlaps #39 in lib.rs"));
        for text in [
            "Projects <span class=\"sub\">2 on this host, 3 running</span>",
            "<b>web</b> <span class=\"chip\">this dashboard</span>",
            "<td class=\"num\">3 <span class=\"sub\">/ 2</span></td><td class=\"num\">4</td><td class=\"num\">2</td><td class=\"num\">2 of 3</td>",
            "<span class=\"pill good\"><i></i>serving</span>",
            "<b>api</b>",
            "<td class=\"num\">-</td><td class=\"num\">-</td><td class=\"num\">-</td>",
            "<span class=\"pill warning\"><i></i>paused</span> <span class=\"pill warning\"><i></i>held: overlaps #39 in lib.rs</span>",
            "host paused",
            "api is not served",
            "PROJECT_WEIGHT_x",
            "<li><b>#41</b> overlaps #39 in lib.rs</li>",
            "<li><b>#42</b> waits on the cap (2 implementing)</li>",
        ] {
            assert!(panel.contains(text), "{text}\n{panel}");
        }
        assert!(projects_panel(&json!({})).is_empty());
        assert_escaped(&projects_panel(&projects_snapshot(HOSTILE, HOSTILE)));
    }

    fn seats_snapshot(account: &str) -> Value {
        json!({"usage": {"available": true, "pool_cap": 3, "width": 4, "room": 1, "agents": [
            {"agent": "claude", "account": account, "cap": 2, "running": 1, "share": "0.5", "seat_cap": 2, "cooling": true,
             "sign_in": {"state": "signed_in"}, "reading": {"state": "fresh"}, "age_s": 60,
             "windows": [{"name": "five_hour", "used_pct": 42.0, "resets_at": "2026-11-29T13:00:00Z", "cap": 2}]},
            {"agent": "codex", "cap": 1, "running": 0, "windows": [], "reading": {"state": "unmetered"}}]}})
    }

    #[test]
    fn seats_show_caps_host_limits_running_windows_and_sign_in() {
        let panel = seats_panel(&seats_snapshot("work"));
        for text in [
            "Seats <span class=\"sub\">pool at most 3 of 4, room for 1</span>",
            "<p class=\"flag sub\"><span>Model order: default</span></p>",
            "<b>claude@<wbr>work</b> <span class=\"pill warning\"><i></i>cooling</span>",
            "<td class=\"num\">1 <span class=\"sub\">of cap 2</span></td><td><span class=\"lines\"><span>share 0.5</span><span>SEAT_CAP 2</span></span></td>",
            "<div class=\"window\"><span class=\"lines\"><span>5-hour <b class=\"num\">42%</b></span><span>resets ",
            "<b style=\"width:42%\"></b>",
            "<span class=\"pill good\"><i></i>signed in</span>",
            "<b>codex</b></td><td class=\"num\">0 <span class=\"sub\">of cap 1</span></td><td><span class=\"sub\">-</span>",
            "unmetered",
        ] {
            assert!(panel.contains(text), "{text}\n{panel}");
        }
        assert_escaped(&seats_panel(&seats_snapshot(HOSTILE)));
        assert!(
            seats_panel(&json!({"usage": {"available": false, "error": "no TICK_MODELS"}}))
                .contains("usage unknown: no TICK_MODELS")
        );

        let mut snapshot = seats_snapshot("work");
        snapshot["accounts"] = json!({"accounts": [
            {"agent": "claude", "account": "work", "state": "ending", "days_left": 1,
             "sign_in": {"state": "signed_in", "expires_at": "2026-12-25T10:40:00Z"}},
            {"agent": "claude", "account": "home", "state": "ready", "days_left": 30,
             "sign_in": {"state": "signed_in", "expires_at": "2027-01-30T10:40:00Z"}}]});
        let panel = seats_panel(&snapshot);
        assert!(
            panel.contains(r#"<span class="pill warning"><i></i>ends in 1 day</span> <span class="sub nowrap">12-25 10:40Z</span>"#),
            "{panel}"
        );
        assert!(
            !panel.contains("01-30"),
            "another account's sign-in: {panel}"
        );
    }

    fn leases_snapshot(text: &str) -> Value {
        json!({"fleet_leases": {"available": true, "error": null, "fetched_at": "2026-11-29T10:00:00Z", "devices": [
            {"name": "dev-a", "error": null,
             "resources": [{"name": "gpu0", "kind": "gpu", "slots": 2, "held": 2, "waiting": 3, "max_hold_s": 3600}],
             "leases": [
                {"resource": "gpu0", "slot": 0, "expires_at": "2026-11-29T10:02:00Z", "expires_in_s": 90,
                 "holder": "0123456789abcdef0123", "project": text, "issue": 41, "kept": false},
                {"resource": "gpu0", "slot": 1, "expires_at": "2026-11-29T09:58:00Z", "expires_in_s": -10,
                 "holder": text, "project": null, "issue": null, "kept": true}]},
            {"name": text, "error": "not_supported: this fleetd keeps no leases", "resources": [], "leases": []}]}})
    }

    #[test]
    fn fleet_leases_show_each_holder_as_the_role_allows_with_expiry_kept_and_waiting() {
        let panel = fleet_leases_panel(&leases_snapshot("web"));
        for text in [
            "Fleet leases <span class=\"sub\">2 held on 2 devices</span>",
            "<td>dev-a</td><td>gpu0</td><td><span class=\"chip\">gpu</span></td><td class=\"num\">2 of 2</td><td><span class=\"pill warning\"><i></i>3 waiting</span></td><td class=\"num\">1h00m</td>",
            "<td class=\"mono\" title=\"0123456789abcdef0123\">0123456789ab</td><td>web #41</td><td><span title=\"2026-11-29T10:02:00Z\">in 1m</span>",
            "hidden from this role",
            "kept past its expiry",
            "not_supported: this fleetd keeps no leases",
        ] {
            assert!(panel.contains(text), "{text}\n{panel}");
        }
        assert!(fleet_leases_panel(&json!({})).is_empty());
        assert_escaped(&fleet_leases_panel(&leases_snapshot(HOSTILE)));
    }

    fn jobs_snapshot(text: &str) -> Value {
        let job = |id: &str, phase: Value, state: &str, exit: Value, here: bool| {
            json!({"id": id, "device": "dev-a", "runner": "bench", "project": "web", "issue": 41, "phase": phase,
                   "state": state, "exit_code": exit, "submitted_at": "2026-11-29T09:00:00Z", "wait_s": 30, "run_s": 600,
                   "collected": false, "here": here})
        };
        json!({"jobs": {"configured": true, "error": null, "fetched_at": "2026-11-29T10:00:00Z", "errors": [text],
            "jobs": [
                job("h-1-queued", json!("queued"), "", Value::Null, true),
                job("h-2-running", json!("running"), "", Value::Null, true),
                job("h-3-done", json!("ended"), "exited 0", json!(0), true),
                job(text, json!("ended"), "exited 3", json!(3), false),
                job("h-5-unseen", Value::Null, "", Value::Null, true)]}})
    }

    #[test]
    fn jobs_show_queued_running_and_recent_with_exit_wait_and_run() {
        let panel = jobs_panel(&jobs_snapshot("dev-c: unreachable"));
        for text in [
            "Jobs <span class=\"sub\">1 queued, 1 running</span>",
            "<h3>Queued</h3><table>",
            "h-1-queued</td><td>dev-a <span class=\"chip\">this host</span></td><td>bench</td><td>web #41</td><td><span class=\"pill info\"><i></i>queued</span></td><td class=\"num\">30s</td><td class=\"num\">10m</td>",
            "<span class=\"pill good\"><i></i>running</span>",
            "<span class=\"pill good\"><i></i>exited 0</span>",
            "<span class=\"chip\">fleet</span>",
            "<span class=\"pill critical\"><i></i>exited 3</span>",
            "not seen by fleet",
            "dev-c: unreachable",
            "fleet read",
        ] {
            assert!(panel.contains(text), "{text}\n{panel}");
        }
        let queued = panel.find("<h3>Queued").unwrap_or(0);
        assert!(queued < panel.find("<h3>Running").unwrap_or(0));
        assert!(panel.find("<h3>Running").unwrap_or(0) < panel.find("<h3>Recent").unwrap_or(0));
        let mut local = jobs_snapshot("x");
        local["jobs"]["configured"] = json!(false);
        assert!(jobs_panel(&local).contains("this host's job files only"));
        assert!(jobs_panel(&json!({})).is_empty());
        assert_escaped(&jobs_panel(&jobs_snapshot(HOSTILE)));
    }
}
