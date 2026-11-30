//! The binary itself: help, configuration errors, and what it prints where.
//!
//! What the binary does around serving, and that it keeps stdout and its
//! secrets to itself while doing it. Serving itself is covered by the
//! protocol, HTTP and end-to-end tests.

use std::io::Write;
use std::process::{Command, Output, Stdio};

const USER: &str = "76561197960287930";
const STEAM_KEY: &str = "0123456789ABCDEF0123456789ABCDEF";
const TOKEN: &str = "cli-test-token-0123456789abcdef0123456789abcdef";
const PUBLIC_URL: &str = "https://steam.example.com";

type Args = &'static [&'static str];
type Env = &'static [(&'static str, &'static str)];

/// Runs the binary with exactly the given environment, and a data
/// directory of its own that is removed afterwards: a shared one would
/// carry a database from one run, or one branch, into the next.
fn run(args: &[&str], env: &[(&str, &str)]) -> Output {
    let data_dir = tempfile::tempdir().expect("a temporary directory");
    Command::new(env!("CARGO_BIN_EXE_mcp-server-steam"))
        .args(args)
        .env_clear()
        .envs(env.iter().copied())
        // A data directory must be derivable without HOME.
        .env("STEAM_MCP_DATA_DIR", data_dir.path())
        .stdin(Stdio::null())
        .output()
        .expect("the binary runs")
}

/// Like [`run`], with `input` on stdin, which is then closed.
fn run_with_input(args: &[&str], env: &[(&str, &str)], input: &str) -> Output {
    let data_dir = tempfile::tempdir().expect("a temporary directory");
    let mut child = Command::new(env!("CARGO_BIN_EXE_mcp-server-steam"))
        .args(args)
        .env_clear()
        .envs(env.iter().copied())
        .env("STEAM_MCP_DATA_DIR", data_dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the binary runs");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("the binary reads its input");
    child.wait_with_output().expect("the binary ends")
}

/// What a client of an older MCP revision sends first.
const INITIALIZE: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","#,
    r#""capabilities":{},"clientInfo":{"name":"older-client","version":"1.0"}}}"#,
    "\n"
);

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn help_is_the_documentation() {
    let output = run(&["--help"], &[]);
    assert!(output.status.success());
    let help = stdout(&output);
    for needle in [
        "Usage: mcp-server-steam",
        "stdio",
        "http",
        "--steam-id",
        "[env: STEAM_ID",
        "[env: STEAM_COUNTRY",
        "[env: STEAM_LANGUAGE",
        "[env: STEAM_MCP_DATA_DIR",
        "[env: LOG_LEVEL",
        "--strict-protocol",
        "[env: MCP_STRICT_PROTOCOL",
        "unless --strict-protocol is given",
        "STEAM_API_KEY",
        "ITAD_API_KEY",
        "MCP_AUTH_TOKENS",
    ] {
        assert!(help.contains(needle), "--help lacks `{needle}`:\n{help}");
    }

    let output = run(&["http", "--help"], &[]);
    assert!(output.status.success());
    let help = stdout(&output);
    for needle in [
        "--listen",
        "127.0.0.1:8080",
        "--public-url",
        "--auth",
        "none",
        "token",
        "--allowed-origin",
        "--i-understand-no-auth",
        "MCP_AUTH_TOKENS",
        "/mcp",
        "/healthz",
        "oauth",
        "--allowed-steam-id",
        "[env: STEAM_ALLOWED_IDS",
        "--oauth-public",
        "[env: MCP_OAUTH_PUBLIC",
        "--client-ip-header",
        "[env: MCP_CLIENT_IP_HEADER",
        "--client-ip-hops",
        "[env: MCP_CLIENT_IP_HOPS",
        "all callers share one budget",
        "--max-connections",
        "reverse proxy that terminates TLS",
    ] {
        assert!(
            help.contains(needle),
            "http --help lacks `{needle}`:\n{help}"
        );
    }

    // The build for the interoperability suite adds what it is; see
    // `interop_gate.rs`.
    let version = run(&["--version"], &[]);
    assert_eq!(
        stdout(&version).trim(),
        format!("mcp-server-steam {}", mcp_server_steam::config::VERSION)
    );
}

