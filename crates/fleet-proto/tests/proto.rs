use std::collections::BTreeMap;

use fleet_proto::output::{
    DeviceError, DeviceReport, DeviceSession, OUTPUT_VERSION, SessionsOutput, StatusOutput,
    TransportKind,
};
use fleet_proto::{
    AdapterInfo, AdapterName, Capabilities, Connection, DeviceInfo, DeviceName, Disk, DispatchSpec,
    ErrorCode, Family, Gpu, Hello, Invalid, Labels, LogLines, MAX_FRAME_LEN, Memory, Metrics,
    ModelName, Op, Origin, PROTOCOL_REVISION, PROTOCOL_VERSION, Platform, Prompt, ProtoError,
    Request, RequestBody, RequestId, Response, ResponseBody, Role, Session, SessionId,
    SessionState, StatusReport, TimeoutCommand, TimeoutSecs, WireError, Workdir,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

fn id(n: u64) -> RequestId {
    RequestId::new(n).unwrap()
}

fn round_trip<T>(value: &T) -> T
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let text = serde_json::to_string(value).unwrap();
    let back: T = serde_json::from_str(&text).unwrap();
    assert_eq!(&back, value, "round trip changed {text}");
    back
}

fn dispatch_spec() -> DispatchSpec {
    let labels: BTreeMap<String, String> = [("issue".to_owned(), "42".to_owned())].into();
    DispatchSpec {
        adapter: "claude".parse().unwrap(),
        workdir: "/srv/work/repo-42".parse().unwrap(),
        model: Some("sonnet".parse().unwrap()),
        prompt: "Fix the bug.\n\tThen test it.".parse().unwrap(),
        timeout_s: Some(TimeoutSecs::try_from(3600).unwrap()),
        labels: Labels::try_from(labels).unwrap(),
    }
}

fn session() -> Session {
    Session {
        id: "d-1700000000-1a2b3c4d".parse().unwrap(),
        adapter: "claude".parse().unwrap(),
        origin: Origin::Dispatched,
        state: SessionState::Exited { code: 0 },
        pid: None,
        started_at: 1_700_000_000,
        ended_at: Some(1_700_000_600),
        cwd: Some("/srv/work/repo-42".into()),
        exe: Some("/usr/local/bin/claude".into()),
        model: Some("sonnet".parse().unwrap()),
        summary: "claude -p (dispatched)".into(),
        labels: Labels::default(),
    }
}

fn linux() -> Platform {
    Platform {
        family: Family::Linux,
        arch: "x86_64".parse().unwrap(),
        capabilities: Capabilities {
            procfs: true,
            flock: true,
            lslocks: true,
            setsid: true,
            gnu_stat: true,
            gnu_date: true,
            timeout: Some(TimeoutCommand::Timeout),
            pgrep: true,
        },
    }
}

fn status_report() -> StatusReport {
    StatusReport {
        device: DeviceInfo {
            name: "dev-a".parse().unwrap(),
            hostname: "dev-a.example.com".into(),
            os: "Ubuntu 24.04".into(),
            kernel: "6.8.0".into(),
            arch: "x86_64".into(),
            cpus: 16,
            fleetd_version: "0.1.0".into(),
            platform: Some(linux()),
        },
        metrics: Metrics {
            sampled_at: 1_700_000_000,
            uptime_s: 86_400,
            load: [0.5, 0.25, 0.125],
            cpu_percent: 12.5,
            memory: Memory {
                total_bytes: 64 << 30,
                used_bytes: 8 << 30,
            },
            swap: Memory {
                total_bytes: 0,
                used_bytes: 0,
            },
            disks: vec![Disk {
                mount: "/".into(),
                total_bytes: 1 << 40,
                available_bytes: 1 << 39,
            }],
            gpus: vec![Gpu {
                index: 0,
                name: "Example GPU".into(),
                util_percent: Some(50.0),
                memory_total_bytes: Some(24 << 30),
                memory_used_bytes: None,
                temperature_c: Some(61.0),
            }],
        },
        adapters: vec![AdapterInfo {
            name: "claude".parse().unwrap(),
            models: vec!["sonnet".parse().unwrap(), "opus".parse().unwrap()],
            max_concurrent: 2,
            running: 1,
        }],
    }
}

// ---- wire format ----

#[test]
fn requests_have_the_documented_wire_form() {
    let cases = [
        (
            RequestBody::Status {},
            json!({"id": 1, "body": {"op": "status"}}),
        ),
        (
            RequestBody::Sessions {},
            json!({"id": 1, "body": {"op": "sessions"}}),
        ),
        (
            RequestBody::Logs {
                session: "d-1".parse().unwrap(),
                lines: LogLines::default(),
                follow: true,
            },
            json!({"id": 1, "body": {"op": "logs", "session": "d-1", "lines": 200, "follow": true}}),
        ),
        (
            RequestBody::Cancel {
                session: "d-1".parse().unwrap(),
            },
            json!({"id": 1, "body": {"op": "cancel", "session": "d-1"}}),
        ),
        (
            RequestBody::Wait {
                session: "d-1".parse().unwrap(),
            },
            json!({"id": 1, "body": {"op": "wait", "session": "d-1"}}),
        ),
        (
            RequestBody::Dispatch(dispatch_spec()),
            json!({"id": 1, "body": {
                "op": "dispatch",
                "adapter": "claude",
                "workdir": "/srv/work/repo-42",
                "model": "sonnet",
                "prompt": "Fix the bug.\n\tThen test it.",
                "timeout_s": 3600,
                "labels": {"issue": "42"},
            }}),
        ),
    ];
    for (body, expected) in cases {
        let req = Request { id: id(1), body };
        assert_eq!(serde_json::to_value(&req).unwrap(), expected);
        round_trip(&req);
    }
}

