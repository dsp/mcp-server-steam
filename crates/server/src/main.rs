//! `mcp-server-steam`: parse, validate, serve.

use clap::Parser;
use mcp_server_steam::app::init_logging;
use mcp_server_steam::config::process_env;
use mcp_server_steam::{Cli, Config};

/// Exit status for a configuration the server refuses to start with,
/// matching what clap uses for unparsable arguments.
const EXIT_USAGE: i32 = 2;
const EXIT_FAILURE: i32 = 1;

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let config = match Config::resolve(cli, &process_env) {
        Ok(config) => config,
        Err(error) => fail(EXIT_USAGE, &error),
    };
    if let Err(error) = init_logging(config.log_level) {
        fail(EXIT_FAILURE, &format!("{error:#}"));
    }
    if let Err(error) = mcp_server_steam::run(config).await {
        fail(EXIT_FAILURE, &format!("{error:#}"));
    }
    // Exit instead of returning: a pending read on stdin sits on a blocking
    // thread that the runtime would otherwise wait for until the client
    // sends another byte.
    std::process::exit(0)
}

/// Reports why the process stops, on stderr whatever the log level, and
/// stops it.
fn fail(code: i32, reason: &dyn std::fmt::Display) -> ! {
    eprintln!("mcp-server-steam: {reason}");
    std::process::exit(code)
}
