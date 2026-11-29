//! The binary itself: help, configuration errors, and what it prints where.
//!
//! These tests stop where the composition root begins: the real backend is
//! wired in at workspace integration, so the binary cannot serve yet. What
//! it does before that point (and that it keeps stdout and its secrets to
//! itself while doing it) is checked here.

use std::process::{Command, Output, Stdio};

const USER: &str = "76561197960287930";
const STEAM_KEY: &str = "0123456789ABCDEF0123456789ABCDEF";
const TOKEN: &str = "cli-test-token-0123456789abcdef0123456789abcdef";

type Args = &'static [&'static str];
type Env = &'static [(&'static str, &'static str)];

/// Runs the binary with exactly the given environment.
fn run(args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mcp-server-steam"))
        .args(args)
        .env_clear()
        .envs(env.iter().copied())
        // A data directory must be derivable without HOME.
        .env(
            "STEAM_MCP_DATA_DIR",
            std::env::temp_dir().join("mcp-server-steam-cli-test"),
        )
        .stdin(Stdio::null())
        .output()
        .expect("the binary runs")
}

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
        "--legacy-protocol",
        "[env: MCP_LEGACY_PROTOCOL",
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
    ] {
        assert!(
            help.contains(needle),
            "http --help lacks `{needle}`:\n{help}"
        );
    }
    assert!(
        !help.contains("oauth"),
        "modes that do not exist are not advertised"
    );

    let version = run(&["--version"], &[]);
    assert_eq!(
        stdout(&version).trim(),
        format!("mcp-server-steam {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn configuration_errors_are_precise() {
    let cases: [(Args, Env, &str); 9] = [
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
            &["http", "--auth", "oauth"],
            &[("STEAM_ID", USER)],
            "invalid value 'oauth'",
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
    }
}

#[test]
fn a_valid_configuration_reaches_the_composition_root() {
    let modes: [(Args, Env); 4] = [
        (&[], &[]),
        (&["stdio", "--legacy-protocol"], &[("LOG_LEVEL", "debug")]),
        (&["http"], &[("MCP_LEGACY_PROTOCOL", "1")]),
        (
            &["http", "--listen", "0.0.0.0:0", "--auth", "token"],
            &[("MCP_AUTH_TOKENS", TOKEN)],
        ),
    ];
    for (args, extra) in modes {
        let mut env = vec![("STEAM_ID", USER), ("STEAM_API_KEY", STEAM_KEY)];
        env.extend_from_slice(extra);
        let output = run(args, &env);
        // The configuration was accepted; only the backend is missing.
        assert_eq!(
            output.status.code(),
            Some(1),
            "{args:?}: {}",
            stderr(&output)
        );
        let message = stderr(&output);
        assert!(
            message.contains("bootstrap::build_services"),
            "{args:?}: the reason is explained:\n{message}"
        );
        assert!(
            stdout(&output).is_empty(),
            "stdout belongs to the protocol: {args:?}"
        );
        assert!(
            !message.contains(STEAM_KEY),
            "secrets are not echoed:\n{message}"
        );
        assert!(
            !message.contains(TOKEN),
            "secrets are not echoed:\n{message}"
        );
    }
}
