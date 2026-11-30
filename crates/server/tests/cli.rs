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
    let cases: [(Args, Env, &str); 30] = [
        // An allow-list means the oauth mode. Saying so comes before
        // asking for STEAM_ID, which that mode does not need.
        (
            &["http", "--public-url", PUBLIC_URL],
            &[("STEAM_API_KEY", STEAM_KEY), ("STEAM_ALLOWED_IDS", USER)],
            "STEAM_ALLOWED_IDS (--allowed-steam-id) only has an effect with --auth oauth, but \
             --auth is `none`. Pass --auth oauth (or MCP_AUTH=oauth)",
        ),
        (
            &["http"],
            &[("MCP_OAUTH_PUBLIC", "1")],
            "--oauth-public (MCP_OAUTH_PUBLIC) only has an effect with --auth oauth",
        ),
        // A name cannot be looked up without the key, and the way out is
        // named.
        (
            &[],
            &[("STEAM_ID", "gabelogannewell")],
            "STEAM_ID `gabelogannewell` is a vanity name, and looking it up needs the Steam Web \
             API. Set STEAM_API_KEY",
        ),
        (
            &[],
            &[("STEAM_ID", "steamcommunity.com/id/gabelogannewell")],
            "or set STEAM_ID to the 17-digit steamid64",
        ),
        (
            &[],
            &[("STEAM_ID", "STEAM_0:7:11101")],
            "STEAM_ID `STEAM_0:7:11101` is not usable: an id in this form is STEAM_0:0:11101 or \
             [U:1:22202]",
        ),
        (
            &[],
            &[("STEAM_ID", USER), ("STEAM_COUNTRY", "UK")],
            "STEAM_COUNTRY `UK` is not an ISO 3166-1 country code; did you mean GB?",
        ),
        (
            &[],
            &[("STEAM_ID", USER), ("STEAM_LANGUAGE", "en")],
            "did you mean english?",
        ),
        (
            &["http", "--listen", "localhost"],
            &[("STEAM_ID", USER)],
            "use an IP address and a port, such as 127.0.0.1:8080",
        ),
        (
            &["http", "--auth", "oauth", "--public-url", PUBLIC_URL],
            &[
                ("STEAM_API_KEY", STEAM_KEY),
                ("STEAM_ALLOWED_IDS", "76561197960287930, gabe"),
            ],
            "invalid value ' gabe' for '--allowed-steam-id <STEAMID64>': not a valid 17-digit \
             steamid64",
        ),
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

// ---------------------------------------------------------------------------
// What people type
// ---------------------------------------------------------------------------

/// What the server says when its client is gone before it asked anything.
const NOTHING_TO_SERVE: &str = "stdin was closed before a request arrived";

#[test]
fn every_spelling_of_an_account_starts_the_server() {
    for steam_id in [
        USER,
        "STEAM_0:0:11101",
        "[U:1:22202]",
        "steamcommunity.com/profiles/76561197960287930",
        "https://steamcommunity.com/profiles/76561197960287930/",
    ] {
        // No key: every one of these is a number, which needs no lookup.
        let output = run(&[], &[("STEAM_ID", steam_id)]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{steam_id}: {}",
            stderr(&output)
        );
        assert!(stdout(&output).is_empty(), "{steam_id}");
    }
}

#[test]
fn log_levels_are_forgiving() {
    let base = [("STEAM_ID", USER), ("STEAM_API_KEY", STEAM_KEY)];
    let with_level = |level: &'static str| {
        let mut env = base.to_vec();
        env.push(("LOG_LEVEL", level));
        run(&[], &env)
    };
    // `warning` is `warn`: the server starts, and says nothing at `info`.
    for level in ["warning", "WARNING", "warn"] {
        let output = with_level(level);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{level}: {}",
            stderr(&output)
        );
        let log = stderr(&output);
        assert!(
            !log.contains("INFO") && !log.contains("LOG_LEVEL"),
            "{level}: warnings only, and none about the level:\n{log}"
        );
    }
    // A level that is none: the server starts at `info` and says so, once.
    for output in [
        with_level("verbose"),
        run(&["--log-level", "verbose"], &base),
    ] {
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let log = stderr(&output);
        let said: Vec<&str> = log
            .lines()
            .filter(|line| line.contains("LOG_LEVEL `verbose` is not a log level"))
            .collect();
        assert_eq!(said.len(), 1, "{log}");
        assert!(said[0].contains("WARN"), "{}", said[0]);
        assert!(said[0].contains("logging at `info`"), "{}", said[0]);
        assert!(
            log.contains("INFO") && log.contains(NOTHING_TO_SERVE),
            "the level is info:\n{log}"
        );
        assert!(stdout(&output).is_empty(), "stdout belongs to the protocol");
    }
}