#[test]
fn configuration_errors_are_precise() {
    let cases: [(Args, Env, &str); 21] = [
        // The allow-list is never a name that can pass to another account.
        (
            &["http", "--auth", "oauth", "--public-url", PUBLIC_URL],
            &[
                ("STEAM_API_KEY", STEAM_KEY),
                ("STEAM_ID", "gabelogannewell"),
            ],
            "STEAM_ID `gabelogannewell` has to be a 17-digit steamid64, not a profile name",
        ),
        (
            &["http", "--client-ip-hops", "2"],
            &[("STEAM_ID", USER)],
            "--client-ip-hops only has an effect with --client-ip-header",
        ),
        (&[], &[], "STEAM_ID is not set"),
        (&[], &[("STEAM_ID", "12345")], "17-digit steamid64"),
        (
            &[],
            &[("STEAM_ID", USER), ("STEAM_COUNTRY", "Germany")],
            "STEAM_COUNTRY `Germany` is not a two-letter",
        ),
        (
            &["http", "--listen", "0.0.0.0:8080"],
            &[("STEAM_ID", USER)],
            "--i-understand-no-auth",
        ),
        (
            &["http", "--auth", "token"],
            &[("STEAM_ID", USER)],
            "--auth token needs MCP_AUTH_TOKENS",
        ),
        (
            &["http", "--auth", "token"],
            &[("STEAM_ID", USER), ("MCP_AUTH_TOKENS", "hunter2")],
            "shorter than 32 characters",
        ),
        (
            &["http"],
            &[("STEAM_ID", USER), ("MCP_AUTH_TOKENS", TOKEN)],
            "MCP_AUTH_TOKENS is set but --auth is `none`",
        ),
        (
            &["http", "--auth", "saml"],
            &[("STEAM_ID", USER)],
            "invalid value 'saml'",
        ),
        // A public URL means outside traffic arrives, whatever the listen
        // address says.
        (
            &["http", "--public-url", "https://steam.example.com"],
            &[("STEAM_ID", USER)],
            "refusing to serve without authentication behind --public-url",
        ),
        (
            &["http", "--auth", "oauth"],
            &[("STEAM_ID", USER), ("STEAM_API_KEY", STEAM_KEY)],
            "--auth oauth needs --public-url",
        ),
        (
            &["http", "--auth", "oauth"],
            &[
                ("STEAM_ID", USER),
                ("STEAM_API_KEY", STEAM_KEY),
                ("MCP_PUBLIC_URL", "http://steam.example.com"),
            ],
            "must use https for --auth oauth",
        ),
        (
            &["http", "--auth", "oauth"],
            &[
                ("STEAM_ID", USER),
                ("STEAM_API_KEY", STEAM_KEY),
                ("MCP_PUBLIC_URL", "https://example.com/steam"),
            ],
            "no path",
        ),
        (
            &["http", "--auth", "oauth", "--public-url", PUBLIC_URL],
            &[("STEAM_ID", USER)],
            "--auth oauth needs STEAM_API_KEY",
        ),
        // Neither an allow-list nor the public flag: no default.
        (
            &["http", "--auth", "oauth", "--public-url", PUBLIC_URL],
            &[("STEAM_API_KEY", STEAM_KEY)],
            "--auth oauth needs to know who may sign in",
        ),
        // Both: a contradiction, not a union.
        (
            &["http", "--auth", "oauth", "--public-url", PUBLIC_URL],
            &[
                ("STEAM_API_KEY", STEAM_KEY),
                ("STEAM_ALLOWED_IDS", USER),
                ("MCP_OAUTH_PUBLIC", "1"),
            ],
            "--oauth-public opens sign-in to every Steam account, but STEAM_ALLOWED_IDS",
        ),
        (
            &[
                "http",
                "--auth",
                "oauth",
                "--public-url",
                PUBLIC_URL,
                "--oauth-public",
            ],
            &[("STEAM_API_KEY", STEAM_KEY), ("STEAM_ID", USER)],
            "but STEAM_ID",
        ),
        (
            &["http", "--auth", "oauth", "--public-url", PUBLIC_URL],
            &[("STEAM_API_KEY", STEAM_KEY), ("STEAM_ALLOWED_IDS", "gabe")],
            "--allowed-steam-id",
        ),
        // An allow-list nobody enforces is refused instead of ignored.
        (
            &["http"],
            &[("STEAM_ID", USER), ("STEAM_ALLOWED_IDS", USER)],
            "only has an effect with --auth oauth",
        ),
        (
            &["http", "--public-url", "steam.example.com/mcp"],
            &[("STEAM_ID", USER)],
            "--public-url",
        ),
    ];
    for (args, env, expected) in cases {
        let output = run(args, env);
        assert_eq!(output.status.code(), Some(2), "{args:?} {env:?}");
        let message = stderr(&output);
        assert!(
            message.contains(expected),
            "{args:?}: expected `{expected}` in:\n{message}"
        );
        assert!(stdout(&output).is_empty(), "stdout stays clean: {args:?}");
        assert!(
            !message.contains("hunter2"),
            "secrets are not echoed:\n{message}"
        );
        assert!(
            !message.contains(TOKEN),
            "secrets are not echoed:\n{message}"
        );
        assert!(
            !message.contains(STEAM_KEY),
            "secrets are not echoed:\n{message}"
        );
    }
}

