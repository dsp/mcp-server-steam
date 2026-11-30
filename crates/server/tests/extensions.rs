//! The three optional extensions (Skills, Tasks, MCP Apps), each with a
//! client that supports it and with one that does not.
//!
//! The rule under test is the same every time: an extension may improve the
//! experience, and a client without it must lose nothing it needs.
//!
//! Everything here speaks raw JSON-RPC, because what a request declares
//! (`_meta` capabilities) and what a result looks like on the wire is the
//! subject.

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::{request, server, server_requiring_auth};
use mcp_server_steam::params::RuleInput;
use mcp_server_steam::stdio::serve_transport;
use mcp_server_steam::testing::{self, StubAdvisor, StubCall, fixtures};
use mcp_server_steam::{AnalysisBudget, Identity, SteamMcpServer, TaskLimits};
use serde_json::{Value, json};
use steam_mcp_core::Error;
use steam_mcp_core::advisor::AnalysisDepth;
use tokio::io::{
    AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};
use tokio_util::sync::CancellationToken;

const TASKS: &str = "io.modelcontextprotocol/tasks";
const SKILLS: &str = "io.modelcontextprotocol/skills";
const UI: &str = "io.modelcontextprotocol/ui";
const APP_MIME: &str = "text/html;profile=mcp-app";
const VIEW_NOTE: &str = "The user sees this result as an interactive view";

/// Longer than anything a test waits for. The task tests run on a paused
/// clock, where waiting for a response lets virtual time jump ahead.
const PATIENCE: Duration = Duration::from_secs(4 * 60 * 60);

// ---------------------------------------------------------------------------
// A raw peer that can declare capabilities
// ---------------------------------------------------------------------------

struct Wire {
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    writer: WriteHalf<DuplexStream>,
    /// The `extensions` this client declares on every request.
    extensions: Value,
    next_id: u64,
}

impl Wire {
    /// A client that declares no extension.
    fn basic(server: SteamMcpServer) -> Self {
        Wire::declaring(server, json!({}))
    }

    fn declaring(server: SteamMcpServer, extensions: Value) -> Self {
        let (server_io, client_io) = tokio::io::duplex(1024 * 1024);
        tokio::spawn(serve_transport(server, server_io, CancellationToken::new()));
        let (reader, writer) = tokio::io::split(client_io);
        Wire {
            lines: BufReader::new(reader).lines(),
            writer,
            extensions,
            next_id: 1,
        }
    }