#[test]
fn stdio_says_that_it_ignores_the_settings_of_http() {
    // A container that was meant to serve HTTP and lacks the `http`
    // argument: no client on stdin, so the process ends at once, with exit
    // status 0. The log has to say what happened.
    let cases: [(Env, &str); 3] = [
        (
            &[("MCP_AUTH", "none"), ("MCP_LISTEN", "0.0.0.0:8080")],
            "set but ignored: MCP_LISTEN, MCP_AUTH. ",
        ),
        (
            &[("MCP_AUTH", "token"), ("MCP_AUTH_TOKENS", TOKEN)],
            "set but ignored: MCP_AUTH, MCP_AUTH_TOKENS. ",
        ),
        (
            &[
                ("MCP_PUBLIC_URL", PUBLIC_URL),
                ("STEAM_ALLOWED_IDS", "76561197960287930, 76561197960287931"),
            ],
            "set but ignored: MCP_PUBLIC_URL, STEAM_ALLOWED_IDS. ",
        ),
    ];
    for (extra, expected) in cases {
        let mut env = vec![("STEAM_ID", USER), ("STEAM_API_KEY", STEAM_KEY)];
        env.extend_from_slice(extra);
        for args in [[].as_slice(), &["stdio"]] {
            let output = run(args, &env);
            assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
            assert!(stdout(&output).is_empty(), "stdout belongs to the protocol");
            let log = stderr(&output);
            let warnings: Vec<&str> = log
                .lines()
                .filter(|line| line.contains("set but ignored"))
                .collect();
            assert_eq!(warnings.len(), 1, "one line:\n{log}");
            let warning = warnings[0];
            assert!(warning.contains("WARN"), "{warning}");
            assert!(warning.contains(expected), "{warning}");
            assert!(
                warning.contains("only apply to `mcp-server-steam http`")
                    && warning.contains("add the `http` argument"),
                "{warning}"
            );
            assert!(!log.contains(TOKEN), "secrets are not echoed:\n{log}");
            // And why the process ends, after the warning.
            let ended = log.find(NOTHING_TO_SERVE).expect("why it ends");
            assert!(
                log.find("set but ignored").expect("warned") < ended,
                "{log}"
            );
        }
    }
    // Nothing of the kind when nothing of the kind is set.
    let plain = run(&[], &[("STEAM_ID", USER), ("STEAM_API_KEY", STEAM_KEY)]);
    assert!(!stderr(&plain).contains("ignored"), "{}", stderr(&plain));
}

/// The server on HTTP, as a process of its own.
struct HttpProcess {
    child: std::process::Child,
    lines: std::sync::mpsc::Receiver<String>,
    /// What it logged until it was ready.
    startup: String,
    /// Where it listens.
    address: std::net::SocketAddr,
    _data_dir: tempfile::TempDir,
}