#[test]
fn a_valid_stdio_configuration_serves_until_the_client_leaves() {
    let modes: [(Args, Env); 2] = [
        (&[], &[]),
        (&["stdio", "--strict-protocol"], &[("LOG_LEVEL", "debug")]),
    ];
    for (args, extra) in modes {
        let mut env = vec![("STEAM_ID", USER), ("STEAM_API_KEY", STEAM_KEY)];
        env.extend_from_slice(extra);
        // stdin is closed, so the client "leaves" at once: a clean exit.
        let output = run(args, &env);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(
            stdout(&output).is_empty(),
            "stdout belongs to the protocol: {args:?}"
        );
        let message = stderr(&output);
        assert!(
            !message.contains(STEAM_KEY),
            "secrets are not echoed:\n{message}"
        );
    }
}

#[test]
fn a_client_that_starts_with_initialize_is_served_by_default() {
    let base = [("STEAM_ID", USER), ("STEAM_API_KEY", STEAM_KEY)];
    // Also with the variable that used to switch this on: it is not read
    // any more, and setting it must not stop the server.
    let with_former_switch = [
        ("STEAM_ID", USER),
        ("STEAM_API_KEY", STEAM_KEY),
        ("MCP_LEGACY_PROTOCOL", "1"),
    ];
    for env in [base.as_slice(), with_former_switch.as_slice()] {
        let output = run_with_input(&[], env, INITIALIZE);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let answer: serde_json::Value =
            serde_json::from_str(stdout(&output).trim()).expect("one JSON-RPC answer");
        assert_eq!(answer["id"], 1, "{answer}");
        assert_eq!(
            answer["result"]["protocolVersion"], "2025-06-18",
            "{answer}"
        );
        assert_eq!(
            answer["result"]["serverInfo"]["name"], "mcp-server-steam",
            "{answer}"
        );
    }
}

