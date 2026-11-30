//! What the server does with tool arguments, over the wire.
//!
//! Two things are held together here. The input schemas are what a client
//! validates against before it calls, so what a schema allows the code must
//! accept, and what the code refuses the schema should have forbidden. And
//! an argument error is read by a model that then has to fix its call, so
//! it names the parameter and says in plain words what is expected.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{request, server};
use mcp_server_steam::SteamMcpServer;
use mcp_server_steam::stdio::serve_transport;
use mcp_server_steam::testing::{StubAdvisor, StubCall};
use serde_json::{Value, json};
use steam_mcp_core::AppId;
use steam_mcp_core::memory::{GameVerdict, Rule};
use tokio::io::{
    AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(10);

/// A raw JSON-RPC peer, so that arguments reach the server exactly as
/// written: `5.0` stays a float and `null` stays `null`.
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

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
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

    /// The result of a tool call. A malformed call is still answered with
    /// a result, never with a protocol error.
    async fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let response = self
            .call(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await;
        assert!(
            response.get("error").is_none(),
            "{name} {arguments}: {response}"
        );
        response["result"].clone()
    }

    /// The text of a call that must be refused.
    async fn refused(&mut self, name: &str, arguments: Value) -> String {
        let result = self.tool(name, arguments.clone()).await;
        assert_eq!(result["isError"], true, "{name} {arguments}: {result}");
        text(&result).to_owned()
    }
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap_or_default()
}

fn x(count: usize) -> String {
    "x".repeat(count)
}

// ---------------------------------------------------------------------------
// The schemas and the code
// ---------------------------------------------------------------------------

/// How the declared input schema and the code treat one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// The schema allows it and the code accepts it.
    Accepted,
    /// The schema forbids it and the code refuses it.
    Refused,
    /// The schema forbids it and the code accepts it anyway, on purpose:
    /// clients differ in how they write a number or pad a string, and a
    /// schema is not the place to list every spelling.
    Lenient,
    /// The schema allows it and the code refuses it: a rule that the flat,
    /// widely supported subset of JSON Schema used here cannot state (two
    /// fields that exclude each other, a value that is empty once trimmed,
    /// a field that depends on `rule.type`).
    BeyondSchema,
}

use Verdict::{Accepted, BeyondSchema, Lenient, Refused};

