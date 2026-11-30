//! Turning domain errors into something a model can act on.
//!
//! A failed tool call comes back as a tool result with `isError: true`, not
//! as a JSON-RPC error: clients show protocol errors as opaque failures,
//! while the text of an error result reaches the model. So every message
//! here says what went wrong *and what to do next* (fix the arguments, ask
//! the user, retry later, give up).
//!
//! JSON-RPC errors are reserved for malformed requests and for resources,
//! where the protocol has no error-result channel.

use rmcp::ErrorData;
use steam_mcp_core::Error;

use crate::identity::NoUser;

/// Steam's menu path to the one privacy setting that hides a library.
const PRIVACY_FIX: &str = "Steam > Profile > Edit Profile > Privacy Settings > set \"Game details\" \
                           to Public";

/// What still works on a server without a Steam Web API key, so that the
/// model does not give up on the store questions too.
const STORE_TOOLS_NEED_NO_KEY: &str = " The store tools work without the key: search_games, \
                                       get_game, get_buy_advice, find_deals and recommend_games.";

/// Upstream messages are diagnostic detail, not content; a runaway HTML
/// error page must not flood the model's context.
const MAX_DETAIL_CHARS: usize = 200;

/// Text another service sent, as an error message may repeat it.
fn detail(text: &str) -> String {
    cut(crate::render::clean(text))
}

/// A sentence this server or its domain composed (what is wrong with the
/// arguments, what was not found). Its quotes are the server's own, around
/// values that were sanitised where they were put in, so they stay.
fn ours(text: &str) -> String {
    cut(crate::render::one_line(text, MAX_DETAIL_CHARS + 1))
}

fn cut(one_line: String) -> String {
    if one_line.chars().count() <= MAX_DETAIL_CHARS {
        one_line
    } else {
        let cut: String = one_line.chars().take(MAX_DETAIL_CHARS).collect();
        format!("{cut}...")
    }
}

/// The text of the error result for a failed tool call.
pub fn tool_message(error: &Error) -> String {
    match error {
        Error::PrivateProfile => format!(
            "Steam is hiding this user's game library, so play history, taste and backlog are \
             unavailable. The user can make it visible under {PRIVACY_FIX} (it can take a few \
             minutes to apply). Store-based tools still work: search_games, get_game, \
             get_buy_advice and find_deals with include_wishlist=false."
        ),
        Error::NotFound(what) => format!(
            "Not found: {}. Check the id or spelling; search_games finds app ids and \
             list_memories lists memory ids.",
            ours(what)
        ),
        Error::InvalidInput(what) => format!(
            "Invalid input: {}. Correct the arguments and call again.",
            ours(what)
        ),
        Error::NotConfigured(what) => {
            let mut message = format!(
                "This server is missing configuration: {}. Tell the user what is missing; calling \
                 again will not help until the operator sets it.",
                detail(what)
            );
            if error.is_missing_steam_api_key() {
                message.push_str(STORE_TOOLS_NEED_NO_KEY);
            }
            message
        }
        Error::Unauthorized(what) => format!(
            "The upstream service rejected this server's credentials ({}). The operator has to \
             check the configured API keys (STEAM_API_KEY, ITAD_API_KEY); calling again will not \
             help.",
            detail(what)
        ),
        Error::RateLimited {
            service,
            retry_after,
        } => match retry_after {
            Some(wait) => format!(
                "{service} is rate limiting this server. Retry in about {} seconds, not sooner.",
                wait.as_secs().max(1)
            ),
            None => format!(
                "{service} is rate limiting this server. Retry later (a minute or more), not \
                 immediately."
            ),
        },
        Error::Upstream {
            service,
            status,
            message,
        } => format!(
            "{service} request failed{}: {}. This is usually temporary: retry once, and if it \
             fails again tell the user the service is unavailable.",
            status.map(|s| format!(" (HTTP {s})")).unwrap_or_default(),
            detail(message)
        ),
        // Storage details can contain filesystem paths; they go to the log, not the model.
        Error::Storage(_) => "The server could not read or write its local data. Tell the user; \
                              the operator should check the server log. Retrying is unlikely to \
                              help."
            .to_owned(),
        Error::Cancelled => "The request was cancelled before it finished.".to_owned(),
    }
}

/// The text of the error result when no user could be determined.
pub fn no_user_message() -> String {
    "No Steam user is bound to this request, so there is no library or memory to work with. The \
     user has to sign in to this server (HTTP) or the operator has to set STEAM_ID (stdio). \
     Calling again will not help."
        .to_owned()
}