#[test]
fn a_strict_server_says_why_it_refuses_an_older_client() {
    let cases: [(Args, Env); 2] = [
        (&["--strict-protocol"], &[]),
        (&[], &[("MCP_STRICT_PROTOCOL", "1")]),
    ];
    for (args, extra) in cases {
        let mut env = vec![("STEAM_ID", USER), ("STEAM_API_KEY", STEAM_KEY)];
        env.extend_from_slice(extra);
        let output = run_with_input(args, &env, INITIALIZE);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let answer: serde_json::Value =
            serde_json::from_str(stdout(&output).trim()).expect("one JSON-RPC answer");
        assert_eq!(answer["error"]["code"], -32022, "{answer}");
        let message = stderr(&output);
        for needle in [
            "--strict-protocol (MCP_STRICT_PROTOCOL)",
            "MCP 2026-07-28 only",
            "Remove that option to accept older revisions",
        ] {
            assert!(
                message.contains(needle),
                "expected `{needle}` in:\n{message}"
            );
        }
    }
}

/// A request of revision 2026-07-28, as one line.
fn modern_request(method: &str, params: serde_json::Value) -> String {
    let mut params = params;
    params["_meta"] = serde_json::json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": { "name": "cli-test", "version": "0.0.1" },
        "io.modelcontextprotocol/clientCapabilities": {}
    });
    let request =
        serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    format!("{request}\n")
}

#[test]
fn a_tool_prefix_is_checked_at_start_and_applied() {
    let long = "x".repeat(33);
    let refused = [
        (
            "my steam.",
            "TOOL_PREFIX `my steam.` is not usable: only ASCII letters, digits, `_` and `-` are \
             allowed",
        ),
        (
            long.as_str(),
            "is not usable: it has 33 characters and at most 32 are allowed",
        ),
    ];
    for (prefix, expected) in refused {
        for output in [
            run(&[], &[("STEAM_ID", USER), ("TOOL_PREFIX", prefix)]),
            run(&["--tool-prefix", prefix], &[("STEAM_ID", USER)]),
        ] {
            assert_eq!(output.status.code(), Some(2), "{prefix}");
            let message = stderr(&output);
            assert!(
                message.contains(expected),
                "expected `{expected}` in:\n{message}"
            );
            assert!(message.contains("such as `steam_`"), "{message}");
            assert!(stdout(&output).is_empty(), "stdout stays clean");
        }
    }

    let env = [
        ("STEAM_ID", USER),
        ("STEAM_API_KEY", STEAM_KEY),
        ("TOOL_PREFIX", "steam_"),
    ];
    let output = run_with_input(
        &[],
        &env,
        &modern_request("tools/list", serde_json::json!({})),
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let answer: serde_json::Value =
        serde_json::from_str(stdout(&output).trim()).expect("one JSON-RPC answer");
    let names: Vec<&str> = answer["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(names.len(), 15, "{answer}");
    assert!(
        names.iter().all(|name| name.starts_with("steam_")),
        "{names:?}"
    );
    assert!(names.contains(&"steam_save_memory"), "{names:?}");

    // The name without the prefix is not a tool of this server.
    let call = modern_request(
        "tools/call",
        serde_json::json!({ "name": "save_memory", "arguments": { "text": "no horror" } }),
    );
    let output = run_with_input(&[], &env, &call);
    let answer: serde_json::Value =
        serde_json::from_str(stdout(&output).trim()).expect("one JSON-RPC answer");
    assert_eq!(answer["error"]["code"], -32602, "{answer}");
    assert_eq!(
        answer["error"]["message"],
        "unknown tool \"save_memory\"; tools/list has the names"
    );
    let call = modern_request(
        "tools/call",
        serde_json::json!({ "name": "steam_save_memory", "arguments": { "text": "no horror" } }),
    );
    let output = run_with_input(&[], &env, &call);
    let answer: serde_json::Value =
        serde_json::from_str(stdout(&output).trim()).expect("one JSON-RPC answer");
    assert_ne!(answer["result"]["isError"], true, "{answer}");
    assert_eq!(
        answer["result"]["structuredContent"]["memory"]["text"], "no horror",
        "{answer}"
    );
}
