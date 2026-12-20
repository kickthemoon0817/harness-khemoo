//! `khemoo mcp`: the status as a Model Context Protocol server on stdin and stdout, for the agent
//! sessions the owner works in.
//!
//! JSON-RPC 2.0, one message or batch a line, as MCP's stdio transport frames it, with the
//! `initialize` handshake. Its three tools take no arguments and return [`super::status`]'s view or a part of
//! it, so a session can name no file or command through them. Nothing here writes, signs in,
//! fetches, runs a command or listens on a port. A line past [`LINE_LIMIT`] is refused unread, and
//! a message that does not parse is answered with an error, never a crash.

use std::io::{self, BufRead, Write};

use serde_json::{Map, Value, json};

use super::status::Status;

/// The most a message may take. Every request this answers fits in a few hundred bytes.
pub const LINE_LIMIT: usize = 64 * 1024;

/// The protocol versions this speaks, newest first: each with the `initialize` handshake.
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// Each tool and what it returns.
const TOOLS: [(&str, &str); 3] = [
    (
        "harness_status",
        "Everything, read-only: what the harness runs now, each account's state and usage, and \
each project's queue. A queue's last_logged_claimable is the count the launcher logged when it last \
started a tick, at logged_at, age_s ago: never 0, possibly old, and null where that count failed. \
paused_by_file is a pause a file holds (state/paused, HOST_PAUSED); a commented-out cron line or a \
supervisor's quiet directive is not read.",
    ),
    (
        "harness_running",
        "The live ticks and supervisor runs, read-only: project, slot, kind, agent@account, model, \
seconds running and the issue each holds.",
    ),
    (
        "harness_accounts",
        "Each account, read-only: agent@name, its state (ready, busy, no-reading, limited, ending, \
ended, signed-out or unknown), days until its sign-in ends, plan, usage windows (used %, resets at), \
tick cap, and when its sign-in was checked (checked_at) and its usage read (read_at).",
    ),
];

/// Answers each message of `input` on `output` until `input` ends, taking the status from
/// `status` afresh for each tool call.
pub fn serve(
    mut input: impl BufRead,
    mut output: impl Write,
    status: &dyn Fn() -> Status,
) -> io::Result<()> {
    while let Some(line) = read_line(&mut input)? {
        let reply = match line {
            Line::Over => Some(error(
                &Value::Null,
                INVALID_REQUEST,
                &format!("a message is at most {LINE_LIMIT} bytes"),
            )),
            Line::Text(bytes) => answer(&bytes, status),
        };
        if let Some(reply) = reply {
            writeln!(output, "{reply}")?;
            output.flush()?;
        }
    }
    Ok(())
}

enum Line {
    Text(Vec<u8>),
    /// Past [`LINE_LIMIT`]: what came of it was dropped as it was read.
    Over,
}

/// The next line without its end, holding no more than [`LINE_LIMIT`] of it at once; `None` once
/// the input ends.
fn read_line(input: &mut impl BufRead) -> io::Result<Option<Line>> {
    let mut line = Vec::new();
    let mut over = false;
    loop {
        let buffer = match input.fill_buf() {
            Ok(buffer) => buffer,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if buffer.is_empty() {
            return Ok(match (over, line.is_empty()) {
                (true, _) => Some(Line::Over),
                (false, true) => None,
                (false, false) => Some(Line::Text(line)),
            });
        }
        let end = buffer.iter().position(|byte| *byte == b'\n');
        let part = &buffer[..end.unwrap_or(buffer.len())];
        if !over && line.len() + part.len() > LINE_LIMIT {
            over = true;
            line = Vec::new();
        }
        if !over {
            line.extend_from_slice(part);
        }
        let taken = end.map_or(buffer.len(), |end| end + 1);
        input.consume(taken);
        if end.is_some() {
            return Ok(Some(if over { Line::Over } else { Line::Text(line) }));
        }
    }
}

/// The reply to one line: none to a notification, nor to a blank line or a response. A batch,
/// which protocol 2025-03-26 allows, is answered item by item in one array, as JSON-RPC 2.0 has
/// it; one of notifications alone gets no reply.
fn answer(bytes: &[u8], status: &dyn Fn() -> Status) -> Option<Value> {
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return None;
    }
    let Ok(message) = serde_json::from_slice::<Value>(bytes) else {
        return Some(error(&Value::Null, PARSE_ERROR, "the message is not JSON"));
    };
    match message {
        Value::Array(items) if items.is_empty() => {
            Some(error(&Value::Null, INVALID_REQUEST, "a batch is not empty"))
        }
        Value::Array(items) => {
            let replies: Vec<Value> = items
                .into_iter()
                .filter_map(|item| one(item, status))
                .collect();
            (!replies.is_empty()).then_some(Value::Array(replies))
        }
        message => one(message, status),
    }
}