/// The text of the error result for arguments that do not match the schema.
///
/// `path` is where in the arguments the problem is (`limit`,
/// `rule.percent`, `games[1]`), empty for the arguments as a whole, and
/// `problem` is the parser's sentence. The message names the parameter and
/// says what was expected in JSON's words, not in those of the
/// implementation: a model corrects "`limit`: expected a whole number", not
/// "expected u32".
pub fn invalid_arguments_message(tool: &str, path: &str, problem: &str) -> String {
    let problem = plain_words(problem);
    let located = if path.is_empty() || path == "." {
        problem
    } else {
        format!("`{path}`: {problem}")
    };
    format!(
        "Invalid arguments for {tool}: {}. Check the tool's input schema and call again.",
        ours(&located)
    )
}

/// The parser's sentence in JSON's words. The parser says "invalid type:
/// map, expected a sequence"; what a model can correct is "expected an
/// array, got an object".
pub(crate) fn plain_words(problem: &str) -> String {
    // "<prefix><found>, expected <wanted>". What was expected is this
    // server's own wording and holds no ", expected " of its own, so the
    // last one is the boundary even when the value found is a string that
    // holds one.
    let parts = |prefix: &str| problem.strip_prefix(prefix)?.rsplit_once(", expected ");
    if let Some((found, wanted)) = parts("invalid type: ") {
        return format!(
            "expected {}, got {}",
            wanted_kind(wanted),
            found_kind(found)
        );
    }
    if let Some((found, wanted)) = parts("invalid value: ") {
        return format!(
            "expected {}, got {}",
            wanted_kind(wanted),
            found_value(found)
        );
    }
    if let Some(rest) = problem.strip_prefix("unknown variant ") {
        return format!("unknown value {rest}");
    }
    if let Some(rest) = problem.strip_prefix("unknown field ") {
        let rest = rest.replace(", there are no fields", "; none are taken here");
        return format!("unknown parameter {rest}");
    }
    if let Some(rest) = problem.strip_prefix("missing field ") {
        return format!("missing required parameter {rest}");
    }
    problem.to_owned()
}

/// What the parser expected, where it names a Rust type instead of
/// describing the value.
fn wanted_kind(wanted: &str) -> &str {
    match wanted {
        "a sequence" => "an array",
        "a map" => "an object",
        "string or map" => "one of the listed strings",
        "unit" | "option" => "null",
        "u8" | "u16" | "u32" | "u64" | "usize" | "i8" | "i16" | "i32" | "i64" | "isize" => {
            "a whole number"
        }
        "f32" | "f64" => "a number",
        _ if wanted.starts_with("struct ") => "an object",
        _ if wanted.starts_with("enum ") => "one of the listed values",
        _ => wanted,
    }
}

/// The JSON type of the value the parser found, without the value.
fn found_kind(found: &str) -> &str {
    let starts = |prefixes: &[&str]| prefixes.iter().any(|prefix| found.starts_with(prefix));
    if starts(&["boolean"]) {
        "a boolean"
    } else if starts(&["integer", "floating point", "number"]) {
        "a number"
    } else if starts(&["string", "character"]) {
        "a string"
    } else if starts(&["null", "unit", "Option"]) {
        "null"
    } else if starts(&["sequence", "array"]) {
        "an array"
    } else if starts(&["map", "object"]) {
        "an object"
    } else {
        found
    }
}

/// The value the parser found, without the parser's name for its type.
fn found_value(found: &str) -> &str {
    ["integer ", "floating point ", "boolean ", "string "]
        .iter()
        .find_map(|prefix| found.strip_prefix(prefix))
        .map_or(found, |value| value.trim_matches('`'))
}

/// A URI as an error message may repeat it: the caller's text, so one
/// line, printable and short.
pub(crate) fn shown_uri(uri: &str) -> String {
    const MAX_URI_CHARS: usize = 200;
    crate::render::sanitize(uri, MAX_URI_CHARS)
}