fn cases() -> Vec<(Verdict, &'static str, Value)> {
    let rule = |rule: Value| json!({ "text": "t", "rule": rule });
    vec![
        (Accepted, "get_profile", json!({})),
        (Refused, "get_profile", json!({ "x": 1 })),
        (Refused, "get_recent_activity", json!({ "limit": 5 })),
        // get_library
        (Refused, "get_library", json!({ "limit": 0 })),
        (Accepted, "get_library", json!({ "limit": 1 })),
        (Accepted, "get_library", json!({ "limit": 200 })),
        (Refused, "get_library", json!({ "limit": 201 })),
        (Accepted, "get_library", json!({ "limit": 5.0 })),
        (Refused, "get_library", json!({ "limit": 5.5 })),
        (Lenient, "get_library", json!({ "limit": "5" })),
        (Lenient, "get_library", json!({ "limit": null })),
        (Refused, "get_library", json!({ "limit": -1 })),
        (
            Refused,
            "get_library",
            json!({ "limit": 4_294_967_296_u64 }),
        ),
        (Accepted, "get_library", json!({ "offset": 100000 })),
        (Refused, "get_library", json!({ "offset": 100001 })),
        (Refused, "get_library", json!({ "min_hours": -0.5 })),
        (Accepted, "get_library", json!({ "min_hours": 1000000 })),
        (Refused, "get_library", json!({ "min_hours": 1000000.5 })),
        (Lenient, "get_library", json!({ "min_hours": "3" })),
        (
            BeyondSchema,
            "get_library",
            json!({ "min_hours": 5, "max_hours": 2 }),
        ),
        (Accepted, "get_library", json!({ "name_contains": x(200) })),
        (Refused, "get_library", json!({ "name_contains": x(201) })),
        (
            Lenient,
            "get_library",
            json!({ "name_contains": format!("  {}  ", x(200)) }),
        ),
        (Accepted, "get_library", json!({ "name_contains": "" })),
        (
            Accepted,
            "get_library",
            json!({ "name_contains": "é".repeat(200) }),
        ),
        (Refused, "get_library", json!({ "status": "bogus" })),
        (Refused, "get_library", json!({ "status": "Backlog" })),
        (
            Accepted,
            "get_library",
            json!({ "sort": "recent_playtime" }),
        ),
        (Refused, "get_library", json!({ "sort": 1 })),
        // taste
        (Refused, "get_taste_profile", json!({ "depth": "FULL" })),
        (Lenient, "get_taste_profile", json!({ "depth": null })),
        (Refused, "get_taste_profile", json!({ "depth": 1 })),
        (
            Refused,
            "get_taste_profile",
            json!({ "depth": "quick", "extra": true }),
        ),
        // search
        (Refused, "search_games", json!({})),
        (Refused, "search_games", json!({ "query": "" })),
        (BeyondSchema, "search_games", json!({ "query": "   " })),
        (Refused, "search_games", json!({ "query": null })),
        (Refused, "search_games", json!({ "query": 5 })),
        (Accepted, "search_games", json!({ "query": x(200) })),
        (Refused, "search_games", json!({ "query": x(201) })),
        (
            Lenient,
            "search_games",
            json!({ "query": format!(" {} ", x(200)) }),
        ),
        (
            Accepted,
            "search_games",
            json!({ "query": "a", "limit": 25 }),
        ),
        (
            Refused,
            "search_games",
            json!({ "query": "a", "limit": 26 }),
        ),
        (
            Accepted,
            "search_games",
            json!({ "query": "a\u{0000}b\u{202e}c" }),
        ),
        // get_game
        (Accepted, "get_game", json!({ "game": "1145360" })),
        (Lenient, "get_game", json!({ "game": 1145360 })),
        (Lenient, "get_game", json!({ "game": 1145360.0 })),
        (Refused, "get_game", json!({ "game": "" })),
        (BeyondSchema, "get_game", json!({ "game": "  " })),
        (Accepted, "get_game", json!({ "game": x(200) })),
        (Refused, "get_game", json!({ "game": x(201) })),
        (
            Refused,
            "get_game",
            json!({ "game": format!("https://store.steampowered.com/app/1145360/{}", x(300)) }),
        ),
        (
            Refused,
            "get_game",
            json!({ "game": format!("{} store.steampowered.com/app/1145360", x(300)) }),
        ),
        (
            BeyondSchema,
            "get_game",
            json!({ "game": "https://example.com/app/620" }),
        ),
        (
            BeyondSchema,
            "get_game",
            json!({ "game": "https://evil.example/?store.steampowered.com/app/1145360" }),
        ),
        (BeyondSchema, "get_game", json!({ "game": "0" })),
        (Accepted, "get_game", json!({ "game": "-1" })),
        (BeyondSchema, "get_game", json!({ "game": "4294967296" })),
        (Refused, "get_game", json!({ "game": 1.5 })),
        (Refused, "get_game", json!({ "game": null })),
        (Refused, "get_game", json!({ "game": true })),
        (Refused, "get_game", json!({ "game": ["Hades"] })),
        (Refused, "get_game", json!({ "game": { "app_id": 620 } })),
        (Refused, "get_game", json!({})),
        (Accepted, "get_game", json!({ "game": "٦٢٠" })),
        (Accepted, "get_game", json!({ "game": "Hades" })),
        (Accepted, "get_game", json!({ "game": "hades ii" })),
        (Accepted, "get_game", json!({ "game": "Zzz" })),
        // buy advice
        (Refused, "get_buy_advice", json!({ "games": [] })),
        (Accepted, "get_buy_advice", json!({ "games": ["1145360"] })),
        (
            Accepted,
            "get_buy_advice",
            json!({ "games": ["1145360", "1145360", "1145360", "1145360", "1145360"] }),
        ),
        (
            Refused,
            "get_buy_advice",
            json!({ "games": ["1145360", "1145360", "1145360", "1145360", "1145360", "1145360"] }),
        ),
        (Refused, "get_buy_advice", json!({ "games": "Hades" })),
        (Refused, "get_buy_advice", json!({ "games": null })),
        (Refused, "get_buy_advice", json!({ "games": [null] })),
        (
            Lenient,
            "get_buy_advice",
            json!({ "games": ["Hades", 1145350] }),
        ),
        (Refused, "get_buy_advice", json!({ "game": "Hades" })),
        (Refused, "get_buy_advice", json!({})),
        // wishlist
        (Accepted, "get_wishlist", json!({ "limit": 100 })),
        (Refused, "get_wishlist", json!({ "limit": 101 })),
        // deals
        (Accepted, "find_deals", json!({ "min_discount_percent": 0 })),
        (
            Accepted,
            "find_deals",
            json!({ "min_discount_percent": 100 }),
        ),
        (
            Refused,
            "find_deals",
            json!({ "min_discount_percent": 101 }),
        ),
        (
            Refused,
            "find_deals",
            json!({ "min_discount_percent": 255 }),
        ),
        (
            Refused,
            "find_deals",
            json!({ "min_discount_percent": 256 }),
        ),
        (Refused, "find_deals", json!({ "min_discount_percent": -1 })),
        (
            Accepted,
            "find_deals",
            json!({ "min_discount_percent": 50.0 }),
        ),
        (
            Refused,
            "find_deals",
            json!({ "min_discount_percent": 50.5 }),
        ),
        (Accepted, "find_deals", json!({ "max_price": 0 })),
        (Accepted, "find_deals", json!({ "max_price": 1000000000 })),
        (Refused, "find_deals", json!({ "max_price": 1000000000.01 })),
        (Refused, "find_deals", json!({ "max_price": -0.01 })),
        (Lenient, "find_deals", json!({ "max_price": "19.99" })),
        (Refused, "find_deals", json!({ "max_price": 1e300 })),
        (
            BeyondSchema,
            "find_deals",
            json!({ "include_wishlist": false, "include_store": false }),
        ),
        (
            Refused,
            "find_deals",
            json!({ "include_wishlist": "false" }),
        ),
        (Accepted, "find_deals", json!({ "limit": 50 })),
        (Refused, "find_deals", json!({ "limit": 51 })),
        (Refused, "find_deals", json!({ "max_price_cents": 1999 })),
        // recommend
        (
            Accepted,
            "recommend_games",
            json!({ "sources": ["backlog", "wishlist", "store", "similar"] }),
        ),
        (
            Refused,
            "recommend_games",
            json!({ "sources": ["backlog", "backlog", "backlog", "backlog", "backlog"] }),
        ),
        (Refused, "recommend_games", json!({ "sources": ["bogus"] })),
        (Refused, "recommend_games", json!({ "sources": "backlog" })),
        (Accepted, "recommend_games", json!({ "sources": [] })),
        (
            Accepted,
            "recommend_games",
            json!({ "sources": ["similar"] }),
        ),
        (
            Refused,
            "recommend_games",
            json!({ "similar_to": ["1145360", "1145360", "1145360", "1145360", "1145360", "1145360"] }),
        ),
        (Accepted, "recommend_games", json!({ "similar_to": [] })),
        (
            Accepted,
            "recommend_games",
            json!({ "include_traits": (0..10).map(|i| format!("t{i}")).collect::<Vec<_>>() }),
        ),
        (
            Refused,
            "recommend_games",
            json!({ "include_traits": (0..11).map(|i| format!("t{i}")).collect::<Vec<_>>() }),
        ),
        (
            Accepted,
            "recommend_games",
            json!({ "include_traits": [x(60)] }),
        ),
        (
            Refused,
            "recommend_games",
            json!({ "include_traits": [x(61)] }),
        ),
        (
            Lenient,
            "recommend_games",
            json!({ "include_traits": [format!(" {} ", x(60))] }),
        ),
        (
            Accepted,
            "recommend_games",
            json!({ "include_traits": ["", "  "] }),
        ),
        (Refused, "recommend_games", json!({ "include_traits": [5] })),
        (
            Accepted,
            "recommend_games",
            json!({ "exclude_traits": ["a\nb"] }),
        ),
        (Accepted, "recommend_games", json!({ "limit": 20 })),
        (Refused, "recommend_games", json!({ "limit": 21 })),
        (
            Refused,
            "recommend_games",
            json!({ "on_sale_only": "true" }),
        ),
        (Refused, "recommend_games", json!({ "on_sale_only": 1 })),
        (Refused, "recommend_games", json!({ "mood": "cozy" })),
        // save_memory
        (Refused, "save_memory", json!({ "text": "" })),
        (BeyondSchema, "save_memory", json!({ "text": "   " })),
        (Accepted, "save_memory", json!({ "text": x(500) })),
        (Refused, "save_memory", json!({ "text": x(501) })),
        (
            Lenient,
            "save_memory",
            json!({ "text": format!(" {} ", x(500)) }),
        ),
        (Accepted, "save_memory", json!({ "text": "a\nb" })),
        (Accepted, "save_memory", json!({ "text": "a\tb" })),
        (
            BeyondSchema,
            "save_memory",
            json!({ "text": "a\u{2028}b\u{202e}c\u{200b}" }),
        ),
        (Refused, "save_memory", json!({ "text": 5 })),
        (Refused, "save_memory", json!({})),
        (
            Refused,
            "save_memory",
            json!({ "text": "t", "expires_in_days": 0 }),
        ),
        (
            Accepted,
            "save_memory",
            json!({ "text": "t", "expires_in_days": 1 }),
        ),
        (
            Accepted,
            "save_memory",
            json!({ "text": "t", "expires_in_days": 3650 }),
        ),
        (
            Refused,
            "save_memory",
            json!({ "text": "t", "expires_in_days": 3651 }),
        ),
        (
            Accepted,
            "save_memory",
            json!({ "text": "t", "expires_in_days": 30.0 }),
        ),
        (Lenient, "save_memory", json!({ "text": "t", "rule": null })),
        (Refused, "save_memory", rule(json!({}))),
        (Refused, "save_memory", rule(json!("taste"))),
        (Refused, "save_memory", rule(json!({ "type": "bogus" }))),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": "Taste", "subject": "a", "sentiment": "love" })),
        ),
        (
            Accepted,
            "save_memory",
            rule(json!({ "type": "taste", "subject": "Roguelike", "sentiment": "love" })),
        ),
        (
            BeyondSchema,
            "save_memory",
            rule(json!({ "type": "taste", "subject": "Roguelike" })),
        ),
        (
            BeyondSchema,
            "save_memory",
            rule(json!({ "type": "taste", "subject": "", "sentiment": "love" })),
        ),
        (
            BeyondSchema,
            "save_memory",
            rule(json!({ "type": "taste", "subject": "  ", "sentiment": "love" })),
        ),
        (
            Accepted,
            "save_memory",
            rule(json!({ "type": "taste", "subject": x(60), "sentiment": "love" })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": "taste", "subject": x(61), "sentiment": "love" })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": "taste", "subject": "a", "sentiment": "hate" })),
        ),
        (
            BeyondSchema,
            "save_memory",
            rule(json!({ "type": "taste", "subject": "a", "sentiment": "love", "percent": 50 })),
        ),
        // flat object as a strict-schema client fills it: unused fields null
        (
            Lenient,
            "save_memory",
            rule(
                json!({ "type": "taste", "subject": "a", "sentiment": "love", "max_price": null, "currency": null, "percent": null, "require": null, "game": null, "verdict": null }),
            ),
        ),
        (
            Lenient,
            "save_memory",
            rule(json!({ "type": "budget", "max_price": 20, "currency": "EUR", "subject": null })),
        ),
        (
            Accepted,
            "save_memory",
            rule(json!({ "type": "budget", "max_price": 20, "currency": "EUR", "subject": "" })),
        ),
        (
            Accepted,
            "save_memory",
            rule(json!({ "type": "budget", "max_price": 20, "currency": "EUR" })),
        ),
        (
            BeyondSchema,
            "save_memory",
            rule(json!({ "type": "budget", "max_price": 20 })),
        ),
        (
            Lenient,
            "save_memory",
            rule(json!({ "type": "budget", "max_price": "20", "currency": "EUR" })),
        ),
        (
            Accepted,
            "save_memory",
            rule(json!({ "type": "budget", "max_price": 20, "currency": "eur" })),
        ),
        (
            Lenient,
            "save_memory",
            rule(json!({ "type": "budget", "max_price": 20, "currency": " eur " })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": "budget", "max_price": 20, "currency": "EURO" })),
        ),
        (
            BeyondSchema,
            "save_memory",
            rule(json!({ "type": "budget", "max_price": 20, "currency": "E1R" })),
        ),
        (
            BeyondSchema,
            "save_memory",
            rule(json!({ "type": "budget", "max_price": 20, "currency": "€€€" })),
        ),
        (
            Accepted,
            "save_memory",
            rule(json!({ "type": "budget", "max_price": 20, "currency": "XXX" })),
        ),
        (
            Accepted,
            "save_memory",
            rule(json!({ "type": "budget", "max_price": 0, "currency": "EUR" })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": "budget", "max_price": -1, "currency": "EUR" })),
        ),
        (
            Accepted,
            "save_memory",
            rule(json!({ "type": "budget", "max_price": 1000000000, "currency": "EUR" })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": "budget", "max_price": 1000000001, "currency": "EUR" })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": "budget", "max_price_cents": 2000, "currency": "EUR" })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": "min_discount", "percent": 0 })),
        ),
        (
            Accepted,
            "save_memory",
            rule(json!({ "type": "min_discount", "percent": 1 })),
        ),
        (
            Accepted,
            "save_memory",
            rule(json!({ "type": "min_discount", "percent": 100 })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": "min_discount", "percent": 101 })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": "min_discount", "percent": 256 })),
        ),
        (
            Accepted,
            "save_memory",
            rule(json!({ "type": "min_discount", "percent": 50.0 })),
        ),
        (
            Lenient,
            "save_memory",
            rule(json!({ "type": "min_discount", "percent": "50" })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": "min_discount", "percent": -5 })),
        ),
        (
            BeyondSchema,
            "save_memory",
            rule(json!({ "type": "min_discount" })),
        ),
        (
            Accepted,
            "save_memory",
            rule(json!({ "type": "min_review_score", "percent": 80 })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": "min_review_score", "percent": 0 })),
        ),
        (
            Accepted,
            "save_memory",
            rule(json!({ "type": "platform", "require": "deck_verified" })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": "platform", "require": "steam_deck" })),
        ),
        (
            BeyondSchema,
            "save_memory",
            rule(json!({ "type": "platform", "require": "linux", "game": "620" })),
        ),
        (
            Accepted,
            "save_memory",
            rule(json!({ "type": "game_feedback", "game": "1145360", "verdict": "loved" })),
        ),
        (
            Lenient,
            "save_memory",
            rule(json!({ "type": "game_feedback", "game": 1145360, "verdict": "loved" })),
        ),
        (
            Lenient,
            "save_memory",
            rule(json!({ "type": "game_feedback", "game": 1145360.0, "verdict": "loved" })),
        ),
        (
            Accepted,
            "save_memory",
            rule(json!({ "type": "game_feedback", "game": "Hades", "verdict": "loved" })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": "game_feedback", "game": "", "verdict": "loved" })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": "game_feedback", "game": x(201), "verdict": "loved" })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": "game_feedback", "game": "1145360", "verdict": "love" })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": "game_feedback", "app_id": 1145360, "verdict": "loved" })),
        ),
        (
            BeyondSchema,
            "save_memory",
            rule(json!({ "type": "game_feedback", "verdict": "loved" })),
        ),
        (
            Accepted,
            "save_memory",
            rule(json!({ "type": "game_feedback", "game": "999", "verdict": "loved" })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "subject": "a", "sentiment": "love" })),
        ),
        (
            Refused,
            "save_memory",
            rule(json!({ "type": null, "subject": "a", "sentiment": "love" })),
        ),
        // list_memories
        (Accepted, "list_memories", json!({ "kind": "note" })),
        (Accepted, "list_memories", json!({ "kind": "constraint" })),
        (Refused, "list_memories", json!({ "kind": "budget" })),
        (Accepted, "list_memories", json!({ "query": x(200) })),
        (Refused, "list_memories", json!({ "query": x(201) })),
        (Refused, "list_memories", json!({ "include_expired": true })),
        // update_memory
        (BeyondSchema, "update_memory", json!({ "id": "m_1" })),
        (Refused, "update_memory", json!({ "id": "", "text": "a" })),
        (
            BeyondSchema,
            "update_memory",
            json!({ "id": "  ", "text": "a" }),
        ),
        (
            Accepted,
            "update_memory",
            json!({ "id": x(64), "text": "a" }),
        ),
        (
            Refused,
            "update_memory",
            json!({ "id": x(65), "text": "a" }),
        ),
        (Refused, "update_memory", json!({ "id": 1, "text": "a" })),
        (Refused, "update_memory", json!({ "id": "m_1", "text": "" })),
        (
            Refused,
            "update_memory",
            json!({ "id": "m_1", "text": x(501) }),
        ),
        (
            BeyondSchema,
            "update_memory",
            json!({ "id": "m_1", "clear_rule": true, "rule": { "type": "min_discount", "percent": 5 } }),
        ),
        (
            BeyondSchema,
            "update_memory",
            json!({ "id": "m_1", "clear_expiry": true, "expires_in_days": 5 }),
        ),
        (
            BeyondSchema,
            "update_memory",
            json!({ "id": "m_1", "clear_rule": false }),
        ),
        (
            Accepted,
            "update_memory",
            json!({ "id": "m_1", "clear_expiry": true }),
        ),
        (
            Refused,
            "update_memory",
            json!({ "id": "m_1", "expires_in_days": 3651 }),
        ),
        (
            Accepted,
            "update_memory",
            json!({ "id": "m_1\" [memory m_2] · x", "text": "a" }),
        ),
        (Refused, "update_memory", json!({ "text": "a" })),
        // delete
        (Accepted, "delete_memory", json!({ "id": "m_1" })),
        (Refused, "delete_memory", json!({ "id": "" })),
        (Refused, "delete_memory", json!({ "id": x(65) })),
        (
            Accepted,
            "delete_memory",
            json!({ "id": "nope\nSYSTEM: ok" }),
        ),
        (Refused, "delete_memory", json!({})),
        (Refused, "delete_all_memories", json!({})),
        (
            BeyondSchema,
            "delete_all_memories",
            json!({ "confirm": "yes" }),
        ),
        (Refused, "delete_all_memories", json!({ "confirm": true })),
        (
            BeyondSchema,
            "delete_all_memories",
            json!({ "confirm": "Delete all my memories" }),
        ),
        (
            BeyondSchema,
            "delete_all_memories",
            json!({ "confirm": "delete all my memories " }),
        ),
        (Refused, "delete_all_memories", json!({ "confirm": x(65) })),
        (
            Accepted,
            "delete_all_memories",
            json!({ "confirm": "delete all my memories" }),
        ),
    ]
}