fn one(message: Value, status: &dyn Fn() -> Status) -> Option<Value> {
    let Value::Object(message) = message else {
        return Some(error(
            &Value::Null,
            INVALID_REQUEST,
            "a message is one JSON object",
        ));
    };
    let method = message.get("method");
    // A notification is never answered, not even with an error, and this sends no request a
    // response could answer.
    let id = message.get("id")?;
    if method.is_none() && (message.contains_key("result") || message.contains_key("error")) {
        return None;
    }
    let id = match id {
        Value::String(_) | Value::Number(_) => id.clone(),
        _ => {
            return Some(error(
                &Value::Null,
                INVALID_REQUEST,
                "an id is a string or a number",
            ));
        }
    };
    let (Some("2.0"), Some(method)) = (
        message.get("jsonrpc").and_then(Value::as_str),
        method.and_then(Value::as_str),
    ) else {
        return Some(error(
            &id,
            INVALID_REQUEST,
            "a request has jsonrpc \"2.0\" and a method",
        ));
    };
    let params = message.get("params");
    let result = match method {
        "initialize" => Ok(initialize(params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => call(params, status),
        _ => Err((METHOD_NOT_FOUND, "no such method".to_owned())),
    };
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => error(&id, code, &message),
    })
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// The version the client asks for where this speaks it, else the newest this speaks, as the
/// handshake has it.
fn initialize(params: Option<&Value>) -> Value {
    let asked = params
        .and_then(|params| params.get("protocolVersion"))
        .and_then(Value::as_str);
    let version = asked
        .and_then(|asked| VERSIONS.iter().find(|version| **version == asked))
        .unwrap_or(&VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "khemoo", "version": env!("CARGO_PKG_VERSION") },
        "instructions": "Read-only status of the khemoo harness: what runs now, each account's \
    state and usage, and each project's queue. The tools take no arguments and change nothing.",
    })
}

fn tools() -> Vec<Value> {
    TOOLS
        .iter()
        .map(|(name, description)| {
            json!({
                "name": name,
                "description": description,
                "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
                "annotations": {
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false,
                },
            })
        })
        .collect()
}

fn call(params: Option<&Value>, status: &dyn Fn() -> Status) -> Result<Value, (i64, String)> {
    let invalid = |message: &str| (INVALID_PARAMS, message.to_owned());
    let params = params
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("tools/call takes a name"))?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("tools/call takes a name"))?;
    if !TOOLS.iter().any(|(tool, _)| *tool == name) {
        return Err(invalid("no such tool"));
    }
    // An error of the call itself rather than of the protocol, so the session's model is shown
    // why, as MCP asks of a tool's errors.
    match params.get("arguments") {
        None | Some(Value::Null) => {}
        Some(Value::Object(arguments)) if arguments.is_empty() => {}
        Some(_) => {
            return Ok(json!({
                "content": [{
                    "type": "text",
                    "text": format!("{name} takes no arguments: call it with none"),
                }],
                "isError": true,
            }));
        }
    }
    let content = part(&status(), name);
    Ok(json!({
        "content": [{ "type": "text", "text": content.to_string() }],
        "structuredContent": content,
        "isError": false,
    }))
}