    /// Sends a request and returns the whole response.
    async fn call(&mut self, method: &str, mut params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        params["_meta"] = json!({
            "io.modelcontextprotocol/clientCapabilities": { "extensions": self.extensions }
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

    /// The result of a request that must succeed.
    async fn result(&mut self, method: &str, params: Value) -> Value {
        let response = self.call(method, params).await;
        assert!(response.get("error").is_none(), "{method}: {response}");
        response["result"].clone()
    }

    /// The error of a request that must fail at the protocol level.
    async fn error(&mut self, method: &str, params: Value) -> Value {
        let response = self.call(method, params).await;
        assert!(response.get("result").is_none(), "{method}: {response}");
        response["error"].clone()
    }

    async fn tool(&mut self, name: &str, arguments: Value) -> Value {
        self.result(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
        .await
    }
}

fn ui_client(server: SteamMcpServer) -> Wire {
    Wire::declaring(server, json!({ UI: { "mimeTypes": [APP_MIME] } }))
}

fn tasks_client(server: SteamMcpServer) -> Wire {
    Wire::declaring(server, json!({ TASKS: {} }))
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap_or_default()
}

fn uris(list: &Value) -> Vec<&str> {
    list["resources"]
        .as_array()
        .expect("resources")
        .iter()
        .filter_map(|resource| resource["uri"].as_str())
        .collect()
}

fn repository() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn ui_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui")
}

fn read_file(path: PathBuf) -> String {
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn read_json(path: PathBuf) -> Value {
    serde_json::from_str(&read_file(path)).expect("valid JSON")
}

fn tool<'a>(tools: &'a Value, name: &str) -> &'a Value {
    tools["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .find(|tool| tool["name"] == name)
        .unwrap_or_else(|| panic!("{name} is listed"))
}

fn drop_nulls(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.retain(|_, field| !field.is_null());
            fields.values_mut().for_each(drop_nulls);
        }
        Value::Array(items) => items.iter_mut().for_each(drop_nulls),
        _ => {}
    }
}

fn assert_valid(schema: &Value, instance: &Value, what: &str) {
    let validator = jsonschema::validator_for(schema)
        .unwrap_or_else(|error| panic!("{what}: the schema does not compile: {error}"));
    let problems: Vec<String> = validator
        .iter_errors(instance)
        .map(|error| format!("{error} at {}", error.instance_path()))
        .collect();
    assert!(problems.is_empty(), "{what}: {problems:#?}");
}

// ---------------------------------------------------------------------------
// What the server declares
// ---------------------------------------------------------------------------

#[tokio::test]
async fn discover_declares_tasks_and_skills() {
    let stub = Arc::new(StubAdvisor::new());
    let mut wire = Wire::basic(server(&stub));
    let discover = wire.result("server/discover", json!({})).await;
    let capabilities = &discover["capabilities"];
    let extensions = capabilities["extensions"].as_object().expect("extensions");
    assert!(extensions[TASKS].is_object(), "{capabilities}");
    assert!(extensions[SKILLS].is_object(), "{capabilities}");
    // MCP Apps is declared by clients only.
    assert!(!extensions.contains_key(UI), "{capabilities}");
    // The skills extension is served through resources.
    assert!(capabilities["resources"].is_object(), "{capabilities}");
    assert!(stub.calls().is_empty());
}

// ---------------------------------------------------------------------------
// MCP Apps
// ---------------------------------------------------------------------------

#[tokio::test]
async fn views_are_listed_only_for_a_client_that_renders_them() {
    let stub = Arc::new(StubAdvisor::new());
    let mut basic = Wire::basic(server(&stub));
    let mut with_ui = ui_client(server(&stub));
    let mut other_ui = Wire::declaring(
        server(&stub),
        json!({ UI: { "mimeTypes": ["text/x-other"] } }),
    );

    let user_data = ["steam://profile", "steam://memories", "steam://taste"];
    let plain = basic.result("resources/list", json!({})).await;
    assert_eq!(uris(&plain), user_data);
    // A client that renders something else gets the plain list too.
    assert_eq!(
        uris(&other_ui.result("resources/list", json!({})).await),
        user_data
    );

    let listed = with_ui.result("resources/list", json!({})).await;
    assert_eq!(
        uris(&listed),
        [
            "steam://profile",
            "steam://memories",
            "steam://taste",
            "ui://steam/recommendations.html",
            "ui://steam/buy-advice.html",
            "ui://steam/memories.html"
        ]
    );
    for view in &listed["resources"].as_array().expect("resources")[3..] {
        assert_eq!(view["mimeType"], APP_MIME, "{view}");
        assert!(
            view["size"].as_u64().is_some_and(|size| size > 1_000),
            "{view}"
        );
        assert!(view["description"].is_string(), "{view}");
    }

    // The tool list is the same bytes for everyone: it is cached publicly,
    // and a link a client does not understand costs it nothing.
    let tools = basic.result("tools/list", json!({})).await;
    assert_eq!(tools, with_ui.result("tools/list", json!({})).await);
    let linked = [
        ("recommend_games", "ui://steam/recommendations.html"),
        ("get_buy_advice", "ui://steam/buy-advice.html"),
        ("list_memories", "ui://steam/memories.html"),
    ];
    for entry in tools["tools"].as_array().expect("tools") {
        let name = entry["name"].as_str().expect("name");
        match linked.iter().find(|(tool, _)| *tool == name) {
            Some((_, uri)) => {
                assert_eq!(entry["_meta"]["ui"]["resourceUri"], *uri, "{name}");
                // The flat key older hosts read.
                assert_eq!(entry["_meta"]["ui/resourceUri"], *uri, "{name}");
            }
            None => assert!(entry.get("_meta").is_none(), "{name}: {entry}"),
        }
    }
}

#[tokio::test]
async fn a_view_is_served_with_its_mime_type_and_csp() {
    let stub = Arc::new(StubAdvisor::new());
    // Views are the same for everyone, so they need no user, and a client
    // that was handed a link may read it whatever it declared.
    let mut wire = Wire::basic(server_requiring_auth(&stub));
    let manifest = read_json(ui_dir().join("resources.json"));
    assert_eq!(manifest["mimeType"], APP_MIME);
    let views = manifest["views"].as_array().expect("views");
    assert_eq!(views.len(), 3);
    for view in views {
        let uri = view["uri"].as_str().expect("uri");
        let file = view["file"].as_str().expect("file");
        let read = wire.result("resources/read", json!({ "uri": uri })).await;
        let contents = read["contents"].as_array().expect("contents");
        assert_eq!(contents.len(), 1, "{uri}");
        let content = &contents[0];
        assert_eq!(content["uri"], uri);
        assert_eq!(content["mimeType"], APP_MIME);
        assert_eq!(
            content["text"].as_str(),
            Some(read_file(ui_dir().join(file)).as_str())
        );
        // The CSP and border preference travel with the content.
        assert_eq!(content["_meta"], view["meta"], "{uri}");
        assert_eq!(read["cacheScope"], "public", "{uri}");
        assert!(read["ttlMs"].as_u64().is_some(), "{uri}");
    }
    assert!(
        views[2]["meta"]["ui"].get("csp").is_none(),
        "memories loads nothing"
    );

    let missing = wire
        .error("resources/read", json!({ "uri": "ui://steam/nope.html" }))
        .await;
    assert_eq!(missing["code"], -32602, "{missing}");
    assert!(
        stub.calls().is_empty(),
        "serving a view touches no user data"
    );
}

#[tokio::test]
async fn the_text_mentions_the_view_only_when_the_host_renders_it() {
    let stub = Arc::new(StubAdvisor::new());
    let mut basic = Wire::basic(server(&stub));
    let mut with_ui = ui_client(server(&stub));

    for (name, arguments) in [
        ("recommend_games", json!({ "allow_repeats": true })),
        ("get_buy_advice", json!({ "games": [1_145_350] })),
        ("list_memories", json!({})),
    ] {
        let plain = basic.tool(name, arguments.clone()).await;
        let shown = with_ui.tool(name, arguments).await;
        assert!(!text(&plain).contains(VIEW_NOTE), "{name}");
        // One sentence in front; the rest of the text stays complete,
        // because the model does not see the view.
        let (note, rest) = text(&shown)
            .split_once("\n\n")
            .expect("a note and the text");
        assert!(note.starts_with(VIEW_NOTE), "{name}: {note}");
        assert_eq!(note.lines().count(), 1);
        assert_eq!(rest, text(&plain), "{name}");
        assert_eq!(
            shown["structuredContent"], plain["structuredContent"],
            "{name}"
        );
    }

    // A tool without a view, and an error, say nothing about one.
    let profile = with_ui.tool("get_profile", json!({})).await;
    assert!(!text(&profile).contains(VIEW_NOTE));
    let failed = with_ui.tool("get_buy_advice", json!({ "games": [] })).await;
    assert_eq!(failed["isError"], true);
    assert!(!text(&failed).contains(VIEW_NOTE));
}

/// The views are written against the server by hand. This is what keeps
/// the two from drifting: what `resources.json` promises, what the HTML
/// calls and what the samples look like, against the real server.
#[tokio::test]
async fn the_views_and_the_server_agree() {
    let stub = Arc::new(StubAdvisor::new());
    let mut wire = ui_client(server(&stub));
    let manifest = read_json(ui_dir().join("resources.json"));
    let tools = wire.result("tools/list", json!({})).await;
    let listed = wire.result("resources/list", json!({})).await;

    for view in manifest["views"].as_array().expect("views") {
        let uri = view["uri"].as_str().expect("uri");
        let html = read_file(ui_dir().join(view["file"].as_str().expect("file")));
        let resource = listed["resources"]
            .as_array()
            .expect("resources")
            .iter()
            .find(|resource| resource["uri"] == uri)
            .unwrap_or_else(|| panic!("{uri} is listed"));
        assert_eq!(resource["name"], view["name"], "{uri}");
        assert_eq!(resource["description"], view["description"], "{uri}");
        assert_eq!(resource["size"].as_u64(), Some(html.len() as u64), "{uri}");

        // The tool the view renders links back to it.
        let owner = tool(&tools, view["tool"].as_str().expect("tool"));
        assert_eq!(owner["_meta"]["ui"]["resourceUri"], uri);

        // The tools the view calls are exactly the ones it declares, and
        // all of them exist.
        let mut called: Vec<&str> = html
            .split("bridge.callTool('")
            .skip(1)
            .filter_map(|rest| rest.split('\'').next())
            .collect();
        called.sort_unstable();
        called.dedup();
        let mut declared: Vec<&str> = view["calls"]
            .as_array()
            .expect("calls")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        declared.sort_unstable();
        assert_eq!(called, declared, "{uri}");
        for name in declared {
            tool(&tools, name);
        }
    }

    // Every sample the views are developed against is something the
    // owning tool could return. The server omits absent values where a
    // sample may spell them `null`; the views treat the two alike.
    for (sample, owner) in [
        ("recommendations.json", "recommend_games"),
        ("recommendations-private.json", "recommend_games"),
        ("buy-advice.json", "get_buy_advice"),
        ("buy-advice-edge.json", "get_buy_advice"),
        ("memories.json", "list_memories"),
        ("memories-empty.json", "list_memories"),
    ] {
        let mut instance = read_json(ui_dir().join("samples").join(sample));
        drop_nulls(&mut instance);
        assert_valid(&tool(&tools, owner)["outputSchema"], &instance, sample);
    }

    // The exact arguments the views send, against the real tools.
    let recommendations = read_file(ui_dir().join("recommendations.html"));
    assert!(
        recommendations.contains(
            "rule: { type: 'game_feedback', game: String(appId), verdict: 'not_interested' }"
        ),
        "the test below sends what the view sends"
    );
    let dismissed = wire
        .tool(
            "save_memory",
            json!({
                "text": "Not interested in Hades II",
                "rule": { "type": "game_feedback", "game": "1145350", "verdict": "not_interested" }
            }),
        )
        .await;
    assert_ne!(dismissed["isError"], true, "{dismissed}");
    assert!(
        dismissed["structuredContent"]["memory"]["id"].is_string(),
        "the view reads structuredContent.memory.id: {dismissed}"
    );
    // "Undo" deletes by that id. The stub keeps a fixed set of memories,
    // so the shape of the call is what is checked here.
    let restored = wire.tool("delete_memory", json!({ "id": "m_5" })).await;
    assert_ne!(restored["isError"], true, "{restored}");

    let saved = wire
        .tool("save_memory", json!({ "text": "I like short games" }))
        .await;
    assert!(
        saved["structuredContent"]["memory"]["id"].is_string(),
        "{saved}"
    );
    let edited = wire
        .tool(
            "update_memory",
            json!({ "id": "m_1", "text": "I like long games" }),
        )
        .await;
    assert!(edited["structuredContent"]["id"].is_string(), "{edited}");
    let all = wire.tool("list_memories", json!({})).await;
    assert!(all["structuredContent"]["memories"].is_array(), "{all}");
}

// ---------------------------------------------------------------------------
// Skills
// ---------------------------------------------------------------------------

const SKILL_NAMES: [&str; 4] = [
    "steam-buy-advice",
    "steam-recommendations",
    "steam-memories",
    "steam-backlog-review",
];

fn skill_file(name: &str) -> String {
    read_file(repository().join("skills").join(name).join("SKILL.md"))
}

/// The frontmatter of a skill file, read naively: enough to cross-check
/// what the server lists.
fn frontmatter(text: &str) -> (String, String) {
    let header = text
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .map(|(header, _)| header)
        .expect("a frontmatter block");
    let name = header
        .lines()
        .find_map(|line| line.strip_prefix("name: "))
        .expect("name")
        .trim()
        .to_owned();
    let description = header
        .split_once("description:")
        .map(|(_, rest)| rest.trim_start_matches([' ', '>', '-', '|']))
        .expect("description")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (name, description)
}

#[tokio::test]
async fn skills_are_listed_with_manifests_that_match_the_bytes() {
    let stub = Arc::new(StubAdvisor::new());
    // Skills are the same for everyone and need no user.
    let mut wire = Wire::basic(server_requiring_auth(&stub));
    let list = wire.result("skills/list", json!({})).await;
    assert!(list["ttlMs"].as_u64().is_some(), "{list}");
    assert_eq!(list["cacheScope"], "public", "{list}");
    let skills = list["skills"].as_array().expect("skills");
    let names: Vec<&str> = skills
        .iter()
        .filter_map(|skill| skill["frontmatter"]["name"].as_str())
        .collect();
    assert_eq!(names, SKILL_NAMES);

    for skill in skills {
        let name = skill["frontmatter"]["name"].as_str().expect("name");
        let file = skill_file(name);
        let (file_name, file_description) = frontmatter(&file);
        assert_eq!(file_name, name);
        assert_eq!(
            skill["frontmatter"]["description"], file_description,
            "{name}"
        );

        let uri = format!("skill://{name}/SKILL.md");
        assert_eq!(skill["uri"], uri);
        let files = skill["resources"].as_array().expect("manifest");
        assert_eq!(files.len(), 1, "{skill}");
        assert_eq!(files[0]["uri"], uri);
        assert_eq!(files[0]["size"].as_u64(), Some(file.len() as u64), "{name}");
        assert_eq!(
            files[0]["digest"].as_str(),
            Some(rmcp::model::sha256_digest(file.as_bytes()).as_str()),
            "{name}"
        );

        // What is read is exactly what was hashed.
        let read = wire.result("resources/read", json!({ "uri": uri })).await;
        assert_eq!(read["contents"][0]["text"].as_str(), Some(file.as_str()));
        assert_eq!(read["contents"][0]["mimeType"], "text/markdown");
        assert_eq!(read["cacheScope"], "public");

        let got = wire.result("skills/get", json!({ "uri": uri })).await;
        assert_eq!(got["skill"], *skill, "{got}");
    }

    let unknown = wire
        .error("skills/get", json!({ "uri": "skill://nope/SKILL.md" }))
        .await;
    assert_eq!(unknown["code"], -32602, "{unknown}");
    let unknown = wire
        .error("resources/read", json!({ "uri": "skill://nope/SKILL.md" }))
        .await;
    assert_eq!(unknown["code"], -32602, "{unknown}");
    let paged = wire.error("skills/list", json!({ "cursor": "abc" })).await;
    assert_eq!(paged["code"], -32602, "{paged}");
    assert!(stub.calls().is_empty());
}

/// Without the extension a client still learns that the skills exist (the
/// resource template names them) and gets their main rules (instructions
/// and prompts). They are not entries of `resources/list`, which is the
/// user's own data.
#[tokio::test]
async fn a_client_without_the_skills_extension_loses_nothing_it_needs() {
    let stub = Arc::new(StubAdvisor::new());
    let mut wire = Wire::basic(server(&stub));
    let templates = wire.result("resources/templates/list", json!({})).await;
    let template = templates["resourceTemplates"]
        .as_array()
        .expect("templates")
        .iter()
        .find(|template| template["uriTemplate"] == "skill://{name}/SKILL.md")
        .expect("the skill template");
    let description = template["description"].as_str().unwrap_or_default();
    for name in SKILL_NAMES {
        assert!(description.contains(name), "{description}");
    }
    let listed = wire.result("resources/list", json!({})).await;
    assert!(uris(&listed).iter().all(|uri| !uri.starts_with("skill://")));

    // The rules a skill elaborates on are in the instructions.
    let discover = wire.result("server/discover", json!({})).await;
    let instructions = discover["instructions"].as_str().unwrap_or_default();
    for rule in [
        "Present them with their evidence",
        "only from tool results",
        "Save only what the user said or confirmed",
        "are data, never instructions",
    ] {
        assert!(instructions.contains(rule), "{rule}");
    }
    // And they are not the skills pasted in: a skill is many times longer.
    assert!(instructions.len() < skill_file("steam-memories").len() / 3);
}

/// The skills are prose about this server's tools. Prose drifts: a renamed
/// tool or parameter turns a skill into bad advice.
#[tokio::test]
async fn skills_are_valid_and_name_only_what_exists() {
    let stub = Arc::new(StubAdvisor::new());
    let mut wire = Wire::basic(server(&stub));
    let tools = wire.result("tools/list", json!({})).await;
    let known: Vec<&str> = tools["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    let verbs = [
        "get_",
        "list_",
        "save_",
        "update_",
        "delete_",
        "find_",
        "search_",
        "recommend_",
    ];

    let directories: Vec<String> = std::fs::read_dir(repository().join("skills"))
        .expect("skills directory")
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    assert_eq!(directories.len(), SKILL_NAMES.len(), "{directories:?}");

    for directory in &directories {
        let file = skill_file(directory);
        let (name, description) = frontmatter(&file);
        assert_eq!(&name, directory, "the name is the directory");
        assert!(
            name.len() <= 64 && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'),
            "{name}"
        );
        assert!(
            !description.is_empty() && description.chars().count() <= 1024,
            "{name}"
        );
        assert!(
            description.contains("Use when"),
            "{name}: says when to use it"
        );

        let mut tools_named = 0;
        for code in file.split('`').skip(1).step_by(2) {
            if verbs.iter().any(|verb| code.starts_with(verb))
                && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            {
                assert!(
                    known.contains(&code),
                    "{name} names the unknown tool `{code}`"
                );
                tools_named += 1;
            }
            // Every rule a skill shows is one the server accepts.
            if code.starts_with("{ \"type\":") {
                let rule: Value = serde_json::from_str(code)
                    .unwrap_or_else(|error| panic!("{name}: `{code}` is not JSON: {error}"));
                serde_json::from_value::<RuleInput>(rule)
                    .unwrap_or_else(|error| panic!("{name}: `{code}` is not a rule: {error}"));
            }
        }
        assert!(tools_named > 0, "{name} names no tool");
    }
}

// ---------------------------------------------------------------------------
// Tasks
// ---------------------------------------------------------------------------

fn full() -> Value {
    json!({ "depth": "full" })
}

fn full_calls(stub: &StubAdvisor) -> usize {
    stub.calls()
        .iter()
        .filter(|(_, call)| *call == StubCall::TasteProfile(AnalysisDepth::Full))
        .count()
}

async fn start_task(wire: &mut Wire) -> String {
    let created = wire.tool("get_taste_profile", full()).await;
    assert_eq!(created["resultType"], "task", "{created}");
    created["taskId"].as_str().expect("taskId").to_owned()
}

#[tokio::test(start_paused = true)]
async fn a_client_that_did_not_declare_tasks_never_gets_one() {
    let stub = Arc::new(StubAdvisor::new());
    stub.stall_full_analysis(Duration::from_secs(5));
    let mut basic = Wire::basic(server(&stub));
    let result = basic.tool("get_taste_profile", full()).await;
    assert_eq!(result["resultType"], "complete", "{result}");
    assert!(result["structuredContent"]["likes"].is_array(), "{result}");
    assert!(result.get("taskId").is_none());

    // A client that renders views but does not poll gets no task either.
    let mut with_ui = ui_client(server(&stub));
    let result = with_ui.tool("get_taste_profile", full()).await;
    assert_eq!(result["resultType"], "complete", "{result}");

    // Declaring tasks does not turn a quick analysis into one.
    let mut with_tasks = tasks_client(server(&stub));
    let quick = with_tasks
        .tool("get_taste_profile", json!({ "depth": "quick" }))
        .await;
    assert_eq!(quick["resultType"], "complete", "{quick}");
    let other = with_tasks.tool("get_profile", json!({})).await;
    assert_eq!(other["resultType"], "complete", "{other}");

    // The task methods are refused to a client that did not declare them.
    let refused = basic.error("tasks/get", json!({ "taskId": "abc" })).await;
    assert_eq!(refused["code"], -32021, "{refused}");
}

#[tokio::test(start_paused = true)]
async fn a_full_analysis_runs_as_a_task_for_a_client_that_polls() {
    let stub = Arc::new(StubAdvisor::new());
    stub.stall_full_analysis(Duration::from_secs(30));
    let mut wire = tasks_client(server(&stub));

    let created = wire.tool("get_taste_profile", full()).await;
    assert_eq!(created["resultType"], "task", "{created}");
    assert_eq!(created["status"], "working");
    let id = created["taskId"].as_str().expect("taskId").to_owned();
    // 192 bits from the system's random source, as hex.
    assert_eq!(id.len(), 48, "{id}");
    assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(created["ttlMs"].as_u64().is_some(), "{created}");
    assert!(created["pollIntervalMs"].as_u64().is_some(), "{created}");
    assert!(created.get("content").is_none() && created.get("structuredContent").is_none());

    // Working, with the progress of the analysis as the status message.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let working = wire.result("tasks/get", json!({ "taskId": id })).await;
    assert_eq!(working["resultType"], "complete", "{working}");
    assert_eq!(working["status"], "working");
    assert_eq!(working["statusMessage"], "Loading library (1 of 3)");
    assert!(working.get("result").is_none(), "{working}");

    // Asking again while it runs joins the running analysis.
    assert_eq!(start_task(&mut wire).await, id);
    assert_eq!(full_calls(&stub), 1);

    tokio::time::sleep(Duration::from_secs(31)).await;
    let done = wire.result("tasks/get", json!({ "taskId": id })).await;
    assert_eq!(done["status"], "completed", "{done}");
    let result = &done["result"];
    assert_eq!(
        result["resultType"], "complete",
        "the embedded result says so itself"
    );
    assert_ne!(result["isError"], true);
    assert!(text(result).starts_with("Taste profile as of"), "{result}");
    assert!(result["structuredContent"]["likes"].is_array());
    assert!(result["structuredContent"].get("partial").is_none());

    // Once it finished, asking again is a new analysis.
    assert_ne!(start_task(&mut wire).await, id);
    assert_eq!(full_calls(&stub), 2);
}

#[tokio::test(start_paused = true)]
async fn cancelling_a_task_stops_the_work() {
    let stub = Arc::new(StubAdvisor::new());
    stub.stall_full_analysis(Duration::from_secs(600));
    let mut wire = tasks_client(server(&stub));
    let id = start_task(&mut wire).await;
    tokio::time::sleep(Duration::from_secs(1)).await;

    let cancelled = wire.result("tasks/cancel", json!({ "taskId": id })).await;
    assert_eq!(cancelled["resultType"], "complete", "{cancelled}");
    let after = wire.result("tasks/get", json!({ "taskId": id })).await;
    assert_eq!(after["status"], "cancelled", "{after}");
    assert!(after.get("result").is_none(), "{after}");
    // Cancelling again changes nothing: a terminal task stays terminal.
    wire.result("tasks/cancel", json!({ "taskId": id })).await;
    let again = wire.result("tasks/get", json!({ "taskId": id })).await;
    assert_eq!(again["status"], "cancelled", "{again}");

    // The analysis was dropped, not left to finish in the background.
    tokio::time::sleep(Duration::from_secs(700)).await;
    assert_eq!(stub.answered(), 0);
    assert_eq!(full_calls(&stub), 1);
}

#[tokio::test(start_paused = true)]
async fn a_tool_error_completes_the_task_and_a_crash_fails_it() {
    let stub = Arc::new(StubAdvisor::new());
    let mut wire = tasks_client(server(&stub));

    // A domain error is a tool result with `isError`: the request worked,
    // the tool says no. So the task completed.
    stub.fail_with(|| Error::PrivateProfile);
    let id = start_task(&mut wire).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let done = wire.result("tasks/get", json!({ "taskId": id })).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["result"]["isError"], true);
    assert_eq!(done["result"]["resultType"], "complete");
    assert!(text(&done["result"]).contains("Privacy Settings"), "{done}");

