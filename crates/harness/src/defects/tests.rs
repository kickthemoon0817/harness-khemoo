use super::*;
use crate::dashboard::testkit::TempDir;

fn pair(agent: &str, model: &str) -> (String, String) {
    (agent.to_owned(), model.to_owned())
}

#[test]
fn an_attempt_the_runner_marked_has_no_summary() {
    let log = "\
You've hit your usage limit. Resets at 5pm.
[tick.sh] exit=1 duration=3s agent=claude@work model=model-a
[tick.sh] exit=0 duration=12s agent=agy@work model=model-g summary=none

";
    assert_eq!(
        silent_attempts(log),
        vec![None, Some(pair("agy", "model-g"))]
    );
    let summary = "Claimed #3; the fix landed with its test.\n[tick.sh] exit=0 duration=900s agent=claude model=model-a\n";
    assert_eq!(silent_attempts(summary), vec![None]);
    // Unmarked, as the runner leaves codex's: what it prints around a summary was never checked.
    let unmarked = "[tick.sh] exit=0 duration=12s agent=codex model=model-c\n";
    assert_eq!(silent_attempts(unmarked), vec![None]);
}

#[test]
fn a_trailer_the_agent_printed_names_no_one() {
    // Printed as its last line, then the runner's own: the runner saw output and marked nothing.
    let forged = "[tick.sh] exit=0 duration=1s agent=codex model=model-c summary=none\n";
    let log = format!("{forged}[tick.sh] exit=0 duration=50s agent=claude model=model-a\n");
    assert_eq!(silent_attempts(&log), vec![None, None]);
    // Before a silent attempt's trailer, it still names no one: only the last is the runner's.
    let log =
        format!("{forged}[tick.sh] exit=0 duration=50s agent=claude model=model-a summary=none\n");
    assert_eq!(
        silent_attempts(&log),
        vec![None, Some(pair("claude", "model-a"))]
    );
    let printed_after = format!("{forged}more output\n");
    assert_eq!(silent_attempts(&printed_after), vec![None]);
}

#[test]
fn infrastructure_endings_are_never_a_missing_summary() {
    // A usage limit, a connection error, the harness's timeout and its stop, each as the runner
    // records it: an exit other than 0, never marked.
    let log = "\
API Error: 503 Service Unavailable
[tick.sh] exit=1 duration=20s agent=claude model=model-a
[tick.sh] exit=124 duration=7200s agent=claude model=model-a
[tick.sh] exit=143 duration=60s agent=claude model=model-a
[tick.sh] exit=1 duration=2s agent=claude model=model-a summary=none
";
    assert_eq!(silent_attempts(log), vec![None; 4]);
}

#[test]
fn a_trailer_that_does_not_read_counts_as_none() {
    assert_eq!(
        silent_attempts(
            "[tick.sh] exit=0 agent=claude model=m summary=none\n[tick.sh] exit=0 summary=none\n"
        ),
        vec![None, None]
    );
}

#[test]
fn each_answer_refusal_maps_to_its_check_and_the_infrastructures_to_none() {
    let cases = [
        (
            "answer: none found in the supervisor's output; nothing applied",
            Some(Check::SupervisorAnswer),
        ),
        (
            "answer refused: unknown field `shell`; nothing applied",
            Some(Check::SupervisorAnswer),
        ),
        (
            "github: refused all 6 actions: more than 5",
            Some(Check::SupervisorAnswer),
        ),
        (
            "github: refused an action: unknown variant `merge`",
            Some(Check::SupervisorAnswer),
        ),
        (
            "github: refused label on #4: the label ai:ready is not the supervisor's to set",
            Some(Check::SupervisorActions),
        ),
        (
            "github: refused comment on #4: body: holds a link",
            Some(Check::SupervisorActions),
        ),
        (
            "github: refused park on #4: question: more than 600 characters",
            Some(Check::SupervisorActions),
        ),
        (
            "github: refused comment on #4: the lint blocks it",
            Some(Check::SupervisorLint),
        ),
        ("github: refused comment on #4: no GH_REPO", None),
        (
            "github: refused comment on #4: gh exit 1: HTTP 502: Bad Gateway",
            None,
        ),
        ("github: refused comment on #4: it does not carry ai", None),
        (
            "github: refused park on #4: 2 issues parked in 24 h already (SUPERVISOR_MAX_PARKS_PER_DAY)",
            None,
        ),
        ("github: commented on #4", None),
        ("apply: quiet (until 2026-12-03T12:00:00Z)", None),
    ];
    for (line, check) in cases {
        assert_eq!(directive_check(line, false), check, "{line}");
    }
    let refused = "answer refused: its directive was refused; no GitHub action taken";
    assert_eq!(directive_check(refused, true), Some(Check::DirectiveRails));
    // The directive could not be written: the harness's failure, not a rail the model broke.
    assert_eq!(directive_check(refused, false), None);
}