/// What tool `name` returns of `status`: all of it, or one part with when it was taken and
/// whether that part could be read.
fn part(status: &Status, name: &str) -> Value {
    let one = |key: &'static str, value: Value| {
        let mut part = Map::new();
        part.insert("taken_at".to_owned(), Value::from(status.taken_at.clone()));
        part.insert(key.to_owned(), value);
        part.insert(
            "unreadable".to_owned(),
            Value::from(status.unreadable.contains(&key)),
        );
        Value::Object(part)
    };
    match name {
        "harness_running" => one("running", json!(status.running)),
        "harness_accounts" => one("accounts", json!(status.accounts)),
        _ => json!(status),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status() -> Status {
        Status {
            taken_at: "2026-12-01T00:00:00Z".to_owned(),
            projects: 0,
            running: Vec::new(),
            accounts: Vec::new(),
            queue: Vec::new(),
            unreadable: vec!["accounts"],
        }
    }

    fn replies(input: &[u8]) -> Vec<Value> {
        let mut output = Vec::new();
        serve(input, &mut output, &status).unwrap();
        String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn a_notification_and_a_blank_line_get_no_reply() {
        let replies = replies(
            b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n\n\
{\"jsonrpc\":\"2.0\",\"method\":\"no/such\"}\r\n\
{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n",
        );
        assert!(replies.is_empty(), "{replies:?}");
    }

    #[test]
    fn the_handshake_agrees_a_version_this_speaks() {
        let replies = replies(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n\
{\"jsonrpc\":\"2.0\",\"id\":\"b\",\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2099-01-01\"}}\n",
        );
        assert_eq!(replies[0]["id"], 1);
        assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(replies[0]["result"]["capabilities"], json!({ "tools": {} }));
        assert_eq!(replies[1]["id"], "b");
        assert_eq!(replies[1]["result"]["protocolVersion"], VERSIONS[0]);
    }

    #[test]
    fn a_bad_message_gets_an_error_and_the_next_an_answer() {
        let mut input = b"{not json\n[]\n\"x\"\n".to_vec();
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":{},\"method\":\"ping\"}\n");
        input.extend_from_slice(b"{\"jsonrpc\":\"1.0\",\"id\":2,\"method\":\"ping\"}\n");
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"resources/list\"}\n");
        input.extend_from_slice(&vec![b'x'; LINE_LIMIT * 3]);
        input.extend_from_slice(b"\n{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"ping\"}\n");
        let codes: Vec<(Value, Value)> = replies(&input)
            .into_iter()
            .map(|reply| {
                (
                    reply["id"].clone(),
                    reply
                        .get("error")
                        .map_or_else(|| reply["result"].clone(), |error| error["code"].clone()),
                )
            })
            .collect();
        assert_eq!(
            codes,
            [
                (Value::Null, json!(PARSE_ERROR)),
                (Value::Null, json!(INVALID_REQUEST)),
                (Value::Null, json!(INVALID_REQUEST)),
                (Value::Null, json!(INVALID_REQUEST)),
                (json!(2), json!(INVALID_REQUEST)),
                (json!(3), json!(METHOD_NOT_FOUND)),
                (Value::Null, json!(INVALID_REQUEST)),
                (json!(4), json!({})),
            ]
        );
    }

    #[test]
    fn a_line_past_the_limit_is_refused_even_at_the_end() {
        let refused = replies(&vec![b'{'; LINE_LIMIT + 1]);
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0]["error"]["code"], INVALID_REQUEST);
        let mut at_limit = vec![b' '; LINE_LIMIT - 1];
        at_limit.push(b'x');
        assert_eq!(
            replies(&at_limit)[0]["error"]["code"],
            PARSE_ERROR,
            "a line of the limit itself is read"
        );
    }

    #[test]
    fn each_tool_takes_no_arguments_and_returns_its_part() {
        let list = &replies(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n")[0];
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| {
                assert_eq!(tool["annotations"]["readOnlyHint"], true);
                assert_eq!(tool["inputSchema"]["properties"], json!({}));
                tool["name"].as_str().unwrap()
            })
            .collect();
        assert_eq!(
            names,
            ["harness_status", "harness_running", "harness_accounts"]
        );
        let call = |name: &str, arguments: &str| {
            let line = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/call\",\"params\":{{\"name\":\"{name}\"{arguments}}}}}\n"
            );
            replies(line.as_bytes()).remove(0)
        };
        let all = call("harness_status", "");
        assert_eq!(all["result"]["structuredContent"], json!(status()));
        assert_eq!(all["result"]["isError"], false);
        let text = all["result"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(text).unwrap(),
            all["result"]["structuredContent"]
        );
        let accounts = call("harness_accounts", ",\"arguments\":{}");
        assert_eq!(
            accounts["result"]["structuredContent"],
            json!({ "taken_at": "2026-12-01T00:00:00Z", "accounts": [], "unreadable": true })
        );
        let running = call("harness_running", ",\"arguments\":null");
        assert_eq!(running["result"]["structuredContent"]["unreadable"], false);
        for arguments in [
            ",\"arguments\":{\"path\":\"/etc/passwd\"}",
            ",\"arguments\":[]",
        ] {
            let refused = &call("harness_running", arguments)["result"];
            assert_eq!(refused["isError"], true, "{arguments}");
            assert_eq!(
                refused["content"][0]["text"],
                "harness_running takes no arguments: call it with none"
            );
            assert!(refused.get("structuredContent").is_none());
        }
        assert_eq!(call("no_such_tool", "")["error"]["code"], INVALID_PARAMS);
    }

    #[test]
    fn a_batch_is_answered_item_by_item() {
        let replies = replies(
            b"[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"},\
{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"},\
7,\
{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"no/such\"}]\n\
[{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}]\n",
        );
        assert_eq!(
            replies,
            [json!([
                { "jsonrpc": "2.0", "id": 1, "result": {} },
                { "jsonrpc": "2.0", "id": null, "error": { "code": INVALID_REQUEST, "message": "a message is one JSON object" } },
                { "jsonrpc": "2.0", "id": 2, "error": { "code": METHOD_NOT_FOUND, "message": "no such method" } },
            ])],
            "a batch of notifications alone gets no reply"
        );
    }
}