/// The JSON-RPC error for a failed resource read.
///
/// `resource_not_found` is `-32002` in rmcp's model; the SDK rewrites it to
/// `-32602` for 2026-07-28 peers, as that revision requires.
pub fn resource_error(error: &Error, uri: &str) -> ErrorData {
    let uri = shown_uri(uri);
    let data = Some(serde_json::json!({ "uri": uri }));
    match error {
        Error::NotFound(_) => {
            ErrorData::resource_not_found(format!("resource not found: {uri}"), data)
        }
        Error::InvalidInput(_) => ErrorData::invalid_params(tool_message(error), data),
        _ => ErrorData::internal_error(tool_message(error), data),
    }
}

/// The JSON-RPC error for a resource read without a user.
pub fn resource_no_user(_: NoUser) -> ErrorData {
    ErrorData::invalid_request(no_user_message(), None)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// The one configuration error a first-time user meets: it has to
    /// name the variable, say where a key comes from, and arrive whole.
    #[test]
    fn a_missing_steam_key_names_the_variable_and_where_to_get_a_key() {
        let message = tool_message(&Error::no_steam_api_key());
        assert_eq!(
            message,
            "This server is missing configuration: no Steam Web API key is set, so the library, \
             play history and wishlist cannot be read; set STEAM_API_KEY to a key from \
             https://steamcommunity.com/dev/apikey and restart the server. Tell the user what is \
             missing; calling again will not help until the operator sets it. The store tools \
             work without the key: search_games, get_game, get_buy_advice, find_deals and \
             recommend_games."
        );
        // Another missing setting does not promise the store tools.
        let other = tool_message(&Error::NotConfigured("ITAD_API_KEY is not set".into()));
        assert!(!other.contains("store tools"), "{other}");
    }

    #[test]
    fn every_variant_says_what_to_do_next() {
        let cases = [
            (Error::PrivateProfile, "\"Game details\" to Public"),
            (
                Error::NotFound("app 42".into()),
                "Not found: app 42. Check the id",
            ),
            (
                Error::InvalidInput("limit must be positive".into()),
                "Correct the arguments",
            ),
            (
                Error::NotConfigured("STEAM_API_KEY is not set".into()),
                "STEAM_API_KEY is not set",
            ),
            (
                Error::Unauthorized("403 from api.steampowered.com".into()),
                "check the configured API keys",
            ),
            (
                Error::RateLimited {
                    service: "Steam store",
                    retry_after: Some(Duration::from_secs(30)),
                },
                "Retry in about 30 seconds",
            ),
            (
                Error::RateLimited {
                    service: "Steam store",
                    retry_after: None,
                },
                "Retry later",
            ),
            (
                Error::Upstream {
                    service: "Steam Web API",
                    status: Some(502),
                    message: "bad gateway".into(),
                },
                "Steam Web API request failed (HTTP 502): bad gateway. This is usually temporary",
            ),
            (
                Error::Storage("/var/lib/steam/db.sqlite is locked".into()),
                "could not read or write its local data",
            ),
            (Error::Cancelled, "cancelled"),
        ];
        for (error, expected) in cases {
            let message = tool_message(&error);
            assert!(message.contains(expected), "{error:?} -> {message}");
        }
    }

    #[test]
    fn private_profile_keeps_store_tools_in_play() {
        let message = tool_message(&Error::PrivateProfile);
        assert!(message.contains("Steam > Profile > Edit Profile > Privacy Settings"));
        assert!(message.contains("Store-based tools still work"));
    }

    #[test]
    fn storage_details_stay_out_of_the_message() {
        let message = tool_message(&Error::Storage("/secret/path/db.sqlite".into()));
        assert!(!message.contains("/secret/path"));
    }

    #[test]
    fn long_upstream_detail_is_cut_to_one_short_line() {
        let message = tool_message(&Error::Upstream {
            service: "Steam store",
            status: None,
            message: format!("<html>\n{}", "x".repeat(1_000)),
        });
        assert_eq!(message.lines().count(), 1);
        assert!(message.len() < 500);
    }

    #[test]
    fn resource_errors_use_protocol_codes() {
        use rmcp::model::ErrorCode;
        let not_found = resource_error(&Error::NotFound("app 1".into()), "steam://game/1");
        assert_eq!(not_found.code, ErrorCode::RESOURCE_NOT_FOUND);
        let invalid = resource_error(&Error::InvalidInput("x".into()), "steam://game/x");
        assert_eq!(invalid.code, ErrorCode::INVALID_PARAMS);
        let private = resource_error(&Error::PrivateProfile, "steam://taste");
        assert_eq!(private.code, ErrorCode::INTERNAL_ERROR);
        assert!(private.message.contains("Game details"));
    }
}
