//! `TOOL_PREFIX`: every tool carries the prefix, wherever it is named.
//!
//! A server with a prefix and one without are asked the same things. The
//! prefixed one must list and accept the prefixed names only, and name the
//! tools that way in every text it writes for a model. The one without
//! must be exactly what it was.

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::{request, server};
use mcp_server_steam::stdio::serve_transport;
use mcp_server_steam::testing::StubAdvisor;
use mcp_server_steam::{SteamMcpServer, ToolPrefix};
use serde_json::{Value, json};
use steam_mcp_core::Error;
use tokio::io::{
    AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};
use tokio_util::sync::CancellationToken;

/// A prefix that occurs nowhere else in what the server says, so taking it
/// out of an answer again gives what a server without a prefix answers.
/// It ends in `-`, the one allowed character that is not part of a word.
const PREFIX: &str = "zq9-";

const TASKS: &str = "io.modelcontextprotocol/tasks";

/// Longer than anything a test waits for, also on a paused clock.
const PATIENCE: Duration = Duration::from_secs(4 * 60 * 60);

struct Wire {
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    writer: WriteHalf<DuplexStream>,
    next_id: u64,
}

impl Wire {
    fn start(server: SteamMcpServer) -> Self {
        let (server_io, client_io) = tokio::io::duplex(1024 * 1024);
        tokio::spawn(serve_transport(server, server_io, CancellationToken::new()));
        let (reader, writer) = tokio::io::split(client_io);
        Wire {
            lines: BufReader::new(reader).lines(),
            writer,
            next_id: 1,
        }
    }

    /// Sends a request from a client that polls tasks, and returns the
    /// whole response.
    async fn call(&mut self, method: &str, mut params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        params["_meta"] = json!({
            "io.modelcontextprotocol/clientCapabilities": { "extensions": { TASKS: {} } }
        });
        let mut line = request(id, method, params).to_string();
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .expect("write to the server");
        loop {
            let line = tokio::time::timeout(PATIENCE, self.lines.next_line())
                .await
                .expect("the server answers")
                .expect("read from the server")
                .expect("the server is still connected");
            let message: Value = serde_json::from_str(&line).expect("the server writes JSON");
            if message["id"] == id {
                return message;
            }
        }
    }

    async fn result(&mut self, method: &str, params: Value) -> Value {
        let response = self.call(method, params).await;
        assert!(response.get("error").is_none(), "{method}: {response}");
        response["result"].clone()
    }