#[test]
fn optional_request_fields_default() {
    let req: Request =
        serde_json::from_value(json!({"id": 9, "body": {"op": "logs", "session": "p-77"}}))
            .unwrap();
    assert_eq!(
        req.body,
        RequestBody::Logs {
            session: "p-77".parse().unwrap(),
            lines: LogLines::default(),
            follow: false,
        }
    );
    let req: Request = serde_json::from_value(json!({"id": 9, "body": {
        "op": "dispatch", "adapter": "codex", "workdir": "/w", "prompt": "hi"}}))
    .unwrap();
    let RequestBody::Dispatch(spec) = req.body else {
        panic!("not a dispatch")
    };
    assert_eq!(spec.model, None);
    assert_eq!(spec.timeout_s, None);
    assert!(spec.labels.is_empty());
}

#[test]
fn responses_round_trip() {
    let bodies = [
        ResponseBody::Status(Box::new(status_report())),
        ResponseBody::Sessions {
            sessions: vec![session()],
            truncated: false,
        },
        ResponseBody::Dispatched {
            session: "d-1".parse().unwrap(),
        },
        ResponseBody::Cancelled {
            session: "d-1".parse().unwrap(),
        },
        ResponseBody::Event {
            data: "line one\nline two\n".into(),
        },
        ResponseBody::End {
            state: SessionState::Running {},
        },
        ResponseBody::End {
            state: SessionState::Signalled { signal: 9 },
        },
        ResponseBody::End {
            state: SessionState::Cancelled {},
        },
        ResponseBody::End {
            state: SessionState::TimedOut {},
        },
        ResponseBody::End {
            state: SessionState::Failed {
                message: "exe not found".into(),
            },
        },
        ResponseBody::Error(WireError::new(
            ErrorCode::Busy,
            "claude is at max_concurrent",
        )),
    ];
    for body in bodies {
        round_trip(&Response { id: 3, body });
    }
}

#[test]
fn responses_have_the_documented_wire_form() {
    let end = Response {
        id: 4,
        body: ResponseBody::End {
            state: SessionState::Exited { code: 2 },
        },
    };
    assert_eq!(
        serde_json::to_value(&end).unwrap(),
        json!({"id": 4, "body": {"kind": "end", "state": {"kind": "exited", "code": 2}}})
    );
    let err = Response::error(0, ErrorCode::TooLarge, "frame too large");
    assert_eq!(
        serde_json::to_value(&err).unwrap(),
        json!({"id": 0, "body": {"kind": "error", "code": "too_large", "message": "frame too large"}})
    );
    let status = serde_json::to_value(Response {
        id: 5,
        body: ResponseBody::Status(Box::new(status_report())),
    })
    .unwrap();
    assert_eq!(status["body"]["kind"], "status");
    assert_eq!(status["body"]["device"]["name"], "dev-a");
    assert_eq!(
        status["body"]["metrics"]["gpus"][0]["memory_used_bytes"],
        Value::Null
    );
}

#[test]
fn error_codes_are_stable_strings() {
    let codes = [
        (ErrorCode::Unauthorized, "unauthorized"),
        (ErrorCode::Forbidden, "forbidden"),
        (ErrorCode::BadRequest, "bad_request"),
        (ErrorCode::NotFound, "not_found"),
        (ErrorCode::Busy, "busy"),
        (ErrorCode::TooLarge, "too_large"),
        (ErrorCode::VersionMismatch, "version_mismatch"),
        (ErrorCode::Unavailable, "unavailable"),
        (ErrorCode::Internal, "internal"),
        (ErrorCode::Unreachable, "unreachable"),
        (ErrorCode::Timeout, "timeout"),
        (ErrorCode::Protocol, "protocol"),
    ];
    for (code, text) in codes {
        assert_eq!(serde_json::to_value(code).unwrap(), json!(text));
        assert_eq!(code.as_str(), text);
        assert_eq!(
            serde_json::from_value::<ErrorCode>(json!(text)).unwrap(),
            code
        );
    }
}

#[test]
fn hub_output_round_trips() {
    let status = StatusOutput {
        version: OUTPUT_VERSION,
        generated_at: 1_700_000_000,
        devices: vec![
            DeviceReport {
                name: "dev-a".parse().unwrap(),
                transport: TransportKind::Tls,
                ok: true,
                error: None,
                status: Some(status_report()),
                sessions: vec![session()],
                sessions_truncated: false,
            },
            DeviceReport {
                name: "dev-b".parse().unwrap(),
                transport: TransportKind::Ssh,
                ok: false,
                error: Some(WireError::new(ErrorCode::Unreachable, "connection refused")),
                status: None,
                sessions: vec![],
                sessions_truncated: false,
            },
        ],
    };
    let v = serde_json::to_value(&status).unwrap();
    assert_eq!(v["devices"][1]["transport"], "ssh");
    assert_eq!(v["devices"][1]["error"]["code"], "unreachable");
    round_trip(&status);
    round_trip(&SessionsOutput {
        version: OUTPUT_VERSION,
        generated_at: 1_700_000_000,
        sessions: vec![DeviceSession {
            device: "dev-a".parse().unwrap(),
            session: session(),
        }],
        errors: vec![DeviceError {
            device: "dev-b".parse().unwrap(),
            error: WireError::new(ErrorCode::Timeout, "no answer in 30s"),
        }],
        truncated: vec![],
    });
}

// ---- strict decoding ----