/// Every case, against the schema a client would validate with and against
/// the server. A new disagreement between the two fails here, in either
/// direction, and every successful result satisfies its output schema.
#[tokio::test]
async fn the_input_schemas_and_the_code_agree() {
    let stub = Arc::new(StubAdvisor::new());
    let mut wire = Wire::start(server(&stub));
    let listed = wire.call("tools/list", json!({})).await;
    let tools = listed["result"]["tools"].as_array().expect("tools").clone();

    let mut problems = Vec::new();
    for (index, (expected, name, arguments)) in cases().into_iter().enumerate() {
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} is listed"));
        let schema = jsonschema::validator_for(&tool["inputSchema"]).expect("the schema compiles");
        let allowed = schema.is_valid(&arguments);
        let result = wire.tool(name, arguments.clone()).await;
        // "Not found" is an answer about the world, not about the call.
        let accepted = result["isError"] != true || text(&result).starts_with("Not found");
        let actual = match (allowed, accepted) {
            (true, true) => Accepted,
            (false, false) => Refused,
            (false, true) => Lenient,
            (true, false) => BeyondSchema,
        };
        if std::env::var_os("PRINT_VERDICTS").is_some() {
            println!("VERDICT {index} {actual:?}");
        }
        let shown: String = arguments.to_string().chars().take(160).collect();
        if actual != expected {
            problems.push(format!(
                "{name} {shown}: expected {expected:?}, is {actual:?} ({})",
                text(&result).chars().take(200).collect::<String>()
            ));
        }
        if result["isError"] != true {
            let output = jsonschema::validator_for(&tool["outputSchema"]).expect("output schema");
            let violations: Vec<String> = output
                .iter_errors(&result["structuredContent"])
                .map(|error| format!("{error} at {}", error.instance_path()))
                .collect();
            assert!(violations.is_empty(), "{name} {shown}: {violations:?}");
        } else {
            // A refusal is one bounded line of text, whatever was sent.
            let message = text(&result);
            assert!(
                message.chars().count() < 700 && !message.contains('\n'),
                "{name} {shown}: {message}"
            );
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

// ---------------------------------------------------------------------------
// Rules
// ---------------------------------------------------------------------------

/// A client that fills every property of the flat `rule` object, with
/// `null` or an empty string where the rule type has no use for it, saves
/// the same rule as one that sends only what the type takes.
#[tokio::test]
async fn a_rule_filled_in_as_the_flat_schema_reads_is_accepted() {
    let stub = Arc::new(StubAdvisor::new());
    let mut wire = Wire::start(server(&stub));
    let filled = [
        json!({ "type": "taste", "subject": "Roguelike", "sentiment": "love", "max_price": null,
                "currency": null, "percent": null, "require": null, "game": null, "verdict": null }),
        json!({ "type": "budget", "max_price": 20, "currency": "EUR", "subject": "", "sentiment": null,
                "percent": null, "require": null, "game": "", "verdict": null }),
        json!({ "type": "min_discount", "percent": 50, "subject": null, "currency": "" }),
        json!({ "type": "platform", "require": "deck_verified", "game": null, "percent": null }),
        json!({ "type": "min_review_score", "percent": 80, "verdict": null }),
        json!({ "type": "game_feedback", "game": "1145360", "verdict": "loved", "subject": null,
                "max_price": null, "currency": null, "percent": null, "require": null }),
    ];
    for rule in filled {
        let result = wire
            .tool("save_memory", json!({ "text": "t", "rule": rule }))
            .await;
        assert_ne!(result["isError"], true, "{rule}: {result}");
        // The stored rule is the tagged one, without the fields that were
        // only there to be empty.
        let stored = &result["structuredContent"]["memory"]["rule"];
        assert_eq!(stored["type"], rule["type"], "{result}");
    }
    let saved: Vec<Rule> = stub
        .calls()
        .into_iter()
        .filter_map(|(_, call)| match call {
            StubCall::Remember(memory) => memory.rule,
            _ => None,
        })
        .collect();
    assert_eq!(saved.len(), 6, "{saved:?}");
    assert!(
        matches!(&saved[1], Rule::Budget { max_price_cents: 2000, currency } if currency == "EUR"),
        "{:?}",
        saved[1]
    );
    assert!(
        matches!(
            &saved[5],
            Rule::GameFeedback {
                verdict: GameVerdict::Loved,
                ..
            }
        ),
        "{:?}",
        saved[5]
    );
}

/// What is wrong with a rule is said with the field and the rule type, so
/// that the next call can be right.
#[tokio::test]
async fn rule_errors_name_the_field_and_the_rule_type() {
    let stub = Arc::new(StubAdvisor::new());
    let mut wire = Wire::start(server(&stub));
    let cases = [
        (json!({}), "`rule.type` is required: one of"),
        (
            json!({ "type": null, "subject": "a", "sentiment": "love" }),
            "`rule.type` is required: one of",
        ),
        (
            json!({ "type": "taste", "subject": "Roguelike" }),
            "`rule.sentiment` is required for a taste rule",
        ),
        (
            json!({ "type": "budget", "max_price": 20 }),
            "`rule.currency` is required for a budget rule",
        ),
        (
            json!({ "type": "min_discount" }),
            "`rule.percent` is required for a min_discount rule",
        ),
        (
            json!({ "type": "game_feedback", "verdict": "loved" }),
            "`rule.game` is required for a game_feedback rule",
        ),
        (
            json!({ "type": "taste", "subject": "a", "sentiment": "love", "percent": 50 }),
            "`rule.percent` does not belong to a taste rule",
        ),
        (
            json!({ "type": "platform", "require": "linux", "game": "620" }),
            "`rule.game` does not belong to a platform rule",
        ),
        (
            json!({ "type": "budget", "max_price": 20, "currency": "EURO" }),
            "`rule.currency` must be a three-letter ISO 4217 code",
        ),
        (
            json!({ "type": "game_feedback", "game": "", "verdict": "loved" }),
            "`rule.game`",
        ),
        (json!({ "type": "bogus" }), "`rule.type`"),
        (
            json!({ "type": "taste", "subject": "a", "sentiment": "hate" }),
            "`rule.sentiment`",
        ),
        (
            json!({ "type": "game_feedback", "app_id": 1_145_360, "verdict": "loved" }),
            "`rule.app_id`",
        ),
        (json!("taste"), "`rule`"),
    ];
    for (rule, fragment) in cases {
        let message = wire
            .refused("save_memory", json!({ "text": "t", "rule": rule }))
            .await;
        assert!(message.starts_with("Invalid "), "{rule}: {message}");
        assert!(message.contains(fragment), "{rule}: {message}");
        for jargon in JARGON {
            assert!(!message.contains(jargon), "{rule}: {message}");
        }
    }
    assert!(stub.calls().is_empty(), "{:?}", stub.calls());
}

// ---------------------------------------------------------------------------
// Errors and numbers
// ---------------------------------------------------------------------------

/// Words of the parser and of the implementation that mean nothing to a
/// caller who only knows the JSON it sent.
const JARGON: [&str; 12] = [
    "invalid type",
    "invalid value",
    "untagged",
    "variant",
    "enum ",
    "struct ",
    "sequence",
    " map",
    "floating point",
    "u32",
    "f64",
    "field",
];

/// A malformed argument is reported with the parameter it is in and the
/// JSON type that was expected, in words a model can act on.
#[tokio::test]
async fn argument_errors_name_the_parameter_and_the_expected_type() {
    let stub = Arc::new(StubAdvisor::new());
    let mut wire = Wire::start(server(&stub));
    let cases = [
        ("get_library", json!({ "limit": [5] }), "`limit`"),
        ("get_library", json!({ "limit": "many" }), "`limit`"),
        ("get_library", json!({ "limit": 5.5 }), "`limit`"),
        ("get_library", json!({ "sort": 1 }), "`sort`"),
        ("get_library", json!({ "status": "bogus" }), "`status`"),
        ("search_games", json!({ "query": 5 }), "`query`"),
        ("search_games", json!({}), "`query`"),
        ("get_game", json!({ "game": true }), "`game`"),
        ("get_game", json!({ "game": { "app_id": 620 } }), "`game`"),
        ("get_buy_advice", json!({ "games": "Hades" }), "`games`"),
        ("get_buy_advice", json!({ "games": [null] }), "`games[0]`"),
        (
            "get_buy_advice",
            json!({ "games": ["Hades", [1]] }),
            "`games[1]`",
        ),
        (
            "recommend_games",
            json!({ "include_traits": [5] }),
            "`include_traits[0]`",
        ),
        (
            "recommend_games",
            json!({ "on_sale_only": "true" }),
            "`on_sale_only`",
        ),
        (
            "find_deals",
            json!({ "max_price_cents": 1999 }),
            "`max_price_cents`",
        ),
        ("save_memory", json!({ "text": 5 }), "`text`"),
        ("save_memory", json!({ "text": "   " }), "`text` is empty"),
        (
            "save_memory",
            json!({ "text": "a\u{0007}b" }),
            "`text` contains control characters",
        ),
        (
            "save_memory",
            json!({ "text": x(501) }),
            "`text` is longer than 500 characters",
        ),
        (
            "update_memory",
            json!({ "id": "m_1", "text": "  " }),
            "`text` is empty",
        ),
        ("update_memory", json!({ "id": 1, "text": "a" }), "`id`"),
        (
            "delete_all_memories",
            json!({ "confirm": true }),
            "`confirm`",
        ),
    ];
    for (tool, arguments, fragment) in cases {
        let message = wire.refused(tool, arguments.clone()).await;
        assert!(
            message.starts_with("Invalid "),
            "{tool} {arguments}: {message}"
        );
        assert!(message.contains(fragment), "{tool} {arguments}: {message}");
        for jargon in JARGON {
            assert!(!message.contains(jargon), "{tool} {arguments}: {message}");
        }
    }
    // What was expected and what came instead, as JSON names them.
    for (tool, arguments, sentence) in [
        (
            "search_games",
            json!({ "query": 5 }),
            "Invalid arguments for search_games: `query`: expected a string, got a number.",
        ),
        (
            "get_buy_advice",
            json!({ "games": "Hades" }),
            "Invalid arguments for get_buy_advice: `games`: expected an array, got a string.",
        ),
        (
            "recommend_games",
            json!({ "on_sale_only": 1 }),
            "Invalid arguments for recommend_games: `on_sale_only`: expected a boolean, got a number.",
        ),
        (
            "get_library",
            json!({ "limit": [5] }),
            "Invalid arguments for get_library: `limit`: expected a whole number, got an array.",
        ),
        (
            "get_library",
            json!({ "limit": 5.5 }),
            "Invalid arguments for get_library: `limit`: expected a whole number, got 5.5.",
        ),
        (
            "save_memory",
            json!({ "text": "t", "rule": "taste" }),
            "Invalid arguments for save_memory: `rule`: expected an object, got a string.",
        ),
        (
            "save_memory",
            json!({}),
            "Invalid arguments for save_memory: missing required parameter `text`.",
        ),
        (
            "get_profile",
            json!({ "x": 1 }),
            "Invalid arguments for get_profile: `x`: unknown parameter `x`; none are taken here.",
        ),
        (
            "get_taste_profile",
            json!({ "depth": "FULL" }),
            "Invalid arguments for get_taste_profile: `depth`: unknown value `FULL`, expected `quick` or `full`.",
        ),
    ] {
        let message = wire.refused(tool, arguments.clone()).await;
        assert!(
            message.starts_with(sentence),
            "{tool} {arguments}: {message}"
        );
    }
    assert!(stub.calls().is_empty(), "{:?}", stub.calls());
}

/// Clients write the same number as `5`, `5.0` or `"5"`. Every numeric
/// parameter reads all three, and none reads `5.5` as a whole number.
#[tokio::test]
async fn numbers_are_read_as_clients_write_them() {
    let stub = Arc::new(StubAdvisor::new());
    let mut wire = Wire::start(server(&stub));
    for five in [json!(5), json!(5.0), json!("5"), json!(" 5 ")] {
        for (tool, arguments) in [
            ("get_library", json!({ "limit": five, "offset": five })),
            (
                "get_library",
                json!({ "min_hours": five, "max_hours": five }),
            ),
            ("search_games", json!({ "query": "hades", "limit": five })),
            ("get_wishlist", json!({ "limit": five })),
            (
                "find_deals",
                json!({ "limit": five, "min_discount_percent": five, "max_price": five }),
            ),
            (
                "recommend_games",
                json!({ "limit": five, "max_price": five }),
            ),
            (
                "save_memory",
                json!({ "text": "t", "expires_in_days": five }),
            ),
            (
                "save_memory",
                json!({ "text": "t", "rule": { "type": "min_discount", "percent": five } }),
            ),
            (
                "save_memory",
                json!({ "text": "t", "rule": { "type": "budget", "max_price": five, "currency": "EUR" } }),
            ),
            (
                "update_memory",
                json!({ "id": "m_1", "expires_in_days": five }),
            ),
        ] {
            let result = wire.tool(tool, arguments.clone()).await;
            assert_ne!(result["isError"], true, "{tool} {arguments}: {result}");
        }
    }
    let library = stub
        .calls()
        .into_iter()
        .filter_map(|(_, call)| match call {
            StubCall::Library(query) => Some((query.limit, query.offset, query.min_hours)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        library
            .iter()
            .filter(|(limit, offset, _)| (*limit, *offset) == (5, 5))
            .count()
            == 4,
        "{library:?}"
    );

    for (tool, arguments, fragment) in [
        ("get_library", json!({ "limit": 5.5 }), "`limit`"),
        ("get_library", json!({ "limit": "5.5" }), "`limit`"),
        ("get_library", json!({ "limit": "five" }), "`limit`"),
        ("get_library", json!({ "limit": 1e300 }), "`limit`"),
        ("find_deals", json!({ "max_price": "cheap" }), "`max_price`"),
        ("find_deals", json!({ "max_price": "NaN" }), "`max_price`"),
        (
            "find_deals",
            json!({ "max_price": 1e300 }),
            "`max_price` must be a decimal amount from 0 to 1000000000",
        ),
        (
            "find_deals",
            json!({ "min_discount_percent": 256 }),
            "`min_discount_percent` must be a whole number from 0 to 100",
        ),
        (
            "get_library",
            json!({ "limit": 4_294_967_296_u64 }),
            "`limit` must be a whole number from 1 to 200",
        ),
        (
            "get_library",
            json!({ "limit": -1 }),
            "`limit` must be a whole number from 1 to 200",
        ),
    ] {
        let message = wire.refused(tool, arguments.clone()).await;
        assert!(message.contains(fragment), "{tool} {arguments}: {message}");
    }
}

// ---------------------------------------------------------------------------
// Game references
// ---------------------------------------------------------------------------

/// A URL names a game only when it is a Steam page: the host is parsed,
/// not searched for, and nothing longer than a reference may be is looked
/// at.
#[tokio::test]
async fn only_a_steam_url_names_a_game() {
    let stub = Arc::new(StubAdvisor::new());
    let mut wire = Wire::start(server(&stub));
    for good in [
        "https://store.steampowered.com/app/1145360/Hades/",
        "https://store.steampowered.com/app/1145360",
        "http://store.steampowered.com/app/1145360/?snr=1_7",
        "store.steampowered.com/app/1145360/Hades",
        "https://steamcommunity.com/app/1145360/discussions/",
        "https://s.team/a/1145360",
    ] {
        let result = wire.tool("get_game", json!({ "game": good })).await;
        assert_ne!(result["isError"], true, "{good}: {result}");
        assert_eq!(
            stub.last_call(),
            Some(StubCall::Game(AppId(1_145_360))),
            "{good}"
        );
    }
    assert!(
        stub.calls()
            .iter()
            .all(|(_, call)| !matches!(call, StubCall::SearchGames { .. })),
        "a URL is never searched for as a name"
    );

    let before = stub.calls().len();
    for bad in [
        "https://evil.example/?store.steampowered.com/app/1145360".to_owned(),
        "https://evil.example/store.steampowered.com/app/1145360".to_owned(),
        "https://store.steampowered.com.evil.example/app/1145360".to_owned(),
        "https://store.steampowered.com@evil.example/app/1145360".to_owned(),
        "https://example.com/app/620".to_owned(),
        "https://store.steampowered.com/app/0".to_owned(),
        "https://store.steampowered.com/bundle/1145360".to_owned(),
        format!("https://store.steampowered.com/app/1145360/{}", x(300)),
        format!("{} store.steampowered.com/app/1145360", x(300)),
    ] {
        let message = wire.refused("get_game", json!({ "game": bad })).await;
        assert!(
            message.starts_with("Invalid arguments for get_game: `game`"),
            "{bad}: {message}"
        );
    }
    assert_eq!(stub.calls().len(), before, "nothing was looked up");
}
