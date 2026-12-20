//! Renders a snapshot as the dashboard page and its independently refreshable sections.
//!
//! Values from the snapshot are HTML-escaped; status always pairs a shape and a word with its
//! colour.

// The page is many small fragments; collecting each formatted piece reads clearest.
#![allow(clippy::format_collect)]

use std::fmt::Write as _;

use serde_json::Value;

use super::collector::{entry_label, wall_clock};
use super::panels;
use super::snapshot::SOURCE_ORDER;
use super::text::{clip, float_g, float_repr, optional_int, parse_iso, sha256_hex, utc};

const SPARK_WIDTH: f64 = 240.0;
const SPARK_HEIGHT: f64 = 34.0;
const SPARK_HIT_BUCKETS: usize = 48;
const STYLE: &str = concat!("\n", include_str!("dashboard.css"));
const QUEUE_TITLES: [(&str, &str); 5] = [
    ("running", "Running"),
    ("claimable", "Claimable"),
    ("operator", "Waiting on the operator"),
    ("signoff", "Waiting for sign-off"),
    ("other", "Everything else"),
];

pub(super) fn status_level(status: &str) -> Option<&'static str> {
    Some(match status {
        "ok" | "alive" | "running" => "good",
        "held" => "info",
        "free" | "unknown" => "idle",
        "orphan" | "down" => "critical",
        // Paused stops every tick until someone resumes it, so it warns wherever it shows.
        "slow" | "paused" => "warning",
        "demoted" => "serious",
        _ => return None,
    })
}