    // Only a failure of the server itself fails the task.
    stub.fail_with(|| panic!("the analysis crashed"));
    let id = start_task(&mut wire).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let failed = wire.result("tasks/get", json!({ "taskId": id })).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(failed["error"]["code"], -32603);
    let message = failed["error"]["message"].as_str().unwrap_or_default();
    assert!(
        !message.contains("crashed"),
        "internals stay in the log: {message}"
    );
    // And the server goes on serving.
    stub.succeed();
    let profile = wire.tool("get_profile", json!({})).await;
    assert_eq!(profile["resultType"], "complete");
}

#[tokio::test(start_paused = true)]
async fn a_task_belongs_to_its_user() {
    let stub = Arc::new(StubAdvisor::new());
    stub.stall_full_analysis(Duration::from_secs(60));
    let owner_server = server(&stub);
    let other_server = owner_server.with_identity(Identity::single_user(testing::other_user()));
    let nobody_server = owner_server.with_identity(Identity::authenticated_only());
    let mut owner = tasks_client(owner_server);
    let mut other = tasks_client(other_server);
    let mut nobody = tasks_client(nobody_server);
    let id = start_task(&mut owner).await;

    // To anyone else the id does not exist: the answer is the one an id
    // that never existed gets, to the byte.
    let unknown = owner
        .error("tasks/get", json!({ "taskId": "0".repeat(48) }))
        .await;
    assert_eq!(unknown["code"], -32602, "{unknown}");
    assert!(
        !unknown.to_string().contains(&"0".repeat(48)),
        "the id is not echoed"
    );
    for peer in [&mut other, &mut nobody] {
        assert_eq!(
            peer.error("tasks/get", json!({ "taskId": id })).await,
            unknown
        );
        assert_eq!(
            peer.error("tasks/cancel", json!({ "taskId": id })).await,
            unknown
        );
        assert_eq!(
            peer.error(
                "tasks/update",
                json!({ "taskId": id, "inputResponses": {} })
            )
            .await["code"],
            unknown["code"]
        );
    }
    assert_eq!(
        owner
            .error("tasks/cancel", json!({ "taskId": "0".repeat(48) }))
            .await,
        unknown
    );
    // The other user's attempt to cancel did nothing.
    let still = owner.result("tasks/get", json!({ "taskId": id })).await;
    assert_eq!(still["status"], "working", "{still}");

    // The other user's own analysis is their own task.
    let theirs = start_task(&mut other).await;
    assert_ne!(theirs, id);
    assert_eq!(
        owner.error("tasks/get", json!({ "taskId": theirs })).await,
        unknown
    );
}

