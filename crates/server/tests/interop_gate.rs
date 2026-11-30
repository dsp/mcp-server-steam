//! The gate around the upstream overrides of the interoperability build.
//!
//! `tests/interop` (the TypeScript suite) needs a binary that talks to
//! stand-ins for Steam. That ability is behind the `interop` Cargo feature
//! (`src/interop.rs`), and a release binary must not have it in any form:
//! pointing the server at another "Steam" would hand that host the API key
//! and let it vouch for sign-ins.
//!
//! These tests look at the binary Cargo built for this test run, so they
//! prove something about the feature set they are run with:
//!
//! - `cargo test -p mcp-server-steam --test interop_gate` (default
//!   features, what a release is built from) proves the overrides are not
//!   there: no trace of the variable names in the binary, and a value that
//!   the interop build refuses to start with is not even looked at.
//! - with `--all-features` (or `--features interop`) the same checks are
//!   turned around, which shows that they can tell the two builds apart.
//!
//! CI runs both: the `check` job with all features, the `interop` job with
//! the default ones.

use std::path::Path;
use std::process::{Command, Output, Stdio};

const BINARY: &str = env!("CARGO_BIN_EXE_mcp-server-steam");
const USER: &str = "76561197960287930";

/// What every override variable starts with (`interop::PREFIX`). Spelled
/// out here because the constant does not exist in a default build.
const PREFIX: &str = "STEAM_MCP_INTEROP_";

const VARIABLES: [&str; 4] = [
    "STEAM_MCP_INTEROP_STEAM_WEB_API_URL",
    "STEAM_MCP_INTEROP_STEAM_STORE_URL",
    "STEAM_MCP_INTEROP_ITAD_URL",
    "STEAM_MCP_INTEROP_STEAM_OPENID_URL",
];

/// A value the interop build refuses to start with: it is not on this
/// machine. Nothing is ever sent there.
const ELSEWHERE: &str = "https://steam.example.com";