#[test]
fn unknown_fields_are_rejected() {
    let cases = [
        json!({"id": 1, "body": {"op": "status"}, "extra": 1}),
        json!({"id": 1, "body": {"op": "status", "extra": 1}}),
        json!({"id": 1, "body": {"op": "cancel", "session": "d-1", "signal": 9}}),
        json!({"id": 1, "body": {"op": "dispatch", "adapter": "claude", "workdir": "/w",
            "prompt": "hi", "exe": "/bin/sh"}}),
        json!({"id": 1, "body": {"op": "dispatch", "adapter": "claude", "workdir": "/w",
            "prompt": "hi", "env": {"LD_PRELOAD": "/tmp/x.so"}}}),
        json!({"id": 1, "body": {"op": "reboot"}}),
    ];
    for case in cases {
        assert!(
            serde_json::from_value::<Request>(case.clone()).is_err(),
            "accepted {case}"
        );
    }

    let mut status = serde_json::to_value(Response {
        id: 1,
        body: ResponseBody::Status(Box::new(status_report())),
    })
    .unwrap();
    status["body"]["metrics"]["extra"] = json!(1);
    assert!(serde_json::from_value::<Response>(status).is_err());

    let mut sessions = serde_json::to_value(Response {
        id: 1,
        body: ResponseBody::Sessions {
            sessions: vec![session()],
            truncated: false,
        },
    })
    .unwrap();
    sessions["body"]["sessions"][0]["argv"] = json!(["claude", "--secret"]);
    assert!(serde_json::from_value::<Response>(sessions).is_err());

    let end = json!({"id": 1, "body": {"kind": "end", "state": {"kind": "running", "x": 1}}});
    assert!(serde_json::from_value::<Response>(end).is_err());

    let error = json!({"id": 1, "body": {"kind": "error", "code": "busy", "message": "m", "x": 1}});
    assert!(serde_json::from_value::<Response>(error).is_err());
}

#[test]
fn hello_tolerates_unknown_fields_so_versions_can_be_compared() {
    let hello: Hello = serde_json::from_value(
        json!({"protocol_version": 7, "role": "monitor", "features": ["future"]}),
    )
    .unwrap();
    assert_eq!(hello.protocol_version, 7);
    assert_eq!(hello.role, Role::Monitor);
}

#[test]
fn request_id_zero_is_rejected() {
    assert!(serde_json::from_value::<Request>(json!({"id": 0, "body": {"op": "status"}})).is_err());
}

// ---- validation ----

#[test]
fn names_are_validated() {
    for ok in ["claude", "codex", "my_agent-2", "a"] {
        assert!(ok.parse::<AdapterName>().is_ok(), "{ok}");
    }
    for bad in [
        "",
        "-x",
        "Claude",
        "a b",
        "a/b",
        "x".repeat(33).as_str(),
        "a\0b",
    ] {
        assert!(bad.parse::<AdapterName>().is_err(), "{bad:?}");
    }
    for ok in [
        "sonnet",
        "claude-opus-4-1",
        "gpt-5.1-codex",
        "org/model:8b",
        "m@2+x",
    ] {
        assert!(ok.parse::<ModelName>().is_ok(), "{ok}");
    }
    for bad in ["", "--model", ".hidden", "a b", "x".repeat(129).as_str()] {
        assert!(bad.parse::<ModelName>().is_err(), "{bad:?}");
    }
    for ok in ["d-1700000000-1a2b3c4d", "p-4242"] {
        assert!(ok.parse::<SessionId>().is_ok(), "{ok}");
    }
    for bad in ["", "../etc", "d.1", "x".repeat(65).as_str()] {
        assert!(bad.parse::<SessionId>().is_err(), "{bad:?}");
    }
}

#[test]
fn workdir_must_be_absolute_bounded_and_nul_free() {
    assert!("/srv/work".parse::<Workdir>().is_ok());
    assert_eq!(
        "srv/work".parse::<Workdir>(),
        Err(Invalid::NotAbsolute { field: "workdir" })
    );
    assert_eq!(
        "".parse::<Workdir>(),
        Err(Invalid::Empty { field: "workdir" })
    );
    assert_eq!(
        "/srv/\0work".parse::<Workdir>(),
        Err(Invalid::BadChar { field: "workdir" })
    );
    let long = format!("/{}", "a".repeat(Workdir::MAX_LEN));
    assert!(matches!(
        long.parse::<Workdir>(),
        Err(Invalid::TooLong { .. })
    ));
}

#[test]
fn a_windows_drive_path_is_absolute_but_not_a_relative_or_share_path() {
    assert!(r"C:\work\repo".parse::<Workdir>().is_ok());
    assert!("d:/work".parse::<Workdir>().is_ok());
    for relative in [
        r"C:work",
        "C:",
        r"work\repo",
        r"\\server\share\repo",
        r"1:\work",
        "//attacker/share/x",
        r"/\host\share",
        "//host@80/x",
        "//./pipe/x",
        "//?/C:/x",
        r"\\?\C:\x",
        r"\\.\pipe\x",
        "//srv/work",
    ] {
        assert_eq!(
            relative.parse::<Workdir>(),
            Err(Invalid::NotAbsolute { field: "workdir" }),
            "{relative}"
        );
    }
}