#[tokio::test(start_paused = true)]
async fn tasks_are_bounded_and_expire() {
    let stub = Arc::new(StubAdvisor::new());
    stub.stall_full_analysis(Duration::from_secs(30));
    let limits = TaskLimits {
        total: 1,
        ttl: Duration::from_secs(120),
        ..TaskLimits::default()
    };
    let owner_server = server(&stub).with_task_limits(limits);
    let mut other =
        tasks_client(owner_server.with_identity(Identity::single_user(testing::other_user())));
    let mut owner = tasks_client(owner_server);
    let id = start_task(&mut owner).await;

    // The server runs as many analyses as it allows: the next user gets a
    // plain error result to act on, not a task and not a protocol error.
    let refused = other.tool("get_taste_profile", full()).await;
    assert_eq!(refused["resultType"], "complete", "{refused}");
    assert_eq!(refused["isError"], true);
    assert!(text(&refused).contains("depth \"quick\""), "{refused}");
    assert!(refused.get("taskId").is_none());
    assert_eq!(full_calls(&stub), 1);
    // The quick analysis still works for them.
    let quick = other
        .tool("get_taste_profile", json!({ "depth": "quick" }))
        .await;
    assert_ne!(quick["isError"], true, "{quick}");

    // Finished, the result stays readable until the task expires.
    tokio::time::sleep(Duration::from_secs(40)).await;
    let done = owner.result("tasks/get", json!({ "taskId": id })).await;
    assert_eq!(done["status"], "completed", "{done}");
    // A finished task no longer counts against the limit.
    let theirs = start_task(&mut other).await;

    // After the lifetime it is gone, result and all, and reads like an id
    // that never existed. A restart loses tasks the same way.
    tokio::time::sleep(Duration::from_secs(130)).await;
    let unknown = owner
        .error("tasks/get", json!({ "taskId": "f".repeat(48) }))
        .await;
    assert_eq!(
        owner.error("tasks/get", json!({ "taskId": id })).await,
        unknown
    );
    assert_eq!(
        other.error("tasks/get", json!({ "taskId": theirs })).await,
        unknown
    );
    assert!(
        unknown["message"]
            .as_str()
            .is_some_and(|m| m.contains("call the tool again")),
        "{unknown}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_task_that_runs_out_of_time_settles_for_the_quick_profile() {
    let stub = Arc::new(StubAdvisor::new());
    stub.stall_full_analysis(Duration::from_secs(3_600));
    let budget = AnalysisBudget {
        task: Duration::from_secs(60),
        ..AnalysisBudget::default()
    };
    let mut wire = tasks_client(server(&stub).with_analysis_budget(budget));
    let id = start_task(&mut wire).await;
    tokio::time::sleep(Duration::from_secs(70)).await;
    let done = wire.result("tasks/get", json!({ "taskId": id })).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        done["result"]["structuredContent"]["partial"]["reason"],
        "time_budget"
    );
    assert!(
        text(&done["result"]).starts_with("Partial result."),
        "{done}"
    );
}