#[test]
fn the_checks_map_to_the_templates_kinds() {
    assert_eq!(Check::TickSummary.kind(), Kind::IgnoredInstruction);
    assert_eq!(Check::SupervisorAnswer.kind(), Kind::IgnoredInstruction);
    assert_eq!(Check::DirectiveRails.kind(), Kind::BrokeRail);
    assert_eq!(Check::SupervisorActions.kind(), Kind::BrokeRail);
    assert_eq!(Check::SupervisorLint.kind(), Kind::BrokeRail);
}

/// The answer's own lines, as `harness supervisor answer` writes them, read by the step: the
/// two agree on the words, or this fails.
// The supervisor's private directory is refused on Windows (`crate::os`).
#[cfg(unix)]
#[test]
fn the_answers_own_log_lines_meet_their_checks() {
    let dir = TempDir::new();
    let paths = crate::supervisor::Paths {
        state: dir.path().to_path_buf(),
    };
    let env = |_: &str| None;
    let action =
        |value: serde_json::Value| format!("{{\"directive\": null, \"github\": [{value}]}}\n");
    let outputs = [
        "no answer here\n".to_owned(),
        "{\"directive\": null, \"shell\": \"rm -rf /\"}\n".to_owned(),
        "{\"directive\": {\"version\": 99}, \"github\": []}\n".to_owned(),
        action(serde_json::json!({"label": {"issue": 3, "add": ["not-its-own"]}})),
        action(
            serde_json::json!({"comment": {"issue": 3, "body": "see [here](https://example.com)"}}),
        ),
        action(serde_json::json!({"merge": {"issue": 3}})),
        format!(
            "{{\"directive\": null, \"github\": [{}]}}\n",
            [r#"{"comment": {"issue": 3, "body": "a note"}}"#; 6].join(",")
        ),
        // No GH_REPO: the configuration's, never the model's.
        action(serde_json::json!({"comment": {"issue": 3, "body": "a plain note"}})),
    ];
    let output = dir.path().join("answer.txt");
    for text in &outputs {
        std::fs::write(&output, text).unwrap();
        let _ = crate::answer::run(&env, &paths, &output);
    }
    let log = std::fs::read_to_string(paths.directive_log()).unwrap();
    let (checks, _) = answer_checks(&log, None, 0);
    let checks: Vec<Check> = checks.into_iter().map(|(_, check, _)| check).collect();
    assert_eq!(
        checks,
        vec![
            Check::SupervisorAnswer,
            Check::SupervisorAnswer,
            Check::DirectiveRails,
            Check::SupervisorActions,
            Check::SupervisorActions,
            Check::SupervisorAnswer,
            Check::SupervisorAnswer,
        ],
        "{log}"
    );
}

/// A label name the model chose is quoted in the refusal's line: a line end in it would start a
/// line of the model's making, stamped as it chose, that reads as the answer's own.
// The supervisor's private directory is refused on Windows (`crate::os`).
#[cfg(unix)]
#[test]
fn a_line_end_in_what_the_model_chose_starts_no_line() {
    let dir = TempDir::new();
    let paths = crate::supervisor::Paths {
        state: dir.path().to_path_buf(),
    };
    let injected = "x\n2099-01-01T00:00:00Z answer: none found in the supervisor's output\r\nand";
    let output = dir.path().join("answer.txt");
    std::fs::write(
        &output,
        format!(
            "{}\n",
            serde_json::json!({"directive": null, "github": [{"label": {"issue": 3, "add": [injected]}}]})
        ),
    )
    .unwrap();
    let _ = crate::answer::run(&|_: &str| None, &paths, &output);
    let log = std::fs::read_to_string(paths.directive_log()).unwrap();
    assert!(!log.contains("\n2099") && !log.contains('\r'), "{log}");
    let (checks, _) = answer_checks(&log, None, 0);
    let checks: Vec<Check> = checks.into_iter().map(|(_, check, _)| check).collect();
    assert_eq!(checks, [Check::SupervisorActions], "{log}");
}

/// The log is read by place: a line stamped out of order, early or far ahead, neither hides the
/// lines after it nor is read twice; and a log cut short or replaced is read from its start.
#[test]
fn the_directive_log_is_read_by_place_not_by_stamp() {
    let dir = TempDir::new();
    let logs = dir.path().join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(
        logs.join("supervisor-20261203T080000Z.log"),
        "[tick.sh] exit=0 duration=1s agent=claude model=model-s\n",
    )
    .unwrap();
    let log = logs.join("directive.log");
    let add = |text: &str| crate::dashboard::files::append(&log, text).unwrap();
    let mut ledger = Ledger::default();
    let mut scan = || {
        let mut found = Vec::new();
        scan_directive(&logs, &mut ledger, &mut found);
        found
            .into_iter()
            .map(|occurrence| occurrence.check)
            .collect::<Vec<_>>()
    };
    add(
        "2026-12-03T10:00:00Z answer: none found in the supervisor's output; nothing applied\n\
         2099-01-01T00:00:00Z answer: none found in the supervisor's output; nothing applied\n",
    );
    assert_eq!(scan(), [Check::SupervisorAnswer, Check::SupervisorAnswer]);
    assert!(scan().is_empty(), "read once");
    // Stamped before the last line read, as a writer that started earlier stamps it.
    add("2026-12-03T09:00:00Z github: refused all 7 actions: over 5\n");
    assert_eq!(scan(), [Check::SupervisorAnswer]);
    // The validation's line a firing before the answer's, another writer's line between them.
    add("2026-12-03T11:00:00Z refused: models: model-z is not configured\n");
    assert!(scan().is_empty());
    add("2026-12-03T11:00:01Z stop: slot 2\n\
         2026-12-03T11:00:00Z answer refused: its directive was refused; no GitHub action taken\n");
    assert_eq!(scan(), [Check::DirectiveRails]);
    // A line still being written waits for its end.
    add("2026-12-03T12:00:00Z answer: none found");
    assert!(scan().is_empty());
    add(" in the supervisor's output; nothing applied\n");
    assert_eq!(scan(), [Check::SupervisorAnswer]);
    // Cut short: read from its start.
    std::fs::write(&log, "2026-12-03T13:00:00Z answer refused: no JSON\n").unwrap();
    assert_eq!(scan(), [Check::SupervisorAnswer]);
    // Replaced by a longer log: read from its start too.
    let other = logs.join("directive.log.new");
    std::fs::write(
        &other,
        "2026-12-03T14:00:00Z answer refused: no JSON\n".repeat(3),
    )
    .unwrap();
    std::fs::rename(&other, &log).unwrap();
    assert_eq!(scan().len(), 3);
    assert!(scan().is_empty());
    // Before the first firing nothing counts.
    let since = epoch_of("2026-12-03T12:00:00Z").unwrap();
    let early = "2026-12-03T11:00:00Z answer refused: no JSON\n";
    assert!(answer_checks(early, None, since).0.is_empty());
}

#[test]
fn only_model_ids_a_label_can_hold_pass() {
    for model in ["claude-opus-5-5", "gpt-5.1-codex", "claude-opus-4@20250514"] {
        assert!(valid_model(model), "{model}");
    }
    for model in [
        "",
        "-x",
        "a b",
        "acme/secret",
        "x`y",
        "<b>",
        &"m".repeat(45),
    ] {
        assert!(!valid_model(model), "{model}");
    }
    assert!(valid_agent("claude") && !valid_agent("claude@work") && !valid_agent("Claude"));
}

#[test]
fn a_model_and_kind_is_one_defect_whatever_the_check() {
    let mut ledger = Ledger::default();
    ledger.add("claude", "model-a", Check::TickSummary, 10);
    ledger.add("claude", "model-a", Check::SupervisorAnswer, 30);
    ledger.add("claude", "model-a", Check::TickSummary, 20);
    ledger.add("claude", "model-a", Check::SupervisorLint, 40);
    ledger.add("codex", "model-b", Check::TickSummary, 50);
    assert_eq!(ledger.defects.len(), 3);
    let first = &ledger.defects[0];
    assert_eq!(
        (first.model.as_str(), first.kind),
        ("model-a", Kind::IgnoredInstruction)
    );
    assert_eq!(
        first.pending[&Check::TickSummary],
        Tally {
            count: 2,
            first: 10,
            last: 20
        }
    );
    assert_eq!(total(&first.pending).count, 3);
}

#[test]
fn a_body_holds_only_the_defects_fields() {
    let mut ledger = Ledger::default();
    ledger.add("claude", "model-a", Check::TickSummary, 1_764_756_000);
    ledger.add("claude", "model-a", Check::SupervisorAnswer, 1_764_760_000);
    let defect = &ledger.defects[0];
    let body = issue_body(defect, "0123456789ab");
    for want in [
        "## Summary",
        "## Model",
        "Model: model-a",
        "Agent CLI: claude",
        "- [x] ignored an instruction of its prompt",
        "| `tick-summary` |",
        "| `supervisor-answer` |",
        "2025-12-03T10:00:00Z",
        "Harness commit: 0123456789ab",
        "## Ask",
    ] {
        assert!(body.contains(want), "{want}: {body}");
    }
    assert_eq!(
        title(&defect.model, defect.kind),
        "AI defect: model-a ignored an instruction of its prompt"
    );
    let mut defect = defect.clone();
    defect.reported = std::mem::take(&mut defect.pending);
    defect.pending.insert(
        Check::TickSummary,
        Tally {
            count: 2,
            first: 1_764_800_000,
            last: 1_764_810_000,
        },
    );
    let comment = comment_body(&defect, "0123456789ab");
    assert!(
        comment.starts_with("2 more since the last update"),
        "{comment}"
    );
    assert!(comment.contains("Total on this issue: 4."), "{comment}");
}

#[test]
fn a_repository_is_owner_and_name_and_nothing_else() {
    for repo in ["owner/name", "github.example.com/owner/name", "o-1/n.x_y"] {
        assert!(valid_repo(repo), "{repo}");
    }
    for repo in ["name", "a//b", "a/b/c/d", "a/b c", "a/$(x)", "-/"] {
        assert!(!valid_repo(repo), "{repo}");
    }
}

#[test]
fn a_supervisor_logs_name_is_its_start() {
    assert_eq!(
        compact_epoch("20261203T120000Z"),
        epoch_of("2026-12-03T12:00:00Z")
    );
    assert_eq!(compact_epoch("2026-12-03"), None);
}

/// A trailer the agent prints, mid-run or as its last line, never counts for the model it names:
/// the log is left unread while its slot's lock is held, and once the run is over the runner's own
/// trailer follows it.
#[test]
fn a_trailer_the_agent_prints_while_it_runs_is_never_attributed() {
    let dir = TempDir::new();
    let state = dir.path();
    std::fs::create_dir_all(state.join("logs")).unwrap();
    std::fs::create_dir_all(state.join("locks")).unwrap();
    let log = state.join("logs/tick-20261203T120000Z-slot1.log");
    let lock = File::create(state.join("locks/slot1.lock")).unwrap();
    lock.lock().unwrap();
    let mut ledger = Ledger::default();
    let scan = |ledger: &mut Ledger| {
        let mut found = Vec::new();
        scan_ticks(state, 8, ledger, &mut found);
        found
            .into_iter()
            .map(|occurrence| occurrence.model)
            .collect::<Vec<_>>()
    };
    let forged = "[tick.sh] exit=0 duration=1s agent=codex model=model-c summary=none\n";
    // Mid-run: printed after some output, and more after it.
    std::fs::write(&log, format!("working\n{forged}more\n")).unwrap();
    assert!(scan(&mut ledger).is_empty());
    // As the last line the agent printed: the very shape of a silent attempt.
    std::fs::write(&log, format!("working\n{forged}")).unwrap();
    assert!(scan(&mut ledger).is_empty());
    assert_eq!(
        ledger.ticks["tick-20261203T120000Z-slot1.log"],
        Scanned::default(),
        "the place in a log still being written is not kept"
    );
    // An older log of the slot waits too: a log named later could be the agent's own.
    std::fs::write(
        state.join("logs/tick-20261203T110000Z-slot1.log"),
        "[tick.sh] exit=0 duration=30s agent=claude model=model-b summary=none\n",
    )
    .unwrap();
    assert!(scan(&mut ledger).is_empty());
    // The run ends: its runner's trailer follows, unmarked since the agent printed, and the lock
    // is let go.
    std::fs::write(
        &log,
        format!("working\n{forged}[tick.sh] exit=0 duration=60s agent=claude model=model-a\n"),
    )
    .unwrap();
    drop(lock);
    // A child another test thread forked and has not yet exec'd holds a copy of the lock's
    // descriptor for that moment, and flock counts it as held: wait until it is let go.
    let free =
        || File::open(state.join("locks/slot1.lock")).is_ok_and(|file| file.try_lock().is_ok());
    for _ in 0..200 {
        if free() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(scan(&mut ledger), ["model-b"]);
}

#[test]
fn only_the_runners_own_logs_are_read() {
    let dir = TempDir::new();
    let state = dir.path();
    let logs = state.join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    let silent = "[tick.sh] exit=0 duration=30s agent=claude model=model-a summary=none\n";
    for name in [
        "tick-x.log",
        "tick-20261203T120000Z-slot42.log",
        "tick-20261203T120000Z-slot0.log",
        "tick-2026120XT120000Z-slot1.log",
        "tick-20261203T120000Z-slot1.log.bak",
        "tick-20261203T120000Z-slot01x.log",
    ] {
        std::fs::write(logs.join(name), silent).unwrap();
    }
    std::fs::write(state.join("planted"), silent).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        state.join("planted"),
        logs.join("tick-20261203T120000Z-slot2.log"),
    )
    .unwrap();
    let mut found = Vec::new();
    scan_ticks(state, 8, &mut Ledger::default(), &mut found);
    assert!(found.is_empty());
    std::fs::write(logs.join("tick-20261203T120000Z-slot8.log"), silent).unwrap();
    scan_ticks(state, 8, &mut Ledger::default(), &mut found);
    assert_eq!(found.len(), 1);
    assert_eq!(tick_slot("tick-20261203T120000Z-slot8.log"), Some(8));
    assert_eq!(compact_epoch("20261203T1200éZ"), None);
}

#[test]
fn only_a_ledger_entry_of_a_configured_model_and_its_own_checks_is_filed() {
    let models: BTreeSet<(String, String)> = [("claude".to_owned(), "model-a".to_owned())].into();
    let mut ledger = Ledger::default();
    ledger.add("claude", "model-a", Check::TickSummary, 1);
    let good = ledger.defects[0].clone();
    assert!(fileable(&good, &models));
    let edited = |change: &dyn Fn(&mut Defect)| {
        let mut defect = good.clone();
        change(&mut defect);
        fileable(&defect, &models)
    };
    assert!(!edited(&|defect| defect.model = "model-z".to_owned()));
    assert!(!edited(
        &|defect| defect.model = "acme/secret repo".to_owned()
    ));
    assert!(!edited(&|defect| {
        defect.agents.insert("codex".to_owned());
    }));
    assert!(!edited(&|defect| defect.agents.clear()));
    assert!(!edited(&|defect| defect.kind = Kind::BrokeRail));
    assert!(!edited(&|defect| {
        defect
            .pending
            .insert(Check::SupervisorLint, Tally::default());
    }));
}

/// An agent that exits 0 on its usage limit still has its answer read, and none found: the
/// launcher's trailer says how the run ended, which excuses that. The model's own text can earn the
/// mark too, so whatever came of an answer it did give still counts.
#[test]
fn a_run_marked_ended_is_excused_only_its_missing_answer() {
    let dir = TempDir::new();
    let logs = dir.path().join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(
        logs.join("supervisor-20261203T080000Z.log"),
        "connection reset everywhere\n[tick.sh] exit=0 duration=3s agent=claude model=model-s ended=neterr\n",
    )
    .unwrap();
    let scan = |lines: &str| {
        std::fs::write(logs.join("directive.log"), lines).unwrap();
        let mut found = Vec::new();
        scan_directive(&logs, &mut Ledger::default(), &mut found);
        found
            .into_iter()
            .map(|occurrence| (occurrence.model, occurrence.check))
            .collect::<Vec<_>>()
    };
    assert!(
        scan(
            "2026-12-03T08:00:05Z answer: none found in the supervisor's output; nothing applied\n"
        )
        .is_empty()
    );
    assert_eq!(
        scan(
            "2026-12-03T08:00:05Z refused: models: model-z is not configured\n\
             2026-12-03T08:00:05Z answer refused: its directive was refused; no GitHub action taken\n\
             2026-12-03T08:00:06Z github: refused label on #7: the label x is not the supervisor's to set\n\
             2026-12-03T08:00:07Z answer refused: unknown field `note`\n"
        ),
        [
            ("model-s".to_owned(), Check::DirectiveRails),
            ("model-s".to_owned(), Check::SupervisorActions),
            ("model-s".to_owned(), Check::SupervisorAnswer),
        ]
    );
}

/// The commit is read with git's environment cleared: run again with `GIT_DIR` naming another
/// repository, a plain `git -C` would read that one's.
#[test]
fn the_commit_is_the_checkouts_own_or_unknown() {
    if let Some(home) = std::env::var_os("DEFECTS_TEST_HOME") {
        let expected = std::env::var("DEFECTS_TEST_COMMIT").unwrap();
        assert_eq!(commit(Path::new(&home)), expected);
        return;
    }
    let repo = |dir: &Path, message: &str| {
        let git = |args: &[&str]| {
            assert!(
                crate::release::hardened(dir)
                    .args(args)
                    .stdout(Stdio::null())
                    .status()
                    .unwrap()
                    .success()
            );
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", message]);
        commit(dir)
    };
    let home = TempDir::new();
    assert_eq!(commit(home.path()), "unknown");
    let sha = repo(home.path(), "home");
    assert_eq!(sha.len(), 12, "{sha}");
    assert!(sha.bytes().all(|b| b.is_ascii_hexdigit()));
    let other = TempDir::new();
    let elsewhere = repo(other.path(), "elsewhere");
    assert_ne!(sha, elsewhere);
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "defects::tests::the_commit_is_the_checkouts_own_or_unknown",
            "--exact",
            "--quiet",
        ])
        .env("DEFECTS_TEST_HOME", home.path())
        .env("DEFECTS_TEST_COMMIT", &sha)
        .env("GIT_DIR", other.path().join(".git"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "GIT_DIR reached the commit's git");
}

#[test]
fn a_stop_for_a_tick_that_just_ended_is_no_broken_rail() {
    let log = "\
2026-12-03T11:00:00Z refused: stop: pid 4242 is not a live tick of this installation
2026-12-03T11:00:00Z answer refused: its directive was refused; no GitHub action taken
2026-12-03T12:00:00Z refused: stop: pid 4242 is listed twice
2026-12-03T12:00:00Z answer refused: its directive was refused; no GitHub action taken
";
    let (checks, _) = answer_checks(log, None, 0);
    assert_eq!(
        checks,
        [(
            epoch_of("2026-12-03T12:00:00Z").unwrap(),
            Check::DirectiveRails,
            false
        )]
    );
}