#[test]
fn prompt_is_bounded_and_free_of_control_characters() {
    assert!("line\n\tindented\r\n".parse::<Prompt>().is_ok());
    assert!("é and ☃".parse::<Prompt>().is_ok());
    assert!(Prompt::try_from("a".repeat(Prompt::MAX_LEN)).is_ok());
    assert!(matches!(
        Prompt::try_from("a".repeat(Prompt::MAX_LEN + 1)),
        Err(Invalid::TooLong { .. })
    ));
    assert!(matches!("".parse::<Prompt>(), Err(Invalid::Empty { .. })));
    for bad in [
        "nul\0byte",
        "escape\x1b[31m",
        "bell\x07",
        "del\x7f",
        "csi\u{9b}31m",
    ] {
        assert!(
            matches!(bad.parse::<Prompt>(), Err(Invalid::BadChar { .. })),
            "{bad:?}"
        );
    }
}

#[test]
fn a_maximal_dispatch_fits_in_one_frame() {
    // Quotes and backslashes are the worst case JSON escaping can do to a valid prompt.
    let mut spec = dispatch_spec();
    spec.prompt = Prompt::try_from("\"\\".repeat(Prompt::MAX_LEN / 2)).unwrap();
    let req = Request {
        id: id(u64::MAX),
        body: RequestBody::Dispatch(spec),
    };
    assert!(serde_json::to_vec(&req).unwrap().len() <= MAX_FRAME_LEN);
}

#[test]
fn device_names_are_validated() {
    for ok in ["dev-a", "dev-a.lab", "0box"] {
        assert!(ok.parse::<DeviceName>().is_ok(), "{ok}");
    }
    for bad in [
        "",
        "Dev-a",
        "-dev",
        ".dev",
        "dev_a",
        "x".repeat(64).as_str(),
    ] {
        assert!(bad.parse::<DeviceName>().is_err(), "{bad:?}");
    }
}

#[test]
fn labels_are_validated() {
    let ok: BTreeMap<String, String> = [("issue".into(), "42".into())].into();
    let labels = Labels::try_from(ok).unwrap();
    assert_eq!(labels.get("issue"), Some("42"));

    let too_many: BTreeMap<String, String> = (0..=Labels::MAX_ENTRIES)
        .map(|i| (format!("k{i}"), String::new()))
        .collect();
    assert!(matches!(
        Labels::try_from(too_many),
        Err(Invalid::TooMany { .. })
    ));
    for (k, v) in [
        ("Issue", "42"),
        ("", "42"),
        ("issue", "4\n2"),
        ("issue", &"x".repeat(Labels::MAX_VALUE_LEN + 1)),
    ] {
        let map: BTreeMap<String, String> = [(k.to_owned(), v.to_owned())].into();
        assert!(Labels::try_from(map).is_err(), "{k:?}={v:?}");
    }
}

#[test]
fn bounded_numbers_are_validated() {
    assert!(TimeoutSecs::try_from(0).is_err());
    assert_eq!(TimeoutSecs::try_from(1).unwrap().get(), 1);
    assert_eq!(TimeoutSecs::try_from(604_800).unwrap().get(), 604_800);
    assert!(TimeoutSecs::try_from(604_801).is_err());
    assert!(TimeoutSecs::try_from(u64::MAX).is_err());
    assert!("12x".parse::<TimeoutSecs>().is_err());
    assert_eq!(LogLines::default().get(), 200);
    assert!(LogLines::try_from(10_001).is_err());
}

#[test]
fn invalid_values_fail_decoding() {
    let base = json!({"op": "dispatch", "adapter": "claude", "workdir": "/w", "prompt": "hi"});
    let cases = [
        ("workdir", json!("relative/dir")),
        ("workdir", json!("/w\u{0}")),
        ("prompt", json!("")),
        ("prompt", json!("a\u{0}b")),
        ("prompt", json!("a".repeat(Prompt::MAX_LEN + 1))),
        ("adapter", json!("../bin/sh")),
        ("model", json!("-e")),
        ("timeout_s", json!(0)),
        ("timeout_s", json!(-5)),
        ("labels", json!({"BAD": "x"})),
    ];
    for (field, value) in cases {
        let mut body = base.clone();
        body[field] = value;
        let req = json!({"id": 1, "body": body});
        assert!(
            serde_json::from_value::<Request>(req).is_err(),
            "accepted {field}"
        );
    }
    let bad_lines = json!({"id": 1, "body": {"op": "logs", "session": "d-1", "lines": 0}});
    assert!(serde_json::from_value::<Request>(bad_lines).is_err());
}

// ---- roles ----

#[test]
fn role_permissions() {
    // monitor ⊂ lease ⊂ dispatch.
    let table = [
        (Op::Status, Role::Monitor),
        (Op::Sessions, Role::Monitor),
        (Op::Logs, Role::Monitor),
        (Op::Wait, Role::Monitor),
        (Op::Dispatch, Role::Dispatch),
        (Op::Cancel, Role::Dispatch),
        (Op::Leases, Role::Monitor),
        (Op::LeaseAcquire, Role::Lease),
        (Op::LeaseRenew, Role::Lease),
        (Op::LeaseRelease, Role::Lease),
        (Op::Jobs, Role::Monitor),
        (Op::JobSubmit, Role::Lease),
        (Op::JobStatus, Role::Monitor),
        (Op::JobWait, Role::Lease),
        (Op::JobCancel, Role::Lease),
        (Op::Records, Role::Monitor),
    ];
    assert_eq!(table.len(), Op::ALL.len());
    for (op, least) in table {
        assert_eq!(op.required_role(), least, "{op:?}");
        for role in [Role::Monitor, Role::Lease, Role::Dispatch] {
            assert_eq!(role.permits(op), role >= least, "{role} {op:?}");
        }
    }
    assert!(Role::Monitor < Role::Lease && Role::Lease < Role::Dispatch);
    for role in [Role::Monitor, Role::Lease, Role::Dispatch] {
        assert_eq!(role.as_str().parse::<Role>().unwrap(), role);
    }
}