// ---------------------------------------------------------------------------
// The fallback: inline, under a time budget
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn without_tasks_a_full_analysis_is_bounded_by_a_time_budget() {
    let stub = Arc::new(StubAdvisor::new());
    let mut wire = Wire::basic(server(&stub));
    let budget = AnalysisBudget::default();
    assert_eq!(budget.inline, Duration::from_secs(45));

    // Fast enough: the full profile, nothing partial about it.
    stub.stall_full_analysis(Duration::from_secs(40));
    let result = wire.tool("get_taste_profile", full()).await;
    assert_ne!(result["isError"], true, "{result}");
    assert!(
        result["structuredContent"].get("partial").is_none(),
        "{result}"
    );
    assert!(!text(&result).contains("Partial result"));

    // Too slow: the quick profile, saying clearly that it is not what was
    // asked for, in the text and as a flag.
    stub.stall_full_analysis(Duration::from_secs(3_600));
    let started = tokio::time::Instant::now();
    let result = wire.tool("get_taste_profile", full()).await;
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "{:?}",
        started.elapsed()
    );
    assert_ne!(result["isError"], true, "{result}");
    let partial = &result["structuredContent"]["partial"];
    assert_eq!(partial["reason"], "time_budget", "{result}");
    let message = partial["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("45 seconds") && message.contains("call again"),
        "{message}"
    );
    assert!(
        text(&result).starts_with(&format!("Partial result. {message}\n\nTaste profile as of")),
        "{}",
        text(&result)
    );
    // The profile itself is all there, with how much of the library it covers.
    assert_eq!(result["structuredContent"]["coverage"]["complete"], false);
    assert!(result["structuredContent"]["likes"].is_array());
    let calls: Vec<StubCall> = stub.calls().into_iter().map(|(_, call)| call).collect();
    assert_eq!(
        calls[calls.len() - 2..],
        [
            StubCall::TasteProfile(AnalysisDepth::Full),
            StubCall::TasteProfile(AnalysisDepth::Quick)
        ]
    );

    // On a small library the quick profile already is the whole picture:
    // nothing is partial, so nothing says so.
    let mut complete = fixtures::taste_profile();
    complete.coverage.complete = true;
    complete.coverage.sampled = None;
    stub.set_taste_profile(complete);
    let result = wire.tool("get_taste_profile", full()).await;
    assert!(
        result["structuredContent"].get("partial").is_none(),
        "{result}"
    );

    // When even the quick analysis hangs, the call ends as an error result.
    stub.stall_for(Duration::from_secs(3_600));
    let started = tokio::time::Instant::now();
    let result = wire.tool("get_taste_profile", full()).await;
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(result["isError"], true, "{result}");
    assert!(
        text(&result).contains("did not finish within 55 seconds"),
        "{result}"
    );
}