impl HttpProcess {
    /// Starts `mcp-server-steam http` and waits until it serves.
    fn start(args: &[&str], env: &[(&str, &str)]) -> Self {
        use std::io::BufRead;
        let data_dir = tempfile::tempdir().expect("a temporary directory");
        let mut child = Command::new(env!("CARGO_BIN_EXE_mcp-server-steam"))
            .arg("http")
            .args(args)
            .env_clear()
            .envs(env.iter().copied())
            .env("STEAM_MCP_DATA_DIR", data_dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the binary runs");
        let log = std::io::BufReader::new(child.stderr.take().expect("stderr is piped"));
        let (sender, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in log.lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut startup = String::new();
        let address = loop {
            let Ok(line) = lines.recv_timeout(std::time::Duration::from_secs(60)) else {
                let _ = child.kill();
                panic!("{args:?} did not start serving:\n{startup}");
            };
            startup.push_str(&line);
            startup.push('\n');
            if let Some((_, rest)) = line.split_once("MCP endpoint ready at http://") {
                let address = rest.split("/mcp").next().expect("an address");
                break address.parse().expect("a socket address");
            }
        };
        HttpProcess {
            child,
            lines,
            startup,
            address,
            _data_dir: data_dir,
        }
    }

    /// Sends one request to the server on this machine, under any `Host`,
    /// and returns the whole answer.
    fn get(&self, path: &str, host: &str, token: Option<&str>) -> String {
        use std::io::Read;
        let port = self.address.port();
        let mut stream =
            std::net::TcpStream::connect(("127.0.0.1", port)).expect("the server listens");
        let authorization = token
            .map(|token| format!("Authorization: Bearer {token}\r\n"))
            .unwrap_or_default();
        let method = if path == "/mcp" { "POST" } else { "GET" };
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\n{authorization}Content-Length: \
             0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).expect("sent");
        let mut answer = String::new();
        stream.read_to_string(&mut answer).expect("answered");
        answer
    }

    /// Stops the server and returns everything it logged.
    fn stop(mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let mut log = std::mem::take(&mut self.startup);
        for line in self.lines.iter() {
            log.push_str(&line);
            log.push('\n');
        }
        log
    }
}

impl Drop for HttpProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_server_for_other_machines_names_the_option_that_lets_them_in() {
    // Reachable from other machines, with tokens, and no --public-url.
    let env = [("STEAM_ID", USER), ("MCP_AUTH_TOKENS", TOKEN)];
    let server = HttpProcess::start(&["--listen", "0.0.0.0:0", "--auth", "token"], &env);
    let port = server.address.port();
    assert!(server.address.ip().is_unspecified());
    let advice = format!("Add --public-url http://<address>:{port}");
    assert!(
        server.startup.contains(&advice),
        "expected `{advice}` in:\n{}",
        server.startup
    );
    assert!(
        server
            .startup
            .contains("403 Forbidden: Host header is not allowed"),
        "{}",
        server.startup
    );

    // What the warning describes: this machine under another name.
    let by_name = server.get("/mcp", &format!("mybox.lan:{port}"), Some(TOKEN));
    assert!(by_name.starts_with("HTTP/1.1 403 "), "{by_name}");
    assert!(
        by_name.ends_with("Forbidden: Host header is not allowed"),
        "{by_name}"
    );
    let local = server.get("/mcp", &format!("localhost:{port}"), Some(TOKEN));
    assert!(!local.starts_with("HTTP/1.1 403 "), "{local}");
    // The root says what this is, to anybody, under any name.
    let root = server.get("/", &format!("mybox.lan:{port}"), None);
    assert!(root.starts_with("HTTP/1.1 200 "), "{root}");
    assert!(
        root.ends_with(&format!(
            "mcp-server-steam {}\nMCP is served at /mcp\n",
            env!("CARGO_PKG_VERSION")
        )),
        "{root}"
    );

    let log = server.stop();
    // A refused host name is not worth a warning for every request, and
    // with tokens there is no sign-in that a proxy could slow down.
    for absent in [
        "DNS rebinding",
        "mybox.lan",
        "sign-in",
        "client-ip-header",
        TOKEN,
    ] {
        assert!(!log.contains(absent), "`{absent}` in:\n{log}");
    }
}

#[test]
fn a_public_url_with_tokens_starts_without_advice_about_sign_ins() {
    let env = [("STEAM_ID", USER), ("MCP_AUTH_TOKENS", TOKEN)];
    let args = [
        "--listen",
        "localhost:0",
        "--auth",
        "token",
        "--public-url",
        "http://mybox.lan:18097",
    ];
    let server = HttpProcess::start(&args, &env);
    // `localhost` is an address to listen on like any other.
    assert!(server.address.ip().is_loopback(), "{}", server.address);
    // The public URL is the name that is accepted now.
    let by_name = server.get("/mcp", "mybox.lan:18097", Some(TOKEN));
    assert!(!by_name.starts_with("HTTP/1.1 403 "), "{by_name}");
    let other = server.get("/mcp", "otherbox.lan:18097", Some(TOKEN));
    assert!(other.starts_with("HTTP/1.1 403 "), "{other}");
    let log = server.stop();
    for absent in [
        "sign-in",
        "client-ip-header",
        "CLIENT-IP-HEADER",
        "no --public-url",
        "DNS rebinding",
    ] {
        assert!(!log.contains(absent), "`{absent}` in:\n{log}");
    }
}