// ---- framing and handshake ----

#[tokio::test]
async fn frames_carry_messages_both_ways() {
    let (a, b) = tokio::io::duplex(4096);
    let (mut client, mut server) = (Connection::new(a), Connection::new(b));
    let req = Request {
        id: id(1),
        body: RequestBody::Dispatch(dispatch_spec()),
    };
    client.send(&req).await.unwrap();
    assert_eq!(server.recv::<Request>().await.unwrap(), Some(req));
    let resp = Response {
        id: 1,
        body: ResponseBody::Dispatched {
            session: "d-1".parse().unwrap(),
        },
    };
    server.send(&resp).await.unwrap();
    assert_eq!(client.recv::<Response>().await.unwrap(), Some(resp));
    drop(server);
    assert!(client.recv::<Response>().await.unwrap().is_none());
}

#[tokio::test]
async fn frames_are_big_endian_u32_length_prefixed_json() {
    let (a, mut b) = tokio::io::duplex(4096);
    let mut conn = Connection::new(a);
    conn.send(&json!({"x": 1})).await.unwrap();
    let mut buf = [0u8; 11];
    tokio::io::AsyncReadExt::read_exact(&mut b, &mut buf)
        .await
        .unwrap();
    assert_eq!(&buf, b"\0\0\0\x07{\"x\":1}");
}

#[tokio::test]
async fn oversize_frames_are_refused_both_ways() {
    let (a, mut b) = tokio::io::duplex(64);
    let mut conn = Connection::new(a);
    let huge = "a".repeat(MAX_FRAME_LEN);
    assert!(matches!(conn.send(&huge).await, Err(ProtoError::TooLarge)));

    let len = u32::try_from(MAX_FRAME_LEN + 1).unwrap();
    b.write_all(&len.to_be_bytes()).await.unwrap();
    assert!(matches!(
        conn.recv::<Value>().await,
        Err(ProtoError::TooLarge)
    ));
}

#[tokio::test]
async fn bad_frames_are_reported() {
    let (a, mut b) = tokio::io::duplex(64);
    let mut conn = Connection::new(a);
    b.write_all(b"\0\0\0\x03{x}").await.unwrap();
    assert!(matches!(
        conn.recv::<Request>().await,
        Err(ProtoError::Decode(_))
    ));
    // A frame cut short by the peer closing is an i/o error, not a clean close.
    b.write_all(b"\0\0\0\x09{").await.unwrap();
    drop(b);
    assert!(matches!(
        conn.recv::<Request>().await,
        Err(ProtoError::Io(_))
    ));
}

#[tokio::test]
async fn handshake_grants_the_lesser_role() {
    for (asked, max, granted) in [
        (Role::Dispatch, Role::Dispatch, Role::Dispatch),
        (Role::Monitor, Role::Dispatch, Role::Monitor),
        (Role::Dispatch, Role::Monitor, Role::Monitor),
    ] {
        let (a, b) = tokio::io::duplex(4096);
        let (mut client, mut server) = (Connection::new(a), Connection::new(b));
        let (c, s) = tokio::join!(client.client_hello(asked), server.server_hello(max));
        assert_eq!(c.unwrap().role, granted);
        let s = s.unwrap();
        assert_eq!(s.role, granted);
        assert_eq!(s.revision, PROTOCOL_REVISION);
    }
}

#[tokio::test]
async fn version_mismatch_fails_both_sides() {
    let (a, b) = tokio::io::duplex(4096);
    let (mut client, mut server) = (Connection::new(a), Connection::new(b));
    client
        .send(&json!({"protocol_version": PROTOCOL_VERSION + 1, "role": "monitor"}))
        .await
        .unwrap();
    let theirs = PROTOCOL_VERSION + 1;
    assert!(matches!(
        server.server_hello(Role::Dispatch).await,
        Err(ProtoError::VersionMismatch { ours: PROTOCOL_VERSION, theirs: t }) if t == theirs
    ));
    // The server still told the client its version.
    let hello: Hello = client.recv().await.unwrap().unwrap();
    assert_eq!(hello.protocol_version, PROTOCOL_VERSION);

    let (a, b) = tokio::io::duplex(4096);
    let (mut client, mut server) = (Connection::new(a), Connection::new(b));
    let fake_server = async {
        let _: Hello = server.recv().await.unwrap().unwrap();
        server
            .send(&json!({"protocol_version": 99, "role": "monitor"}))
            .await
            .unwrap();
    };
    let (c, ()) = tokio::join!(client.client_hello(Role::Monitor), fake_server);
    assert!(matches!(
        c,
        Err(ProtoError::VersionMismatch { theirs: 99, .. })
    ));
}

#[tokio::test]
async fn a_later_hello_with_unknown_values_reports_the_version_mismatch() {
    let (a, b) = tokio::io::duplex(4096);
    let (mut client, mut server) = (Connection::new(a), Connection::new(b));
    client
        .send(&json!({"protocol_version": PROTOCOL_VERSION + 1, "role": "admin"}))
        .await
        .unwrap();
    assert!(matches!(
        server.server_hello(Role::Dispatch).await,
        Err(ProtoError::VersionMismatch { .. })
    ));
    let hello: Hello = client.recv().await.unwrap().unwrap();
    assert_eq!(hello.role, Role::Monitor);

    // At the same version, an unknown role is simply undecodable.
    let (a, b) = tokio::io::duplex(4096);
    let (mut client, mut server) = (Connection::new(a), Connection::new(b));
    client
        .send(&json!({"protocol_version": PROTOCOL_VERSION, "role": "admin"}))
        .await
        .unwrap();
    assert!(matches!(
        server.server_hello(Role::Dispatch).await,
        Err(ProtoError::Decode(_))
    ));
}