    async fn tool(&mut self, name: &str, arguments: Value) -> Value {
        self.result(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
        .await
    }
}

fn prefix() -> ToolPrefix {
    PREFIX.parse().expect("a valid prefix")
}

fn prefixed(stub: &Arc<StubAdvisor>) -> Wire {
    Wire::start(server(stub).with_tool_prefix(prefix()))
}

fn plain(stub: &Arc<StubAdvisor>) -> Wire {
    Wire::start(server(stub))
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap_or_default()
}

fn names(tools: &Value) -> Vec<String> {
    tools["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|tool| tool["name"].as_str().expect("a name").to_owned())
        .collect()
}

/// Every place in `text` where a tool is named without the prefix.
fn bare_mentions(text: &str, tools: &[String]) -> Vec<String> {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut found = Vec::new();
    let mut start = None;
    for (at, c) in text.char_indices().chain([(text.len(), ' ')]) {
        match (start, is_word(c)) {
            (None, true) => start = Some(at),
            (Some(from), false) => {
                let word = &text[from..at];
                if tools.iter().any(|tool| tool == word) && !text[..from].ends_with(PREFIX) {
                    let context = from.saturating_sub(30);
                    let context = (context..=from)
                        .find(|at| text.is_char_boundary(*at))
                        .unwrap_or(from);
                    found.push(text[context..at].to_owned());
                }
                start = None;
            }
            _ => {}
        }
    }
    found
}

#[tokio::test]
async fn every_tool_is_listed_under_the_prefix_and_nothing_else_changes() {
    let stub = Arc::new(StubAdvisor::new());
    let listed = prefixed(&stub).result("tools/list", json!({})).await;
    let original = plain(&stub).result("tools/list", json!({})).await;

    let registered = names(&original);
    assert_eq!(registered.len(), 15);
    let expected: Vec<String> = registered
        .iter()
        .map(|name| format!("{PREFIX}{name}"))
        .collect();
    assert_eq!(names(&listed), expected, "same tools, same order");
    for name in &expected {
        assert!(name.len() <= 64, "{name}");
        assert!(
            name.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
            "{name} is a valid tool name"
        );
    }

    // Descriptions and schemas name the other tools the same way ...
    let wire = listed.to_string();
    assert_eq!(bare_mentions(&wire, &registered), Vec::<String>::new());
    assert!(
        wire.contains(&format!("{PREFIX}get_buy_advice")),
        "descriptions refer to other tools"
    );
    // ... and that is the only difference: titles, annotations, schemas
    // and the links to the views are what they were.
    assert_eq!(wire.replace(PREFIX, ""), original.to_string());
}

#[tokio::test]
async fn a_tool_is_called_by_its_listed_name_only() {
    let stub = Arc::new(StubAdvisor::new());
    let mut wire = prefixed(&stub);
    let expected = plain(&stub).tool("get_profile", json!({})).await;

    let result = wire.tool(&format!("{PREFIX}get_profile"), json!({})).await;
    assert_ne!(result["isError"], true, "{result}");
    assert_eq!(result["structuredContent"], expected["structuredContent"]);
    assert_eq!(text(&result), text(&expected));
    let before = stub.answered();

    // The name the tool is registered under is unknown, like any other.
    for unknown in ["get_profile", "zq9-nope", "zq9-", "ZQ9-get_profile"] {
        let response = wire
            .call("tools/call", json!({ "name": unknown, "arguments": {} }))
            .await;
        assert_eq!(response["error"]["code"], -32602, "{unknown}: {response}");
        assert_eq!(
            response["error"]["message"],
            format!("unknown tool \"{unknown}\"; tools/list has the names"),
        );
    }
    assert_eq!(stub.answered(), before, "nothing reached a tool");

    // Every tool is reachable under its listed name.
    let listed = wire.result("tools/list", json!({})).await;
    for name in names(&listed) {
        let response = wire
            .call("tools/call", json!({ "name": name, "arguments": {} }))
            .await;
        assert!(response.get("error").is_none(), "{name}: {response}");
    }
}

#[tokio::test]
async fn result_and_error_texts_name_the_prefixed_tools() {
    let stub = Arc::new(StubAdvisor::new());
    let mut wire = prefixed(&stub);
    let registered = names(&plain(&stub).result("tools/list", json!({})).await);

    // Wrong arguments: the message names the tool that was called.
    let invalid = wire.tool(&format!("{PREFIX}save_memory"), json!({})).await;
    assert_eq!(invalid["isError"], true, "{invalid}");
    assert!(
        text(&invalid).starts_with("Invalid arguments for zq9-save_memory: "),
        "{invalid}"
    );

    // A failure whose advice names other tools.
    stub.fail_with(|| Error::PrivateProfile);
    let hidden = wire.tool(&format!("{PREFIX}get_library"), json!({})).await;
    assert_eq!(hidden["isError"], true, "{hidden}");
    let message = text(&hidden);
    assert!(
        message.contains(
            "Store-based tools still work: zq9-search_games, zq9-get_game, zq9-get_buy_advice \
             and zq9-find_deals"
        ),
        "{message}"
    );
    assert_eq!(bare_mentions(message, &registered), Vec::<String>::new());
    // The same failure on a server without a prefix reads as before.
    let unprefixed = plain(&stub).tool("get_library", json!({})).await;
    assert_eq!(message.replace(PREFIX, ""), text(&unprefixed));
    stub.succeed();
}

#[tokio::test(start_paused = true)]
async fn the_result_of_a_task_names_the_prefixed_tools() {
    let stub = Arc::new(StubAdvisor::new());
    stub.fail_analysis_with(|| Error::NotFound("the library".to_owned()));
    let mut wire = prefixed(&stub);
    let created = wire
        .tool(
            &format!("{PREFIX}get_taste_profile"),
            json!({ "depth": "full" }),
        )
        .await;
    assert_eq!(created["resultType"], "task", "{created}");
    let id = created["taskId"].as_str().expect("taskId").to_owned();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let done = wire.result("tasks/get", json!({ "taskId": id })).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["result"]["isError"], true, "{done}");
    let message = text(&done["result"]);
    assert!(
        message.contains("zq9-search_games finds app ids and zq9-list_memories lists memory ids"),
        "{message}"
    );
    // Asked again, the stored result is not translated a second time.
    let again = wire.result("tasks/get", json!({ "taskId": id })).await;
    assert_eq!(text(&again["result"]), message);
}

#[tokio::test]
async fn instructions_prompts_and_skills_name_the_prefixed_tools() {
    let stub = Arc::new(StubAdvisor::new());
    let mut wire = prefixed(&stub);
    let mut original = plain(&stub);
    let registered = names(&original.result("tools/list", json!({})).await);
    let assert_translated = |what: &str, ours: &Value, theirs: &Value| {
        let ours = ours.to_string();
        assert_eq!(
            bare_mentions(&ours, &registered),
            Vec::<String>::new(),
            "{what}"
        );
        assert_eq!(ours.replace(PREFIX, ""), theirs.to_string(), "{what}");
    };

    // The instructions, for clients of both kinds.
    let discover = wire.result("server/discover", json!({})).await;
    let instructions = discover["instructions"].as_str().expect("instructions");
    for needle in [
        "zq9-get_buy_advice for \"should I buy X\"",
        "offer to save it with zq9-save_memory",
        "zq9-list_memories is for reviewing",
    ] {
        assert!(instructions.contains(needle), "{instructions}");
    }
    assert_translated(
        "server/discover",
        &discover,
        &original.result("server/discover", json!({})).await,
    );

    // Prompts.
    let prompts = wire.result("prompts/list", json!({})).await;
    assert_translated(
        "prompts/list",
        &prompts,
        &original.result("prompts/list", json!({})).await,
    );
    let mut mentions = 0;
    for prompt in prompts["prompts"].as_array().expect("prompts") {
        let params = json!({ "name": prompt["name"], "arguments": { "game": "Hades" } });
        let got = wire.result("prompts/get", params.clone()).await;
        let body = got["messages"][0]["content"]["text"]
            .as_str()
            .expect("text");
        assert!(
            body.contains("offer to save it with zq9-save_memory"),
            "{body}"
        );
        mentions += body.matches(PREFIX).count();
        assert_translated(
            "prompts/get",
            &got,
            &original.result("prompts/get", params).await,
        );
    }
    assert!(mentions >= 15, "the prompts name tools: {mentions}");

    // Skills: the text, and a manifest that describes the text served.
    let skills = wire.result("skills/list", json!({})).await;
    let mut backticked = 0;
    for skill in skills["skills"].as_array().expect("skills") {
        let uri = skill["uri"].as_str().expect("uri");
        let read = wire.result("resources/read", json!({ "uri": uri })).await;
        let body = read["contents"][0]["text"].as_str().expect("text");
        assert_eq!(
            bare_mentions(body, &registered),
            Vec::<String>::new(),
            "{uri}"
        );
        for tool in &registered {
            backticked += body.matches(&format!("`{PREFIX}{tool}`")).count();
        }
        let listed = &skill["resources"][0];
        assert_eq!(listed["size"], body.len(), "{uri}");
        assert_eq!(
            listed["digest"],
            rmcp::model::sha256_digest(body.as_bytes()),
            "{uri}"
        );
        let theirs = original
            .result("resources/read", json!({ "uri": uri }))
            .await;
        assert_eq!(
            body.replace(PREFIX, ""),
            theirs["contents"][0]["text"].as_str().expect("text"),
            "{uri}"
        );
        let got = wire.result("skills/get", json!({ "uri": uri })).await;
        assert_eq!(&got["skill"], skill, "{uri}");
    }
    assert!(backticked >= 10, "the skills name tools: {backticked}");

    // The listings of resources name no tool, with or without a prefix.
    for method in ["resources/list", "resources/templates/list"] {
        let ours = wire.result(method, json!({})).await;
        assert_translated(method, &ours, &original.result(method, json!({})).await);
    }
}

#[tokio::test]
async fn the_views_are_served_with_the_prefix_to_call_tools_by() {
    let stub = Arc::new(StubAdvisor::new());
    let mut wire = prefixed(&stub);
    let mut original = plain(&stub);
    let ui = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui");
    for file in ["recommendations.html", "buy-advice.html", "memories.html"] {
        let params = json!({ "uri": format!("ui://steam/{file}") });
        let on_disk = std::fs::read_to_string(ui.join(file)).expect("the view");
        // Without a prefix: the file, byte for byte.
        let read = original.result("resources/read", params.clone()).await;
        assert_eq!(read["contents"][0]["text"], on_disk, "{file}");
        assert!(on_disk.contains(r#"<meta name="mcp-tool-prefix" content="">"#));
        // With one: the same file, told what the prefix is.
        let read = wire.result("resources/read", params).await;
        let served = read["contents"][0]["text"].as_str().expect("text");
        assert!(
            served.contains(r#"<meta name="mcp-tool-prefix" content="zq9-">"#),
            "{file}"
        );
        assert_eq!(
            served.replacen(r#"content="zq9-">"#, r#"content="">"#, 1),
            on_disk,
            "{file}"
        );
        // The view puts the prefix in front of the tools it calls.
        assert!(
            served.contains("{ name: toolName(name), arguments: args }"),
            "{file}"
        );
    }
    // The link from the tool to its view is found under the listed name.
    let tools = wire.result("tools/list", json!({})).await;
    let with_view: Vec<&str> = tools["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter(|tool| tool["_meta"]["ui"]["resourceUri"].is_string())
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(
        with_view,
        [
            "zq9-get_buy_advice",
            "zq9-recommend_games",
            "zq9-list_memories"
        ]
    );
}

#[tokio::test]
async fn an_empty_prefix_is_no_prefix() {
    let stub = Arc::new(StubAdvisor::new());
    let mut default = plain(&stub);
    let mut explicit = Wire::start(server(&stub).with_tool_prefix(ToolPrefix::none()));
    for (method, params) in [
        ("server/discover", json!({})),
        ("tools/list", json!({})),
        ("prompts/list", json!({})),
        ("prompts/get", json!({ "name": "deal-hunt" })),
        ("skills/list", json!({})),
        (
            "resources/read",
            json!({ "uri": "ui://steam/memories.html" }),
        ),
        (
            "tools/call",
            json!({ "name": "save_memory", "arguments": {} }),
        ),
    ] {
        assert_eq!(
            explicit.result(method, params.clone()).await.to_string(),
            default.result(method, params).await.to_string(),
            "{method}"
        );
    }
}