fn binary_mentions(needle: &str) -> bool {
    let bytes = std::fs::read(BINARY).expect("the binary is readable");
    bytes
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

/// Runs the binary with exactly the given environment and a closed stdin,
/// so that a stdio server that starts also ends at once.
fn run(args: &[&str], env: &[(&str, &str)]) -> Output {
    let data_dir = tempfile::tempdir().expect("a temporary directory");
    Command::new(BINARY)
        .args(args)
        .env_clear()
        .envs(env.iter().copied())
        .env("STEAM_MCP_DATA_DIR", data_dir.path())
        .stdin(Stdio::null())
        .output()
        .expect("the binary runs")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(not(feature = "interop"))]
mod default_build {
    use super::*;

    #[test]
    fn the_binary_does_not_know_the_override_variables() {
        // The check can find such a string at all: the binary does carry
        // the names of the variables it reads.
        assert!(binary_mentions("STEAM_MCP_DATA_DIR"));
        assert!(
            !binary_mentions(PREFIX),
            "a binary built without the `interop` feature contains `{PREFIX}`"
        );
    }

    #[test]
    fn the_version_is_the_plain_version() {
        let output = run(&["--version"], &[]);
        assert_eq!(
            text(&output.stdout).trim(),
            format!("mcp-server-steam {}", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn override_variables_are_not_looked_at() {
        // The interop build stops with an error on each of these values
        // (see `interop_build` below). This build starts, serves its
        // (absent) client and leaves, without a word about them.
        for variable in VARIABLES {
            let output = run(&[], &[("STEAM_ID", USER), (variable, ELSEWHERE)]);
            let stderr = text(&output.stderr);
            assert!(output.status.success(), "{variable}: {stderr}");
            assert!(!stderr.contains(PREFIX), "{variable}: {stderr}");
            assert!(output.stdout.is_empty(), "{variable}");
        }
        let help =
            text(&run(&["--help"], &[]).stdout) + &text(&run(&["http", "--help"], &[]).stdout);
        assert!(!help.contains(PREFIX), "{help}");
    }
}

#[cfg(feature = "interop")]
mod interop_build {
    use super::*;

    #[test]
    fn the_binary_says_what_it_is() {
        assert!(binary_mentions(PREFIX));
        let output = run(&["--version"], &[]);
        let version = text(&output.stdout);
        assert!(
            version.starts_with(&format!("mcp-server-steam {}", env!("CARGO_PKG_VERSION"))),
            "{version}"
        );
        assert!(version.contains("interop test build"), "{version}");
        assert!(version.contains(PREFIX), "{version}");
    }

    #[test]
    fn it_only_accepts_stand_ins_on_this_machine() {
        for variable in VARIABLES {
            let output = run(&[], &[("STEAM_ID", USER), (variable, ELSEWHERE)]);
            let stderr = text(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{variable}: {stderr}");
            assert!(stderr.contains(variable), "{stderr}");
            assert!(stderr.contains("loopback"), "{stderr}");
            assert!(output.stdout.is_empty(), "{variable}");
        }
    }

    #[test]
    fn without_the_variables_it_is_the_ordinary_server() {
        let output = run(&[], &[("STEAM_ID", USER)]);
        let stderr = text(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        // No warning about redirected traffic: nothing is redirected.
        assert!(!stderr.contains(PREFIX), "{stderr}");
        assert!(!stderr.contains("interop test build"), "{stderr}");
    }
}

/// The source, whatever the feature set: the variables are read in one
/// module, that module and its one caller are compiled only with the
/// feature, and nothing turns the feature on by default.
#[test]
fn the_overrides_live_behind_the_feature() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let read = |path: &str| {
        std::fs::read_to_string(root.join(path)).unwrap_or_else(|error| panic!("{path}: {error}"))
    };

    let mut mentioning = Vec::new();
    let mut pending = vec![root.join("src")];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).expect("a source directory") {
            let path = entry.expect("a directory entry").path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let source = std::fs::read_to_string(&path).expect("a source file");
                if source.contains(PREFIX) || source.contains("interop::") {
                    let relative = path.strip_prefix(root).expect("under the crate");
                    mentioning.push(relative.to_string_lossy().replace('\\', "/"));
                }
            }
        }
    }
    mentioning.sort();
    assert_eq!(
        mentioning,
        ["src/app.rs", "src/config.rs", "src/interop.rs"],
        "the files that mention the overrides"
    );

    // The module exists only with the feature.
    assert!(
        read("src/lib.rs").contains("#[cfg(feature = \"interop\")]\npub mod interop;"),
        "`mod interop` is not gated"
    );
    // Its one caller as well, and the default path builds the real world.
    let app = read("src/app.rs");
    assert_eq!(app.matches("interop::").count(), 1, "one caller");
    let call = app.find("crate::interop::overrides").expect("the caller");
    let gate = app[..call]
        .rfind("#[cfg(feature = \"interop\")]")
        .expect("the caller is gated");
    assert!(
        !app[gate..call].contains(';'),
        "the gate is on the statement that reads the overrides"
    );
    assert!(app.contains(
        "#[cfg(not(feature = \"interop\"))]\n    let backend = bootstrap::build_services(&config).await?;"
    ));
    // `--version` carries the marker only with the feature.
    let config = read("src/config.rs");
    assert_eq!(config.matches(PREFIX).count(), 1, "the version marker");
    let marker = config.find(PREFIX).expect("the marker");
    assert!(
        config[..marker]
            .rfind("#[cfg(")
            .is_some_and(|at| config[at..].starts_with("#[cfg(feature = \"interop\")]")),
        "the version marker is gated"
    );

    // Off unless asked for: no default features, and no other feature or
    // dependency of the workspace pulls it in.
    let manifest = read("Cargo.toml");
    assert!(
        manifest.contains("\ninterop = [\"testing\"]\n"),
        "{manifest}"
    );
    assert!(!manifest.contains("\ndefault = "), "{manifest}");
    assert_eq!(
        manifest.matches("interop").count(),
        manifest
            .lines()
            .filter(|line| line.starts_with('#') || line.starts_with("interop = "))
            .map(|line| line.matches("interop").count())
            .sum::<usize>(),
        "`interop` is named outside its own definition and comments"
    );
    for other in ["../../Cargo.toml", "../../Dockerfile"] {
        assert!(!read(other).contains("interop"), "{other}");
    }
}