#[tokio::test]
async fn into_parts_keeps_bytes_read_past_the_hello() {
    let (a, b) = tokio::io::duplex(4096);
    let (mut client, mut server) = (Connection::new(a), Connection::new(b));
    let pipelined = async {
        client
            .send(&json!({"protocol_version": PROTOCOL_VERSION, "role": "monitor"}))
            .await
            .unwrap();
        client.send(&json!({"next": "frame"})).await.unwrap();
        client
    };
    let (client, s) = tokio::join!(pipelined, server.server_hello(Role::Dispatch));
    assert_eq!(s.unwrap().role, Role::Monitor);
    let (_io, buffered) = server.into_parts();
    let expected = b"\0\0\0\x10{\"next\":\"frame\"}";
    assert!(expected.starts_with(&buffered));
    drop(client);
}

#[tokio::test]
async fn handshake_with_a_closed_peer_fails() {
    let (a, b) = tokio::io::duplex(64);
    drop(b);
    let mut server = Connection::new(a);
    assert!(matches!(
        server.server_hello(Role::Monitor).await,
        Err(ProtoError::Closed)
    ));
}

// ---- revisions: a field added within a protocol version ----

/// `DeviceInfo` as a hub before revision 1 decodes it.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct DeviceInfoRevision0 {
    name: DeviceName,
    hostname: String,
    os: String,
    kernel: String,
    arch: String,
    cpus: u32,
    fleetd_version: String,
}

#[test]
fn the_platform_reaches_only_a_client_that_reads_it() {
    let device = status_report().device;
    let sent = serde_json::to_value(&device).unwrap();
    assert_eq!(sent["platform"]["family"], "linux");
    assert_eq!(sent["platform"]["capabilities"]["timeout"], "timeout");
    // Why it is left out for an older hub: that hub refuses any field it does not know.
    assert!(serde_json::from_value::<DeviceInfoRevision0>(sent).is_err());

    let older = serde_json::to_value(device.clone().for_revision(0)).unwrap();
    assert!(older.get("platform").is_none());
    serde_json::from_value::<DeviceInfoRevision0>(older.clone()).unwrap();
    // And a hub of this revision reads an older fleetd's report, without a platform.
    let back: DeviceInfo = serde_json::from_value(older).unwrap();
    assert_eq!(back.platform, None);
    assert_eq!(device.clone().for_revision(PROTOCOL_REVISION), device);
}

#[test]
fn a_windows_and_a_macos_device_report_their_records_unchanged() {
    let windows = Platform {
        family: Family::Windows,
        arch: "x86_64".parse().unwrap(),
        capabilities: Capabilities::default(),
    };
    let sent = json!({"family": "windows", "arch": "x86_64", "capabilities": {
        "procfs": false, "flock": false, "lslocks": false, "setsid": false,
        "gnu_stat": false, "gnu_date": false, "timeout": null, "pgrep": false}});
    assert_eq!(serde_json::to_value(&windows).unwrap(), sent);
    assert_eq!(serde_json::from_value::<Platform>(sent).unwrap(), windows);

    let mut device = status_report().device;
    device.platform = Some(Platform {
        family: Family::Macos,
        arch: "aarch64".parse().unwrap(),
        capabilities: Capabilities {
            timeout: Some(TimeoutCommand::Gtimeout),
            pgrep: true,
            ..Capabilities::default()
        },
    });
    round_trip(&device);
}

#[test]
fn a_later_fleetd_s_capability_or_family_still_reads_and_the_rest_is_strict() {
    let mut sent = serde_json::to_value(status_report().device).unwrap();
    sent["platform"]["capabilities"]["fuse"] = json!(true);
    sent["platform"]["family"] = json!("haiku");
    let read: DeviceInfo = serde_json::from_value(sent.clone()).unwrap();
    let platform = read.platform.unwrap();
    assert_eq!(platform.family, Family::Other);
    assert!(platform.capabilities.flock);

    let mut missing = sent.clone();
    missing["platform"]["capabilities"]
        .as_object_mut()
        .unwrap()
        .remove("flock");
    assert!(serde_json::from_value::<DeviceInfo>(missing).is_err());
    let mut extra = sent;
    extra["platform"]["kernel_flags"] = json!([]);
    assert!(serde_json::from_value::<DeviceInfo>(extra).is_err());
}

#[test]
fn a_platform_s_arch_is_validated() {
    let platform = |arch: Value| {
        serde_json::from_value::<Platform>(json!({"family": "linux", "arch": arch,
            "capabilities": serde_json::to_value(Capabilities::default()).unwrap()}))
    };
    for good in ["x86_64", "aarch64", "riscv64", "x86"] {
        assert!(platform(json!(good)).is_ok(), "{good}");
    }
    for bad in [
        json!(""),
        json!("x".repeat(200 * 1024)),
        json!("x86_64\u{202e}"),
        json!("X86_64"),
        json!("aarch64\u{1b}]0;x"),
        json!("_x86"),
        json!(64),
    ] {
        assert!(platform(bad.clone()).is_err(), "{bad}");
    }
}

#[test]
fn a_hello_without_a_revision_reads_as_revision_0_and_is_written_without_one() {
    let hello: Hello =
        serde_json::from_value(json!({"protocol_version": PROTOCOL_VERSION, "role": "monitor"}))
            .unwrap();
    assert_eq!(hello.revision, 0);
    assert_eq!(
        serde_json::to_value(hello).unwrap(),
        json!({"protocol_version": PROTOCOL_VERSION, "role": "monitor"})
    );
}