/// A value as text: `None`, `True` and `False`, a whole float with `.0`.
pub(super) fn text_of(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => match (number.as_i64(), number.as_u64(), number.as_f64()) {
            (Some(integer), _, _) => integer.to_string(),
            (_, Some(integer), _) => integer.to_string(),
            (_, _, Some(float)) => float_repr(float),
            _ => number.to_string(),
        },
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

pub(super) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// `value`, or `default` when the value is null, false, zero or empty.
fn or<'v>(value: &'v Value, default: &'v Value) -> &'v Value {
    if truthy(value) { value } else { default }
}

/// HTML-escaped text for element and attribute content.
pub fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#x27;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// A value as text, escaped for the page.
pub(super) fn t(value: &Value) -> String {
    escape(&text_of(value))
}

/// A snapshot value, escaped; none reads as an empty string.
pub(super) fn e(value: &Value) -> String {
    if value.is_null() {
        String::new()
    } else {
        escape(&text_of(value))
    }
}

pub(super) fn s(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

pub(super) fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

// Each agent's mark, drawn once and referenced by `agent_mark`. Claude's and OpenAI's (Codex) are
// from Simple Icons (CC0); Antigravity's (agy) is from LobeHub Icons (MIT, Copyright (c) LobeHub).
const AGENT_MARKS: &str = concat!(
    r#"<svg class="sprite" aria-hidden="true">"#,
    r#"<symbol id="mark-claude" viewBox="0 0 24 24"><path d="m4.7144 15.9555 4.7174-2.6471.079-.2307-.079-.1275h-.2307l-.7893-.0486-2.6956-.0729-2.3375-.0971-2.2646-.1214-.5707-.1215-.5343-.7042.0546-.3522.4797-.3218.686.0608 1.5179.1032 2.2767.1578 1.6514.0972 2.4468.255h.3886l.0546-.1579-.1336-.0971-.1032-.0972L6.973 9.8356l-2.55-1.6879-1.3356-.9714-.7225-.4918-.3643-.4614-.1578-1.0078.6557-.7225.8803.0607.2246.0607.8925.686 1.9064 1.4754 2.4893 1.8336.3643.3035.1457-.1032.0182-.0728-.164-.2733-1.3539-2.4467-1.445-2.4893-.6435-1.032-.17-.6194c-.0607-.255-.1032-.4674-.1032-.7285L6.287.1335 6.6997 0l.9957.1336.419.3642.6192 1.4147 1.0018 2.2282 1.5543 3.0296.4553.8985.2429.8318.091.255h.1579v-.1457l.1275-1.706.2368-2.0947.2307-2.6957.0789-.7589.3764-.9107.7468-.4918.5828.2793.4797.686-.0668.4433-.2853 1.8517-.5586 2.9021-.3643 1.9429h.2125l.2429-.2429.9835-1.3053 1.6514-2.0643.7286-.8196.85-.9046.5464-.4311h1.0321l.759 1.1293-.34 1.1657-1.0625 1.3478-.8804 1.1414-1.2628 1.7-.7893 1.36.0729.1093.1882-.0183 2.8535-.607 1.5421-.2794 1.8396-.3157.8318.3886.091.3946-.3278.8075-1.967.4857-2.3072.4614-3.4364.8136-.0425.0304.0486.0607 1.5482.1457.6618.0364h1.621l3.0175.2247.7892.522.4736.6376-.079.4857-1.2142.6193-1.6393-.3886-3.825-.9107-1.3113-.3279h-.1822v.1093l1.0929 1.0686 2.0035 1.8092 2.5075 2.3314.1275.5768-.3218.4554-.34-.0486-2.2039-1.6575-.85-.7468-1.9246-1.621h-.1275v.17l.4432.6496 2.3436 3.5214.1214 1.0807-.17.3521-.6071.2125-.6679-.1214-1.3721-1.9246L14.38 17.959l-1.1414-1.9428-.1397.079-.674 7.2552-.3156.3703-.7286.2793-.6071-.4614-.3218-.7468.3218-1.4753.3886-1.9246.3157-1.53.2853-1.9004.17-.6314-.0121-.0425-.1397.0182-1.4328 1.9672-2.1796 2.9446-1.7243 1.8456-.4128.164-.7164-.3704.0667-.6618.4008-.5889 2.386-3.0357 1.4389-1.882.929-1.0868-.0062-.1579h-.0546l-6.3385 4.1164-1.1293.1457-.4857-.4554.0608-.7467.2307-.2429 1.9064-1.3114Z"/></symbol>"#,
    r#"<symbol id="mark-codex" viewBox="0 0 24 24"><path d="M22.2819 9.8211a5.9847 5.9847 0 0 0-.5157-4.9108 6.0462 6.0462 0 0 0-6.5098-2.9A6.0651 6.0651 0 0 0 4.9807 4.1818a5.9847 5.9847 0 0 0-3.9977 2.9 6.0462 6.0462 0 0 0 .7427 7.0966 5.98 5.98 0 0 0 .511 4.9107 6.051 6.051 0 0 0 6.5146 2.9001A5.9847 5.9847 0 0 0 13.2599 24a6.0557 6.0557 0 0 0 5.7718-4.2058 5.9894 5.9894 0 0 0 3.9977-2.9001 6.0557 6.0557 0 0 0-.7475-7.0729zm-9.022 12.6081a4.4755 4.4755 0 0 1-2.8764-1.0408l.1419-.0804 4.7783-2.7582a.7948.7948 0 0 0 .3927-.6813v-6.7369l2.02 1.1686a.071.071 0 0 1 .038.052v5.5826a4.504 4.504 0 0 1-4.4945 4.4944zm-9.6607-4.1254a4.4708 4.4708 0 0 1-.5346-3.0137l.142.0852 4.783 2.7582a.7712.7712 0 0 0 .7806 0l5.8428-3.3685v2.3324a.0804.0804 0 0 1-.0332.0615L9.74 19.9502a4.4992 4.4992 0 0 1-6.1408-1.6464zM2.3408 7.8956a4.485 4.485 0 0 1 2.3655-1.9728V11.6a.7664.7664 0 0 0 .3879.6765l5.8144 3.3543-2.0201 1.1685a.0757.0757 0 0 1-.071 0l-4.8303-2.7865A4.504 4.504 0 0 1 2.3408 7.872zm16.5963 3.8558L13.1038 8.364 15.1192 7.2a.0757.0757 0 0 1 .071 0l4.8303 2.7913a4.4944 4.4944 0 0 1-.6765 8.1042v-5.6772a.79.79 0 0 0-.407-.667zm2.0107-3.0231l-.142-.0852-4.7735-2.7818a.7759.7759 0 0 0-.7854 0L9.409 9.2297V6.8974a.0662.0662 0 0 1 .0284-.0615l4.8303-2.7866a4.4992 4.4992 0 0 1 6.6802 4.66zM8.3065 12.863l-2.02-1.1638a.0804.0804 0 0 1-.038-.0567V6.0742a4.4992 4.4992 0 0 1 7.3757-3.4537l-.142.0805L8.704 5.459a.7948.7948 0 0 0-.3927.6813zm1.0976-2.3654l2.602-1.4998 2.6069 1.4998v2.9994l-2.5974 1.4997-2.6067-1.4997Z"/></symbol>"#,
    r#"<symbol id="mark-agy" viewBox="0 0 24 24"><path fill-rule="evenodd" d="M21.751 22.607c1.34 1.005 3.35.335 1.508-1.508C17.73 15.74 18.904 1 12.037 1 5.17 1 6.342 15.74.815 21.1c-2.01 2.009.167 2.511 1.507 1.506 5.192-3.517 4.857-9.714 9.715-9.714 4.857 0 4.522 6.197 9.714 9.715z"/></symbol>"#,
    "</svg>"
);

// GitHub's mark and its issue, pull request and merged marks, from Primer Octicons (MIT, Copyright
// (c) GitHub, Inc.), drawn once and referenced by `issue_link` and the GitHub panels' headings.
const GITHUB_MARKS: &str = concat!(
    r#"<svg class="sprite" aria-hidden="true">"#,
    r#"<symbol id="gh-github" viewBox="0 0 16 16"><path d="M6.766 11.328c-2.063-.25-3.516-1.734-3.516-3.656 0-.781.281-1.625.75-2.188-.203-.515-.172-1.609.063-2.062.625-.078 1.468.25 1.968.703.594-.187 1.219-.281 1.985-.281.765 0 1.39.094 1.953.265.484-.437 1.344-.765 1.969-.687.218.422.25 1.515.046 2.047.5.593.766 1.39.766 2.203 0 1.922-1.453 3.375-3.547 3.64.531.344.89 1.094.89 1.954v1.625c0 .468.391.734.86.547C13.781 14.359 16 11.53 16 8.03 16 3.61 12.406 0 7.984 0 3.563 0 0 3.61 0 8.031a7.88 7.88 0 0 0 5.172 7.422c.422.156.828-.125.828-.547v-1.25c-.219.094-.5.156-.75.156-1.031 0-1.64-.562-2.078-1.609-.172-.422-.36-.672-.719-.719-.187-.015-.25-.093-.25-.187 0-.188.313-.328.625-.328.453 0 .844.281 1.25.86.313.452.64.655 1.031.655s.641-.14 1-.5c.266-.265.47-.5.657-.656"/></symbol>"#,
    r#"<symbol id="gh-issue" viewBox="0 0 16 16"><path d="M8 9.5a1.5 1.5 0 1 0 0-3 1.5 1.5 0 0 0 0 3Z"/><path d="M8 0a8 8 0 1 1 0 16A8 8 0 0 1 8 0ZM1.5 8a6.5 6.5 0 1 0 13 0 6.5 6.5 0 0 0-13 0Z"/></symbol>"#,
    r#"<symbol id="gh-pull" viewBox="0 0 16 16"><path d="M1.5 3.25a2.25 2.25 0 1 1 3 2.122v5.256a2.251 2.251 0 1 1-1.5 0V5.372A2.25 2.25 0 0 1 1.5 3.25Zm5.677-.177L9.573.677A.25.25 0 0 1 10 .854V2.5h1A2.5 2.5 0 0 1 13.5 5v5.628a2.251 2.251 0 1 1-1.5 0V5a1 1 0 0 0-1-1h-1v1.646a.25.25 0 0 1-.427.177L7.177 3.427a.25.25 0 0 1 0-.354ZM3.75 2.5a.75.75 0 1 0 0 1.5.75.75 0 0 0 0-1.5Zm0 9.5a.75.75 0 1 0 0 1.5.75.75 0 0 0 0-1.5Zm8.25.75a.75.75 0 1 0 1.5 0 .75.75 0 0 0-1.5 0Z"/></symbol>"#,
    r#"<symbol id="gh-merged" viewBox="0 0 16 16"><path d="M5.45 5.154A4.25 4.25 0 0 0 9.25 7.5h1.378a2.251 2.251 0 1 1 0 1.5H9.25A5.734 5.734 0 0 1 5 7.123v3.505a2.25 2.25 0 1 1-1.5 0V5.372a2.25 2.25 0 1 1 1.95-.218ZM4.25 13.5a.75.75 0 1 0 0-1.5.75.75 0 0 0 0 1.5Zm8.5-4.5a.75.75 0 1 0 0-1.5.75.75 0 0 0 0 1.5ZM5 3.25a.75.75 0 1 0 0 .005V3.25Z"/></symbol>"#,
    "</svg>"
);

/// The mark of a known agent, to put before its name; nothing for any other.
pub(super) fn agent_mark(agent: &str) -> &'static str {
    match agent {
        "claude" => r##"<svg class="mark" aria-hidden="true"><use href="#mark-claude"/></svg>"##,
        "codex" => r##"<svg class="mark" aria-hidden="true"><use href="#mark-codex"/></svg>"##,
        "agy" => r##"<svg class="mark" aria-hidden="true"><use href="#mark-agy"/></svg>"##,
        _ => "",
    }
}

pub(super) fn pill(level: &str, text: &str) -> String {
    format!(
        r#"<span class="pill {}"><i></i>{}</span>"#,
        escape(status_level(level).unwrap_or(level)),
        escape(text)
    )
}

/// Each non-empty part on a line of its own. Callers escape the parts: they are inserted as HTML.
pub(super) fn lines(parts: impl IntoIterator<Item = String>) -> String {
    let parts: String = parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .map(|part| format!("<span>{part}</span>"))
        .collect();
    format!(r#"<span class="lines">{parts}</span>"#)
}

/// An issue's or PR's number, linked, after GitHub's mark for it: a PR's URL holds `/pull/`.
pub(super) fn issue_link(number: &Value, url: &Value) -> String {
    let kind = if url.as_str().is_some_and(|url| url.contains("/pull/")) {
        "gh-pull"
    } else {
        "gh-issue"
    };
    reference(number, url, kind)
}

/// True when the GitHub panels read more than one project.
pub(super) fn many_projects(snapshot: &Value) -> bool {
    list(&snapshot["queue"]["projects"]).len() > 1
}

/// The attribute a client-side filter shows or hides an issue's or PR's row by.
pub(super) fn project_attribute(item: &Value) -> String {
    format!(r#" data-project="{}""#, e(&item["project"]))
}

/// An issue's or PR's project before its number, while the page reads more than one.
pub(super) fn project_prefix(item: &Value, many: bool) -> String {
    if many && truthy(&item["project"]) {
        format!(r#"<span class="sub">{}</span> "#, e(&item["project"]))
    } else {
        String::new()
    }
}

/// The repository the GitHub panels read, linked to its page: `OWNER/NAME` on github.com,
/// `HOST/OWNER/NAME` on that host; any other value as text. Over several projects, how many.
fn repo_name(snapshot: &Value) -> String {
    if many_projects(snapshot) {
        return format!("{} projects", list(&snapshot["queue"]["projects"]).len());
    }
    let repo = s(&snapshot["repo"]);
    let parts: Vec<&str> = repo.split('/').collect();
    // Only names of these characters reach a link, so the URL needs no escaping.
    let plain = parts.iter().all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    });
    let page = match (plain, parts.as_slice()) {
        (true, [owner, name]) => format!("https://github.com/{owner}/{name}"),
        (true, [host, owner, name]) => format!("https://{host}/{owner}/{name}"),
        _ => return escape(repo),
    };
    let name = parts[parts.len() - 2..].join("/");
    format!(r#"<a href="{page}" target="_blank" rel="noopener noreferrer">{name}</a>"#)
}

/// A merged PR's number, linked, after GitHub's merged mark.
fn merged_link(number: &Value, url: &Value) -> String {
    reference(number, url, "gh-merged")
}

fn reference(number: &Value, url: &Value, kind: &str) -> String {
    if number.is_null() {
        return String::new();
    }
    let mark = github_mark(kind);
    // Only an https URL becomes a link: a `javascript:` or `data:` one must not run on a click.
    if url.as_str().is_some_and(|url| url.starts_with("https://")) {
        return format!(
            r#"{mark}<a href="{}" target="_blank" rel="noopener noreferrer">#{}</a>"#,
            e(url),
            e(number)
        );
    }
    format!("{mark}#{}", e(number))
}

pub(super) fn github_mark(kind: &str) -> String {
    format!(r##"<svg class="mark" aria-hidden="true"><use href="#{kind}"/></svg>"##)
}

fn issue_ref(issue: &Value, holder: &Value) -> String {
    if issue.is_null() {
        e(or(holder, &Value::String(String::new()))).clone()
    } else {
        format!("{}#{}", github_mark("gh-issue"), e(issue))
    }
}

/// `45s`, `12m`, `3h05m` or `2d04h`; `-` when unknown.
pub(super) fn duration(seconds: &Value) -> String {
    let Some(seconds) = seconds
        .as_f64()
        .or_else(|| seconds.as_str().and_then(|text| text.parse().ok()))
    else {
        return "-".to_owned();
    };
    #[allow(clippy::cast_possible_truncation)]
    let total = (seconds as i64).max(0);
    if total < 60 {
        format!("{total}s")
    } else if total < 3600 {
        format!("{}m", total / 60)
    } else if total < 86400 {
        format!("{}h{:02}m", total / 3600, (total % 3600) / 60)
    } else {
        format!("{}d{:02}h", total / 86400, (total % 86400) / 3600)
    }
}

/// `HH:MMZ`, prefixed with `MM-DD` when not today (UTC).
fn clock_epoch(epoch: f64, seconds: bool) -> String {
    let moment = utc(epoch);
    let today = moment.date() == utc(wall_clock()).date();
    let clock = if seconds {
        format!(
            "{:02}:{:02}:{:02}Z",
            moment.hour(),
            moment.minute(),
            moment.second()
        )
    } else {
        format!("{:02}:{:02}Z", moment.hour(), moment.minute())
    };
    if today {
        clock
    } else {
        format!(
            "{:02}-{:02} {clock}",
            u8::from(moment.month()),
            moment.day()
        )
    }
}

/// The clock of an ISO time, or `-`.
pub(super) fn clock(iso_text: &Value, seconds: bool) -> String {
    let epoch = iso_text
        .as_str()
        .filter(|text| !text.is_empty())
        .and_then(parse_iso)
        .unwrap_or(0.0);
    if epoch == 0.0 {
        "-".to_owned()
    } else {
        clock_epoch(epoch, seconds)
    }
}

pub(super) fn number(value: &Value, decimals: usize) -> String {
    value
        .as_f64()
        .map_or_else(|| "-".to_owned(), |value| format!("{value:.decimals$}"))
}

fn number_of(value: f64, decimals: usize) -> String {
    format!("{value:.decimals$}")
}

pub(super) fn percent(value: &Value) -> String {
    value
        .as_f64()
        .map_or_else(|| "-".to_owned(), |value| format!("{value:.0}%"))
}

fn gb(megabytes: &Value) -> String {
    megabytes
        .as_f64()
        .map_or_else(|| "-".to_owned(), |value| format!("{:.1}", value / 1024.0))
}

fn bytes_gb(count: &Value) -> String {
    count.as_f64().map_or_else(
        || "-".to_owned(),
        |value| format!("{:.1}", value / 1_073_741_824.0),
    )
}

pub(super) fn short_host(host: &str) -> &str {
    host.split_once('@').map_or(host, |(_, name)| name)
}

/// A timestamp the client can display as an age.
pub(super) fn sample_time(stamp: &Value) -> String {
    if !truthy(stamp) {
        return "-".to_owned();
    }
    format!(
        r#"<time datetime="{0}" title="{0}">{1}</time>"#,
        e(stamp),
        clock(stamp, true)
    )
}

fn query_of(access_token: &str) -> String {
    if access_token.is_empty() {
        return String::new();
    }
    let mut query = "?t=".to_owned();
    for byte in access_token.bytes() {
        if byte.is_ascii_alphanumeric() || b"_.-~".contains(&byte) {
            query.push(char::from(byte));
        } else {
            write!(query, "%{byte:02X}").ok();
        }
    }
    query
}

/// The page's views, in the navigation's order: each one's anchor, its name and the sections it
/// shows. A view is listed while any of its sections has content.
const VIEWS: [(&str, &str, &[&str]); 13] = [
    // Attention leads while it lists anything; with nothing, its calm line moves after the figures.
    ("overview", "Overview", &["attention", "header"]),
    ("ticks", "Ticks", &["ticks"]),
    ("queue", "Queue", &["queue", "pulls", "landings"]),
    ("projects", "Projects", &["projects"]),
    ("seats", "Seats", &["seats"]),
    (
        "devices",
        "Devices",
        &["machines", "fleet_devices", "fleet_sessions"],
    ),
    ("leases", "Leases", &["leases", "fleet_leases"]),
    ("jobs", "Jobs", &["jobs"]),
    ("records", "Records", &["records"]),
    ("accounts", "Accounts", &["accounts"]),
    ("supervisor", "Supervisor", &["supervisor"]),
    ("flow", "Flow", &["flow"]),
    ("logs", "Logs", &["stalls", "allocator", "sources"]),
];

/// The units a browser can update independently: section names and escaped HTML in display
/// order.
pub fn sections(snapshot: &Value, access_token: &str) -> Vec<(String, String)> {
    let query = query_of(access_token);
    let mut sections = vec![
        ("masthead".to_owned(), masthead(snapshot)),
        ("header".to_owned(), header(snapshot)),
        ("attention".to_owned(), panels::attention_panel(snapshot)),
    ];
    for machine in list(&snapshot["machines"]) {
        let key = sha256_hex(s(&machine["key"]).as_bytes());
        sections.push((format!("machine-{key}"), machine_card(machine, snapshot)));
    }
    sections.extend([
        ("ticks".to_owned(), ticks_panel(snapshot)),
        ("leases".to_owned(), leases_panel(snapshot)),
        ("fleet_devices".to_owned(), fleet_devices_panel(snapshot)),
        ("fleet_sessions".to_owned(), fleet_sessions_panel(snapshot)),
        ("queue".to_owned(), queue_section(snapshot)),
        ("pulls".to_owned(), pulls_panel(snapshot)),
        ("landings".to_owned(), landings_panel(snapshot)),
        ("stalls".to_owned(), stalls_panel(snapshot)),
        ("allocator".to_owned(), allocator_panel(snapshot)),
        ("supervisor".to_owned(), supervisor_panel(snapshot)),
        ("flow".to_owned(), flow_section(snapshot)),
        ("seats".to_owned(), panels::seats_panel(snapshot)),
        ("sources".to_owned(), sources_footer(snapshot, &query)),
    ]);
    // A panel whose source is off leaves the page and its section list as they were without it.
    for (key, render) in [
        ("accounts", accounts_panel as fn(&Value) -> String),
        ("records", records_panel),
        ("projects", panels::projects_panel),
        ("fleet_leases", panels::fleet_leases_panel),
        ("jobs", panels::jobs_panel),
    ] {
        if !snapshot[key].is_null() {
            sections.push((key.to_owned(), render(snapshot)));
        }
    }
    let nav = navigation(&sections, panels::attention_count(snapshot));
    sections.insert(0, ("nav".to_owned(), nav));
    sections
}

/// The views' links, each a plain anchor: without the page's script every view shows, stacked,
/// and a link scrolls to its view.
fn navigation(sections: &[(String, String)], attention: usize) -> String {
    let shown = |names: &[&str]| {
        sections.iter().any(|(name, body)| {
            !body.is_empty()
                && names.iter().any(|wanted| {
                    name == wanted || (*wanted == "machines" && name.starts_with("machine-"))
                })
        })
    };
    let links: String = VIEWS
        .iter()
        .filter(|(_, _, names)| shown(names))
        .map(|(id, label, _)| {
            let count = if *id == "overview" && attention > 0 {
                format!(
                    r#"<span class="count" aria-label="{attention} to look at">{attention}</span>"#
                )
            } else {
                String::new()
            };
            format!(r##"<li><a href="#{id}">{label}{count}</a></li>"##)
        })
        .collect();
    format!("<ul>{links}</ul>")
}

/// The whole page.
#[cfg(test)]
pub fn render(snapshot: &Value, refresh_s: u64, access_token: &str) -> String {
    document(
        &sections(snapshot, access_token),
        &[],
        refresh_s,
        access_token,
        s(&snapshot["title"]),
    )
}

/// Wraps the prepared sections in the initial document: the navigation beside the views, each
/// view its sections in order. A section left out of the list leaves its slot off the page.
pub fn document(
    sections: &[(String, String)],
    versions: &[(String, String)],
    refresh_s: u64,
    access_token: &str,
    title: &str,
) -> String {
    let query = query_of(access_token);
    let slot = |name: &str| -> String {
        let Some((_, body)) = sections.iter().find(|(section, _)| section == name) else {
            return String::new();
        };
        let version = versions
            .iter()
            .find(|(section, _)| section == name)
            .map_or("", |(_, version)| version.as_str());
        format!(r#"<div data-section="{name}" data-version="{version}">{body}</div>"#)
    };
    let views: String = VIEWS
        .iter()
        .map(|(id, label, names)| {
            let body = names
                .iter()
                .map(|name| {
                    if *name == "machines" {
                        let machines: String = sections
                            .iter()
                            .filter(|(section, _)| section.starts_with("machine-"))
                            .map(|(section, _)| slot(section))
                            .collect();
                        format!(r#"<div class="grid machines">{machines}</div>"#)
                    } else {
                        slot(name)
                    }
                })
                .collect::<String>();
            if body.is_empty() {
                return String::new();
            }
            format!(
                r#"<section class="view" id="{id}" aria-label="{label}" tabindex="-1">{body}</section>"#
            )
        })
        .collect();
    format!(
        concat!(
            r#"<!doctype html><html lang="en"><head><meta charset="utf-8">"#,
            r#"<meta name="viewport" content="width=device-width,initial-scale=1">"#,
            r#"<noscript><meta http-equiv="refresh" content="{refresh};url=/{query}"></noscript>"#,
            r#"<meta name="referrer" content="no-referrer"><link rel="icon" href="data:,">"#,
            "<title>{title}</title>",
            r#"<style>{style}</style><script defer src="/dashboard.js{query}"></script></head>"#,
            r##"<body data-refresh="{refresh}">{marks}{github_marks}<a class="skip" href="#main">Skip to content</a>"##,
            r#"<div class="shell"><nav class="side" aria-label="Views">"#,
            // Shown by the page script, which keeps the choice; without it the sidebar stays open.
            r#"<button class="pin" type="button" aria-pressed="true" aria-label="Keep the sidebar open" title="Keep the sidebar open" hidden>"#,
            r#"<svg viewBox="0 0 24 24" width="16" height="16" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round">"#,
            r#"<path class="head" d="M10 3v6l-3 4h10l-3-4V3z"/><path d="M8 3h8M12 13v8"/></svg></button>{nav}</nav>"#,
            r#"<main id="main" tabindex="-1">{masthead}{views}</main></div></body></html>"#
        ),
        refresh = refresh_s,
        query = query,
        title = escape(if title.is_empty() {
            "Harness status"
        } else {
            title
        }),
        style = STYLE,
        marks = AGENT_MARKS,
        github_marks = GITHUB_MARKS,
        nav = slot("nav"),
        masthead = slot("masthead"),
        views = views,
    )
}

/// A headline number with its label above and its detail under it. Callers escape all three:
/// `detail` is inserted as HTML.
fn figure(label: &str, value: &str, detail: &str) -> String {
    format!(
        r#"<div class="figure"><span class="k">{label}</span><span class="v num">{value}</span>{detail}</div>"#
    )
}

/// The page's title over every view: the dashboard's title and the repository it reads, whether
/// the harness runs, and when the snapshot was taken.
fn masthead(snapshot: &Value) -> String {
    let harness = &snapshot["harness"];
    // Why it is paused or held is the attention list's to say; here only the state shows.
    let (level, label) = if truthy(&harness["paused"]) || truthy(&snapshot["projects"]["paused"]) {
        ("warning", "Paused")
    } else if truthy(&snapshot["hold"]) {
        ("warning", "Held")
    } else {
        ("good", "Running")
    };
    let title = s(&snapshot["title"]);
    format!(
        concat!(
            r#"<div class="masthead"><h1>{title} <span class="repo">{repo}</span></h1>"#,
            r#"<span class="pill {level} state"><i></i>{label}</span>"#,
            r#"<span class="sub num updated">updated {updated}</span>"#,
            // Filled and shown by the page script, which converts every UTC clock on the page into
            // the zone picked here and names it; without the script the page stays in UTC.
            r#"<label class="zone" data-keep hidden><span class="zone-name"></span>"#,
            r#"<select class="tz" aria-label="Time zone"></select></label></div>"#
        ),
        title = escape(if title.is_empty() {
            "Harness status"
        } else {
            title
        }),
        repo = repo_name(snapshot),
        level = level,
        label = label,
        updated = clock(&snapshot["generated_at"], true),
    )
}

/// Each live tick's issue and model, a line each, linked to the Ticks view; nothing while none runs.
fn live_list(snapshot: &Value) -> String {
    let items: String = list(&snapshot["ticks"])
        .iter()
        .map(|tick| {
            let issue = if !tick["issue"].is_null() {
                format!("#{}", e(&tick["issue"]))
            } else if truthy(&tick["choosing"]) {
                "choosing an issue".to_owned()
            } else {
                "issue unknown".to_owned()
            };
            let kind = s(&tick["kind"]);
            let model = format!(
                "{}{}",
                tick["model_label"].as_str().unwrap_or("?"),
                if kind.is_empty() || kind == "work" {
                    String::new()
                } else {
                    format!(" {kind}")
                }
            );
            format!(
                r##"<li><a href="#ticks">{issue} <span class="sub">{}{}</span></a></li>"##,
                agent_mark(s(&tick["agent"])),
                escape(&model)
            )
        })
        .collect();
    if items.is_empty() {
        return String::new();
    }
    format!(r#"<ul class="live" aria-label="Live ticks">{items}</ul>"#)
}

/// The overview's figures: live ticks, work waiting, the pool, usage windows and sign-ins.
fn header(snapshot: &Value) -> String {
    let harness = &snapshot["harness"];
    let allowed = if harness["last_allowed"].is_null() {
        String::new()
    } else {
        format!(
            r#"<span class="note">allocator allowed {} at {}</span>"#,
            t(&harness["last_allowed"]),
            clock(&harness["last_allowed_at"], false)
        )
    };
    let ticks = figure(
        "Ticks live",
        &t(or(&harness["live_ticks"], &Value::from(0))),
        &format!("{allowed}{}", live_list(snapshot)),
    );
    let count_note = if truthy(&harness["waiting_count_from_failing_read"]) {
        r#"<span class="note">at the last good read</span>"#
    } else {
        ""
    };
    let idle = if truthy(&harness["work_waiting"]) {
        pill("warning", "work waiting, slots idle")
    } else {
        String::new()
    };
    let waiting = if harness["waiting_count"].is_null() {
        r#"<div class="figure"><span class="k">Claimable</span><span class="note">GitHub not read yet</span></div>"#.to_owned()
    } else {
        figure(
            "Claimable",
            &t(&harness["waiting_count"]),
            &format!("{count_note}{idle}"),
        )
    };
    let (mut pool, mut agents) = usage_block(&snapshot["usage"]);
    pool.push_str(&soonest_end(&snapshot["accounts"]));
    if truthy(&snapshot["usage"]["available"]) {
        agents.push_str(&others_block(&snapshot["usage"], &snapshot["accounts"]));
    }
    format!(r#"<header><div class="figures">{ticks}{waiting}{pool}</div>{agents}</header>"#)
}

/// The model priority list, best first, with the entries cooling down and the lane's model.
pub(super) fn model_order(harness: &Value) -> String {
    let models: Vec<String> = list(&harness["tick_models"])
        .iter()
        .map(|entry| {
            let entry = s(entry);
            let agent = entry.split([':', '@']).next().unwrap_or_default();
            format!("{}{}", agent_mark(agent), escape(&entry_label(entry)))
        })
        .collect();
    let cooling: String = list(&harness["cooling_models"])
        .iter()
        .map(|model| {
            pill(
                "warning",
                &format!(
                    "{} cooling {}",
                    e(&model["label"]),
                    duration(&model["remaining_s"])
                ),
            )
        })
        .collect();
    let lane_label = s(&harness["labels"]["lane"]);
    let lane = if truthy(&harness["lane_model"]) && !lane_label.is_empty() {
        format!(
            "<span>lane: {} for {}</span>",
            escape(&entry_label(s(&harness["lane_model"]))),
            escape(lane_label)
        )
    } else {
        String::new()
    };
    let models_text = if models.is_empty() {
        "default".to_owned()
    } else {
        models.join(" &gt; ")
    };
    format!(r#"<p class="flag sub"><span>Model order: {models_text}</span>{cooling}{lane}</p>"#)
}

/// An agent's account as `agent@account`, escaped, with a line break allowed after its `@`. A
/// hyphen allows one already, so a narrow column breaks a name at either and never inside a word.
pub(super) fn account_key(agent: &str, account: Option<&str>) -> String {
    match account {
        Some(account) => format!("{}@<wbr>{}", escape(agent), escape(account)),
        None => escape(agent),
    }
}

/// A window's reset: Unix seconds or an ISO time, as the source gives it.
/// `None` without one that reads as a time, such as the empty one a cache gives a plan without
/// that window: no reset is said then, rather than `resets -`.
pub(super) fn reset_text(resets: &Value) -> Option<String> {
    #[allow(clippy::cast_precision_loss)]
    match resets {
        Value::Number(seconds) => seconds
            .as_u64()
            .map(|seconds| clock_epoch(seconds as f64, false)),
        Value::String(text) => parse_iso(text).map(|epoch| clock_epoch(epoch, false)),
        _ => None,
    }
}

/// How fresh an agent's reading is, as a pill.
pub(super) fn freshness_pill(agent: &Value) -> String {
    let reading = &agent["reading"];
    let age = duration(&agent["age_s"]);
    match s(&reading["state"]) {
        "fresh" => format!(r#"<span class="sub">read {age} ago</span>"#),
        "holding" => pill("info", &format!("holding, read {age} ago")),
        "stale" => pill("warning", &format!("stale {age}")),
        "unmetered" => pill("idle", "unmetered"),
        // A built-in fetch that has not written yet: nothing is wrong, and its path says nothing.
        "unreadable" if reading["detail"] == crate::usage::sources::NO_READING_YET => {
            pill("idle", crate::usage::sources::NO_READING_YET)
        }
        "unreadable" => pill(
            "critical",
            &format!("unreadable: {}", s(&reading["detail"])),
        ),
        other => pill("idle", other),
    }
}

/// A window's label ([`crate::usage::sources::window_label`]).
pub(super) fn window_label(window: &Value) -> String {
    crate::usage::sources::window_label(
        s(&window["name"]),
        window["window_minutes"].as_u64().unwrap_or(0),
    )
}

/// A plan as its CLI names it, for people: `max_20x` reads `Max 20x`.
fn plan_label(plan: &str) -> String {
    let words = plan.replace('_', " ");
    let mut letters = words.chars();
    letters.next().map_or_else(String::new, |first| {
        format!("{}{}", first.to_ascii_uppercase(), letters.as_str())
    })
}

/// `windows` in the order they are shown: each group together, in the order the reading first
/// names it, and within it shortest first.
fn ordered(windows: &[Value]) -> Vec<&Value> {
    let group = |window: &Value| {
        let name = s(&window["name"]);
        name.strip_suffix("_five_hour")
            .or_else(|| name.strip_suffix("_weekly"))
            .unwrap_or("")
            .to_owned()
    };
    let mut groups: Vec<String> = Vec::new();
    for window in windows {
        let group = group(window);
        if !groups.contains(&group) {
            groups.push(group);
        }
    }
    let mut ordered: Vec<&Value> = windows.iter().collect();
    ordered.sort_by_key(|window| {
        (
            groups.iter().position(|seen| *seen == group(window)),
            window["window_minutes"].as_u64().unwrap_or(u64::MAX),
        )
    });
    ordered
}

/// How full a usage window reads, as a meter's class: a warning from its first step, where it
/// allows fewer ticks, critical from its last or once it allows none (its ceiling).
pub(super) fn usage_level(window: &Value) -> &'static str {
    let used = window["used_pct"].as_f64().unwrap_or(0.0);
    let steps: Vec<f64> = list(&window["steps"])
        .iter()
        .filter_map(Value::as_f64)
        .collect();
    if window["cap"].as_u64() == Some(0) || steps.last().is_some_and(|last| used >= *last) {
        " critical"
    } else if steps.first().is_some_and(|first| used >= *first) {
        " warning"
    } else {
        ""
    }
}

/// A window's reset, as a span, when the reading gives one.
fn resets_span(window: &Value) -> String {
    reset_text(&window["resets_at"])
        .map_or_else(String::new, |at| format!("<span>resets {at}</span>"))
}

/// What makes a meter's bar one to a screen reader: its name, its value of 100 and how that reads.
/// Callers escape `label` and `text`.
pub(super) fn meter_role(label: &str, percent: f64, text: &str) -> String {
    format!(
        r#" role="meter" aria-label="{label}" aria-valuemin="0" aria-valuemax="100" aria-valuenow="{:.0}" aria-valuetext="{text}""#,
        percent.clamp(0.0, 100.0)
    )
}

/// An account's windows, compact: a row each of its label, a bar of its use, the use and its reset.
pub(super) fn compact_uses(windows: &[Value]) -> String {
    let rows: String = ordered(windows)
        .into_iter()
        .map(|window| {
            let used = window["used_pct"].as_f64().unwrap_or(0.0);
            format!(
                concat!(
                    r#"<div><span class="w">{label}</span>"#,
                    r#"<span class="meter{level}"{role}><b style="width:{width:.0}%"></b></span>"#,
                    r#"<span class="v num">{percent}</span><span class="note num">{resets}</span></div>"#
                ),
                label = escape(&window_label(window)),
                level = usage_level(window),
                role = meter_role(
                    &escape(&window_label(window)),
                    used,
                    &percent(&window["used_pct"])
                ),
                width = used.clamp(0.0, 100.0),
                percent = percent(&window["used_pct"]),
                resets = resets_span(window),
            )
        })
        .collect();
    format!(r#"<div class="uses compact">{rows}</div>"#)
}

/// Each account and agent the seats leave out (`accounts`, as the Accounts view lists them), with its
/// fullest window and when its sign-in ends: a row of figures per agent, under the seats'. agy's
/// one sign-in is its seat whatever name it carries. The Accounts view gives every window.
fn others_block(usage: &Value, accounts: &Value) -> String {
    let seats = list(&usage["agents"]);
    let seated = |account: &Value| {
        seats.iter().any(|seat| {
            seat["agent"] == account["agent"]
                && (seat["account"] == account["account"] || seat["agent"] == "agy")
        })
    };
    let mut groups: Vec<(&str, String)> = Vec::new();
    for account in list(&accounts["accounts"]) {
        if seated(account) {
            continue;
        }
        let agent = s(&account["agent"]);
        let at = groups
            .iter()
            .position(|(name, _)| *name == agent)
            .unwrap_or_else(|| {
                groups.push((agent, String::new()));
                groups.len() - 1
            });
        let name = account_key(agent, account["account"].as_str());
        let fullest = list(&account["windows"]).iter().max_by(|a, b| {
            let used = |window: &Value| window["used_pct"].as_f64().unwrap_or(0.0);
            used(a).total_cmp(&used(b))
        });
        let uses = fullest.map_or_else(String::new, |window| {
            compact_uses(std::slice::from_ref(window))
        });
        write!(
            groups[at].1,
            r#"<div class="figure usage"><span class="k">{}{name}</span>{uses}<span class="note num">{}</span></div>"#,
            agent_mark(agent),
            lines(
                [format!("cap {}", t(&account["cap"])), freshness_pill(account)]
                    .into_iter()
                    .chain(sign_in_ends(account))
            )
        )
        .ok();
    }
    groups
        .iter()
        .map(|(_, figures)| format!(r#"<div class="figures others">{figures}</div>"#))
        .collect()
}

/// The account whose sign-in ends soonest, as a figure: how long it has left, and which it is.
fn soonest_end(accounts: &Value) -> String {
    let Some((account, days)) = list(&accounts["accounts"])
        .iter()
        .filter_map(|account| Some((account, account["days_left"].as_i64()?)))
        .min_by_key(|(_, days)| *days)
    else {
        return String::new();
    };
    let left = match days {
        ..0 => "ended".to_owned(),
        0 => "< 1 day".to_owned(),
        1 => "1 day".to_owned(),
        days => format!("{days} days"),
    };
    let detail = format!(
        r#"<span class="note">{}, {}</span>"#,
        escape(&format!(
            "{}@{}",
            s(&account["agent"]),
            s(&account["account"])
        )),
        escape(&clock(&account["sign_in"]["expires_at"], false))
    );
    figure("Next sign-in end", &left, &detail)
}

/// The pool's cap as a figure, and each agent's usage windows as meters marked at their steps with
/// the ticks each allows: one row of figures per agent, its accounts side by side.
fn usage_block(usage: &Value) -> (String, String) {
    if !truthy(&usage["available"]) {
        let unknown = format!(
            r#"<span class="pill warning"><i></i>usage unknown: {}</span>"#,
            e(&usage["error"])
        );
        return (unknown, String::new());
    }
    let mut groups: Vec<(&str, String)> = Vec::new();
    for agent in list(&usage["agents"]) {
        let kind = s(&agent["agent"]);
        let at = groups
            .iter()
            .position(|(name, _)| *name == kind)
            .unwrap_or_else(|| {
                groups.push((kind, String::new()));
                groups.len() - 1
            });
        let rows = &mut groups[at].1;
        let name = format!(
            "{}{}",
            agent_mark(s(&agent["agent"])),
            account_key(s(&agent["agent"]), agent["account"].as_str())
        );
        let mut cooling = if truthy(&agent["cooling"]) {
            format!(" {}", pill("warning", "every entry cooling"))
        } else {
            String::new()
        };
        if agent["sign_in"]["state"] == "signed_out" {
            cooling.push(' ');
            cooling.push_str(&pill("critical", "signed out"));
        }
        let windows = list(&agent["windows"]);
        if windows.is_empty() {
            write!(
                rows,
                r#"<div class="figure"><span class="k">{name}</span><span class="meter" aria-hidden="true"><b class="none"></b></span><span class="note num">{}</span></div>"#,
                lines([
                    format!("cap {}", t(&agent["cap"])),
                    format!("{}{cooling}", freshness_pill(agent))
                ])
            )
            .ok();
            continue;
        }
        // A stale reading allows no tick and a holding one at most one, whatever its windows
        // allow: each window's cap says so, and why.
        let reading = s(&agent["reading"]["state"]);
        let seat_cap = agent["cap"]
            .as_u64()
            .filter(|_| matches!(reading, "stale" | "holding"));
        let mut uses = String::new();
        for window in ordered(windows) {
            let cap = match (seat_cap, window["cap"].as_u64()) {
                (Some(seat), Some(own)) if seat < own => format!("{seat} ({reading})"),
                _ => t(&window["cap"]),
            };
            let steps: Vec<f64> = list(&window["steps"])
                .iter()
                .filter_map(Value::as_f64)
                .collect();
            let used = window["used_pct"].as_f64().unwrap_or(0.0);
            let ticks: String = steps
                .iter()
                .map(|step| format!(r#"<span class="tick" style="left:{step:.0}%"></span>"#))
                .collect();
            let step_text: Vec<String> = list(&window["steps"])
                .iter()
                .map(|step| format!("{}%", t(step)))
                .collect();
            write!(
                uses,
                concat!(
                    r#"<div><span class="w">{label}</span>"#,
                    r#"<span class="meter{level}" title="steps {steps}"{role}><b style="width:{width:.0}%"></b>{ticks}</span>"#,
                    r#"<span class="v num">{percent}</span><span class="note num"><span>cap {cap}</span>{resets}</span></div>"#
                ),
                label = escape(&window_label(window)),
                level = usage_level(window),
                steps = step_text.join(", "),
                role = meter_role(
                    &escape(&window_label(window)),
                    used,
                    &format!("{}, cap {cap}", percent(&window["used_pct"]))
                ),
                width = used.clamp(0.0, 100.0),
                ticks = ticks,
                percent = percent(&window["used_pct"]),
                cap = cap,
                resets = resets_span(window),
            )
            .ok();
        }
        // An account's windows sit together, shortest first; a plan without a five-hour limit
        // reports only its weekly window, and only that shows.
        write!(
            rows,
            r#"<div class="figure usage"><span class="k">{name}</span><div class="uses">{uses}</div><span class="note num">{}{cooling}</span></div>"#,
            freshness_pill(agent)
        )
        .ok();
    }
    // The launcher leaves out a lane-only agent while no lane tick is wanted, which this page
    // cannot tell, so its cap is shown as the bound it is.
    let bound = format!(
        "at most, of {}; room for {}",
        text_of(&usage["width"]),
        text_of(&usage["room"])
    );
    let bound = if usage["pool_cap"].as_u64().is_some_and(|cap| cap > 0) {
        format!(r#"<span class="note">{}</span>"#, escape(&bound))
    } else {
        pill("warning", &bound)
    };
    let rows = groups
        .iter()
        .map(|(_, figures)| format!(r#"<div class="figures">{figures}</div>"#))
        .collect();
    (figure("Pool", &t(&usage["pool_cap"]), &bound), rows)
}

pub(super) fn meter_row(label: &str, value: &Value, total: &Value, text: &str) -> String {
    let fraction = match (value.as_f64(), total.as_f64().filter(|total| *total != 0.0)) {
        (Some(value), Some(total)) => Some(value / total),
        _ => None,
    };
    let meter = match fraction {
        Some(fraction) => format!(
            r#"<span class="meter"{}><b style="width:{:.1}%"></b></span>"#,
            meter_role(label, fraction * 100.0, text),
            (fraction * 100.0).clamp(0.0, 100.0)
        ),
        None => r#"<span class="meter" aria-hidden="true"><b class="none"></b></span>"#.to_owned(),
    };
    format!(r#"<span class="k">{label}</span>{meter}<em>{text}</em>"#)
}

/// One machine: status, meters, sparklines, slots, device processes and containers; the device
/// rows only when the machine reports a device, and the slots only when the instance reports
/// resources.
#[allow(clippy::too_many_lines)]
fn machine_card(machine: &Value, snapshot: &Value) -> String {
    let status = s(&machine["status"]);
    let mut pills = vec![pill(
        status_level(status).unwrap_or("idle"),
        if machine["status"].is_null() {
            "unknown"
        } else {
            status
        },
    )];
    for signal in list(&machine["signals"]) {
        pills.push(pill(s(&signal["level"]), s(&signal["text"])));
    }
    let empty = Value::Object(serde_json::Map::new());
    let gpu = if truthy(&machine["gpu"]) {
        &machine["gpu"]
    } else {
        &empty
    };
    let history = &machine["history"];
    let has_device = truthy(gpu) || truthy(&history["gpu_util"]);
    let mut facts = Vec::new();
    if truthy(&gpu["name"]) {
        facts.push(e(&gpu["name"]));
    }
    if truthy(&machine["preferred_rank"]) {
        facts.push(format!(
            "harness preference #{}",
            t(&machine["preferred_rank"])
        ));
    }
    if truthy(&machine["card_note"]) {
        facts.push(e(&machine["card_note"]));
    }
    if truthy(&machine["slot_count"]) {
        facts.push(format!("{} slots", t(&machine["slot_count"])));
    }
    let nproc = &machine["nproc"];
    let cores = if truthy(nproc) {
        t(nproc)
    } else {
        "?".to_owned()
    };
    let mut meters = String::new();
    if has_device {
        meters.push_str(&meter_row(
            "Device",
            &gpu["util_pct"],
            &Value::from(100.0),
            &percent(&gpu["util_pct"]),
        ));
        meters.push_str(&meter_row(
            "Dev mem",
            &gpu["mem_used_mb"],
            &gpu["mem_total_mb"],
            &format!(
                "{} / {} GB",
                gb(&gpu["mem_used_mb"]),
                gb(&gpu["mem_total_mb"])
            ),
        ));
    }
    let meters = if meters.is_empty() {
        meters
    } else {
        format!(r#"<div class="meters">{meters}</div>"#)
    };
    let link = if machine["kind"] == "remote" {
        let upload = if truthy(&machine["upload_timed_out"]) {
            "timeout".to_owned()
        } else {
            format!("{} MB/s", number(&machine["upload_mb_s"], 1))
        };
        format!(
            r#"<div class="kv"><span>upload <b>{upload}</b></span><span>connect <b>{} s</b></span><span>probed {}</span></div>"#,
            number(&machine["connect_s"], 2),
            sample_time(&machine["probed_at"])
        )
    } else {
        String::new()
    };
    let now = snapshot["generated_epoch"].as_f64().unwrap_or(0.0);
    let hours = window_hours(snapshot);
    // Time passing by less than one chart pixel need not shift every SVG coordinate.
    let pixel_s = (hours * 3600.0 / SPARK_WIDTH).max(1.0);
    let mut right_edge = now - now.rem_euclid(pixel_s);
    for series in ["gpu_util", "load_per_core", "mem_pct"] {
        if let Some(last) = list(&history[series]).last() {
            right_edge = right_edge.max(last[0].as_f64().unwrap_or(0.0));
        }
    }
    if let Some(last) = list(&history["down"]).last() {
        right_edge = right_edge.max(last.as_f64().unwrap_or(0.0));
    }
    let window_text = format!("{} h", float_g(hours));
    let down: Vec<f64> = list(&history["down"])
        .iter()
        .filter_map(Value::as_f64)
        .collect();
    let mut sparks = String::new();
    if has_device {
        sparks.push_str(&spark_row(
            "Device util",
            &window_text,
            &points(&history["gpu_util"]),
            right_edge,
            hours,
            Some(100.0),
            None,
            "%",
            &down,
            gpu["util_pct"].as_f64(),
        ));
    }
    sparks.push_str(&spark_row(
        "CPU",
        &format!("{cores} cores<br>{window_text}"),
        &points(&history["load_per_core"]),
        right_edge,
        hours,
        None,
        Some(1.0),
        "",
        &down,
        ratio(&machine["load1"], &machine["nproc"]),
    ));
    sparks.push_str(&spark_row(
        "Memory",
        &format!("{} GB<br>{window_text}", gb(&machine["mem_total_mb"])),
        &points(&history["mem_pct"]),
        right_edge,
        hours,
        Some(100.0),
        None,
        "%",
        &down,
        ratio(&machine["mem_used_mb"], &machine["mem_total_mb"]).map(|share| share * 100.0),
    ));
    let mut slot_chips: String = list(&machine["slots"])
        .iter()
        .map(|slot| {
            let tags: Vec<String> = list(&slot["tags"]).iter().map(text_of).collect();
            format!(
                r#"<span class="chip strong">slot {} {}{}{}</span>"#,
                t(&slot["slot"]),
                issue_ref(&slot["issue"], &slot["holder"]),
                if tags.is_empty() {
                    String::new()
                } else {
                    format!(" {}", escape(&tags.join(" ")))
                },
                if slot["state"] == "orphan" {
                    " ORPHAN"
                } else {
                    ""
                }
            )
        })
        .collect();
    if slot_chips.is_empty() {
        r#"<span class="note">no slot held</span>"#.clone_into(&mut slot_chips);
    }
    if snapshot["leases"].is_null() {
        slot_chips = String::new();
    }
    let processes: Vec<String> = list(&machine["gpu_processes"])
        .iter()
        .map(|process| {
            let name = if truthy(&process["container"]) {
                &process["container"]
            } else {
                &process["name"]
            };
            format!(
                "{} pid {} {} GB",
                e(name),
                t(&process["pid"]),
                gb(&process["used_mb"])
            )
        })
        .collect();
    let containers: Vec<String> = list(&machine["containers"])
        .iter()
        .map(|container| {
            format!(
                r#"<li><span class="line" title="{}">{}</span><span class="sub">{}</span></li>"#,
                e(&container["image"]),
                e(&container["name"]),
                e(&container["status"])
            )
        })
        .collect();
    let mut details = String::new();
    if !processes.is_empty() {
        write!(
            details,
            r#"<li title="processes on the device">device: {}</li>"#,
            processes.join("; ")
        )
        .ok();
    }
    if !containers.is_empty() {
        write!(
            details,
            r#"<li data-key="containers"><details><summary>containers <span class="sub">{}</span></summary><ul class="containers">{}</ul></details></li>"#,
            containers.len(),
            containers.concat()
        )
        .ok();
    }
    if !details.is_empty() {
        details = format!(r#"<ul class="list">{details}</ul>"#);
    }
    let error = if truthy(&machine["probe_error"]) {
        format!(
            r#"<div class="err">live read: {}</div>"#,
            e(&machine["probe_error"])
        )
    } else {
        String::new()
    };
    let sampled = if machine["age_s"].is_null() {
        r#"<div class="note">no live sample yet</div>"#.to_owned()
    } else {
        format!(
            r#"<div class="note">sampled {}</div>"#,
            sample_time(&machine["sampled_at"])
        )
    };
    let facts = if facts.is_empty() {
        "&nbsp;".to_owned()
    } else {
        lines(facts)
    };
    let slots = if slot_chips.is_empty() {
        String::new()
    } else {
        format!(r#"<div class="slots">{slot_chips}</div>"#)
    };
    format!(
        concat!(
            r#"<article class="panel"><div class="card-head"><b title="{name}">{name}</b><span class="pills">{pills}</span></div>"#,
            r#"<div class="note">{facts}</div>{meters}{link}{sparks}{slots}"#,
            r#"{details}{error}{sampled}</article>"#
        ),
        name = e(&machine["name"]),
        pills = pills.concat(),
        facts = facts,
        meters = meters,
        link = link,
        sparks = sparks,
        slots = slots,
        details = details,
        error = error,
        sampled = sampled,
    )
}

fn points(series: &Value) -> Vec<(f64, f64)> {
    list(series)
        .iter()
        .filter_map(|point| Some((point[0].as_f64()?, point[1].as_f64()?)))
        .collect()
}

/// `part` over `whole`; none when either is missing or the whole is zero.
fn ratio(part: &Value, whole: &Value) -> Option<f64> {
    Some(part.as_f64()? / whole.as_f64().filter(|whole| *whole != 0.0)?)
}

/// One labelled sparkline with its current value and peak; with no points, the probe's
/// `reading` stands as the current value, so a host whose history has not built up yet still
/// shows one.
#[allow(clippy::too_many_arguments)]
fn spark_row(
    label: &str,
    window_text: &str,
    points: &[(f64, f64)],
    now: f64,
    hours: f64,
    fixed_max: Option<f64>,
    reference: Option<f64>,
    unit: &str,
    down: &[f64],
    reading: Option<f64>,
) -> String {
    let decimals = if unit.is_empty() { 2 } else { 0 };
    let current = points
        .last()
        .map(|(_, value)| *value)
        .or(reading)
        .map_or_else(
            || "-".to_owned(),
            |value| format!("{}{unit}", number_of(value, decimals)),
        );
    let peak = match points.iter().map(|(_, value)| *value).reduce(f64::max) {
        Some(peak) => format!("peak {}{unit}", number_of(peak, decimals)),
        None if reading.is_some() => "no history yet".to_owned(),
        None => "no data".to_owned(),
    };
    let name = escape(&format!(
        "{label}, last {} h: now {current}, {peak}",
        float_g(hours)
    ));
    let svg = sparkline(&name, points, now, hours, fixed_max, reference, unit, down);
    format!(
        r#"<div class="spark"><span class="k">{label}<br>{window_text}</span>{svg}<span class="v"><b>{current}</b><br>{peak}</span></div>"#
    )
}

/// A time-scaled sparkline: area, line, optional reference line, down marks and hover targets.
/// A gap longer than three times the typical sample spacing breaks the line, so a missing
/// stretch of probes reads as missing rather than as a straight ramp. `name`, escaped, says what
/// it shows and its values to a screen reader.
#[allow(clippy::too_many_arguments)]
fn sparkline(
    name: &str,
    points: &[(f64, f64)],
    now: f64,
    hours: f64,
    fixed_max: Option<f64>,
    reference: Option<f64>,
    unit: &str,
    down: &[f64],
) -> String {
    let (width, height) = (SPARK_WIDTH, SPARK_HEIGHT);
    let start = now - hours * 3600.0;
    let span_s = (now - start).max(1.0);
    let visible: Vec<(f64, f64)> = points
        .iter()
        .copied()
        .filter(|(epoch, _)| *epoch >= start)
        .collect();
    let mut y_max = fixed_max.unwrap_or_else(|| {
        visible
            .iter()
            .map(|(_, value)| *value)
            .fold(reference.unwrap_or(0.0), f64::max)
            * 1.1
    });
    if y_max == 0.0 {
        y_max = 1.0;
    }
    let x_of = |epoch: f64| (epoch - start) / span_s * width;
    let y_of = |value: f64| height - 1.0 - (value / y_max).clamp(0.0, 1.0) * (height - 3.0);
    let mut spacings: Vec<f64> = visible
        .windows(2)
        .map(|pair| pair[1].0 - pair[0].0)
        .collect();
    spacings.sort_by(f64::total_cmp);
    let gap_s = if spacings.is_empty() {
        span_s
    } else {
        spacings[spacings.len() / 2] * 3.0
    };
    let mut segments: Vec<Vec<(f64, f64)>> = Vec::new();
    for point in &visible {
        match segments.last_mut() {
            Some(segment) if segment.last().is_some_and(|last| point.0 - last.0 <= gap_s) => {
                segment.push(*point);
            }
            _ => segments.push(vec![*point]),
        }
    }
    let mut parts = String::new();
    if let Some(reference) = reference.filter(|reference| *reference <= y_max) {
        write!(
            parts,
            r#"<line class="ref" x1="0" x2="{}" y1="{:.1}" y2="{:.1}"/>"#,
            float_g(width),
            y_of(reference),
            y_of(reference)
        )
        .ok();
    }
    let height_text = float_g(height);
    for segment in &segments {
        let coordinates: Vec<String> = segment
            .iter()
            .map(|(epoch, value)| format!("{:.1},{:.1}", x_of(*epoch), y_of(*value)))
            .collect();
        let coordinates = coordinates.join(" ");
        if let [(epoch, value)] = segment.as_slice() {
            write!(
                parts,
                r#"<rect class="area" x="{:.1}" y="{:.1}" width="2" height="{:.1}"/>"#,
                x_of(*epoch) - 1.0,
                y_of(*value),
                height - y_of(*value)
            )
            .ok();
            continue;
        }
        let (first, last) = (segment[0].0, segment[segment.len() - 1].0);
        write!(
            parts,
            r#"<polygon class="area" points="{:.1},{height_text} {coordinates} {:.1},{height_text}"/><polyline class="line" points="{coordinates}"/>"#,
            x_of(first),
            x_of(last)
        )
        .ok();
    }
    for epoch in down.iter().copied().filter(|epoch| *epoch >= start) {
        write!(
            parts,
            r#"<rect class="down" x="{:.1}" y="{}" width="2" height="3"><title>{} down</title></rect>"#,
            x_of(epoch) - 1.0,
            float_g(height - 3.0),
            clock_epoch(epoch, false)
        )
        .ok();
    }
    #[allow(clippy::cast_precision_loss)]
    let bucket_s = span_s / SPARK_HIT_BUCKETS as f64;
    let decimals = if unit.is_empty() { 2 } else { 0 };
    for bucket in 0..SPARK_HIT_BUCKETS {
        #[allow(clippy::cast_precision_loss)]
        let bucket_start = start + bucket as f64 * bucket_s;
        let in_bucket: Vec<f64> = visible
            .iter()
            .filter(|(epoch, _)| bucket_start <= *epoch && *epoch < bucket_start + bucket_s)
            .map(|(_, value)| *value)
            .collect();
        if in_bucket.is_empty() {
            continue;
        }
        let max = in_bucket.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        #[allow(clippy::cast_precision_loss)]
        let mean = in_bucket.iter().sum::<f64>() / in_bucket.len() as f64;
        #[allow(clippy::cast_precision_loss)]
        let bucket_width = width / SPARK_HIT_BUCKETS as f64;
        write!(
            parts,
            r#"<rect class="hit" x="{:.1}" y="0" width="{bucket_width:.1}" height="{height_text}"><title>{}: max {}{unit}, mean {}{unit}</title></rect>"#,
            x_of(bucket_start),
            clock_epoch(bucket_start, false),
            number_of(max, decimals),
            number_of(mean, decimals)
        )
        .ok();
    }
    if visible.is_empty() {
        write!(
            parts,
            r#"<text x="{}" y="{}" text-anchor="middle" font-size="10" fill="currentColor" opacity=".5">no samples in window</text>"#,
            float_repr(width / 2.0),
            float_repr(height / 2.0 + 4.0)
        )
        .ok();
    }
    format!(
        r#"<svg viewBox="0 0 {} {height_text}" preserveAspectRatio="none" role="img" aria-label="{name}, {} samples">{parts}</svg>"#,
        float_g(width),
        visible.len()
    )
}

/// Column names a screen reader announces, for a table whose rows read plainly on screen without
/// them.
fn unseen_head(names: &[&str]) -> String {
    let cells: String = names
        .iter()
        .map(|name| format!(r#"<th scope="col"><span class="vh">{name}</span></th>"#))
        .collect();
    format!(r#"<thead class="unseen"><tr>{cells}</tr></thead>"#)
}

/// The live ticks.
fn ticks_panel(snapshot: &Value) -> String {
    let ticks = list(&snapshot["ticks"]);
    let with_leases = !snapshot["leases"].is_null();
    let mut rows = String::new();
    for tick in ticks {
        let issue_cell = if !tick["issue"].is_null() {
            format!(
                r#"{} <span title="{1}">{1}</span>"#,
                issue_link(&tick["issue"], &tick["url"]),
                e(&tick["title"])
            )
        } else if truthy(&tick["choosing"]) {
            r#"<span class="note">choosing an issue</span>"#.to_owned()
        } else {
            r#"<span class="err">issue unknown</span>"#.to_owned()
        };
        let kind = s(&tick["kind"]);
        let kind_level = match kind {
            "lane" => "serious",
            "landing" => "info",
            _ => "good",
        };
        let model_text = format!(
            "{} {}{}",
            s(&tick["agent"]),
            tick["model_label"].as_str().unwrap_or("?"),
            if kind == "work" {
                String::new()
            } else {
                format!(" {kind}")
            }
        );
        let doing = s(&tick["doing"]);
        let doing_cell = if doing.is_empty() {
            r#"<span class="note">thinking</span>"#.to_owned()
        } else {
            format!(
                r#"<span title="{0}">{1} {0}</span>"#,
                escape(doing),
                duration(&tick["doing_age_s"])
            )
        };
        let leases = if with_leases {
            let slots: Vec<String> = list(&tick["lease_slots"])
                .iter()
                .map(|slot| format!("#{}", t(slot)))
                .collect();
            format!(
                "<td>{}</td>",
                if slots.is_empty() {
                    "-".to_owned()
                } else {
                    slots.join(" ")
                }
            )
        } else {
            String::new()
        };
        let slot = if truthy(&tick["slot"]) {
            t(&tick["slot"])
        } else {
            "-".to_owned()
        };
        let source = if truthy(&tick["issue_source"]) {
            e(&tick["issue_source"])
        } else {
            "-".to_owned()
        };
        write!(
            rows,
            r#"<tr><td>{issue_cell}</td><td><span class="pill {kind_level}"><i></i><span>{}{}</span></span></td><td>{slot}</td><td>{}</td>{leases}<td>{doing_cell}</td><td class="sub"><span class="mono">{}</span> <span class="chip">{source}</span></td></tr>"#,
            agent_mark(s(&tick["agent"])),
            escape(&model_text),
            duration(&tick["age_s"]),
            t(&tick["pid"])
        )
        .ok();
    }
    let table = if rows.is_empty() {
        r#"<div class="empty">no tick running</div>"#.to_owned()
    } else {
        format!(
            concat!(
                r#"<table><colgroup><col style="width:34%"><col style="width:140px"><col style="width:40px">"#,
                r#"<col style="width:56px">{}<col><col style="width:118px"></colgroup>"#,
                "<tr><th scope=\"col\">Issue</th><th scope=\"col\">Model</th><th scope=\"col\">Slot</th><th scope=\"col\">Age</th>{}<th scope=\"col\">Now</th><th scope=\"col\">PID / from</th></tr>{}</table>"
            ),
            if with_leases {
                r#"<col style="width:64px">"#
            } else {
                ""
            },
            if with_leases {
                "<th scope=\"col\">Leases</th>"
            } else {
                ""
            },
            rows
        )
    };
    format!(
        r#"<article class="panel"><h2 id="ticks-h">Running ticks <span class="sub">{} live</span></h2><div class="hscroll" role="region" aria-labelledby="ticks-h">{table}</div></article>"#,
        ticks.len()
    )
}

/// The resource slots, whole-device holds, device lease, operator priority and waits; nothing
/// when the instance reports no resources.
fn leases_panel(snapshot: &Value) -> String {
    let leases = &snapshot["leases"];
    if leases.is_null() {
        return String::new();
    }
    if !truthy(&leases["available"]) {
        let error = if truthy(&leases["error"]) {
            e(&leases["error"])
        } else {
            "resource status not read".to_owned()
        };
        return format!(
            r#"<article class="panel"><h2>Resource slots and leases</h2><div class="err">{error}</div></article>"#
        );
    }
    let mut rows = String::new();
    for slot in list(&leases["slots"]) {
        let state = s(&slot["state"]);
        let holder_kind = s(&slot["holder_kind"]);
        let tags: Vec<String> = list(&slot["tags"]).iter().map(text_of).collect();
        let chips: String = tags
            .iter()
            .map(|tag| format!("<span class=chip>{}</span>", escape(tag)))
            .collect();
        let free = state == "free";
        write!(
            rows,
            concat!(
                r#"<tr class="{dim}"><td>{slot}</td><td title="{host}">{short}</td><td>{state}</td><td>{issue}</td>"#,
                r#"<td title="{kind_title}">{kind} {chips}</td><td>{held}</td></tr>"#
            ),
            dim = if free { "dim" } else { "" },
            slot = t(&slot["slot"]),
            host = e(&slot["host"]),
            short = escape(short_host(s(&slot["host"]))),
            state = pill(status_level(state).unwrap_or("idle"), state),
            issue = if free { String::new() } else { issue_ref(&slot["issue"], &slot["holder"]) },
            kind_title = escape(&format!("{holder_kind} {}", tags.join(" "))),
            kind = escape(holder_kind.split(' ').next().unwrap_or_default()),
            chips = chips,
            held = if free { String::new() } else { duration(&slot["held_s"]) },
        )
        .ok();
    }
    let table = format!(
        concat!(
            r#"<table><colgroup><col style="width:36px"><col style="width:27%"><col style="width:74px">"#,
            r#"<col style="width:58px"><col><col style="width:64px"></colgroup>"#,
            "<tr><th scope=\"col\">Slot</th><th scope=\"col\">Host</th><th scope=\"col\">State</th><th scope=\"col\">Issue</th><th scope=\"col\">Holder and tags</th><th scope=\"col\">Held</th></tr>{}</table>"
        ),
        rows
    );
    let mut notes = Vec::new();
    for hold in list(&leases["whole_card_holds"]) {
        let verb = if truthy(&hold["reserving"]) {
            "reserving"
        } else {
            "holds"
        };
        let slots: Vec<String> = list(&hold["slots"]).iter().map(t).collect();
        notes.push(format!(
            "<li>{} {} {verb} {} (slots {}) for {}, holder {}</li>",
            pill("info", "whole device"),
            issue_ref(&hold["issue"], &hold["holder"]),
            escape(short_host(s(&hold["host"]))),
            slots.join(", "),
            duration(&hold["held_s"]),
            e(&hold["holder_kind"])
        ));
    }
    let device = &leases["device"];
    if truthy(device) {
        let state = s(&device["state"]);
        notes.push(format!(
            "<li>{} {} for {}</li>",
            pill(
                status_level(state).unwrap_or("idle"),
                &format!("device {state}")
            ),
            issue_ref(&device["issue"], &device["holder"]),
            duration(&device["held_s"])
        ));
    }
    let priority: Vec<String> = list(&leases["operator_priority"])
        .iter()
        .map(|item| {
            issue_ref(
                &optional_int(s(item)).map_or(Value::Null, Value::from),
                item,
            )
        })
        .collect();
    notes.push(format!(
        "<li>operator priority: {}</li>",
        if priority.is_empty() {
            r#"<span class="note">none</span>"#.to_owned()
        } else {
            priority.join(" > ")
        }
    ));
    for wait in list(&leases["waits"]) {
        let tag = if truthy(&wait["tag"]) {
            format!(" ({})", e(&wait["tag"]))
        } else {
            String::new()
        };
        notes.push(format!(
            "<li>{} {} for {} {} min{tag}</li>",
            pill("warning", "waiting"),
            issue_ref(&wait["issue"], &Value::Null),
            e(&wait["kind"]),
            t(&wait["minutes"])
        ));
    }
    let preferred: Vec<String> = list(&leases["harness_only_hosts"])
        .iter()
        .map(text_of)
        .collect();
    if !preferred.is_empty() {
        notes.push(format!(
            "<li>harness hosts, preferred first: {}</li>",
            escape(&preferred.join(" > "))
        ));
    }
    if truthy(&leases["local_card_off"]) {
        notes.push("<li>local device off: every run goes to a remote device</li>".to_owned());
    }
    for line in list(&leases["unparsed"]) {
        notes.push(format!(r#"<li class="note">{}</li>"#, e(line)));
    }
    let error = if truthy(&leases["error"]) {
        format!(
            r#"<div class="err">last read failed: {}</div>"#,
            e(&leases["error"])
        )
    } else {
        String::new()
    };
    let slots = list(&leases["slots"]);
    let held = slots.iter().filter(|slot| slot["state"] != "free").count();
    format!(
        r#"<article class="panel"><h2 id="leases-h">Resource slots and leases <span class="sub">{held} of {} held</span></h2><div class="hscroll" role="region" aria-labelledby="leases-h">{table}</div><ul class="list">{}</ul>{error}</article>"#,
        slots.len(),
        notes.concat()
    )
}

/// fleet's devices: reachability, CPU, memory, GPUs and each adapter's dispatched sessions
/// against its capacity; nothing without `FLEET_STATUS_CMD` or when its document lists no devices.
fn fleet_devices_panel(snapshot: &Value) -> String {
    let fleet = &snapshot["fleet"];
    if fleet.is_null() || (truthy(&fleet["available"]) && fleet["devices"].is_null()) {
        return String::new();
    }
    let devices = list(&fleet["devices"]);
    let mut rows = String::new();
    for device in devices {
        let (state, reading) = if truthy(&device["error"]) {
            (
                // An outage on this side says nothing about the device.
                if truthy(&fleet["local_network_down"]) {
                    pill("idle", "unreachable (local network)")
                } else {
                    pill("critical", "unreachable")
                },
                format!(
                    r#"<td colspan="4" class="err" title="{0}">{0}</td>"#,
                    e(&device["error"])
                ),
            )
        } else {
            let load = list(&device["load"]);
            let gpus: Vec<String> = list(&device["gpus"])
                .iter()
                .map(|gpu| {
                    let memory = if gpu["mem_total_bytes"].is_null() {
                        String::new()
                    } else {
                        format!(
                            " {} / {} GB",
                            bytes_gb(&gpu["mem_used_bytes"]),
                            bytes_gb(&gpu["mem_total_bytes"])
                        )
                    };
                    format!("{} {}{memory}", e(&gpu["name"]), percent(&gpu["util_pct"]))
                })
                .collect();
            let gpus = if gpus.is_empty() {
                r#"<span class="note">none</span>"#.to_owned()
            } else {
                gpus.join("; ")
            };
            let adapters: String = list(&device["adapters"])
                .iter()
                .map(|adapter| {
                    let models: Vec<String> =
                        list(&adapter["models"]).iter().map(text_of).collect();
                    let capacity = if truthy(&adapter["max_concurrent"]) {
                        format!(
                            "{}/{}",
                            t(&adapter["running"]),
                            t(&adapter["max_concurrent"])
                        )
                    } else {
                        "watch only".to_owned()
                    };
                    format!(
                        r#"<span class="chip" title="{}">{} {capacity}</span>"#,
                        escape(&models.join(", ")),
                        e(&adapter["name"])
                    )
                })
                .collect();
            let cpus = if truthy(&device["cpus"]) {
                t(&device["cpus"])
            } else {
                "?".to_owned()
            };
            (
                pill("good", "reachable"),
                format!(
                    r#"<td class="num">{}</td><td class="num">{} / {} GB</td><td>{gpus}</td><td>{adapters}</td>"#,
                    lines([
                        percent(&device["cpu_percent"]),
                        format!(
                            "load {} / {cpus}",
                            number(load.first().unwrap_or(&Value::Null), 2)
                        )
                    ]),
                    bytes_gb(&device["mem_used_bytes"]),
                    bytes_gb(&device["mem_total_bytes"])
                ),
            )
        };
        let platform: Vec<String> = [&device["family"], &device["arch"]]
            .into_iter()
            .filter(|part| truthy(part))
            .map(text_of)
            .collect();
        let platform = Value::String(platform.join(" "));
        let host: Vec<String> = [&device["hostname"], &device["os"], &platform]
            .into_iter()
            .filter(|part| truthy(part))
            .map(e)
            .collect();
        write!(
            rows,
            r#"<tr><td title="{0}"><b>{0}</b><div class="note">{1}</div></td><td>{2}</td><td>{state}</td>{reading}</tr>"#,
            e(&device["name"]),
            lines(host),
            e(&device["transport"])
        )
        .ok();
    }
    let table = if rows.is_empty() {
        r#"<div class="empty">no device read</div>"#.to_owned()
    } else {
        format!(
            concat!(
                r#"<table><colgroup><col style="width:18%"><col style="width:60px"><col style="width:110px">"#,
                r#"<col style="width:150px"><col style="width:110px"><col><col style="width:22%"></colgroup>"#,
                "<tr><th scope=\"col\">Device</th><th scope=\"col\">Via</th><th scope=\"col\">State</th><th scope=\"col\">CPU</th><th scope=\"col\">Memory</th><th scope=\"col\">GPUs</th><th scope=\"col\">Adapters</th></tr>{}</table>"
            ),
            rows
        )
    };
    let reachable = devices
        .iter()
        .filter(|device| !truthy(&device["error"]))
        .count();
    format!(
        r#"<article class="panel"><h2 id="devices-h">Devices <span class="sub">{reachable} of {} reachable through fleet</span></h2><div class="hscroll" role="region" aria-labelledby="devices-h">{table}</div>{}</article>"#,
        devices.len(),
        fleet_read_note(fleet)
    )
}

/// The agent sessions fleet reports on every device, dispatched and discovered; nothing without
/// `FLEET_STATUS_CMD`.
fn fleet_sessions_panel(snapshot: &Value) -> String {
    let fleet = &snapshot["fleet"];
    if fleet.is_null() {
        return String::new();
    }
    let sessions = list(&fleet["sessions"]);
    let mut rows = String::new();
    for session in sessions {
        let running = truthy(&session["running"]);
        let level = if running {
            "good"
        } else if session["state"] == "exited 0" {
            "idle"
        } else {
            "warning"
        };
        let issue = if session["issue"].is_null() {
            r#"<span class="note">-</span>"#.to_owned()
        } else {
            format!(
                r#"{} <span class="chip">{}</span>"#,
                issue_link(&session["issue"], &session["url"]),
                e(&session["issue_source"])
            )
        };
        let who = if session["pid"].is_null() {
            e(&session["id"])
        } else {
            format!("pid {}", t(&session["pid"]))
        };
        let model = if truthy(&session["model"]) {
            format!(r#" <span class="sub">{}</span>"#, e(&session["model"]))
        } else {
            String::new()
        };
        let cwd = if truthy(&session["cwd"]) {
            e(&session["cwd"])
        } else {
            "-".to_owned()
        };
        write!(
            rows,
            concat!(
                r#"<tr class="{dim}"><td>{device}</td><td>{adapter}{model}</td><td class="mono" title="{id} {origin}: {summary}">{who}</td>"#,
                r#"<td>{state}</td><td>{age}</td><td class="mono" title="{cwd_title}">{cwd}</td><td title="{title}">{issue}</td></tr>"#
            ),
            dim = if running { "" } else { "dim" },
            device = e(&session["device"]),
            adapter = format!("{}{}", agent_mark(s(&session["adapter"])), e(&session["adapter"])),
            model = model,
            id = e(&session["id"]),
            origin = e(&session["origin"]),
            summary = e(&session["summary"]),
            who = who,
            state = pill(level, s(&session["state"])),
            age = duration(&session["age_s"]),
            cwd_title = e(&session["cwd"]),
            cwd = cwd,
            title = e(&session["title"]),
            issue = issue,
        )
        .ok();
    }
    let table = if rows.is_empty() {
        r#"<div class="empty">no agent session</div>"#.to_owned()
    } else {
        format!(
            concat!(
                r#"<table><colgroup><col style="width:14%"><col style="width:16%"><col style="width:16%">"#,
                r#"<col style="width:100px"><col style="width:64px"><col><col style="width:110px"></colgroup>"#,
                "<tr><th scope=\"col\">Device</th><th scope=\"col\">Adapter</th><th scope=\"col\">Session</th><th scope=\"col\">State</th><th scope=\"col\">Age</th><th scope=\"col\">Workdir</th><th scope=\"col\">Issue</th></tr>{}</table>"
            ),
            rows
        )
    };
    let mut notes = String::new();
    if fleet["devices"].is_null() {
        for error in list(&fleet["errors"]) {
            write!(notes, r#"<li class="err">{}</li>"#, e(error)).ok();
        }
    }
    for name in list(&fleet["truncated"]) {
        write!(
            notes,
            r#"<li class="note">{}: more sessions than one answer holds</li>"#,
            e(name)
        )
        .ok();
    }
    let notes = if notes.is_empty() {
        String::new()
    } else {
        format!("<ul class=list>{notes}</ul>")
    };
    let running = sessions
        .iter()
        .filter(|session| truthy(&session["running"]))
        .count();
    format!(
        r#"<article class="panel"><h2 id="sessions-h">Agent sessions <span class="sub">{running} running</span></h2><div class="hscroll" role="region" aria-labelledby="sessions-h">{table}</div>{notes}{}</article>"#,
        fleet_read_note(fleet)
    )
}

fn fleet_read_note(fleet: &Value) -> String {
    if truthy(&fleet["error"]) {
        return format!(
            r#"<div class="err">last read failed: {}</div>"#,
            e(&fleet["error"])
        );
    }
    format!(
        r#"<div class="note">read {}</div>"#,
        sample_time(&fleet["fetched_at"])
    )
}

/// Each card's share of the records window its slot was held and its card in use, then this
/// host's own day and week: busy time by issue, jobs by runner, quiet waits and busy time per day.
fn records_panel(snapshot: &Value) -> String {
    let records = &snapshot["records"];
    let window = records["window_s"].as_f64().filter(|window| *window > 0.0);
    let mut figures = String::new();
    for resource in list(&records["resources"]) {
        let sampled = resource["sampled_s"].as_f64().filter(|span| *span > 0.0);
        let span = window.or(sampled);
        let share = |key: &str| {
            resource[key]
                .as_f64()
                .zip(span)
                .map(|(seconds, span)| (seconds / span * 100.0).clamp(0.0, 100.0))
        };
        let held = share("held_s");
        let used =
            share("used_s").map_or_else(String::new, |used| format!("card in use {used:.0}%"));
        let of = span.map_or_else(String::new, |span| {
            let hours = span / 3600.0;
            if hours.fract() == 0.0 {
                format!(" of {hours:.0} h")
            } else {
                format!(" of {}", duration(&Value::from(span)))
            }
        });
        // A device that started inside the window covers less of it than the share implies.
        let short = match (window, sampled) {
            (Some(window), Some(sampled)) if sampled < window => {
                format!("{} sampled", duration(&Value::from(sampled)))
            }
            _ => String::new(),
        };
        figures.push_str(&figure(
            &lines([e(&resource["device"]), e(&resource["resource"])]),
            &held.map_or_else(|| "-".to_owned(), |held| format!("{held:.0}%")),
            &format!(
                r#"<span class="meter"{}><b style="width:{:.0}%"></b></span><span class="note num">{}</span>"#,
                meter_role(
                    &escape(&format!(
                        "{} {} slot held",
                        s(&resource["device"]),
                        s(&resource["resource"])
                    )),
                    held.unwrap_or(0.0),
                    &held.map_or_else(|| "unknown".to_owned(), |held| format!("{held:.0}%"))
                ),
                held.unwrap_or(0.0),
                lines([format!("slot held{of}"), used, short])
            ),
        ));
    }
    if !figures.is_empty() {
        figures = format!(r#"<div class="figures">{figures}</div>"#);
    }
    let errors: Vec<String> = list(&records["errors"]).iter().map(e).collect();
    if !errors.is_empty() {
        write!(figures, r#"<div class="kv">{}</div>"#, errors.join("; ")).ok();
    }
    if truthy(&records["error"]) {
        write!(
            figures,
            r#"<div class="err">last read failed: {}</div>"#,
            e(&records["error"])
        )
        .ok();
    }
    let days = list(&records["days"]);
    let today = days.last().map_or_else(String::new, records_today);
    let busy_of = |day: &Value| -> u64 {
        day["resources"].as_object().map_or(0, |busy| {
            busy.values()
                .filter_map(Value::as_u64)
                .fold(0, u64::saturating_add)
        })
    };
    let most = days.iter().map(busy_of).max().unwrap_or(0);
    let week: String = days
        .iter()
        .map(|day| {
            let busy = Value::from(busy_of(day));
            meter_row(
                &escape(s(&day["date"]).get(5..).unwrap_or_default()),
                &busy,
                &Value::from(most),
                &duration(&busy),
            )
        })
        .collect();
    let days_block = if days.is_empty() {
        String::new()
    } else {
        format!(
            concat!(
                r#"<div class="grid split"><div>{today}</div><div><h3>Last {count} days "#,
                r#"<span class="sub">busy time on this host's leases</span></h3><div class="meters">{week}</div></div></div>"#
            ),
            today = today,
            count = days.len(),
            week = week,
        )
    };
    format!(
        r#"<article class="panel"><h2>Records <span class="sub">how busy each card was, and this host's week</span></h2>{figures}{days_block}</article>"#
    )
}

/// One day of this host's records: busy time by issue, longest first, each runner's jobs with
/// their mean wait and run, and the quiet leases asked for.
fn records_today(day: &Value) -> String {
    let mut issues: Vec<(&String, u64)> = day["issues"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(issue, busy)| (issue, busy.as_u64().unwrap_or(0)))
        .collect();
    issues.sort_by(|(a, a_busy), (b, b_busy)| b_busy.cmp(a_busy).then(a.cmp(b)));
    let mut body = String::new();
    if !issues.is_empty() {
        let items: String = issues
            .iter()
            .map(|(issue, busy)| {
                format!(
                    "<span>{} <b>{}</b></span>",
                    escape(issue),
                    duration(&Value::from(*busy))
                )
            })
            .collect();
        write!(
            body,
            r#"<div class="kv"><span>busy by issue</span>{items}</div>"#
        )
        .ok();
    }
    let mean = |total: &Value, count: &Value| match (total.as_f64(), count.as_f64()) {
        (Some(total), Some(count)) if count > 0.0 => duration(&Value::from(total / count)),
        _ => "-".to_owned(),
    };
    let runners: String = day["runners"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(runner, jobs)| {
            format!(
                r#"<tr><td>{}</td><td class="num">{}</td><td>{}</td><td>{}</td></tr>"#,
                escape(runner),
                t(&jobs["jobs"]),
                mean(&jobs["wait_s"], &jobs["jobs"]),
                mean(&jobs["run_s"], &jobs["jobs"])
            )
        })
        .collect();
    if !runners.is_empty() {
        write!(
            body,
            concat!(
                r#"<table><colgroup><col><col style="width:64px"><col style="width:96px"><col style="width:96px"></colgroup>"#,
                "<tr><th scope=\"col\">Runner</th><th scope=\"col\">Jobs</th><th scope=\"col\">Mean wait</th><th scope=\"col\">Mean run</th></tr>{}</table>"
            ),
            runners
        )
        .ok();
    }
    let quiet = &day["quiet"];
    if truthy(&quiet["asked"]) {
        write!(
            body,
            r#"<div class="kv"><span>quiet leases</span><span><b>{}</b> asked</span><span>mean wait <b>{}</b></span><span><b>{}</b> got none</span></div>"#,
            t(&quiet["asked"]),
            mean(&quiet["wait_s"], &quiet["asked"]),
            t(&quiet["unserved"])
        )
        .ok();
    }
    if body.is_empty() {
        r#"<div class="empty">nothing recorded yet</div>"#.clone_into(&mut body);
    }
    format!(
        r#"<h3>Today <span class="sub">{}</span></h3>{body}"#,
        e(&day["date"])
    )
}

/// One panel per issue group, sign-off stacked under claimable since both are usually short.
/// The claimable panel leads with the dashboard's own count, sets the queue count's and the
/// allocator's beside it, and lists under it what the first-before-low gate holds back.
fn queue_section(snapshot: &Value) -> String {
    let queue = &snapshot["queue"];
    let groups = &queue["groups"];
    let many = many_projects(snapshot);
    // Each issue's chips leave out its own project's structural labels.
    let row = |issue: &Value| {
        let labels = list(&queue["projects"])
            .iter()
            .find(|project| project["project"] == issue["project"])
            .map_or(&snapshot["harness"]["labels"], |project| &project["labels"]);
        issue_row(issue, labels, many)
    };
    let mut panels: Vec<(&str, String)> = Vec::new();
    for (name, title) in QUEUE_TITLES {
        let issues = list(&groups[name]);
        let mut rows: String = issues.iter().map(&row).collect();
        if rows.is_empty() {
            r#"<tr><td class="empty" colspan="2">none</td></tr>"#.clone_into(&mut rows);
        }
        let mut sub = issues.len().to_string();
        if name == "claimable" {
            sub = claimable_counts(
                queue,
                s(&snapshot["harness"]["queue_label"]),
                issues.len(),
                many,
            );
            let held = list(&groups["held"]);
            if !held.is_empty() {
                write!(rows, r#"<tr><td colspan="2" class="note"><b>held back by the first-before-low gate: {}</b></td></tr>"#, held.len()).ok();
                rows.extend(held.iter().map(&row));
            }
        }
        panels.push((
            name,
            format!(
                r#"<article class="panel"><h2 id="queue-{name}-h">{title} <span class="sub">{sub}</span></h2><div class="scroll" role="region" aria-labelledby="queue-{name}-h"><table><colgroup><col><col style="width:76px"></colgroup>{head}{rows}</table></div></article>"#,
                head = unseen_head(&["Issue", "Last comment"]),
            ),
        ));
    }
    let panel = |name: &str| {
        panels
            .iter()
            .find(|(key, _)| *key == name)
            .map_or("", |(_, body)| body.as_str())
            .to_owned()
    };
    let status = if truthy(&queue["error"]) {
        format!(r#"<div class="err">GitHub: {}</div>"#, e(&queue["error"]))
    } else {
        String::new()
    };
    let age = if truthy(&queue["fetched_at"]) {
        format!("issues read {}", sample_time(&queue["fetched_at"]))
    } else {
        "issues not read yet".to_owned()
    };
    // Another project's failing read keeps its last rows, or none, with nothing else to say so.
    let failing = list(&queue["projects"])
        .iter()
        .filter(|project| !truthy(&project["own"]) && truthy(&project["error"]))
        .map(|project| {
            let read = if truthy(&project["fetched_at"]) {
                format!("issues read {}", sample_time(&project["fetched_at"]))
            } else {
                "issues not read yet".to_owned()
            };
            format!(
                r#"<span class="err">{}: GitHub: {}; {read}</span>"#,
                e(or(&project["project"], &project["repo"])),
                e(&project["error"])
            )
        });
    let github = github_mark("gh-github");
    let repo = repo_name(snapshot);
    // Filled and shown by the page script from the projects the rows name.
    let filter = if many {
        r#"<nav class="filter" data-keep aria-label="Project" hidden></nav>"#
    } else {
        ""
    };
    format!(
        r#"<section><div class="note lede">{}</div>{filter}{status}<div class="grid queue">{}<div class="stack">{}{}</div>{}{}</div></section>"#,
        lines(
            [format!("{github}Issue queue {repo}"), age]
                .into_iter()
                .chain(failing)
        ),
        panel("running"),
        panel("claimable"),
        panel("signoff"),
        panel("operator"),
        panel("other")
    )
}

/// The queue count's and the allocator's counts beside the dashboard's own, each marked
/// unverified when the dashboard's own GitHub read was failing as it was taken: the queue count
/// prints 1 when its own read fails.
/// The claimable count heads the panel; with several projects it covers them all, while the queue
/// count and the allocator's figure that follow are its own project's.
fn claimable_counts(queue: &Value, queue_label: &str, count: usize, many: bool) -> String {
    let unverified = pill("warning", "unverified");
    let scope = if many { " across all projects" } else { "" };
    let mut parts = vec![format!(
        "{count} from this read{scope} ({})",
        escape(queue_label)
    )];

    let claimable = &queue["claimable_sh"];
    if !claimable["value"].is_null() {
        parts.push(format!(
            "{}queue count {}, {}{}",
            if many { "own project's " } else { "" },
            t(&claimable["value"]),
            sample_time(&claimable["fetched_at"]),
            if truthy(&claimable["unverified"]) {
                format!(" {unverified}")
            } else {
                String::new()
            }
        ));
    } else if truthy(&claimable["error"]) {
        parts.push(format!(
            r#"<span class="err">queue count: {}</span>"#,
            e(&claimable["error"])
        ));
    }
    let allocator = &queue["allocator_claimable"];
    if truthy(allocator) {
        parts.push(format!(
            "allocator {} at {}{}",
            e(&allocator["value"]),
            clock(&allocator["at"], false),
            if truthy(&allocator["unverified"]) {
                format!(" {unverified}")
            } else {
                String::new()
            }
        ));
    }
    lines(parts)
}

/// One issue: number and title, then its labels other than the queue's own and why it is in its
/// group, then the age of its last comment.
fn issue_row(issue: &Value, labels: &Value, many: bool) -> String {
    let all_label = labels["all_issues"].as_str().unwrap_or("ai");
    let structural: Vec<&str> = ["all_issues", "queue", "wip", "operator", "signoff"]
        .iter()
        .map(|key| s(&labels[*key]))
        .collect();
    let strong: Vec<&str> = ["first", "lane"]
        .iter()
        .map(|key| s(&labels[*key]))
        .filter(|label| !label.is_empty())
        .collect();
    let prefix = format!("{all_label}:");
    let flags: String = list(&issue["labels"])
        .iter()
        .map(s)
        .filter(|label| !structural.contains(label))
        .map(|label| {
            format!(
                r#"<span class="chip{}">{}</span>"#,
                if strong.contains(&label) {
                    " strong"
                } else {
                    ""
                },
                escape(label.strip_prefix(&prefix).unwrap_or(label))
            )
        })
        .collect();
    let last_comment = or(&issue["last_comment_at"], &issue["updated_at"]);
    let title = e(&issue["title"]);
    format!(
        r#"<tr{}><td title="{title}">{}{} {title}<div class="note">{flags}{}</div></td><td class="sub" title="last comment {}">{}</td></tr>"#,
        project_attribute(issue),
        project_prefix(issue, many),
        issue_link(&issue["number"], &issue["url"]),
        e(&issue["reason"]),
        e(last_comment),
        sample_time(last_comment)
    )
}

/// The PRs merged in the last 24 hours.
fn landings_panel(snapshot: &Value) -> String {
    let landings = list(&snapshot["landings"]);
    let many = many_projects(snapshot);
    let mut rows: String = landings
        .iter()
        .map(|pull| {
            format!(
                r#"<tr{4}><td title="{0}">{5}{1} {0}</td><td><span class="chip">{2}</span></td><td class="sub">{3}</td></tr>"#,
                e(&pull["title"]),
                merged_link(&pull["number"], &pull["url"]),
                e(&pull["baseRefName"]),
                sample_time(&pull["mergedAt"]),
                project_attribute(pull),
                project_prefix(pull, many)
            )
        })
        .collect();
    if rows.is_empty() {
        r#"<tr><td class="empty">none in the last 24 h</td></tr>"#.clone_into(&mut rows);
    }
    format!(
        r#"<article class="panel"><h2 id="landings-h"><span>{}Landings</span> <span class="sub">{}</span> <span class="sub">{} merged in 24 h</span></h2><div class="scroll" role="region" aria-labelledby="landings-h"><table><colgroup><col><col style="width:110px"><col style="width:76px"></colgroup>{}{rows}</table></div></article>"#,
        github_mark("gh-github"),
        repo_name(snapshot),
        landings.len(),
        unseen_head(&["Pull request", "Branch", "Merged"])
    )
}

/// The open PRs, most recently updated first: draft or review state, the last commit's checks and
/// when each last changed.
fn pulls_panel(snapshot: &Value) -> String {
    let pulls = list(&snapshot["pulls"]);
    let many = many_projects(snapshot);
    let mut rows: String = pulls
        .iter()
        .map(|pull| {
            let review = if truthy(&pull["draft"]) {
                pill("idle", "draft")
            } else {
                match s(&pull["review"]) {
                    "APPROVED" => pill("good", "approved"),
                    "CHANGES_REQUESTED" => pill("serious", "changes requested"),
                    "REVIEW_REQUIRED" => pill("idle", "review required"),
                    _ => r#"<span class="sub">-</span>"#.to_owned(),
                }
            };
            let checks = match s(&pull["checks"]) {
                "SUCCESS" => pill("good", "passing"),
                "FAILURE" | "ERROR" => pill("critical", "failing"),
                "PENDING" | "EXPECTED" => pill("info", "running"),
                _ => r#"<span class="sub">-</span>"#.to_owned(),
            };
            let fork = if pull["fork"] == false {
                ""
            } else {
                r#" <span class="chip">fork</span>"#
            };
            format!(
                r#"<tr{3}><td title="{0}">{4}{1} {0}{fork}</td><td>{review}</td><td>{checks}</td><td class="sub">{2}</td></tr>"#,
                e(&pull["title"]),
                issue_link(&pull["number"], &pull["url"]),
                sample_time(&pull["updated_at"]),
                project_attribute(pull),
                project_prefix(pull, many)
            )
        })
        .collect();
    if rows.is_empty() {
        r#"<tr><td class="empty">no open pull request</td></tr>"#.clone_into(&mut rows);
    }
    format!(
        concat!(
            r#"<article class="panel"><h2 id="pulls-h"><span>{}Pull requests</span> <span class="sub">{}</span> <span class="sub">{} open</span></h2>"#,
            r#"<div class="scroll hscroll" role="region" aria-labelledby="pulls-h"><table>"#,
            r#"<colgroup><col><col style="width:160px"><col style="width:96px"><col style="width:104px"></colgroup>{head}{rows}</table></div></article>"#
        ),
        github_mark("gh-github"),
        repo_name(snapshot),
        pulls.len(),
        head = unseen_head(&["Pull request", "Review", "Checks", "Updated"]),
        rows = rows
    )
}

/// The newest lines of state/stalls.log; nothing when the file does not exist.
fn stalls_panel(snapshot: &Value) -> String {
    let logged = &snapshot["health"]["stalls"];
    if logged.is_null() {
        return String::new();
    }
    let mut rows: String = list(logged)
        .iter()
        .rev()
        .map(|stall| {
            let kind = s(&stall["kind"]);
            format!(
                r#"<tr><td class="sub">{}</td><td>{}</td><td title="{}"><b>{}</b> {}</td></tr>"#,
                sample_time(&stall["time"]),
                pill(
                    if kind == "host_degraded" {
                        "serious"
                    } else {
                        "warning"
                    },
                    kind
                ),
                e(&stall["detail"]),
                escape(short_host(s(&stall["key"]))),
                escape(&clip(s(&stall["detail"]), 220))
            )
        })
        .collect();
    if rows.is_empty() {
        r#"<tr><td class="empty">no stall logged</td></tr>"#.clone_into(&mut rows);
    }
    format!(
        r#"<article class="panel"><h2 id="stalls-h">Stalls <span class="sub">state/stalls.log, newest first</span></h2><div class="scroll" role="region" aria-labelledby="stalls-h"><table><colgroup><col style="width:76px"><col style="width:120px"><col></colgroup>{}{rows}</table></div></article>"#,
        unseen_head(&["Logged", "Kind", "Detail"])
    )
}

/// The supervisor: when it is next due, the directive in force with its stops, its last runs and
/// the directive log's tail. Left off while the supervisor is off: the snapshot has no key for it.
fn supervisor_panel(snapshot: &Value) -> String {
    let view = &snapshot["supervisor"];
    let directive = &view["directive"];
    let status = s(&directive["status"]);
    if view.is_null() {
        return String::new();
    }
    let state = format!(
        "on, next due between {} and {}",
        e(&view["next_due"]["earliest"]),
        e(&view["next_due"]["latest"])
    );
    let level = match status {
        "active" => "good",
        "invalid" => "critical",
        "expired" => "idle",
        _ => "info",
    };
    let body = &directive["directive"];
    let mut fields: Vec<String> = ["width", "models", "wake_at", "focus", "avoid"]
        .iter()
        .filter(|key| !body[**key].is_null())
        .map(|key| format!("{key}={}", escape(&text_of_list(&body[*key]))))
        .collect();
    if !body["pause"].is_null() {
        fields.push(format!(
            "pause until {}: {}",
            e(&body["pause"]["until"]),
            e(&body["pause"]["reason"])
        ));
    }
    let detail = match status {
        "invalid" => e(&directive["error"]),
        "none" | "" => "none: the configuration's own formulas hold".to_owned(),
        _ => format!(
            "<b>{}</b> until {} {}",
            e(&body["reason"]),
            e(&body["expires_at"]),
            fields.join(" ")
        ),
    };
    let stops: String = list(&directive["stops"])
        .iter()
        .map(|stop| {
            format!(
                r#"<tr><td class="sub">{}</td><td>pid {}</td><td>{} {}</td></tr>"#,
                e(&stop["due_at"]),
                t(&stop["pid"]),
                if truthy(&stop["sent"]) {
                    "sent"
                } else {
                    "pending"
                },
                e(&stop["reason"])
            )
        })
        .collect();
    // A table only with rows to hold: an empty one reads as a table of nothing.
    let table = |head: &[&str], rows: String, none: &str| -> String {
        if rows.is_empty() {
            format!(r#"<div class="empty">{none}</div>"#)
        } else {
            format!("<table>{}{rows}</table>", unseen_head(head))
        }
    };
    let lines = |key: &str| -> String {
        list(&view[key])
            .iter()
            .map(|line| format!("<tr><td>{}</td></tr>", e(line)))
            .collect()
    };
    let stops = if stops.is_empty() {
        String::new()
    } else {
        table(&["Due", "Process", "Stop"], stops, "")
    };
    format!(
        concat!(
            r#"<article class="panel"><h2 id="supervisor-h">Supervisor <span class="sub">{state}</span></h2>"#,
            r#"<p>{pill} {detail}</p><div class="scroll" role="region" aria-labelledby="supervisor-h">{stops}"#,
            r#"<h3>Last runs <span class="sub">{failures} failed in a row</span></h3>{runs}"#,
            r#"<h3>Directive log <span class="sub">state/logs/directive.log, newest first</span></h3>{log}</div></article>"#
        ),
        state = state,
        pill = pill(level, if status.is_empty() { "none" } else { status }),
        detail = detail,
        stops = stops,
        failures = t(&view["failures"]),
        runs = table(&["Run"], lines("runs"), "no run yet"),
        log = table(&["Entry"], lines("directive_log"), "nothing logged yet"),
    )
}

/// How long an account's sign-in has left, "in N days".
pub(super) fn days_text(days: i64) -> String {
    match days {
        0 => "in under a day".to_owned(),
        1 => "in 1 day".to_owned(),
        days => format!("in {days} days"),
    }
}

/// When an account's sign-in ends: a warning while it is `ending`, critical once it has ended;
/// none when the CLI gives no end.
pub(super) fn sign_in_ends(account: &Value) -> Option<String> {
    let days = account["days_left"].as_i64()?;
    let at = clock(&account["sign_in"]["expires_at"], false);
    Some(match s(&account["state"]) {
        "ended" => pill("critical", &format!("ended {at}")),
        "ending" => format!(
            r#"{} <span class="sub nowrap">{}</span>"#,
            pill("warning", &format!("ends {}", days_text(days))),
            escape(&at)
        ),
        _ => format!(
            r#"<span class="sub">ends {}, <span class="nowrap">{}</span></span>"#,
            days_text(days),
            escape(&at)
        ),
    })
}

/// An account's state as a pill, critical once it can run nothing, a warning while it soon will
/// not or has no reading to run by.
pub(super) fn account_state(account: &Value) -> String {
    let (level, word) = match s(&account["state"]) {
        "signed-out" => ("critical", "signed out"),
        "ended" => ("critical", "sign-in ended"),
        "ending" => ("warning", "sign-in ending"),
        "limited" => ("warning", "limited"),
        "no-reading" => ("warning", "no reading"),
        "busy" => ("info", "busy"),
        "ready" => ("good", "ready"),
        _ => ("idle", "unknown"),
    };
    pill(level, word)
}

/// What decided an account's state, and its reading. A no-reading state's why is its reading's,
/// which the reading's pill says once.
fn account_detail(account: &Value) -> String {
    let decided = if account["detail"].is_null() || account["state"] == "no-reading" {
        String::new()
    } else {
        format!(r#"<span class="sub">{}</span>"#, e(&account["detail"]))
    };
    lines([decided, freshness_pill(account)])
}

/// Each account folder and agy's one sign-in, worst first: its state, its sign-in as last checked
/// and when that ends, its plan, the ticks its usage allows and its windows.
fn accounts_panel(snapshot: &Value) -> String {
    let view = &snapshot["accounts"];
    let mut rows: String = list(&view["accounts"])
        .iter()
        .map(|account| {
            let sign_in = &account["sign_in"];
            let how = sign_in["method"]
                .as_str()
                .map(|method| format!(" ({})", escape(method)))
                .unwrap_or_default();
            let signed = match s(&sign_in["state"]) {
                "signed_in" => format!("signed in{how}"),
                "signed_out" => "signed out".to_owned(),
                "unknown" => "sign-in unknown".to_owned(),
                _ => "not checked yet".to_owned(),
            };
            // Why it cannot be told, as agy's: kept in the OS keychain.
            let reason = match sign_in["reason"].as_str() {
                Some(reason) if sign_in["state"] == "unknown" => {
                    format!(r#"<span class="sub">{}</span>"#, escape(reason))
                }
                _ => String::new(),
            };
            let ends = sign_in_ends(account).unwrap_or_else(|| {
                if sign_in["state"] == "signed_in" {
                    r#"<span class="sub">end not reported</span>"#.to_owned()
                } else {
                    String::new()
                }
            });
            let plan = match account["plan"].as_str() {
                Some(plan) => escape(&plan_label(plan)),
                None => r#"<span class="sub">-</span>"#.to_owned(),
            };
            let windows = list(&account["windows"]);
            let uses = if windows.is_empty() {
                r#"<span class="sub">-</span>"#.to_owned()
            } else {
                compact_uses(windows)
            };
            format!(
                r#"<tr><td>{}{}</td><td>{}</td><td>{}</td><td>{plan}</td><td>{uses}</td><td class="num">{}</td><td>{}</td></tr>"#,
                agent_mark(s(&account["agent"])),
                account_key(s(&account["agent"]), account["account"].as_str()),
                account_state(account),
                lines([signed, reason, ends]),
                t(&account["cap"]),
                account_detail(account)
            )
        })
        .collect();
    if rows.is_empty() {
        r#"<tr><td class="empty" colspan="7">no account folder</td></tr>"#.clone_into(&mut rows);
    }
    let error = if view["error"].is_null() {
        String::new()
    } else {
        format!("<p>{}</p>", pill("critical", s(&view["error"])))
    };
    format!(
        concat!(
            r#"<article class="panel"><h2 id="accounts-h">Accounts <span class="sub">worst first, sign-in as last checked</span></h2>{error}"#,
            r#"<div class="scroll hscroll" role="region" aria-labelledby="accounts-h"><table class="wide"><colgroup><col style="width:17%"><col style="width:120px"><col style="width:17%">"#,
            r#"<col style="width:72px"><col><col style="width:44px"><col style="width:136px"></colgroup>"#,
            r#"<thead><tr><th scope="col">Account</th><th scope="col">State</th><th scope="col">Sign-in</th><th scope="col">Plan</th>"#,
            r#"<th scope="col">Usage</th><th scope="col">Cap</th><th scope="col">Detail</th></tr></thead><tbody>{rows}</tbody></table></div></article>"#
        ),
        error = error,
        rows = rows,
    )
}

/// A list's items joined by spaces, any other value as text.
fn text_of_list(value: &Value) -> String {
    match value.as_array() {
        Some(items) => items.iter().map(text_of).collect::<Vec<_>>().join(" "),
        None => text_of(value),
    }
}

/// The allocator's last decisions.
fn allocator_panel(snapshot: &Value) -> String {
    let mut rows = String::new();
    for line in list(&snapshot["health"]["allocator"]).iter().rev() {
        let fields = &line["fields"];
        let mut summary: Vec<String> = list(&line["usage"])
            .iter()
            .map(|agent| {
                let windows = match agent["windows"].as_array() {
                    Some(windows) => windows
                        .iter()
                        .map(|window| format!("{}:{}%", e(&window["name"]), t(&window["used_pct"])))
                        .collect::<Vec<_>>()
                        .join(","),
                    None => "unknown".to_owned(),
                };
                format!("{}={}[{windows}]", e(&agent["agent"]), t(&agent["cap"]))
            })
            .collect();
        summary.extend(
            [
                "usage",
                "allowed",
                "busy",
                "claimable",
                "young",
                "ready",
                "spawning",
            ]
            .iter()
            .filter(|key| !fields[**key].is_null())
            .map(|key| format!("{key}={}", e(&fields[*key]))),
        );
        if truthy(&line["claimable_unverified"]) {
            summary.push(pill("warning", "claimable unverified"));
        }
        let summary = if summary.is_empty() {
            e(&line["text"])
        } else {
            summary.join(" ")
        };
        write!(
            rows,
            r#"<tr><td class="sub">{}</td><td><span class="chip strong">{}</span>{}</td><td title="{}">{summary}</td></tr>"#,
            sample_time(&line["time"]),
            e(&line["kind"]),
            e(&line["slot"]),
            e(&line["text"])
        )
        .ok();
    }
    if rows.is_empty() {
        r#"<tr><td class="empty">no allocator line</td></tr>"#.clone_into(&mut rows);
    }
    format!(
        r#"<article class="panel"><h2 id="allocator-h">Allocator <span class="sub">state/logs/allocator.log, newest first</span></h2><div class="scroll" role="region" aria-labelledby="allocator-h"><table><colgroup><col style="width:76px"><col style="width:110px"><col></colgroup>{}{rows}</table></div></article>"#,
        unseen_head(&["Logged", "Kind", "Decision"])
    )
}

/// A line from a device's anchor down to `track`, across to `gutter`, down to `middle` and into a
/// card's side at `end`, its corners rounded.
fn elbow_path(x: f64, y: f64, track: f64, gutter: f64, middle: f64, end: f64) -> String {
    let across = if gutter < x { -1.0 } else { 1.0 };
    let turn = 6.0_f64.min((gutter - x).abs() / 2.0);
    let drop = 6.0_f64.min((middle - track) / 2.0).max(0.0);
    format!(
        "M{x:.1},{y:.1} V{:.1} Q{x:.1},{track:.1} {:.1},{track:.1} H{:.1} Q{gutter:.1},{track:.1} {gutter:.1},{:.1} V{:.1} Q{gutter:.1},{middle:.1} {:.1},{middle:.1} H{end:.1}",
        track - turn,
        x + across * turn,
        gutter - across * turn,
        track + turn,
        middle - drop,
        gutter + drop,
    )
}

/// The flow diagram: devices on top, issue cards in state columns under them, a line from each
/// card to each device lane it holds (solid) or waits for (dashed), and the newest transitions
/// under it. A card that moved since the last diagram starts where it was and slides to its
/// place; new cards and lines fade in. Positions come from the snapshot, so the page needs no
/// script.
fn flow_section(snapshot: &Value) -> String {
    let flow = &snapshot["flow"];
    if !truthy(flow) {
        return String::new();
    }
    #[allow(clippy::cast_possible_truncation)]
    let (width, height) = (
        flow["width"].as_f64().unwrap_or(0.0) as i64,
        flow["height"].as_f64().unwrap_or(0.0) as i64,
    );
    let moved: Vec<&Value> = list(&flow["cards"])
        .iter()
        .filter(|card| truthy(&card["moved"]))
        .map(|card| &card["issue"])
        .collect();
    // Each edge runs at right angles: down from its device to a track of its own in the band above
    // the column titles, along it to the gutter left of its card's column, down that gutter and into
    // the card's side, so no line crosses a card, a title or another line's track.
    let titles_y = list(&flow["columns"])
        .first()
        .and_then(|column| column["y"].as_f64())
        .unwrap_or(0.0);
    let mut paths = String::new();
    for (index, edge) in list(&flow["edges"]).iter().enumerate() {
        let coordinate = |key: &str| edge[key].as_f64().unwrap_or(0.0);
        let (x1, y1, x2, y2) = (
            coordinate("x1"),
            coordinate("y1"),
            coordinate("x2"),
            coordinate("y2"),
        );
        let card = list(&flow["cards"])
            .iter()
            .find(|card| card["issue"] == edge["issue"]);
        let (card_x, card_middle) = card.map_or((x1, y1), |card| {
            let number = |key: &str| card[key].as_f64().unwrap_or(0.0);
            (number("x"), number("y") + number("h") / 2.0)
        });
        let tracks = ((titles_y - y2 - 20.0) / 8.0).floor().max(1.0);
        #[allow(clippy::cast_precision_loss)]
        let track = y2 + 10.0 + (index as f64 % tracks) * 8.0;
        let path = elbow_path(x2, y2, track, card_x - 4.0, card_middle, card_x);
        let state = if moved.contains(&&edge["issue"]) {
            "late"
        } else if truthy(&edge["fresh"]) {
            "fresh"
        } else {
            ""
        };
        let edge_key: Vec<String> = ["issue", "device", "lane", "kind"]
            .iter()
            .map(|key| text_of(&edge[*key]))
            .collect();
        write!(
            paths,
            r#"<path class="fedge {lane} {kind} {state}" data-key="edge-{key}" d="{path}"><title>#{issue} {kind} the {lane} lane of {device}</title></path>"#,
            lane = e(&edge["lane"]),
            kind = e(&edge["kind"]),
            key = escape(&edge_key.join("|")),
            issue = e(&edge["issue"]),
            device = e(&edge["device"]),
        )
        .ok();
    }
    let mut parts = vec![format!(
        r#"<svg class="flow-edges" data-key="edges" width="{width}" height="{height}" viewBox="0 0 {width} {height}" aria-hidden="true">{paths}</svg>"#
    )];
    parts.extend(list(&flow["devices"]).iter().map(flow_device));
    for column in list(&flow["columns"]) {
        parts.push(format!(
            r#"<div class="fcol" data-key="col-{}" style="left:{}px;top:{}px;width:{}px">{} <span class="sub">{}</span></div>"#,
            e(&column["key"]),
            t(&column["x"]),
            t(&column["y"]),
            t(&column["w"]),
            e(&column["title"]),
            t(&column["count"])
        ));
        if truthy(&column["hidden"]) {
            parts.push(format!(
                r#"<div class="fmore" data-key="more-{}" style="left:{}px;top:{}px">+{} more</div>"#,
                e(&column["key"]),
                column["x"].as_i64().unwrap_or(0) + 4,
                t(&column["more_y"]),
                t(&column["hidden"])
            ));
        }
    }
    let many = many_projects(snapshot);
    parts.extend(
        list(&flow["cards"])
            .iter()
            .map(|card| flow_card(card, many)),
    );
    let mut legend = r#"<div class="flow-legend">"#.to_owned();
    for lane in list(&flow["lanes"]).iter().map(s) {
        let lane_name = if lane == "device" {
            "a device"
        } else {
            "a compile lane"
        };
        for kind in ["holds", "waits"] {
            write!(
                legend,
                r#"<span><svg width="28" height="8"><line x1="0" y1="4" x2="28" y2="4" class="fedge {lane} {kind}"/></svg> {} {lane_name}</span>"#,
                kind.replace("waits", "waits for"),
                lane = escape(lane),
            )
            .ok();
        }
    }
    legend.push_str("<span>cards slide to their new state on each refresh</span></div>");
    let mut trail: String = list(&flow["transitions"])
        .iter()
        .take(8)
        .map(|transition| {
            format!(
                r#"<li title="{0} → {1}"><span class="sub">{2}</span> <b>#{3}</b> {0} → {1}</li>"#,
                e(&transition["from"]),
                e(&transition["to"]),
                clock(&transition["time"], false),
                e(&transition["issue"])
            )
        })
        .collect();
    if trail.is_empty() {
        r#"<li class="note">no transition seen yet</li>"#.clone_into(&mut trail);
    }
    format!(
        concat!(
            r#"<section class="panel"><h2 id="flow-h">Flow <span class="sub">issues by state, and the device each holds or waits for</span></h2>"#,
            r#"{}<div class="flow-scroll" role="region" aria-labelledby="flow-h"><div class="flow-canvas" style="width:{}px;height:{}px">{}</div></div><ol class="flow-trail">{}</ol></section>"#
        ),
        legend,
        width,
        height,
        parts.concat(),
        trail
    )
}

/// One device node: device use and memory when probed, load, lease holders and compile lane
/// when the instance has them, why the harness places no kit on it, and the idle flag.
fn flow_device(device: &Value) -> String {
    let util = &device["gpu_util_pct"];
    let flagged = truthy(&device["idle_with_queue"]);
    let flag = if flagged {
        pill(
            "warning",
            device["idle_flag"]
                .as_str()
                .filter(|flag| !flag.is_empty())
                .unwrap_or("device idle, queue waiting"),
        )
    } else {
        String::new()
    };
    let status_text = device["status"]
        .as_str()
        .filter(|status| !status.is_empty());
    let status = pill(
        status_level(status_text.unwrap_or("")).unwrap_or("idle"),
        status_text.unwrap_or("unknown"),
    );
    let cores = if truthy(&device["nproc"]) {
        t(&device["nproc"])
    } else {
        "?".to_owned()
    };
    let load = format!("{} / {cores} cores", number(&device["load1"], 1));
    let probed = !util.is_null() || truthy(&device["gpu_name"]);
    let mut usage = String::new();
    let mut memory = String::new();
    if probed {
        let width = util.as_f64().unwrap_or(0.0).clamp(0.0, 100.0);
        let name = if truthy(&device["gpu_name"]) {
            e(&device["gpu_name"])
        } else {
            "device".to_owned()
        };
        usage = format!(
            r#"<div class="sub">{name}</div><div class="use"><span class="sub">Device</span><span class="meter"{}><b style="width:{width:.0}%"></b></span><span class="num">{}</span></div>"#,
            meter_role("Device", width, &percent(util)),
            percent(util)
        );
        if !device["gpu_mem_total_mb"].is_null() {
            memory = format!(
                r#"<div class="sub num">device memory {} / {} GB</div>"#,
                gb(&device["gpu_mem_used_mb"]),
                gb(&device["gpu_mem_total_mb"])
            );
        }
    }
    let device_width = device["w"].as_f64().unwrap_or(0.0);
    let mut holders = String::new();
    let mut anchors = String::new();
    if !device["holders"].is_null() {
        let held: Vec<String> = list(&device["holders"]).iter().map(e).collect();
        let held = if held.is_empty() {
            "no lease held".to_owned()
        } else {
            held.join(", ")
        };
        holders = format!(r#"<div class="holders" title="{held}">lease: {held}</div>"#);
        write!(
            anchors,
            r#"<span style="left:{:.0}px">▾ device</span>"#,
            device_width * 0.3
        )
        .ok();
    }
    let mut compile_line = String::new();
    if !device["compile"].is_null() {
        compile_line = format!(r#"<div class="sub">{}</div>"#, e(&device["compile"]));
        write!(
            anchors,
            r#"<span style="left:{:.0}px">▾ compile</span>"#,
            device_width * 0.75
        )
        .ok();
    }
    if truthy(&device["note"]) {
        write!(
            compile_line,
            r#"<div class="sub">{}</div>"#,
            e(&device["note"])
        )
        .ok();
    }
    format!(
        concat!(
            r#"<div class="fdev{flagged}" data-key="device-{key}" style="left:{x}px;top:{y}px;width:{w}px;height:{h}px">"#,
            r#"<div class="top"><span><b>{tag}</b> <span class="sub">{name}</span></span><span class="pills">{flag}{status}</span></div>"#,
            r#"{usage}<div class="sub num">load {load}</div>{memory}{holders}{compile}<div class="anchors">{anchors}</div></div>"#
        ),
        flagged = if flagged { " flagged" } else { "" },
        key = e(&device["key"]),
        x = t(&device["x"]),
        y = t(&device["y"]),
        w = t(&device["w"]),
        h = t(&device["h"]),
        tag = e(&device["tag"]),
        name = e(&device["name"]),
        flag = flag,
        status = status,
        usage = usage,
        load = load,
        memory = memory,
        holders = holders,
        compile = compile_line,
        anchors = anchors,
    )
}

/// One issue card at its place; a moved card starts at its old place, a new one fades in.
fn flow_card(card: &Value, many: bool) -> String {
    let mut classes = format!("fcard {}", e(&card["column"]));
    let mut motion = String::new();
    if truthy(&card["moved"]) && !card["from_x"].is_null() {
        classes.push_str(" moved");
        let delta = |from: &str, to: &str| {
            card[from].as_f64().unwrap_or(0.0) - card[to].as_f64().unwrap_or(0.0)
        };
        motion = format!(
            ";--dx:{:.0}px;--dy:{:.0}px",
            delta("from_x", "x"),
            delta("from_y", "y")
        );
    } else if truthy(&card["fresh"]) {
        classes.push_str(" fresh");
    }
    let chips: String = list(&card["chips"])
        .iter()
        .map(|chip| format!(r#"<span class="chip">{}</span>"#, e(chip)))
        .collect();
    let hover = format!(
        "#{} {}: {}",
        t(&card["issue"]),
        s(&card["title"]),
        s(&card["detail"])
    );
    format!(
        concat!(
            r#"<div class="{classes}" data-key="issue-{issue}"{project} style="left:{x}px;top:{y}px;width:{w}px;height:{h}px{motion}" title="{hover}">"#,
            r#"<div class="l1">{prefix}{link}{chips}</div><div class="l2">{detail}</div><div class="l3">{title}</div></div>"#
        ),
        classes = classes,
        issue = card["issue"].as_i64().unwrap_or(0),
        project = project_attribute(card),
        prefix = project_prefix(card, many),
        x = t(&card["x"]),
        y = t(&card["y"]),
        w = t(&card["w"]),
        h = t(&card["h"]),
        motion = motion,
        hover = escape(&hover),
        link = issue_link(&card["issue"], &card["url"]),
        chips = chips,
        detail = e(&card["detail"]),
        title = e(&card["title"]),
    )
}

/// Every source's age, cadence, duration and last error.
fn sources_footer(snapshot: &Value, token_query: &str) -> String {
    let sources = &snapshot["sources"];
    let mut names: Vec<&str> = SOURCE_ORDER
        .iter()
        .copied()
        .filter(|name| !sources[*name].is_null())
        .collect();
    if let Some(map) = sources.as_object() {
        names.extend(
            map.keys()
                .map(String::as_str)
                .filter(|name| !SOURCE_ORDER.contains(name)),
        );
    }
    let mut rows = String::new();
    for name in names {
        let source = &sources[name];
        if source["interval_s"].as_f64().unwrap_or(0.0) <= 0.0 && source["age_s"].is_null() {
            continue;
        }
        let age = if source["age_s"].is_null() {
            "never".to_owned()
        } else {
            duration(&source["age_s"])
        };
        let took = if source["duration_s"].is_null() {
            String::new()
        } else {
            format!("{} s", t(&source["duration_s"]))
        };
        let error_class = if truthy(&source["error"]) { "err" } else { "" };
        write!(
            rows,
            r#"<tr><td>{}</td><td>{age}</td><td>every {}</td><td>{took}</td><td class="{error_class}">{}</td></tr>"#,
            escape(name),
            duration(&source["interval_s"]),
            e(or(&source["error"], &Value::String(String::new())))
        )
        .ok();
    }
    let table = if rows.is_empty() {
        r#"<div class="empty">no source read yet</div>"#.to_owned()
    } else {
        format!(
            concat!(
                r#"<div class="hscroll" role="region" aria-label="Sources"><table><colgroup><col style="width:120px"><col style="width:70px">"#,
                r#"<col style="width:90px"><col style="width:70px"><col></colgroup>"#,
                "<tr><th scope=\"col\">Source</th><th scope=\"col\">Age</th><th scope=\"col\">Cadence</th><th scope=\"col\">Took</th><th scope=\"col\">Last error</th></tr>{}</table></div>"
            ),
            rows
        )
    };
    format!(
        r#"<footer class="panel">{table}<div class="json">JSON: <a href="/api/state{}">/api/state</a></div></footer>"#,
        escape(token_query)
    )
}

fn window_hours(snapshot: &Value) -> f64 {
    snapshot["history_hours"]
        .as_f64()
        .filter(|hours| *hours != 0.0)
        .unwrap_or(6.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn accounts_snapshot(text: &str) -> Value {
        json!({"accounts": {"error": null, "accounts": [
            {"agent": "claude", "account": "old", "state": "ended", "days_left": -2, "plan": "max",
             "sign_in": {"state": "signed_in", "method": "claude.ai", "expires_at": "2025-11-27T10:40:00Z"},
             "cap": 0, "reading": {"state": "fresh"}, "age_s": 60},
            {"agent": "claude", "account": "work", "state": "ending", "days_left": 6, "plan": text,
             "sign_in": {"state": "signed_in", "method": text, "expires_at": "2025-12-05T10:40:00Z"},
             "cap": 2, "reading": {"state": "fresh"}, "age_s": 60},
            {"agent": "codex", "account": "home", "state": "busy", "days_left": null, "plan": null, "detail": text,
             "sign_in": {"state": "signed_in", "method": "chatgpt"}, "cap": 1, "reading": {"state": "fresh"}, "age_s": 60},
            {"agent": "codex", "account": "gone", "state": "signed-out", "days_left": null, "plan": null,
             "sign_in": {"state": "signed_out"}, "cap": 0, "reading": {"state": "fresh"}, "age_s": 60},
            {"agent": "claude", "account": "full", "state": "limited", "days_left": 20, "plan": "max_20x",
             "detail": "5-hour at 92%", "sign_in": {"state": "signed_in", "expires_at": "2025-03-19T10:40:00Z"},
             "cap": 0, "reading": {"state": "fresh"}, "age_s": 60},
            {"agent": "claude", "account": "new", "state": "unknown", "days_left": null, "plan": null,
             "cap": 0, "reading": {"state": "fresh"}, "age_s": 60}]}})
    }

    #[test]
    fn accounts_show_their_state_end_and_plan() {
        let panel = accounts_panel(&accounts_snapshot("max_20x"));
        for text in [
            "claude@<wbr>old</td><td><span class=\"pill critical\"><i></i>sign-in ended</span></td><td><span class=\"lines\"><span>signed in (claude.ai)</span><span><span class=\"pill critical\"><i></i>ended 11-27 10:40Z</span></span></span></td><td>Max</td>",
            r#"<thead><tr><th scope="col">Account</th><th scope="col">State</th><th scope="col">Sign-in</th><th scope="col">Plan</th><th scope="col">Usage</th><th scope="col">Cap</th><th scope="col">Detail</th></tr></thead>"#,
            "<span class=\"pill warning\"><i></i>sign-in ending</span>",
            "<span class=\"pill warning\"><i></i>ends in 6 days</span> <span class=\"sub nowrap\">12-05 10:40Z</span>",
            "<td>Max 20x</td>",
            "<span class=\"pill info\"><i></i>busy</span></td>",
            "<td><span class=\"lines\"><span><span class=\"sub\">max_20x</span></span><span><span class=\"sub\">read 1m ago</span></span></span></td>",
            "<span>signed in (chatgpt)</span><span><span class=\"sub\">end not reported</span></span>",
            "<span class=\"pill critical\"><i></i>signed out</span>",
            "<span class=\"pill warning\"><i></i>limited</span></td>",
            "<span class=\"sub\">5-hour at 92%</span>",
            "<span class=\"sub\">ends in 20 days, <span class=\"nowrap\">03-19 10:40Z</span></span>",
            "<span class=\"pill idle\"><i></i>unknown</span>",
            "<span>not checked yet</span>",
        ] {
            assert!(panel.contains(text), "{text}\n{panel}");
        }
        let hostile = accounts_panel(&accounts_snapshot("<img src=x onerror=alert(1)>"));
        assert!(!hostile.contains("<img"), "{hostile}");
        assert_eq!(
            hostile
                .matches("&lt;img src=x onerror=alert(1)&gt;")
                .count(),
            3,
            "the plan, method and detail, each escaped: {hostile}"
        );
    }

    fn every_agent_snapshot(hostile: &str) -> Value {
        let window = |name: &str, used: f64, minutes: u64, resets: Value| {
            json!({"name": name, "used_pct": used, "window_minutes": minutes, "resets_at": resets,
                   "long": minutes >= 1440, "steps": [60, 70, 80], "cap": 4})
        };
        let claude_windows = json!([
            window("weekly", 31.0, 10_080, json!("2026-12-24T00:00:00Z")),
            window("five_hour", 12.0, 300, json!("2026-12-20T09:00:00Z")),
        ]);
        json!({
            "usage": {"available": true, "width": 4, "pool_cap": 4, "room": 4, "cooling": [], "agents": [
                {"agent": "claude", "account": "work", "cap": 4, "running": 0, "windows": claude_windows,
                 "reading": {"state": "fresh"}, "age_s": 30}]},
            "accounts": {"error": null, "accounts": [
                {"agent": "claude", "account": "work", "state": "ready", "cap": 4, "plan": "max",
                 "days_left": 20, "sign_in": {"state": "signed_in", "expires_at": "2026-01-09T10:40:00Z"},
                 "reading": {"state": "fresh"}, "age_s": 30,
                 "windows": claude_windows},
                {"agent": "claude", "account": "home", "state": "ending", "cap": 2, "plan": "pro",
                 "days_left": 3, "sign_in": {"state": "signed_in", "expires_at": "2025-12-23T10:40:00Z"},
                 "reading": {"state": "fresh"}, "age_s": 90,
                 "windows": [window("weekly", 72.0, 10_080, Value::Null)]},
                {"agent": "codex", "account": "work", "state": "ready", "cap": 0, "plan": null,
                 "sign_in": {"state": "signed_in"}, "windows": [], "age_s": null,
                 "reading": {"state": "unreadable", "detail": "no reading yet"}},
                {"agent": "codex", "account": "home", "state": "limited", "cap": 0, "plan": null,
                 "sign_in": {"state": "signed_in"}, "reading": {"state": "fresh"}, "age_s": 60,
                 "windows": [window("five_hour", 20.0, 300, json!(1_797_760_395)),
                             window("weekly", 35.0, 10_080, json!(1_798_347_195)),
                             window("limit_reached", 100.0, 300, Value::Null)]},
                {"agent": "agy", "account": "default", "state": "unknown", "cap": 4, "plan": null,
                 "sign_in": {"state": "unknown", "reason": "agy keeps it in the OS keychain"}, "reading": {"state": "fresh"}, "age_s": 60,
                 "windows": [window("gemini_weekly", 10.0, 10_080, json!(1_798_347_195)),
                             window("gemini_five_hour", 60.0, 300, Value::Null),
                             window("other_weekly", 0.0, 10_080, Value::Null),
                             window(hostile, 0.0, 300, Value::Null)]}]}
        })
    }

    #[test]
    fn a_usage_meter_warns_from_its_first_step_and_is_critical_from_its_last_or_its_ceiling() {
        let window = |used: f64, cap: u64| json!({"name": "five_hour", "used_pct": used, "steps": [60, 70, 80], "cap": cap});
        assert_eq!(usage_level(&window(59.0, 4)), "");
        assert_eq!(usage_level(&window(60.0, 2)), " warning");
        assert_eq!(usage_level(&window(79.0, 1)), " warning");
        assert_eq!(usage_level(&window(80.0, 0)), " critical");
        assert_eq!(
            usage_level(&window(75.0, 0)),
            " critical",
            "a ceiling under the last step"
        );
        assert_eq!(usage_level(&json!({"used_pct": 99.0})), "", "no steps");
        let block = usage_block(&json!({"available": true, "agents": [
            {"agent": "claude", "cap": 0, "reading": {"state": "fresh"}, "windows": [window(85.0, 0)]}]}))
        .1;
        assert!(
            block.contains(r#"<span class="meter critical" title="steps 60%, 70%, 80%" role="meter" aria-label="5-hour" aria-valuemin="0" aria-valuemax="100" aria-valuenow="85" aria-valuetext="85%, cap 0">"#),
            "{block}"
        );
    }

    #[test]
    fn a_window_of_a_seat_its_freshness_zeroes_shows_the_seats_cap_and_why() {
        let window =
            json!({"name": "five_hour", "used_pct": 20.0, "steps": [60, 70, 80], "cap": 4});
        let block = |state: &str, cap: u64| {
            usage_block(&json!({"available": true, "agents": [
                {"agent": "codex", "cap": cap, "reading": {"state": state}, "windows": [window.clone()]}]}))
            .1
        };
        assert!(block("stale", 0).contains("<span>cap 0 (stale)</span>"));
        assert!(block("holding", 1).contains("<span>cap 1 (holding)</span>"));
        assert!(block("fresh", 4).contains("<span>cap 4</span>"));
    }

    #[test]
    fn every_account_shows_its_windows_in_the_accounts_view() {
        let panel = accounts_panel(&every_agent_snapshot("other_five_hour"));
        for text in [
            r#"<span class="w">5-hour</span><span class="meter" role="meter" aria-label="5-hour" aria-valuemin="0" aria-valuemax="100" aria-valuenow="20" aria-valuetext="20%"><b style="width:20%"></b></span><span class="v num">20%</span>"#,
            r#"<span class="w">Weekly</span><span class="meter warning" role="meter" aria-label="Weekly" aria-valuemin="0" aria-valuemax="100" aria-valuenow="72" aria-valuetext="72%"><b style="width:72%"></b></span><span class="v num">72%</span><span class="note num"></span>"#,
            r#"<span class="w">Limit reached</span><span class="meter critical" role="meter" aria-label="Limit reached" aria-valuemin="0" aria-valuemax="100" aria-valuenow="100" aria-valuetext="100%"><b style="width:100%"></b></span>"#,
            // Each of agy's groups together, shortest first.
            r#"<span class="w">Gemini 5-hour</span><span class="meter warning" role="meter" aria-label="Gemini 5-hour" aria-valuemin="0" aria-valuemax="100" aria-valuenow="60" aria-valuetext="60%"><b style="width:60%"></b></span><span class="v num">60%</span><span class="note num"></span></div><div><span class="w">Gemini weekly</span>"#,
            r#"<span class="w">Other 5-hour</span><span class="meter" role="meter" aria-label="Other 5-hour" aria-valuemin="0" aria-valuemax="100" aria-valuenow="0" aria-valuetext="0%"><b style="width:0%"></b></span><span class="v num">0%</span><span class="note num"></span></div><div><span class="w">Other weekly</span>"#,
            "</svg>agy@<wbr>default</td>",
            r#"<span>sign-in unknown</span><span><span class="sub">agy keeps it in the OS keychain</span></span>"#,
            "</svg>codex@<wbr>work</td>",
            r#"<span class="pill idle"><i></i>no reading yet</span>"#,
        ] {
            assert!(panel.contains(text), "{text}\n{panel}");
        }
        assert!(!panel.contains("unreadable"), "{panel}");
        let hostile = accounts_panel(&every_agent_snapshot("<img src=x>_weekly"));
        assert!(!hostile.contains("<img"), "{hostile}");
        assert!(hostile.contains("&lt;img src=x&gt; weekly"), "{hostile}");
    }

    #[test]
    fn a_window_without_a_reset_time_says_none() {
        for resets in [Value::Null, json!(""), json!("soon"), json!(-1)] {
            let window = json!({"name": "weekly", "used_pct": 3, "window_minutes": 10_080, "resets_at": resets});
            let shown = compact_uses(&[window]);
            assert!(!shown.contains("resets"), "{resets}: {shown}");
        }
        let at = json!({"name": "weekly", "used_pct": 3, "window_minutes": 10_080, "resets_at": "2025-12-05T10:40:00Z"});
        assert!(compact_uses(&[at]).contains("<span>resets 12-05 10:40Z</span>"));
    }

    #[test]
    fn the_masthead_names_the_page_and_its_repository_and_labels_the_state() {
        let head = masthead(&json!({"title": "<b>web</b>", "repo": "example/web", "harness": {}}));
        assert!(
            head.contains(r#"<h1>&lt;b&gt;web&lt;/b&gt; <span class="repo"><a href="https://github.com/example/web" target="_blank" rel="noopener noreferrer">example/web</a></span></h1>"#),
            "{head}"
        );
        assert!(head.contains(r#"<span class="pill good state"><i></i>Running</span>"#));
        let held = masthead(&json!({"hold": "the build farm is down", "harness": {}}));
        assert!(held.contains("<h1>Harness status "), "{held}");
        assert!(held.contains(r#"<span class="pill warning state"><i></i>Held</span>"#));
        assert!(!held.contains("build farm"), "why is the attention list's");
        for paused in [
            json!({"harness": {"paused": true}, "hold": "x"}),
            json!({"harness": {}, "projects": {"paused": true}}),
        ] {
            assert!(
                masthead(&paused)
                    .contains(r#"<span class="pill warning state"><i></i>Paused</span>"#)
            );
        }
    }

    #[test]
    fn attention_leads_the_overview_under_the_masthead() {
        let page = render(&json!({"hold": "x", "harness": {}}), 30, "");
        let at = |text: &str| page.find(text).expect(text);
        assert!(at(r#"<div class="masthead">"#) < at(r#"<section class="view" id="overview""#));
        assert!(at(r#"data-section="attention""#) < at(r#"data-section="header""#));
    }

    #[test]
    fn ticks_live_lists_each_ticks_issue_and_model_linked_to_the_ticks_view() {
        let head = header(&json!({"harness": {"live_ticks": 3}, "ticks": [
            {"issue": 41, "agent": "claude", "model_label": "Opus 5.5", "kind": "work"},
            {"issue": null, "choosing": true, "agent": "codex", "model_label": "<b>x</b>", "kind": "landing"},
            {"issue": null, "agent": "other", "kind": "work"}]}));
        for text in [
            r##"<ul class="live" aria-label="Live ticks"><li><a href="#ticks">#41 <span class="sub"><svg class="mark" aria-hidden="true"><use href="#mark-claude"/></svg>Opus 5.5</span></a></li>"##,
            r##"<li><a href="#ticks">choosing an issue <span class="sub"><svg class="mark" aria-hidden="true"><use href="#mark-codex"/></svg>&lt;b&gt;x&lt;/b&gt; landing</span></a></li>"##,
            r##"<li><a href="#ticks">issue unknown <span class="sub">?</span></a></li></ul>"##,
        ] {
            assert!(head.contains(text), "{text}\n{head}");
        }
        assert!(!header(&json!({"harness": {}})).contains("<ul"));
    }

    #[test]
    fn an_account_name_may_break_only_after_its_at_sign_or_a_hyphen() {
        assert_eq!(
            account_key("claude", Some("kickthemoon0817-gmail")),
            "claude@<wbr>kickthemoon0817-gmail"
        );
        assert_eq!(account_key("<b>", Some("<i>")), "&lt;b&gt;@<wbr>&lt;i&gt;");
        assert_eq!(account_key("codex", None), "codex");
    }

    #[test]
    fn a_sparkline_names_its_values_to_a_screen_reader() {
        let row = spark_row(
            "Memory",
            "32 GB<br>6 h",
            &[(3600.0, 40.0), (7200.0, 62.5)],
            7200.0,
            6.0,
            Some(100.0),
            None,
            "%",
            &[],
            None,
        );
        assert!(
            row.contains(r#"aria-label="Memory, last 6 h: now 62%, peak 62%, 2 samples""#),
            "{row}"
        );
    }

    #[test]
    fn no_list_or_table_is_left_empty() {
        let page = render(
            &json!({"supervisor": {"directive": {"status": "none"}, "next_due": {}},
                    "machines": [{"key": "local", "name": "box", "kind": "local", "status": "ok"}]}),
            30,
            "",
        );
        for empty in ["<ul></ul>", "<table></table>", "<ul class=\"list\"></ul>"] {
            assert!(!page.contains(empty), "{empty}");
        }
        for table in page.split("<table").skip(1) {
            let table = table.split("</table>").next().unwrap_or_default();
            assert!(table.contains("<td"), "a table with no row: {table}");
        }
        assert!(page.contains(r#"<div class="empty">no run yet</div>"#));
        assert!(page.contains(r#"<div class="empty">no source read yet</div>"#));
    }

    #[test]
    fn claimable_shows_its_count_even_at_zero_and_none_before_a_read() {
        let head = header(&json!({"harness": {"waiting_count": 0, "work_waiting": false}}));
        assert!(
            head.contains(r#"<span class="k">Claimable</span><span class="v num">0</span></div>"#),
            "{head}"
        );
        let head = header(&json!({"harness": {"waiting_count": 2, "work_waiting": true}}));
        assert!(
            head.contains(r#"<span class="v num">2</span><span class="pill warning"><i></i>work waiting, slots idle</span>"#),
            "{head}"
        );
        let head = header(&json!({"harness": {"waiting_count_from_failing_read": true}}));
        assert!(
            head.contains(r#"<span class="k">Claimable</span><span class="note">GitHub not read yet</span></div>"#),
            "{head}"
        );
        assert!(!head.contains("at the last good read"), "{head}");
    }

    #[test]
    fn the_overview_shows_every_account_the_seats_leave_out_by_agent() {
        let snapshot = every_agent_snapshot("other_five_hour");
        let head = header(&snapshot);
        let others = &head[head.find(r#"<div class="figures others">"#).expect(&head)..];
        let order = [
            "claude@<wbr>home",
            "codex@<wbr>work",
            "codex@<wbr>home",
            "agy@<wbr>default",
        ];
        for key in order {
            assert!(
                others.contains(&format!("</svg>{key}</span>")),
                "{key}\n{others}"
            );
        }
        let at = |key: &str| others.find(&format!("</svg>{key}</span>")).unwrap();
        assert!(order.windows(2).all(|pair| at(pair[0]) < at(pair[1])));
        assert_eq!(
            others.matches(r#"<div class="figures others">"#).count(),
            3,
            "a row per agent"
        );
        assert!(
            !others.contains("claude@<wbr>work"),
            "a seat shows once, above"
        );
        assert!(others.contains(r#"<span class="pill idle"><i></i>no reading yet</span>"#));
        // Each with its fullest window alone, and when its sign-in ends.
        let agy = &others[at("agy@<wbr>default")..];
        assert!(
            agy.contains(r#"<span class="w">Gemini 5-hour</span>"#),
            "{agy}"
        );
        assert!(
            !agy.contains("Gemini weekly") && !agy.contains("Other"),
            "{agy}"
        );
        let codex = &others[at("codex@<wbr>home")..at("agy@<wbr>default")];
        assert!(
            codex.contains("Limit reached") && !codex.contains(">Weekly<"),
            "{codex}"
        );
        assert!(
            others[at("claude@<wbr>home")..].contains("ends in 3 days"),
            "{others}"
        );
        // The soonest end of every account, a seat's included.
        assert!(
            head.contains(r#"<span class="k">Next sign-in end</span><span class="v num">3 days</span><span class="note">claude@home, 12-23 10:40Z</span>"#),
            "{head}"
        );
        // agy's seat in the lists stands for its one sign-in, whatever name it carries.
        let mut seated = snapshot.clone();
        seated["usage"]["agents"]
            .as_array_mut()
            .unwrap()
            .push(json!({"agent": "agy", "cap": 4, "windows": [], "reading": {"state": "fresh"}}));
        assert!(!header(&seated).contains("</svg>agy@<wbr>default</span>"));
    }

    #[test]
    fn cpu_and_memory_are_graphs_without_bars() {
        let snapshot = json!({"generated_epoch": 7200, "machines": [{
            "key": "local", "name": "box", "kind": "local", "status": "ok", "slots": [],
            "nproc": 8, "mem_total_mb": 32768,
            "history": {"load_per_core": [[3600, 0.5], [7200, 0.25]], "mem_pct": [[3600, 40.0], [7200, 62.5]]},
        }]});
        let page = render(&snapshot, 30, "");
        assert!(page.contains(r#"<span class="k">CPU<br>8 cores<br>"#));
        assert!(page.contains(r#"<span class="k">Memory<br>32.0 GB<br>"#));
        assert!(page.contains("<b>0.25</b><br>peak 0.50"));
        assert!(page.contains("<b>62%</b><br>peak 62%"));
        assert!(!page.contains(r#"<div class="meters">"#));
    }

    #[test]
    fn containers_fold_into_a_details_list() {
        let snapshot = json!({"generated_epoch": 0, "machines": [{
            "key": "local", "name": "box", "kind": "local", "status": "ok", "history": {}, "slots": [],
            "containers": [{"name": "dev-run-4", "status": "Up 8 minutes", "image": "sim:1"},
                           {"name": "sim_dev", "status": "Up 3 weeks", "image": "sim:2"}],
        }]});
        let page = render(&snapshot, 30, "");
        assert!(
            page.contains("<details><summary>containers <span class=\"sub\">2</span></summary>")
        );
        assert!(page.contains("<li><span class=\"line\" title=\"sim:1\">dev-run-4</span>"));
        assert!(!page.contains("dev-run-4 <span class=\"sub\">Up 8 minutes</span>; "));
    }

    #[test]
    fn every_value_is_escaped_and_only_https_links() {
        let snapshot = json!({"generated_epoch": 0, "leases": {"available": true, "slots": [], "waits": [
            {"issue": 1, "kind": "single-slot", "minutes": "<img src=x>", "tag": ""}]},
            "ticks": [{"issue": 7, "url": "javascript:alert(1)", "title": "t", "pid": "<b>pid</b>", "slot": "<q>"}],
            "machines": [{"key": "local", "name": "box", "kind": "local", "status": "ok", "history": {}, "slots": [],
                          "slot_count": "<script>", "nproc": "<u>"}],
            "flow": {"width": 10, "height": 10, "lanes": ["<x>"], "cards": [], "edges": [], "devices": [], "columns": []}});
        let page = render(&snapshot, 30, "");
        for raw in [
            "<img src=x>",
            "<b>pid</b>",
            "<q>",
            "<script> slots",
            "<u> cores",
            "class=\"fedge <x>",
        ] {
            assert!(!page.contains(raw), "{raw}");
        }
        assert!(!page.contains("javascript:"));
        assert!(page.contains("#7 "));
        let issue = github_mark("gh-issue");
        assert_eq!(
            issue_link(&json!(1), &json!("https://example.com/i/1")),
            format!(
                r#"{issue}<a href="https://example.com/i/1" target="_blank" rel="noopener noreferrer">#1</a>"#
            )
        );
        assert_eq!(
            issue_link(&json!(1), &json!("http://example.com/i/1")),
            format!("{issue}#1")
        );
        assert!(
            issue_link(&json!(2), &json!("https://example.com/o/r/pull/2"))
                .starts_with(&github_mark("gh-pull"))
        );
        assert!(
            merged_link(&json!(3), &json!("https://example.com/o/r/pull/3"))
                .starts_with(&github_mark("gh-merged"))
        );
        let repo = |name: &str| repo_name(&json!({"repo": name}));
        assert!(repo("o/r").contains(r#"href="https://github.com/o/r""#));
        assert!(
            repo("git.example.com/o/r").contains(r#"href="https://git.example.com/o/r" target="_blank" rel="noopener noreferrer">o/r</a>"#)
        );
        assert_eq!(repo("o/<b>"), "o/&lt;b&gt;");
        assert_eq!(repo(""), "");
    }

    #[test]
    fn the_queue_lede_names_each_other_projects_failing_read_and_its_age() {
        let snapshot = json!({"generated_epoch": 0, "queue": {"error": "own read failed",
            "fetched_at": "2026-11-29T10:00:00Z", "projects": [
            {"project": "api", "repo": "o/api", "own": true, "error": "own read failed"},
            {"project": "web", "repo": "o/web", "own": false, "error": "<b>rate limited</b>",
             "fetched_at": "2026-11-29T09:00:00Z"},
            {"project": null, "repo": "o/<i>", "own": false, "error": "GH_REPO is empty",
             "fetched_at": null},
            {"project": "ok", "repo": "o/ok", "own": false, "error": null,
             "fetched_at": "2026-11-29T10:00:00Z"}]}});
        let (_, section) = sections(&snapshot, "")
            .into_iter()
            .find(|(name, _)| name == "queue")
            .expect("a queue section");
        let lede = section
            .split(r#"<div class="note lede">"#)
            .nth(1)
            .and_then(|rest| rest.split("</div>").next())
            .expect("a lede");
        let web = format!(
            r#"<span><span class="err">web: GitHub: &lt;b&gt;rate limited&lt;/b&gt;; issues read {}</span></span>"#,
            sample_time(&json!("2026-11-29T09:00:00Z"))
        );
        assert!(lede.contains(&web), "{lede}");
        assert!(
            lede.contains(r#"<span class="err">o/&lt;i&gt;: GitHub: GH_REPO is empty; issues not read yet</span>"#),
            "{lede}"
        );
        assert!(
            !lede.contains("own read failed"),
            "its own error has a line of its own"
        );
        assert!(!lede.contains("ok: GitHub"), "{lede}");
        assert!(section.contains(r#"<div class="err">GitHub: own read failed</div>"#));
    }

    #[test]
    fn a_machine_with_no_history_yet_shows_its_probes_reading() {
        let snapshot = json!({"generated_epoch": 0, "machines": [{"key": "ci@b", "name": "ci@b",
            "kind": "remote", "load1": 4.0, "nproc": 16, "mem_used_mb": 8192.0,
            "mem_total_mb": 32768.0, "history": {"load_per_core": [], "mem_pct": []}}]});
        let page = render(&snapshot, 30, "");
        assert!(
            page.contains(r#"<span class="v"><b>0.25</b><br>no history yet</span>"#),
            "{page}"
        );
        assert!(
            page.contains(r#"<span class="v"><b>25%</b><br>no history yet</span>"#),
            "{page}"
        );
        assert!(!page.contains("no data"), "{page}");
    }

    fn records_snapshot(device: &str, resource: &str, used_s: &Value) -> Value {
        let quiet_day = |date: &str| {
            json!({"date": date, "resources": {}, "issues": {}, "runners": {},
                   "quiet": {"asked": 0, "wait_s": 0, "unserved": 0}})
        };
        let mut days: Vec<Value> = (23..29)
            .map(|day| quiet_day(&format!("2026-11-{day}")))
            .collect();
        days[5]["resources"] = json!({"dev-a/gpu0": 1800});
        days.push(json!({"date": "2026-11-29",
            "resources": {format!("{device}/{resource}"): 3600},
            "issues": {"repo#42": 600, "repo#7": 3000, resource: 60},
            "runners": {"arm": {"jobs": 2, "wait_s": 60, "run_s": 1200}, device: {"jobs": 1, "wait_s": 0, "run_s": 5}},
            "quiet": {"asked": 2, "wait_s": 630, "unserved": 1}}));
        json!({"generated_epoch": 0, "records": {
            "window_s": 21600,
            "resources": [{"device": device, "resource": resource, "sampled_s": 21600,
                           "held_s": 12960, "used_s": used_s, "runners": {"arm": 7200}}],
            "errors": [format!("{device}: not_supported: this fleetd keeps no records")],
            "error": null,
            "days": days}})
    }

    fn records_section(snapshot: &Value) -> Option<String> {
        sections(snapshot, "")
            .into_iter()
            .find(|(name, _)| name == "records")
            .map(|(_, body)| body)
    }

    #[test]
    fn records_show_each_cards_share_of_the_window_and_the_hosts_day_and_week() {
        let snapshot = records_snapshot("dev-a", "gpu0", &json!(9720));
        let panel = records_section(&snapshot).expect("a records section");
        for text in [
            r#"<span class="k"><span class="lines"><span>dev-a</span><span>gpu0</span></span></span><span class="v num">60%</span>"#,
            r#"<b style="width:60%"></b>"#,
            "<span>slot held of 6 h</span><span>card in use 45%</span></span>",
            r#"<div class="kv">dev-a: not_supported: this fleetd keeps no records</div>"#,
            r#"<h3>Today <span class="sub">2026-11-29</span></h3>"#,
            "<span>busy by issue</span><span>repo#7 <b>50m</b></span><span>repo#42 <b>10m</b></span>",
            r#"<tr><td>arm</td><td class="num">2</td><td>30s</td><td>10m</td></tr>"#,
            "<span><b>2</b> asked</span><span>mean wait <b>5m</b></span><span><b>1</b> got none</span>",
            "<h3>Last 7 days ",
            r#"<span class="k">11-29</span><span class="meter" role="meter" aria-label="11-29" aria-valuemin="0" aria-valuemax="100" aria-valuenow="100" aria-valuetext="1h00m"><b style="width:100.0%"></b></span><em>1h00m</em>"#,
            r#"<span class="k">11-28</span><span class="meter" role="meter" aria-label="11-28" aria-valuemin="0" aria-valuemax="100" aria-valuenow="50" aria-valuetext="30m"><b style="width:50.0%"></b></span><em>30m</em>"#,
            r#"<span class="k">11-23</span><span class="meter" role="meter" aria-label="11-23" aria-valuemin="0" aria-valuemax="100" aria-valuenow="0" aria-valuetext="0s"><b style="width:0.0%"></b></span><em>0s</em>"#,
        ] {
            assert!(panel.contains(text), "{text}\n{panel}");
        }
        assert!(!panel.contains("sampled"), "a whole window is not short");
        let page = render(&snapshot, 30, "");
        let at = |text: &str| page.find(text).unwrap_or_else(|| panic!("{text}"));
        assert!(at(r#"<section class="view" id="records""#) < at(r#"data-section="records""#));
        assert!(at(r#"data-section="records""#) < at(r#"<section class="view" id="flow""#));
        assert!(page.contains(r##"<li><a href="#records">Records</a></li>"##));
    }

    #[test]
    fn a_card_without_a_use_reading_shows_only_its_slot() {
        let snapshot = records_snapshot("dev-a", "build0", &Value::Null);
        let panel = records_section(&snapshot).expect("a records section");
        assert!(panel.contains("slot held of 6 h</span>"), "{panel}");
        assert!(!panel.contains("card in use"));
    }

    #[test]
    fn a_device_that_started_inside_the_window_says_how_much_it_sampled() {
        let mut snapshot = records_snapshot("dev-a", "gpu0", &json!(0));
        snapshot["records"]["resources"][0]["sampled_s"] = json!(7200);
        let panel = records_section(&snapshot).expect("a records section");
        assert!(
            panel.contains(
                "<span>slot held of 6 h</span><span>card in use 0%</span><span>2h00m sampled</span>"
            ),
            "{panel}"
        );
    }

    #[test]
    fn records_absent_leave_the_sections_and_the_page_as_they_were() {
        let snapshot = json!({"generated_epoch": 0});
        assert!(records_section(&snapshot).is_none());
        let page = render(&snapshot, 30, "");
        assert!(!page.contains("data-section=\"records\""));
        assert!(!page.contains("<h2>Records"));
        assert!(!page.contains("id=\"records\""));
        assert!(!page.contains("href=\"#records\""));
    }

    #[test]
    fn every_records_string_is_escaped() {
        let mut snapshot = records_snapshot("<script>x</script>", "<img src=y>", &json!(1));
        snapshot["records"]["error"] = json!("<b>failed</b>");
        snapshot["records"]["days"][6]["date"] = json!("2026-<i>9");
        let panel = records_section(&snapshot).expect("a records section");
        for raw in ["<script>", "<img src=y>", "<b>failed</b>", "<i>"] {
            assert!(!panel.contains(raw), "{raw}\n{panel}");
        }
        for escaped in [
            "<span>&lt;script&gt;x&lt;/script&gt;</span><span>&lt;img src=y&gt;</span>",
            "<td>&lt;script&gt;x&lt;/script&gt;</td>",
            "<span>&lt;img src=y&gt; <b>1m</b></span>",
            "&lt;script&gt;x&lt;/script&gt;: not_supported",
            "last read failed: &lt;b&gt;failed&lt;/b&gt;",
            "<span class=\"k\">&lt;i&gt;9</span>",
        ] {
            assert!(panel.contains(escaped), "{escaped}\n{panel}");
        }
    }

    #[test]
    fn escape_covers_both_quotes() {
        assert_eq!(
            escape(r"<a href='x'>&"),
            "&lt;a href=&#x27;x&#x27;&gt;&amp;"
        );
    }
}