#[tokio::test]
async fn the_server_learns_the_revision_its_client_reads() {
    let (a, b) = tokio::io::duplex(4096);
    let (mut client, mut server) = (Connection::new(a), Connection::new(b));
    let (c, s) = tokio::join!(
        client.client_hello_as(Hello {
            protocol_version: PROTOCOL_VERSION,
            role: Role::Monitor,
            revision: 0,
            client: None,
        }),
        server.server_hello(Role::Dispatch)
    );
    assert_eq!(c.unwrap().role, Role::Monitor);
    assert_eq!(s.unwrap().revision, 0);
}

// ---- revision 2: leases and jobs ----

#[test]
fn lease_requests_have_the_documented_wire_form() {
    let acquire = json!({"id": 3, "body": {
        "op": "lease_acquire",
        "kind": "gpu",
        "matches": ["vram_gb>=24", "model=a6000"],
        "holder": {"boot_id": "0b9e-77", "pid": 4242, "start_ticks": 123_456,
                   "project": "repo", "issue": 42},
        "priority": "lane",
        "key": "0b9e-77:4242:123456:5f3a",
        "wait_s": 300,
    }});
    let req: Request = serde_json::from_value(acquire.clone()).unwrap();
    let RequestBody::LeaseAcquire(spec) = &req.body else {
        panic!("{req:?}")
    };
    assert_eq!(spec.kind, fleet_proto::ResourceKind::Gpu);
    assert_eq!(spec.priority, fleet_proto::Priority::Lane);
    assert_eq!(spec.holder.tick(), "0b9e-77:4242:123456");
    assert_eq!(serde_json::to_value(&req).unwrap(), acquire);
    assert_eq!(req.body.op(), Op::LeaseAcquire);

    let token = "0123456789abcdef0123456789abcdef";
    for body in [
        json!({"op": "lease_renew", "lease": "l-1-ab", "token": token}),
        json!({"op": "lease_renew", "lease": "l-1-ab", "token": token, "group": 4242}),
        json!({"op": "lease_release", "lease": "l-1-ab", "token": token}),
        json!({"op": "leases"}),
        json!({"op": "jobs"}),
        json!({"op": "job_status", "job": "j-1-ab"}),
        json!({"op": "job_wait", "job": "j-1-ab"}),
        json!({"op": "job_cancel", "job": "j-1-ab", "token": token}),
        json!({"op": "records", "since": 0}),
        json!({"op": "job_submit", "runner": "train", "params": {"steps": "100"},
               "commit": "a".repeat(40), "deadline": 1_700_000_000u64,
               "holder": {"boot_id": "b", "pid": 2, "start_ticks": 1, "project": "repo"},
               "priority": "work", "key": "k"}),
    ] {
        let frame = json!({"id": 1, "body": body});
        let req: Request =
            serde_json::from_value(frame.clone()).unwrap_or_else(|e| panic!("{frame}: {e}"));
        round_trip(&req);
    }
    // The wait and the token are bounded; a holder names no more than its fields.
    for bad in [
        json!({"op": "lease_renew", "lease": "l-1", "token": "short"}),
        json!({"op": "lease_renew", "lease": "l-1", "token": token.to_uppercase()}),
        json!({"op": "lease_acquire", "kind": "gpu", "priority": "work", "key": "k",
               "wait_s": 3601, "holder": {"boot_id": "b", "pid": 2, "start_ticks": 1, "project": "p"}}),
        json!({"op": "lease_acquire", "kind": "tpu", "priority": "work", "key": "k",
               "holder": {"boot_id": "b", "pid": 2, "start_ticks": 1, "project": "p"}}),
        json!({"op": "lease_acquire", "kind": "gpu", "priority": "work", "key": "k",
               "holder": {"boot_id": "b", "pid": 2, "start_ticks": 1, "project": "p", "seat": "x"}}),
        json!({"op": "lease_acquire", "kind": "gpu", "priority": "urgent", "key": "k",
               "holder": {"boot_id": "b", "pid": 2, "start_ticks": 1, "project": "p"}}),
        json!({"op": "job_submit", "runner": "train", "argv": ["/bin/sh"], "commit": "a".repeat(40),
               "deadline": 1, "holder": {"boot_id": "b", "pid": 2, "start_ticks": 1, "project": "p"},
               "priority": "work", "key": "k"}),
        json!({"op": "job_submit", "runner": "train", "commit": "main", "deadline": 1,
               "holder": {"boot_id": "b", "pid": 2, "start_ticks": 1, "project": "p"},
               "priority": "work", "key": "k"}),
    ] {
        let frame = json!({"id": 1, "body": bad});
        assert!(
            serde_json::from_value::<Request>(frame.clone()).is_err(),
            "accepted {frame}"
        );
    }
}

#[test]
fn lease_responses_round_trip_and_a_grant_names_its_resource_kind_apart_from_its_tag() {
    let grant = json!({"id": 3, "body": {
        "kind": "granted", "lease": "l-1700000000-0011223344556677",
        "token": "0123456789abcdef0123456789abcdef", "resource": "gpu0",
        "resource_kind": "gpu", "slot": 0, "generation": 9, "expires_at": 1_700_000_120u64,
        "ttl_s": 120, "env": {"CUDA_VISIBLE_DEVICES": "0", "FLEET_LEASE_GEN": "9"},
    }});
    let resp: Response = serde_json::from_value(grant.clone()).unwrap();
    assert_eq!(serde_json::to_value(&resp).unwrap(), grant);
    for body in [
        json!({"kind": "waiting"}),
        json!({"kind": "renewed", "lease": "l-1", "expires_at": 5, "ttl_s": 120}),
        json!({"kind": "released", "lease": "l-1"}),
        json!({"kind": "leases", "resources": [{"name": "gpu0", "kind": "gpu", "slots": 2,
            "held": 1, "waiting": 0, "labels": {"vram_gb": "24"}, "max_hold_s": 86400}],
            "leases": [{"resource": "gpu0", "slot": 0, "expires_at": 5,
                        "holder": "0011223344556677"}]}),
        json!({"kind": "error", "code": "expired", "message": "late"}),
        json!({"kind": "error", "code": "not_supported", "message": "no jobs"}),
    ] {
        let frame = json!({"id": 1, "body": body});
        let resp: Response =
            serde_json::from_value(frame.clone()).unwrap_or_else(|e| panic!("{frame}: {e}"));
        assert_eq!(serde_json::to_value(&resp).unwrap(), frame);
    }
}

#[test]
fn a_holder_token_never_shows_in_debug_output() {
    let token: fleet_proto::HolderToken = "0123456789abcdef0123456789abcdef".parse().unwrap();
    assert!(!format!("{token:?}").contains("0123"));
}

#[test]
fn label_matches_compare_strings_exactly_and_numbers_by_order() {
    let m = |s: &str| s.parse::<fleet_proto::LabelMatch>().unwrap();
    assert!(m("model=a6000").accepts(Some("a6000")));
    assert!(!m("model=a6000").accepts(Some("A6000")));
    assert!(!m("model=a6000").accepts(None));
    assert!(m("vram_gb>=24").accepts(Some("24")));
    assert!(m("vram_gb>=24").accepts(Some("80")));
    assert!(!m("vram_gb>=24").accepts(Some("16")));
    assert!(!m("vram_gb>=24").accepts(Some("lots")));
    assert!(m("cc<=8.6").accepts(Some("8.0")));
    assert_eq!(String::from(m("vram_gb>=24")), "vram_gb>=24");
    for bad in ["vram_gb>=big", "novalue", "Bad=x", "k=\u{1}"] {
        assert!(bad.parse::<fleet_proto::LabelMatch>().is_err(), "{bad}");
    }
}

#[test]
fn grant_env_names_come_from_a_per_kind_list_and_never_carry_a_secret() {
    use fleet_proto::ResourceKind::{Build, Docker, Gpu};
    let env = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    };
    let check = fleet_proto::check_grant_env;
    assert!(
        check(
            Gpu,
            &env(&[("CUDA_VISIBLE_DEVICES", "0,1"), ("FLEET_LEASE_GEN", "4")])
        )
        .is_ok()
    );
    assert!(check(Docker, &env(&[("DOCKER_HOST", "unix:///run/docker.sock")])).is_ok());
    assert!(check(Docker, &env(&[("DOCKER_HOST", "ssh://builder@host")])).is_ok());
    for (kind, bad) in [
        (Build, env(&[("CUDA_VISIBLE_DEVICES", "0")])),
        (Gpu, env(&[("DOCKER_HOST", "tcp://h")])),
        (Gpu, env(&[("PATH", "/tmp")])),
        (Gpu, env(&[("FLEET_LEASE_", "x")])),
        (Gpu, env(&[("FLEET_LEASE_TOKEN", "x")])),
        (Gpu, env(&[("FLEET_LEASE_API_KEY", "x")])),
        (Gpu, env(&[("CUDA_VISIBLE_DEVICES", "0\n")])),
        (Gpu, env(&[("CUDA_VISIBLE_DEVICES", &"0".repeat(1025))])),
        (
            Docker,
            env(&[("DOCKER_HOST", "tcp://user:hunter2@host:2376")]),
        ),
    ] {
        assert!(check(kind, &bad).is_err(), "{kind} {bad:?}");
    }
    let many: BTreeMap<String, String> = (0..17)
        .map(|i| (format!("FLEET_LEASE_X{i}"), "1".to_owned()))
        .collect();
    assert!(check(Gpu, &many).is_err());
}

#[tokio::test]
async fn a_client_before_revision_2_is_never_granted_the_lease_role() {
    for (revision, asked, max, granted) in [
        (1, Role::Lease, Role::Dispatch, Role::Monitor),
        (0, Role::Dispatch, Role::Lease, Role::Monitor),
        (2, Role::Dispatch, Role::Lease, Role::Lease),
        (2, Role::Lease, Role::Dispatch, Role::Lease),
        (1, Role::Dispatch, Role::Dispatch, Role::Dispatch),
    ] {
        let (a, b) = tokio::io::duplex(4096);
        let (mut client, mut server) = (Connection::new(a), Connection::new(b));
        let hello = Hello {
            protocol_version: PROTOCOL_VERSION,
            role: asked,
            revision,
            client: None,
        };
        let (c, s) = tokio::join!(client.client_hello_as(hello), server.server_hello(max));
        assert_eq!(c.unwrap().role, granted, "revision {revision}");
        assert_eq!(s.unwrap().role, granted);
    }
}

#[test]
fn a_hello_names_its_client_only_when_it_has_one() {
    let mut hello = Hello {
        protocol_version: PROTOCOL_VERSION,
        role: Role::Lease,
        revision: 2,
        client: None,
    };
    assert_eq!(
        serde_json::to_value(&hello).unwrap(),
        json!({"protocol_version": 1, "role": "lease", "revision": 2})
    );
    hello.client = Some("hub-b".parse().unwrap());
    assert_eq!(serde_json::to_value(&hello).unwrap()["client"], "hub-b");
}
