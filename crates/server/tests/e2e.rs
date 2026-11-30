//! End to end through the real composition.
//!
//! The backend the binary builds (`bootstrap::build_services_with`): the
//! real `SteamAdvisor` over the real `steam-mcp-client` with its production
//! rate limits, pointed at a local mock of Steam and IsThereAnyDeal, with
//! real SQLite storage in a temp dir. It is driven directly and through
//! the MCP layer with an in-process rmcp client. See `e2e_support` for the
//! fake.
//!
//! The sections: every method and tool on an ordinary account; degraded
//! accounts and configurations; `scale_*`, what large libraries cost in
//! requests; what the advisor makes of the store's less ordinary answers
//! (outages, older copies, region locks, other currencies); and `ops_*`,
//! what a long-running server does to its database. Set
//! `E2E_EVIDENCE_DIR` to keep transcripts.

mod common;
mod e2e_support;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Client, call, text};
use e2e_support::{
    APPDETAILS, GET_ITEMS, NOW, Owned, Pace, Rig, Setup, World, evidence, synthetic_item,
};
use mcp_server_steam::maintenance::CACHE_GRACE_SECONDS;
use rmcp::model::Tool;
use serde_json::{Value, json};
use steam_mcp_core::advisor::{AnalysisDepth, NoProgress};
use steam_mcp_core::memory::{
    MemoryFilter, MemoryPatch, MemorySource, NewMemory, PlatformRequirement, Rule, Sentiment,
};
use steam_mcp_core::output::{
    DealRequest, LibraryQuery, RecommendRequest, UnansweredReason, Verdict,
};
use steam_mcp_core::ports::{KeyValueCache, MemoryStore};
use steam_mcp_core::{AppId, Error};
use steam_mcp_storage::{Database, SqliteCache, SqliteMemoryStore};

const CYBERPUNK: u32 = 1_091_500;
const PORTAL_2: u32 = 620;

/// A small, ordinary account: 40 games, a wishlist, a tracker that knows
/// one game.
fn small_world() -> World {
    let mut world = World::default().with_library(10_000, 40);
    world.wishlist = vec![CYBERPUNK, 500_001, 500_002];
    world.itad_known.insert(CYBERPUNK);
    world
}

fn note(rule: Rule) -> NewMemory {
    NewMemory {
        text: "user statement".to_owned(),
        rule: Some(rule),
        source: MemorySource::Conversation,
        expires_at: None,
    }
}

// ---------------------------------------------------------------------------
// MCP helpers
// ---------------------------------------------------------------------------

/// One tool call as a model sees it.
struct Outcome {
    tool: &'static str,
    arguments: Value,
    is_error: bool,
    text: String,
    structured: Option<Value>,
    elapsed: Duration,
}

struct Session {
    client: Client,
    tools: Vec<Tool>,
    transcript: Vec<Outcome>,
}

impl Session {
    async fn start(rig: &Rig) -> Self {
        let client = rig.client().await;
        let tools = client.list_all_tools().await.expect("tools/list");
        Session {
            client,
            tools,
            transcript: Vec::new(),
        }
    }

    /// Calls a tool; a success must satisfy the tool's own output schema.
    async fn call(&mut self, tool: &'static str, arguments: Value) -> &Outcome {
        let started = Instant::now();
        let result = self
            .client
            .call_tool(call(tool, arguments.clone()))
            .await
            .unwrap_or_else(|error| panic!("{tool}: protocol error: {error}"));
        let is_error = result.is_error == Some(true);
        if !is_error {
            let structured = result
                .structured_content
                .as_ref()
                .unwrap_or_else(|| panic!("{tool}: success without structured content"));
            let schema = self
                .tools
                .iter()
                .find(|listed| listed.name == tool)
                .and_then(|listed| listed.output_schema.clone())
                .unwrap_or_else(|| panic!("{tool} declares an output schema"));
            let validator = jsonschema::validator_for(&Value::Object((*schema).clone()))
                .unwrap_or_else(|error| panic!("{tool}: schema does not compile: {error}"));
            let problems: Vec<String> = validator
                .iter_errors(structured)
                .map(|error| format!("{error} at {}", error.instance_path()))
                .collect();
            assert!(problems.is_empty(), "{tool}: {problems:#?}");
        }
        self.transcript.push(Outcome {
            tool,
            arguments,
            is_error,
            text: text(&result).to_owned(),
            structured: result.structured_content,
            elapsed: started.elapsed(),
        });
        self.transcript.last().expect("just pushed")
    }

    async fn ok(&mut self, tool: &'static str, arguments: Value) -> &Outcome {
        let outcome = self.call(tool, arguments).await;
        assert!(!outcome.is_error, "{tool} failed: {}", outcome.text);
        outcome
    }

    /// Every tool once, the way a first conversation would use them.
    /// Nothing is asserted: the caller decides what each world must give.
    async fn tour(&mut self) {
        self.call("get_profile", json!({})).await;
        self.call("get_library", json!({ "limit": 5 })).await;
        self.call("get_recent_activity", json!({})).await;
        self.call("get_taste_profile", json!({})).await;
        self.call("get_taste_profile", json!({ "depth": "full" }))
            .await;
        self.call("search_games", json!({ "query": "portal" }))
            .await;
        self.call("get_game", json!({ "game": PORTAL_2 })).await;
        self.call("get_game", json!({ "game": "Portal 2" })).await;
        self.call(
            "get_buy_advice",
            json!({ "games": [CYBERPUNK, "Portal 2"] }),
        )
        .await;
        self.call("get_wishlist", json!({})).await;
        self.call("find_deals", json!({})).await;
        self.call("recommend_games", json!({})).await;
        self.call(
            "save_memory",
            json!({ "text": "Never more than 30 dollars", "rule": { "type": "budget", "max_price": 30, "currency": "USD" } }),
        )
        .await;
        self.call(
            "save_memory",
            json!({ "text": "I avoid horror", "rule": { "type": "taste", "subject": "Horror", "sentiment": "avoid" } }),
        )
        .await;
        let saved = self
            .call(
                "save_memory",
                json!({ "text": "Loved Portal 2", "rule": { "type": "game_feedback", "game": "Portal 2", "verdict": "loved" } }),
            )
            .await;
        let id = saved
            .structured
            .as_ref()
            .and_then(|saved| saved["memory"]["id"].as_str().map(str::to_owned));
        self.call("list_memories", json!({})).await;
        self.call(
            "recommend_games",
            json!({ "sources": ["store", "wishlist"] }),
        )
        .await;
        if let Some(id) = id {
            self.call(
                "update_memory",
                json!({ "id": id, "text": "Adored Portal 2" }),
            )
            .await;
            self.call("delete_memory", json!({ "id": id })).await;
        }
        self.call(
            "delete_all_memories",
            json!({ "confirm": "delete all my memories" }),
        )
        .await;
    }

    fn outcome(&self, tool: &str) -> &Outcome {
        self.transcript
            .iter()
            .find(|outcome| outcome.tool == tool)
            .unwrap_or_else(|| panic!("{tool} was called"))
    }

    fn errors(&self) -> Vec<String> {
        self.transcript
            .iter()
            .filter(|outcome| outcome.is_error)
            .map(|outcome| format!("{} {}: {}", outcome.tool, outcome.arguments, outcome.text))
            .collect()
    }

    fn dump(&self, name: &str) {
        let mut out = String::new();
        for outcome in &self.transcript {
            let _ = writeln!(
                out,
                "=== {} {} [{}; {} ms]\n{}\n--- structured\n{}\n",
                outcome.tool,
                outcome.arguments,
                if outcome.is_error { "ERROR" } else { "ok" },
                outcome.elapsed.as_millis(),
                outcome.text,
                outcome
                    .structured
                    .as_ref()
                    .map(|value| serde_json::to_string_pretty(value).unwrap_or_default())
                    .unwrap_or_default(),
            );
        }
        evidence(name, &out);
    }
}

// ---------------------------------------------------------------------------
// 1. Every Advisor method and every tool on an ordinary account
// ---------------------------------------------------------------------------

#[tokio::test]
async fn advisor_answers_every_method() {
    let rig = Rig::start(Setup {
        world: small_world(),
        itad_key: true,
        ..Setup::default()
    })
    .await;
    let (advisor, user) = (rig.advisor.clone(), rig.user);

    let profile = advisor.profile(user).await.expect("profile");
    assert_eq!(profile.library.as_ref().map(|l| l.total_games), Some(40));
    let page = advisor
        .library(user, &LibraryQuery::default())
        .await
        .expect("library");
    assert_eq!(page.total_matching, 40);
    advisor
        .recent_activity(user)
        .await
        .expect("recent activity");
    let quick = advisor
        .taste_profile(user, AnalysisDepth::Quick, &NoProgress)
        .await
        .expect("quick taste");
    assert!(!quick.likes.is_empty(), "a played library yields likes");
    advisor
        .taste_profile(user, AnalysisDepth::Full, &NoProgress)
        .await
        .expect("full taste");
    let hits = advisor
        .search_games(user, "portal", 5)
        .await
        .expect("search");
    assert_eq!(hits.first().map(|hit| hit.app_id), Some(AppId(PORTAL_2)));
    let report = advisor.game(user, AppId(CYBERPUNK)).await.expect("game");
    assert!(
        report.price_history.is_some(),
        "the tracker knows this game"
    );
    let advice = advisor
        .buy_advice(user, &[AppId(CYBERPUNK), AppId(PORTAL_2)])
        .await
        .expect("buy advice");
    assert_eq!(advice.advice.len(), 2);
    assert!(advice.unanswered.is_empty() && !advice.degraded);
    let wishlist = advisor.wishlist(user, 20).await.expect("wishlist");
    assert_eq!(wishlist.total, 3);
    advisor
        .deals(user, &DealRequest::default())
        .await
        .expect("deals");
    let set = advisor
        .recommend(user, &RecommendRequest::default(), &NoProgress)
        .await
        .expect("recommend");
    assert!(!set.items.is_empty(), "caveats: {:?}", set.caveats);

    let saved = advisor
        .remember(
            user,
            note(Rule::Taste {
                subject: "Horror".into(),
                sentiment: Sentiment::Avoid,
            }),
        )
        .await
        .expect("remember");
    assert_eq!(
        advisor
            .memories(user, &MemoryFilter::default())
            .await
            .expect("memories")
            .len(),
        1
    );
    advisor
        .update_memory(
            user,
            &saved.memory.id,
            MemoryPatch {
                text: Some("No horror at all".into()),
                ..MemoryPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("exists");
    advisor
        .forget(user, &saved.memory.id)
        .await
        .expect("forget")
        .expect("existed");
    assert_eq!(advisor.forget_everything(user).await.expect("wipe"), 0);
}

#[tokio::test]
async fn every_tool_answers_on_an_ordinary_account() {
    let rig = Rig::start(Setup {
        world: small_world(),
        itad_key: true,
        ..Setup::default()
    })
    .await;
    let mut session = Session::start(&rig).await;
    session.tour().await;
    session.dump("tour_ordinary.txt");
    assert!(session.errors().is_empty(), "{:#?}", session.errors());
    let slowest = session
        .transcript
        .iter()
        .max_by_key(|outcome| outcome.elapsed)
        .expect("calls were made");
    assert!(
        slowest.elapsed < Duration::from_secs(5),
        "{} took {:?} on a 40-game library",
        slowest.tool,
        slowest.elapsed
    );
}

// ---------------------------------------------------------------------------
// 2. Degraded accounts and configurations
// ---------------------------------------------------------------------------

#[tokio::test]
async fn private_library_every_tool_explains_or_degrades() {
    let mut world = small_world();
    world.library = None;
    let rig = Rig::start(Setup {
        world,
        ..Setup::default()
    })
    .await;
    let mut session = Session::start(&rig).await;
    session.tour().await;
    session.dump("tour_private.txt");

    // The tools about the library itself explain the privacy setting...
    for tool in ["get_library", "get_recent_activity", "get_taste_profile"] {
        let outcome = session.outcome(tool);
        assert!(outcome.is_error, "{tool}: {}", outcome.text);
        assert!(
            outcome.text.contains("Game details"),
            "{tool}: {}",
            outcome.text
        );
    }
    // ...and everything else still answers.
    for tool in [
        "get_profile",
        "search_games",
        "get_game",
        "get_buy_advice",
        "get_wishlist",
        "find_deals",
        "recommend_games",
        "save_memory",
        "list_memories",
    ] {
        let outcome = session.outcome(tool);
        assert!(!outcome.is_error, "{tool}: {}", outcome.text);
    }
    assert!(
        session.outcome("get_buy_advice").text.contains("private"),
        "buy advice names the private library"
    );
}

/// "Private" is an answer, not a failure: it should be remembered for the
/// five minutes any other answer about the player is.
#[tokio::test]
async fn private_library_is_not_asked_again_on_every_call() {
    let mut world = small_world();
    world.library = None;
    let rig = Rig::start(Setup {
        world,
        ..Setup::default()
    })
    .await;
    let started = Instant::now();
    for _ in 0..12 {
        rig.advisor
            .buy_advice(rig.user, &[AppId(CYBERPUNK)])
            .await
            .expect("advice");
    }
    let elapsed = started.elapsed();
    let traffic = rig.steam.drain().await;
    let line = format!(
        "12 x get_buy_advice for one game, private library: {:.2} s, {}",
        elapsed.as_secs_f64(),
        traffic.summary()
    );
    evidence("private_repeat.txt", &line);
    println!("{line}");
    assert!(
        traffic.web_api() <= 6 && elapsed < Duration::from_secs(2),
        "every call asks Steam again whether the library and wishlist are still private:\n{line}"
    );
}

/// The sentence every list of store games carries on a server without a
/// Steam Web API key.
const NO_KEY_LIST: &str = "No Steam Web API key is set (STEAM_API_KEY), so your library is unknown: games you own are not filtered out and nothing is ranked by your play history.";

/// Where a key comes from; every error about the missing key says it.
const KEY_PAGE: &str = "https://steamcommunity.com/dev/apikey";

/// The ordinary account, with one more game in the library: Cyberpunk,
/// which is on sale on the store front. A server with a key leaves it
/// out of every offer; a server without one cannot know.
fn world_owning_a_featured_game() -> World {
    let mut world = small_world();
    world.wishlist = vec![500_001, 500_002];
    world
        .library
        .as_mut()
        .expect("a public library")
        .push(Owned {
            app: CYBERPUNK,
            name: "Cyberpunk 2077".to_owned(),
            minutes: 600,
            minutes_2weeks: 0,
            last_played: NOW - 86_400,
        });
    world
}

/// A server without a Steam Web API key, with a price tracker.
async fn keyless(world: World) -> Rig {
    Rig::start(Setup {
        world,
        steam_key: false,
        itad_key: true,
        ..Setup::default()
    })
    .await
}

fn strings(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// The app ids of the games in a list result (`items[].game.app_id`).
fn offered(structured: &Value) -> Vec<u64> {
    structured["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["game"]["app_id"].as_u64())
        .collect()
}

fn assert_names_the_key(outcome: &Outcome) {
    assert!(outcome.is_error, "{}: {}", outcome.tool, outcome.text);
    for needle in ["STEAM_API_KEY", KEY_PAGE, "search_games"] {
        assert!(
            outcome.text.contains(needle),
            "{} {} must say `{needle}`: {}",
            outcome.tool,
            outcome.arguments,
            outcome.text
        );
    }
}

#[tokio::test]
async fn without_a_steam_key_store_tools_work_and_the_rest_say_what_is_missing() {
    let rig = Rig::start(Setup {
        world: small_world(),
        steam_key: false,
        ..Setup::default()
    })
    .await;
    let mut session = Session::start(&rig).await;
    session.tour().await;
    session.dump("tour_no_key.txt");

    // What is about the account says which setting is missing, where a
    // key comes from, and what still works.
    for tool in [
        "get_profile",
        "get_library",
        "get_recent_activity",
        "get_taste_profile",
        "get_wishlist",
    ] {
        let outcome = session.outcome(tool);
        assert!(
            outcome.text.contains("missing configuration"),
            "{tool}: {}",
            outcome.text
        );
        assert_names_the_key(outcome);
    }
    // `--help` promises: "store search, game details and deals work without it".
    // A server without a key is a store-only server, not a broken one.
    for tool in [
        "search_games",
        "get_game",
        "get_buy_advice",
        "find_deals",
        "recommend_games",
        "save_memory",
        "list_memories",
        "update_memory",
        "delete_memory",
        "delete_all_memories",
    ] {
        let outcome = session.outcome(tool);
        assert!(!outcome.is_error, "{tool}: {}", outcome.text);
    }
    for tool in ["find_deals", "recommend_games"] {
        let outcome = session.outcome(tool);
        assert!(
            outcome.text.contains(NO_KEY_LIST),
            "{tool} must say that ownership is unknown: {}",
            outcome.text
        );
    }
    // Nothing reads like an outage of something that was never there.
    for outcome in &session.transcript {
        for outage in [
            "library could not be loaded",
            "wishlist could not be loaded",
            "profile could not be loaded",
            "not configured",
        ] {
            assert!(
                !outcome.text.contains(outage),
                "{} {} says `{outage}`: {}",
                outcome.tool,
                outcome.arguments,
                outcome.text
            );
        }
    }
    // No request may have carried a key.
    let traffic = rig.steam.drain().await;
    assert!(
        traffic
            .requests
            .iter()
            .all(|request| !request.headers.contains_key("x-webapi-key")),
        "a key header was sent without a key"
    );
}

#[tokio::test]
async fn without_a_steam_key_find_deals_answers_from_the_store() {
    // With a key, the owned game is not offered.
    let with_key = Rig::start(Setup {
        world: world_owning_a_featured_game(),
        ..Setup::default()
    })
    .await;
    let mut session = Session::start(&with_key).await;
    let deals = session.ok("find_deals", json!({})).await;
    let structured = deals.structured.as_ref().expect("structured");
    assert!(!offered(structured).contains(&u64::from(CYBERPUNK)));
    assert!(!deals.text.contains("STEAM_API_KEY"), "{}", deals.text);

    let rig = keyless(world_owning_a_featured_game()).await;
    let mut session = Session::start(&rig).await;

    // Every source: the store front answers, the wishlist says it needs
    // the key, and the call does not fail.
    let deals = session.ok("find_deals", json!({})).await;
    let structured = deals.structured.as_ref().expect("structured");
    assert_eq!(structured["degraded"], json!(true));
    assert_eq!(
        strings(&structured["caveats"])[..2],
        [
            NO_KEY_LIST,
            "The wishlist needs that key, so only store games are included."
        ]
    );
    assert!(
        deals.text.starts_with("Partial result:") && deals.text.contains(NO_KEY_LIST),
        "{}",
        deals.text
    );
    // The owned game is offered, and not called owned: nothing is known.
    let items = structured["items"].as_array().expect("items");
    let cyberpunk = items
        .iter()
        .find(|item| item["game"]["app_id"] == json!(CYBERPUNK))
        .unwrap_or_else(|| panic!("the owned game is not filtered out: {}", deals.text));
    assert!(cyberpunk["game"].get("owned").is_none());
    assert!(items.iter().all(|item| item.get("taste_score").is_none()));

    // The store front alone: the one sentence about the library.
    let deals = session
        .ok("find_deals", json!({ "include_wishlist": false }))
        .await;
    let structured = deals.structured.as_ref().expect("structured");
    assert!(!offered(structured).is_empty());
    let caveats = strings(&structured["caveats"]);
    assert_eq!(caveats[0], NO_KEY_LIST);
    assert!(
        caveats.iter().all(|c| !c.contains("wishlist")),
        "{caveats:?}"
    );

    // The wishlist alone needs the key: an error that names it.
    let deals = session
        .call("find_deals", json!({ "include_store": false }))
        .await;
    assert_names_the_key(deals);

    // Saved rules are the server's own data and still apply.
    session
        .ok(
            "save_memory",
            json!({ "text": "Never more than 10 dollars", "rule": { "type": "budget", "max_price": 10, "currency": "USD" } }),
        )
        .await;
    let deals = session
        .ok("find_deals", json!({ "include_wishlist": false }))
        .await;
    let items = deals.structured.as_ref().expect("structured")["items"]
        .as_array()
        .expect("items")
        .clone();
    assert!(!items.is_empty(), "{}", deals.text);
    for item in &items {
        let price = item["game"]["price"]["final_cents"]
            .as_u64()
            .expect("price");
        assert!(price <= 1000, "over the saved budget: {item}");
    }
}

/// The store is all a server without a key has. When it is down, the
/// answer is the outage, which passes, and not the key.
#[tokio::test]
async fn without_a_steam_key_a_store_outage_is_named_as_the_outage() {
    let rig = keyless(small_world()).await;
    {
        let mut world = rig.steam.edit();
        world.broken.insert(e2e_support::FEATURED, 503);
        world.broken.insert(e2e_support::MOST_PLAYED, 503);
    }
    let mut session = Session::start(&rig).await;
    for (tool, arguments) in [
        ("find_deals", json!({})),
        ("find_deals", json!({ "include_wishlist": false })),
        ("recommend_games", json!({})),
        ("recommend_games", json!({ "sources": ["store"] })),
    ] {
        let outcome = session.call(tool, arguments).await;
        assert!(outcome.is_error, "{tool}: {}", outcome.text);
        assert!(
            outcome.text.contains("Steam store request failed")
                && outcome.text.contains("retry")
                && !outcome.text.contains("missing configuration"),
            "{tool} {}: {}",
            outcome.arguments,
            outcome.text
        );
    }
}

#[tokio::test]
async fn without_a_steam_key_recommend_games_answers_from_the_store() {
    let with_key = Rig::start(Setup {
        world: world_owning_a_featured_game(),
        ..Setup::default()
    })
    .await;
    let mut session = Session::start(&with_key).await;
    let picks = session
        .ok(
            "recommend_games",
            json!({ "sources": ["store"], "limit": 20 }),
        )
        .await;
    let structured = picks.structured.as_ref().expect("structured");
    assert!(!offered(structured).contains(&u64::from(CYBERPUNK)));

    let rig = keyless(world_owning_a_featured_game()).await;
    let mut session = Session::start(&rig).await;

    // Every source: the store answers, the backlog and the wishlist say
    // that they need the key, and the call does not fail.
    let picks = session.ok("recommend_games", json!({ "limit": 20 })).await;
    let structured = picks.structured.as_ref().expect("structured");
    assert_eq!(structured["degraded"], json!(true));
    assert_eq!(
        strings(&structured["caveats"]),
        [
            NO_KEY_LIST,
            "The backlog and the wishlist need that key, so only store games are included."
        ]
    );
    assert!(
        picks.text.starts_with("Partial result:") && picks.text.contains(NO_KEY_LIST),
        "{}",
        picks.text
    );
    let items = structured["items"].as_array().expect("items");
    assert!(!items.is_empty());
    assert!(items.iter().all(|item| item["source"] == json!("store")));
    // The owned game is offered, and not called owned: nothing is known.
    let cyberpunk = items
        .iter()
        .find(|item| item["game"]["app_id"] == json!(CYBERPUNK))
        .unwrap_or_else(|| panic!("the owned game is not filtered out: {}", picks.text));
    assert!(cyberpunk["game"].get("owned").is_none());
    assert_eq!(structured["coverage"]["played_games"], json!(0));

    // The store alone: the one sentence about the library.
    let picks = session
        .ok(
            "recommend_games",
            json!({ "sources": ["store"], "allow_repeats": true }),
        )
        .await;
    let structured = picks.structured.as_ref().expect("structured");
    assert!(!offered(structured).is_empty());
    assert_eq!(strings(&structured["caveats"]), [NO_KEY_LIST]);

    // Sources that only the account has: an error that names the key.
    for sources in [
        json!(["backlog"]),
        json!(["wishlist"]),
        json!(["backlog", "wishlist"]),
    ] {
        let picks = session
            .call("recommend_games", json!({ "sources": sources }))
            .await;
        assert_names_the_key(picks);
    }

    // Saved rules are the server's own data and still apply.
    session
        .ok(
            "save_memory",
            json!({ "text": "Never more than 10 dollars", "rule": { "type": "budget", "max_price": 10, "currency": "USD" } }),
        )
        .await;
    let picks = session
        .ok(
            "recommend_games",
            json!({ "sources": ["store"], "allow_repeats": true, "limit": 20 }),
        )
        .await;
    let items = picks.structured.as_ref().expect("structured")["items"]
        .as_array()
        .expect("items")
        .clone();
    assert!(!items.is_empty(), "{}", picks.text);
    for item in &items {
        let price = item["game"]["price"]["final_cents"]
            .as_u64()
            .expect("price");
        assert!(price <= 1000, "over the saved budget: {item}");
    }
}

#[tokio::test]
async fn without_a_steam_key_buy_advice_answers_and_marks_what_is_missing() {
    let rig = keyless(world_owning_a_featured_game()).await;
    let mut session = Session::start(&rig).await;

    let advice = session
        .ok("get_buy_advice", json!({ "games": [CYBERPUNK] }))
        .await;
    let structured = advice.structured.as_ref().expect("structured");
    let item = &structured["advice"][0];
    assert_eq!(
        strings(&item["missing"]),
        [
            "Ownership could not be checked: no Steam Web API key is set (STEAM_API_KEY), so you may already own this game.",
            "Play history: no Steam Web API key is set (STEAM_API_KEY), so the taste fit could not be judged.",
        ]
    );
    // The user owns the game; the server cannot know and does not guess.
    assert_ne!(item["verdict"], json!("already_owned"));
    assert!(item["game"].get("owned").is_none());
    assert!(item.get("taste").is_none());
    // The store page, the reviews and the price history are all used.
    let signals: Vec<&str> = item["factors"]
        .as_array()
        .expect("factors")
        .iter()
        .filter_map(|factor| factor["signal"].as_str())
        .collect();
    for signal in ["price", "reviews", "price_history"] {
        assert!(signals.contains(&signal), "{signal} in {signals:?}");
    }
    assert!(item.get("price_history").is_some());
    assert!(
        advice.text.contains("Data that was unavailable:\n- Ownership could not be checked: no Steam Web API key is set (STEAM_API_KEY)"),
        "{}",
        advice.text
    );

    // The facts about a game come the same way.
    let report = session.ok("get_game", json!({ "game": CYBERPUNK })).await;
    let structured = report.structured.as_ref().expect("structured");
    assert_eq!(structured["library_unknown"], json!(true));
    assert_eq!(
        strings(&structured["caveats"])[0],
        "No Steam Web API key is set (STEAM_API_KEY), so your library is unknown: whether you own this game and how it fits your taste cannot be said."
    );
    assert!(
        report.text.contains("User: ownership unknown") && !report.text.contains("does not own"),
        "{}",
        report.text
    );
    assert!(structured.get("price_history").is_some());

    // Search needs nothing but the store.
    let search = session
        .ok("search_games", json!({ "query": "portal" }))
        .await;
    assert!(!search.text.contains("STEAM_API_KEY"), "{}", search.text);
}

/// Collects what is logged on this thread.
#[derive(Clone, Default)]
struct LogCapture(Arc<std::sync::Mutex<Vec<u8>>>);

impl LogCapture {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("lock")).into_owned()
    }
}

impl std::io::Write for LogCapture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The missing key is said once, when the server starts. A call does not
/// repeat it as a warning: a log full of them would bury real failures.
#[tokio::test]
async fn without_a_steam_key_calls_do_not_fill_the_log_with_warnings() {
    let rig = Rig::start(Setup {
        world: small_world(),
        steam_key: false,
        ..Setup::default()
    })
    .await;
    let mut session = Session::start(&rig).await;

    let log = LogCapture::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    // This test's runtime has one thread, so the server's tasks log here.
    let guard = tracing::subscriber::set_default(subscriber);
    session.tour().await;
    drop(guard);

    let text = log.text();
    let loud: Vec<&str> = text
        .lines()
        .filter(|line| line.contains(" WARN ") || line.contains(" ERROR "))
        .collect();
    assert!(loud.is_empty(), "{loud:#?}");
    // It is still in the log for whoever asks for detail.
    assert!(
        text.lines()
            .any(|line| line.contains("DEBUG") && line.contains("STEAM_API_KEY")),
        "{text}"
    );
}

#[tokio::test]
async fn without_a_price_tracker_advice_says_so_and_with_one_it_uses_it() {
    let without = Rig::start(Setup {
        world: small_world(),
        ..Setup::default()
    })
    .await;
    let advice = without
        .advisor
        .buy_advice(without.user, &[AppId(CYBERPUNK)])
        .await
        .expect("advice")
        .advice;
    assert!(advice[0].price_history.is_none());
    assert!(
        advice[0]
            .missing
            .iter()
            .any(|m| m.contains("no price tracker")),
        "{:?}",
        advice[0].missing
    );

    let with = Rig::start(Setup {
        world: small_world(),
        itad_key: true,
        ..Setup::default()
    })
    .await;
    let advice = with
        .advisor
        .buy_advice(with.user, &[AppId(CYBERPUNK)])
        .await
        .expect("advice")
        .advice;
    let history = advice[0].price_history.as_ref().expect("history");
    assert_eq!(history.steam_low.as_ref().map(|low| low.cents), Some(1799));
}

// ---------------------------------------------------------------------------
// 3. Scale: a thousand owned games against the production rate limits
// ---------------------------------------------------------------------------

struct Measured {
    label: &'static str,
    elapsed: Duration,
    traffic: e2e_support::Traffic,
    note: String,
}

fn report(rows: &[Measured]) -> String {
    let mut out = String::new();
    for row in rows {
        let _ = writeln!(
            out,
            "{:<44} {:>7.2} s  {}  {}",
            row.label,
            row.elapsed.as_secs_f64(),
            row.traffic.summary(),
            row.note
        );
    }
    out
}

/// Cold and warm cost of the two expensive tools on a 1,000-game library,
/// with the production retry policy and rate limits. The counts are
/// regression guards: the ceilings sit just above what the calls cost
/// today, so that a change that makes them cost more has to say so here.
#[tokio::test]
async fn scale_thousand_games_cost_of_recommend_and_taste() {
    let mut rows = Vec::new();

    // --- recommend_games, cold then warm, on a fresh process -------------
    let rig = Rig::start(Setup {
        world: small_world().with_library(10_000, 1_000),
        pace: Pace::Production,
        ..Setup::default()
    })
    .await;
    let request = RecommendRequest::default();
    // The backlog of a large library is examined over a few calls; each
    // says how far that has got. Call until it is done, then once more.
    let mut backlog_done_after = None;
    for (call, label) in [
        "recommend_games cold",
        "recommend_games warm",
        "recommend_games third",
        "recommend_games fourth",
        "recommend_games fifth",
    ]
    .into_iter()
    .enumerate()
    {
        let started = Instant::now();
        let set = rig
            .advisor
            .recommend(rig.user, &request, &NoProgress)
            .await
            .expect("recommend");
        assert!(!set.degraded, "{label}: {:?}", set.caveats);
        assert!(set.coverage.complete, "{label}: {:?}", set.coverage);
        let backlog = set.backlog.expect("a backlog request states its coverage");
        if backlog.examined == backlog.total {
            backlog_done_after.get_or_insert(call + 1);
        }
        rows.push(Measured {
            label,
            elapsed: started.elapsed(),
            traffic: rig.steam.drain().await,
            note: format!(
                "items={} backlog={}/{} caveats={:?}",
                set.items.len(),
                backlog.examined,
                backlog.total,
                set.caveats
            ),
        });
    }

    // --- get_taste_profile quick and full, each cold then warm -----------
    for (depth, cold, warm) in [
        (AnalysisDepth::Quick, "taste quick cold", "taste quick warm"),
        (AnalysisDepth::Full, "taste full cold", "taste full warm"),
    ] {
        let rig = Rig::start(Setup {
            world: small_world().with_library(10_000, 1_000),
            pace: Pace::Production,
            ..Setup::default()
        })
        .await;
        for label in [cold, warm] {
            let started = Instant::now();
            let profile = rig
                .advisor
                .taste_profile(rig.user, depth, &NoProgress)
                .await
                .expect("taste");
            // A quick analysis is a sample by design, which is not the
            // same as an incomplete answer.
            assert!(profile.coverage.complete, "{label}: {:?}", profile.coverage);
            assert_eq!(
                profile.coverage.sampled.is_some(),
                depth == AnalysisDepth::Quick,
                "{label}: {:?}",
                profile.coverage
            );
            rows.push(Measured {
                label,
                elapsed: started.elapsed(),
                traffic: rig.steam.drain().await,
                note: format!(
                    "analysed={} complete={} sampled={:?}",
                    profile.coverage.games_with_metadata,
                    profile.coverage.complete,
                    profile.coverage.sampled
                ),
            });
        }
    }

    let table = report(&rows);
    evidence("scale_1000.txt", &table);
    println!("{table}");

    let by_label: BTreeMap<&str, &Measured> = rows.iter().map(|row| (row.label, row)).collect();
    let cost = |label: &str| {
        let traffic = &by_label[label].traffic;
        (traffic.total(), traffic.count(GET_ITEMS))
    };

    // Cold: the account (library, wishlist, profile), the store's lists
    // and the tag dictionary once each, then store pages in batches of 50:
    // the most played games, the candidates, and a first slice of the
    // backlog. Measured: 15 requests, 8 of them batches.
    let (total, batches) = cost("recommend_games cold");
    assert!(total <= 18 && batches <= 10, "{table}");
    // Warm: nothing but the next slice of the backlog (240 games at most,
    // which is five batches, plus the candidates that slice brings up).
    // Measured: 6 requests.
    let (total, batches) = cost("recommend_games warm");
    assert!(total <= 7 && total == batches, "{table}");
    // The whole backlog has been examined within three calls, and from
    // then on a warm call needs nothing from Steam: the library is cached
    // for five minutes and store pages for an hour.
    assert!(
        backlog_done_after.is_some_and(|calls| calls <= 3),
        "{backlog_done_after:?}\n{table}"
    );
    for after in ["recommend_games fourth", "recommend_games fifth"] {
        assert_eq!(cost(after).0, 0, "{after}: {table}");
    }
    // The design promises "most calls finish in a second or two".
    assert!(
        by_label["recommend_games cold"].elapsed < Duration::from_secs(3),
        "{table}"
    );

    // A quick analysis looks at the 150 most played games: 3 batches.
    // Measured: 7 requests.
    let (total, batches) = cost("taste quick cold");
    assert!(total <= 8 && batches == 3, "{table}");
    // A full analysis fetches only played games with taste evidence (>= 2 h;
    // 468 of the 700 played games here): 10 batches, 14 requests total.
    let (total, batches) = cost("taste full cold");
    assert!(total <= 15 && batches == 10, "{table}");
    assert!(
        by_label["taste full cold"].elapsed < Duration::from_secs(10),
        "{table}"
    );
    for warm in ["taste quick warm", "taste full warm"] {
        assert_eq!(cost(warm).0, 0, "{warm}: {table}");
    }
}

/// A full analysis of a library large enough to drain the Web API bucket:
/// every batch after the burst waits for a token.
#[tokio::test]
async fn scale_three_thousand_played_games_full_analysis() {
    let world = World {
        library: Some(
            (0..3_000u32)
                .map(|index| Owned {
                    app: 20_000 + index,
                    name: format!("Game {index}"),
                    minutes: 600,
                    minutes_2weeks: 0,
                    last_played: NOW - 86_400,
                })
                .collect(),
        ),
        ..World::default()
    };
    let rig = Rig::start(Setup {
        world,
        pace: Pace::Production,
        ..Setup::default()
    })
    .await;
    let started = Instant::now();
    let profile = rig
        .advisor
        .taste_profile(rig.user, AnalysisDepth::Full, &NoProgress)
        .await
        .expect("taste");
    let elapsed = started.elapsed();
    let traffic = rig.steam.drain().await;
    let line = format!(
        "taste full cold, 3000 played: {:.2} s, {}, analysed={} complete={}",
        elapsed.as_secs_f64(),
        traffic.summary(),
        profile.coverage.games_with_metadata,
        profile.coverage.complete
    );
    evidence("scale_3000.txt", &line);
    println!("{line}");
    assert_eq!(traffic.count(GET_ITEMS), 60, "{line}");
    assert!(profile.coverage.complete, "{line}");
}

/// Models call tools in parallel. Three cold calls at once must not turn
/// into rate-limit failures inside the server.
#[tokio::test]
async fn scale_parallel_cold_calls_do_not_trip_the_limiter() {
    let rig = Rig::start(Setup {
        world: small_world().with_library(10_000, 1_000),
        pace: Pace::Production,
        ..Setup::default()
    })
    .await;
    let request = RecommendRequest::default();
    let deal_request = DealRequest::default();
    let started = Instant::now();
    let (taste, set, deals) = tokio::join!(
        rig.advisor
            .taste_profile(rig.user, AnalysisDepth::Full, &NoProgress),
        rig.advisor.recommend(rig.user, &request, &NoProgress),
        rig.advisor.deals(rig.user, &deal_request),
    );
    let elapsed = started.elapsed();
    let traffic = rig.steam.drain().await;
    let (taste, set, deals) = (
        taste.expect("taste"),
        set.expect("recommend"),
        deals.expect("deals"),
    );
    let line = format!(
        "parallel taste(full)+recommend+deals cold, 1000 games: {:.2} s, {}\n taste complete={} analysed={}\n recommend caveats={:?}\n deals caveats={:?}",
        elapsed.as_secs_f64(),
        traffic.summary(),
        taste.coverage.complete,
        taste.coverage.games_with_metadata,
        set.caveats,
        deals.caveats
    );
    evidence("scale_parallel.txt", &line);
    println!("{line}");
    assert!(taste.coverage.complete, "{line}");
    assert!(
        !set.caveats
            .iter()
            .chain(&deals.caveats)
            .any(|c| c.contains("rate limit")),
        "{line}"
    );
}

/// Hosted mode: several users arrive cold at once. All of them share the
/// one Web API limiter (burst 20, 1/s, give up after 10 s in the queue).
/// The fake serves the same library to everyone and the client does not
/// deduplicate in-flight lookups, so four calls for one user cost the same
/// requests as four users with libraries of that size.
#[tokio::test]
async fn scale_four_cold_users_at_once_are_not_failed_by_our_own_limiter() {
    let rig = Rig::start(Setup {
        world: small_world().with_library(10_000, 1_000),
        pace: Pace::Production,
        ..Setup::default()
    })
    .await;
    let started = Instant::now();
    let calls = (0..4).map(|_| {
        let advisor = rig.advisor.clone();
        let user = rig.user;
        async move {
            advisor
                .taste_profile(user, AnalysisDepth::Full, &NoProgress)
                .await
        }
    });
    let outcomes = futures_util::future::join_all(calls).await;
    let elapsed = started.elapsed();
    let traffic = rig.steam.drain().await;
    let mut line = format!(
        "4 concurrent cold full analyses, 700 played games each: {:.2} s, {}\n",
        elapsed.as_secs_f64(),
        traffic.summary()
    );
    for outcome in &outcomes {
        match outcome {
            Ok(profile) => {
                let _ = writeln!(
                    line,
                    " ok: analysed={} complete={}",
                    profile.coverage.games_with_metadata, profile.coverage.complete
                );
            }
            Err(error) => {
                let _ = writeln!(line, " error: {error}");
            }
        }
    }
    evidence("scale_four_users.txt", &line);
    println!("{line}");
    for outcome in outcomes {
        let profile = outcome.unwrap_or_else(|error| panic!("{error}\n{line}"));
        assert!(
            profile.coverage.complete,
            "Steam answered every request, yet the analysis is incomplete because the client's \
             own limiter refused to queue for more than 10 s:\n{line}"
        );
    }
}

// ---------------------------------------------------------------------------
// 4. What the advisor makes of the store's less ordinary answers
// ---------------------------------------------------------------------------

/// Steam publishes a rounded percentage; the client reconstructs counts
/// from it and the core compares the unrounded ratio of those counts.
#[tokio::test]
async fn min_review_rule_agrees_with_the_percentage_steam_shows() {
    let mut world = small_world();
    let mut item = synthetic_item(700_001);
    item["reviews"]["summary_filtered"] = json!({
        "review_count": 999, "percent_positive": 80, "review_score_label": "Very Positive"
    });
    world.items.insert(700_001, item);
    let rig = Rig::start(Setup {
        world,
        ..Setup::default()
    })
    .await;
    rig.advisor
        .remember(rig.user, note(Rule::MinReviewScore { percent: 80 }))
        .await
        .expect("remember");
    let advice = rig
        .advisor
        .buy_advice(rig.user, &[AppId(700_001)])
        .await
        .expect("advice")
        .advice;
    let details: Vec<&str> = advice[0]
        .factors
        .iter()
        .map(|f| f.detail.as_str())
        .collect();
    assert_ne!(
        advice[0].verdict,
        Verdict::Skip,
        "a game Steam shows at 80% fails a minimum of 80%: {details:?}"
    );
}

/// When `GetItems` fails, the client falls back to the per-app endpoint,
/// for at most 10 apps per call. Apps beyond that cap were not looked up
/// at all: they must be reported as not loaded, never as nonexistent, and
/// nothing may be remembered about them.
///
/// (An app that a *successful* `GetItems` answer leaves out is a different
/// matter: there the store has spoken, and the app has no page. See
/// `delisted_library_games_do_not_starve_the_store_host`.)
#[tokio::test]
async fn apps_beyond_the_fallback_cap_are_not_declared_nonexistent() {
    let mut world = small_world();
    let wished: Vec<u32> = (800_000..800_015).collect();
    world.wishlist = wished.clone();
    let rig = Rig::start(Setup {
        world,
        ..Setup::default()
    })
    .await;
    // The library's pages are known from an earlier call.
    rig.advisor
        .taste_profile(rig.user, AnalysisDepth::Full, &NoProgress)
        .await
        .expect("taste");
    rig.steam.edit().broken.insert(GET_ITEMS, 503);
    rig.steam.drain().await;

    let view = rig.advisor.wishlist(rig.user, 100).await.expect("wishlist");
    let traffic = rig.steam.drain().await;
    let line = format!(
        "wishlist of 15 apps while GetItems is down: {} shown, {} not loaded, {} not on the store, caveats {:?}, {}",
        view.items.len(),
        view.not_loaded.len(),
        view.not_on_store.len(),
        view.caveats,
        traffic.summary()
    );
    evidence("fallback_cap.txt", &line);
    assert_eq!(view.not_loaded.len(), 15, "{line}");
    assert!(
        view.not_on_store.is_empty(),
        "apps that were never looked up are reported as gone from the store:\n{line}"
    );
    assert!(view.degraded, "{line}");
    assert_eq!(view.total, 15, "{line}");
    assert!(
        view.caveats
            .iter()
            .any(|caveat| caveat.contains("15 wishlist entries could not be loaded right now")),
        "{line}"
    );
    assert_eq!(traffic.count(APPDETAILS), 0, "{line}");

    // One game at a time fits the fallback and is answered from it.
    for app in &wished[..3] {
        match rig.advisor.game(rig.user, AppId(*app)).await {
            Ok(report) => assert_eq!(report.game.app_id, AppId(*app)),
            Err(error) => panic!("app {app}: {error}\n{line}"),
        }
    }

    // Steam is back: every entry is there. Nothing was remembered as
    // nonexistent in the meantime.
    rig.steam.edit().broken.remove(GET_ITEMS);
    let view = rig.advisor.wishlist(rig.user, 100).await.expect("wishlist");
    assert_eq!(view.items.len(), 15, "{:?}", view.caveats);
    assert!(view.not_loaded.is_empty() && view.not_on_store.is_empty());
    assert!(!view.degraded, "{:?}", view.caveats);
}

/// During an outage the cached catalog answers with what it has. The
/// advisor must not read "not in the answer" as "does not exist".
#[tokio::test]
async fn an_outage_is_not_reported_as_unknown_app() {
    let rig = Rig::start(Setup {
        world: small_world(),
        ..Setup::default()
    })
    .await;
    rig.advisor
        .buy_advice(rig.user, &[AppId(CYBERPUNK)])
        .await
        .expect("warm the cache with one game");
    rig.steam.take_down();
    // The game whose page is cached still gets its advice; the other one
    // is named as not loaded, which is not the same as not existing.
    let set = rig
        .advisor
        .buy_advice(rig.user, &[AppId(CYBERPUNK), AppId(900_001)])
        .await
        .expect("the cached game still gets advice");
    assert_eq!(set.advice.len(), 1, "{set:?}");
    assert_eq!(set.advice[0].game.app_id, AppId(CYBERPUNK));
    assert_eq!(set.unanswered.len(), 1, "{set:?}");
    assert_eq!(set.unanswered[0].app_id, AppId(900_001));
    assert_eq!(set.unanswered[0].reason, UnansweredReason::NotLoaded);
    assert!(set.degraded, "{set:?}");
    assert!(
        set.caveats
            .iter()
            .any(|c| c.contains("could not be loaded")),
        "{:?}",
        set.caveats
    );

    // Asked for alone, there is nothing to answer with. That is a failure
    // worth retrying, never "no such game".
    for outcome in [
        rig.advisor
            .buy_advice(rig.user, &[AppId(900_001)])
            .await
            .map(|_| ()),
        rig.advisor.game(rig.user, AppId(900_001)).await.map(|_| ()),
    ] {
        match outcome {
            Err(Error::NotFound(what)) => panic!(
                "Steam is down, yet the user is told the game does not exist: not found: {what}"
            ),
            Err(error) => {
                assert!(error.is_transient(), "{error}");
                let message = error.to_string();
                assert!(message.contains("could not be loaded"), "{message}");
            }
            Ok(()) => panic!("nothing is known about this game"),
        }
    }
}

/// Older copies of store pages are served when Steam is down. Whoever
/// reads the advice must be told so first, and a price from such a copy is
/// never presented as the current one.
#[tokio::test]
async fn stale_prices_are_flagged_as_stale() {
    let rig = Rig::start(Setup {
        world: small_world(),
        ..Setup::default()
    })
    .await;
    let fresh = rig
        .advisor
        .buy_advice(rig.user, &[AppId(CYBERPUNK)])
        .await
        .expect("fresh advice")
        .advice;
    let seen = fresh[0].game.price.clone().expect("a price");
    assert_eq!(seen.discount_percent, 50);
    let quoted = format!("{}.{:02}", seen.final_cents / 100, seen.final_cents % 100);

    // Three hours later Steam is unreachable. The copy is recent enough to
    // quote its price, as what it was then.
    rig.clock.advance(3 * 3_600);
    rig.steam.take_down();
    let mut session = Session::start(&rig).await;
    let outcome = session
        .call("get_buy_advice", json!({ "games": [CYBERPUNK] }))
        .await;
    let (is_error, text) = (outcome.is_error, outcome.text.clone());
    let structured = outcome.structured.clone().unwrap_or_default();
    assert!(!is_error, "older data should still answer: {text}");
    assert!(
        text.starts_with("Older store data: Steam could not be reached"),
        "a three-hour-old price ({seen:?}) is presented as current:\n{text}"
    );
    assert!(text.contains("3 hours ago"), "{text}");
    assert!(
        text.contains(&format!("{quoted} USD"))
            && text.contains("as of 2026-11-29, may have changed"),
        "{text}"
    );
    assert_eq!(structured["degraded"], true, "{text}");
    assert_eq!(structured["store_gaps"]["stale"], 1, "{text}");
    assert_eq!(
        structured["store_gaps"]["oldest_stale_as_of"], NOW,
        "{text}"
    );
    assert_eq!(
        structured["advice"][0]["game"]["stale_as_of"], NOW,
        "{text}"
    );
    assert_ne!(
        structured["advice"][0]["verdict"], "buy_now",
        "a discount nobody could confirm is advised as a purchase:\n{text}"
    );

    // Three days later the sale is over for all anyone knows. The price on
    // record is too old to quote at all.
    rig.clock.advance(3 * 86_400 - 3 * 3_600);
    let outcome = session
        .call("get_buy_advice", json!({ "games": [CYBERPUNK] }))
        .await;
    let (is_error, text) = (outcome.is_error, outcome.text.clone());
    let structured = outcome.structured.clone().unwrap_or_default();
    session.dump("stale_prices.txt");
    assert!(!is_error, "older data should still answer: {text}");
    assert!(
        text.starts_with("Older store data: Steam could not be reached"),
        "{text}"
    );
    assert!(text.contains("3 days ago"), "{text}");
    assert!(
        !text.contains(&quoted) && text.contains("price unknown (Steam could not be reached)"),
        "a three-day-old price ({seen:?}) is presented as current:\n{text}"
    );
    assert!(structured["advice"][0]["game"]["price"].is_null(), "{text}");
    assert_ne!(structured["advice"][0]["verdict"], "buy_now", "{text}");
}

/// With part of a batch cached and Steam down, the catalog returns the
/// cached part without an error. The profile must not claim to be complete.
#[tokio::test]
async fn partial_metadata_during_an_outage_is_not_called_complete() {
    let rig = Rig::start(Setup {
        world: World::default().with_library(10_000, 20),
        ..Setup::default()
    })
    .await;
    let before = rig
        .advisor
        .taste_profile(rig.user, AnalysisDepth::Full, &NoProgress)
        .await
        .expect("first profile");
    assert!(before.coverage.complete);

    // The user buys and plays more games; ten minutes later Steam's store
    // API is down while the library call still works.
    let grown = World::default().with_library(10_000, 40).library;
    rig.steam.edit().library = grown;
    rig.clock.advance(600);
    for path in [GET_ITEMS, APPDETAILS] {
        rig.steam.edit().broken.insert(path, 503);
    }
    let after = rig
        .advisor
        .taste_profile(rig.user, AnalysisDepth::Full, &NoProgress)
        .await
        .expect("second profile");
    assert!(
        after.coverage.games_with_metadata < after.coverage.played_games,
        "the test needs a partial answer: {:?}",
        after.coverage
    );
    assert!(
        !after.coverage.complete,
        "store data for {} of {} played games could not be loaded, but coverage.complete is true",
        after.coverage.played_games - after.coverage.games_with_metadata,
        after.coverage.played_games
    );
    // Not a sample taken by design: pages are missing, and how many.
    assert!(after.degraded);
    assert_eq!(after.coverage.sampled, None);
    let gaps = after.store_gaps.expect("the gaps are counted");
    assert_eq!(
        gaps.not_loaded,
        after.coverage.played_games - after.coverage.games_with_metadata
    );
    assert!(
        after
            .caveats
            .iter()
            .any(|caveat| caveat.contains("could not be loaded right now")),
        "{:?}",
        after.caveats
    );
    // Through the tool, that is the first thing said.
    let mut session = Session::start(&rig).await;
    let outcome = session
        .ok("get_taste_profile", json!({ "depth": "full" }))
        .await;
    assert!(
        outcome.text.starts_with("Partial result"),
        "{}",
        outcome.text
    );
    assert!(
        outcome
            .text
            .contains("based on 14 of 28 played games (86% of playtime); data for the rest could not be loaded"),
        "{}",
        outcome.text
    );
    let structured = outcome.structured.as_ref().expect("structured");
    assert_eq!(structured["degraded"], true);
    assert_eq!(structured["coverage"]["complete"], false);
    assert!(structured.get("partial").is_none(), "nothing was cut short");
}

/// `--country` is documented as "Store region for prices and availability".
#[tokio::test]
async fn the_configured_country_decides_the_store_region() {
    let mut world = small_world();
    world.profile_country = Some("DE".to_owned());
    let rig = Rig::start(Setup {
        world,
        country: Some("GB"),
        ..Setup::default()
    })
    .await;
    let advice = rig
        .advisor
        .buy_advice(rig.user, &[AppId(CYBERPUNK)])
        .await
        .expect("advice")
        .advice;
    let currency = advice[0]
        .game
        .price
        .as_ref()
        .map(|price| price.currency.clone());
    assert_eq!(
        currency.as_deref(),
        Some("GBP"),
        "the operator configured GB, the Steam profile says DE, and DE won"
    );
}

/// Zero-decimal currencies: Steam reports them in hundredths like every
/// other currency, and every renderer divides by 100.
#[tokio::test]
async fn yen_prices_survive_the_trip() {
    let mut world = small_world();
    world.profile_country = Some("JP".to_owned());
    let mut item = synthetic_item(700_002);
    item["best_purchase_option"] = json!({ "final_price_in_cents": "198000" });
    world.items.insert(700_002, item);
    let rig = Rig::start(Setup {
        world,
        ..Setup::default()
    })
    .await;
    let mut session = Session::start(&rig).await;
    let outcome = session.ok("get_game", json!({ "game": 700_002 })).await;
    let price = outcome.structured.as_ref().expect("structured")["game"]["price"].clone();
    let text = outcome.text.clone();
    assert_eq!(price["currency"], "JPY", "{price}");
    assert_eq!(price["final_cents"], 198_000, "{price}");
    assert!(text.contains("1980.00 JPY"), "{text}");
}

/// A budget in a currency whose everyday prices have many digits.
#[tokio::test]
async fn budgets_in_high_denomination_currencies_are_accepted() {
    let rig = Rig::start(Setup {
        world: small_world(),
        ..Setup::default()
    })
    .await;
    let mut session = Session::start(&rig).await;
    let saved = session
        .call(
            "save_memory",
            json!({ "text": "At most 1.5 million rupiah", "rule": { "type": "budget", "max_price": 1_500_000, "currency": "IDR" } }),
        )
        .await;
    assert!(
        !saved.is_error,
        "an ordinary budget in rupiah or dong is rejected: {}",
        saved.text
    );
}

/// What the advisor makes of store pages that are not ordinary games.
#[tokio::test]
async fn unusual_store_pages() {
    let mut world = small_world();
    // DLC whose base game the user does not own.
    let mut dlc = synthetic_item(2_138_330);
    dlc["type"] = json!(4);
    dlc["name"] = json!("Cyberpunk 2077: Phantom Liberty");
    dlc["related_items"] = json!({ "parent_appid": CYBERPUNK });
    world.items.insert(2_138_330, dlc);
    // A soundtrack.
    let mut music = synthetic_item(700_010);
    music["type"] = json!(11);
    music["name"] = json!("Some Game Soundtrack");
    world.items.insert(700_010, music);
    // Region locked: listed, not sold here.
    let mut locked = synthetic_item(700_011);
    locked["visible"] = json!(false);
    locked["unvailable_for_country_restriction"] = json!(true);
    locked
        .as_object_mut()
        .expect("object")
        .remove("best_purchase_option");
    world.items.insert(700_011, locked);
    // Delisted: the page is gone from the store but still in libraries.
    world.items.insert(
        700_012,
        json!({ "item_type": 0, "id": 700_012, "appid": 700_012, "success": 2 }),
    );
    world.appdetails_unknown.insert(700_012);
    // Hardware on the top sellers list, as in the live capture.
    for hardware in [4_165_910u32, 1_675_200] {
        let mut item = synthetic_item(hardware);
        item["type"] = json!(10);
        item["name"] = json!("Steam Deck");
        world.items.insert(hardware, item);
    }
    // The region-locked game is on the most-played chart.
    world.most_played = vec![700_011, 730];
    let rig = Rig::start(Setup {
        world,
        ..Setup::default()
    })
    .await;
    let mut session = Session::start(&rig).await;
    session
        .call(
            "get_buy_advice",
            json!({ "games": [2_138_330, 700_010, 700_011] }),
        )
        .await;
    session.call("get_game", json!({ "game": 700_011 })).await;
    session.call("get_game", json!({ "game": 700_012 })).await;
    session
        .call("recommend_games", json!({ "sources": ["store"] }))
        .await;
    session.call("find_deals", json!({})).await;
    session.dump("unusual_pages.txt");

    let advice = session.outcome("get_buy_advice");
    assert!(!advice.is_error, "{}", advice.text);
    let structured = advice.structured.as_ref().expect("structured");
    let verdict = |index: usize| structured["advice"][index]["verdict"].clone();
    // A soundtrack is not a game to be judged by taste in games.
    assert_ne!(verdict(1), json!("buy_now"), "{}", advice.text);
    let soundtrack = advice
        .text
        .split("## ")
        .find(|section| section.contains("(app 700010)"))
        .expect("a section for the soundtrack");
    assert!(
        !soundtrack.contains("Taste fit"),
        "a soundtrack is scored against the games the user plays:\n{soundtrack}"
    );
    // A game that cannot be bought here must say so. ("the store lists no
    // price" is what a free or unreleased game gets too.)
    let locked = advice
        .text
        .split("## ")
        .find(|section| section.contains("(app 700011)"))
        .expect("a section for the region-locked game")
        .to_lowercase();
    assert!(
        [
            "not available in",
            "unavailable in",
            "not sold",
            "restricted"
        ]
        .iter()
        .any(|phrase| locked.contains(phrase)),
        "Steam says `unvailable_for_country_restriction`, the advice says to consider it:\n{locked}"
    );
    assert!(locked.contains("not sold in your country"), "{locked}");
    assert_eq!(verdict(2), json!("no_advice"), "{}", advice.text);
    assert_eq!(
        structured["advice"][2]["game"]["availability"],
        "not_sold_in_country"
    );
    // The page itself says the same before anything else about the game.
    let page = session
        .transcript
        .iter()
        .find(|outcome| outcome.tool == "get_game" && outcome.arguments["game"] == 700_011)
        .expect("get_game was called");
    assert!(!page.is_error, "{}", page.text);
    assert_eq!(
        page.text
            .lines()
            .nth(1)
            .map(|line| line.starts_with("Not sold in your country")),
        Some(true),
        "{}",
        page.text
    );
    // A page the store no longer has is "no store page", in those words.
    let gone = session
        .transcript
        .iter()
        .find(|outcome| outcome.tool == "get_game" && outcome.arguments["game"] == 700_012)
        .expect("get_game was called");
    assert!(
        gone.is_error && gone.text.contains("app 700012 has no store page"),
        "{}",
        gone.text
    );
    let store_picks = session.outcome("recommend_games");
    assert!(
        !store_picks.text.contains("app 700011"),
        "a game that is not sold in the user's country is recommended from the store:\n{}",
        store_picks.text
    );
    assert!(
        !store_picks.text.contains("Steam Deck (app"),
        "{}",
        store_picks.text
    );
}

/// The per-app fallback path: `GetItems` is down, `appdetails` answers.
#[tokio::test]
async fn fallback_pages_do_not_turn_unknown_into_skip() {
    let mut world = small_world();
    world.appdetails.insert(
        CYBERPUNK,
        e2e_support::fixture("appdetails_1091500_discounted.json")["1091500"]["data"].clone(),
    );
    world.broken.insert(GET_ITEMS, 503);
    let rig = Rig::start(Setup {
        world,
        ..Setup::default()
    })
    .await;
    rig.advisor
        .remember(
            rig.user,
            note(Rule::Platform {
                require: PlatformRequirement::DeckPlayable,
            }),
        )
        .await
        .expect("remember");
    let mut session = Session::start(&rig).await;
    let outcome = session
        .call("get_buy_advice", json!({ "games": [CYBERPUNK] }))
        .await;
    let (is_error, text, structured) = (
        outcome.is_error,
        outcome.text.clone(),
        outcome.structured.clone(),
    );
    session.call("get_game", json!({ "game": CYBERPUNK })).await;
    session.dump("fallback_shape.txt");
    assert!(!is_error, "{text}");
    let advice = &structured.expect("structured")["advice"][0];
    assert_eq!(advice["game"]["price"]["final_cents"], 1799, "{text}");
    assert_ne!(
        advice["verdict"], "skip",
        "Steam's batch API is down, so the Deck rating is unknown, and the verdict is SKIP:\n{text}"
    );
}

/// Apps `GetItems` leaves out (delisted games sit in every old library)
/// are looked up one by one on the store host, whose budget is 20 requests
/// and then one every two seconds, shared with search and featured lists.
#[tokio::test]
async fn delisted_library_games_do_not_starve_the_store_host() {
    let mut world = small_world().with_library(10_000, 1_000);
    // Six percent of the library is gone from the store.
    let gone: Vec<u32> = (10_000..11_000).filter(|app| app % 17 == 0).collect();
    world.unmentioned.extend(gone.iter().copied());
    world.appdetails_unknown.extend(gone.iter().copied());
    let rig = Rig::start(Setup {
        world,
        pace: Pace::Production,
        ..Setup::default()
    })
    .await;
    let started = Instant::now();
    let profile = rig
        .advisor
        .taste_profile(rig.user, AnalysisDepth::Full, &NoProgress)
        .await
        .expect("taste");
    let taste_elapsed = started.elapsed();
    let taste_traffic = rig.steam.drain().await;

    let started = Instant::now();
    let search = rig.advisor.search_games(rig.user, "portal", 5).await;
    let search_elapsed = started.elapsed();
    let line = format!(
        "full analysis, 1000 games, {} delisted: {:.2} s, {} (complete={})\nsearch_games right after: {:.2} s, {}",
        gone.len(),
        taste_elapsed.as_secs_f64(),
        taste_traffic.summary(),
        profile.coverage.complete,
        search_elapsed.as_secs_f64(),
        match &search {
            Ok(hits) => format!("{} hits", hits.len()),
            Err(error) => format!("error: {error}"),
        }
    );
    evidence("delisted_library.txt", &line);
    println!("{line}");
    assert!(
        taste_traffic.count(APPDETAILS) <= 5,
        "one tool call spent {} of the store host's shared budget on apps Steam no longer lists:\n{line}",
        taste_traffic.count(APPDETAILS)
    );
    assert!(
        search.is_ok() && search_elapsed < Duration::from_secs(2),
        "{line}"
    );
}

// ---------------------------------------------------------------------------
// 5. Operations
// ---------------------------------------------------------------------------

/// A server that runs for weeks must not keep every row it ever wrote.
/// The maintenance task (hourly in the binary, here once a simulated day)
/// removes what has expired: cache rows a week after their expiry, because
/// until then they are the older copies served when Steam is down.
#[tokio::test]
async fn ops_expired_rows_are_removed_by_the_maintenance_task() {
    let rig = Rig::start(Setup {
        world: small_world(),
        pace: Pace::Unthrottled,
        ..Setup::default()
    })
    .await;
    let maintenance = rig.backend.maintenance();
    let request = RecommendRequest::default();
    let mut lines = Vec::new();
    let mut removed = Vec::new();
    // Twelve days of one user asking once a day, each day about one more
    // game that is never looked at again.
    const DAYS: u32 = 12;
    for day in 0..DAYS {
        rig.advisor
            .recommend(rig.user, &request, &NoProgress)
            .await
            .expect("recommend");
        rig.advisor
            .game(rig.user, AppId(710_000 + day))
            .await
            .expect("game");
        let purged = maintenance.run_once().await;
        assert_eq!(purged.failures, 0, "day {day}: {purged:?}");
        removed.push(purged.cache);
        lines.push(format!(
            "day {day}: database {} bytes, removed {purged:?}",
            rig.database_bytes()
        ));
        rig.clock.advance(86_400);
    }
    // What is left for a purge with the same grace period: nothing.
    let last = maintenance.run_once().await;
    let overdue = rig
        .cache
        .purge_expired(CACHE_GRACE_SECONDS)
        .await
        .expect("purge");
    lines.push(format!(
        "after {DAYS} days: {} cache rows removed in all, {overdue} overdue",
        removed.iter().sum::<u64>() + last.cache
    ));
    let report = lines.join("\n");
    evidence("ops_growth.txt", &report);
    println!("{report}");
    // During the first week nothing is old enough to go: an expired page
    // is still the older copy to serve when Steam is down.
    assert_eq!(removed[..7].iter().sum::<u64>(), 0, "{report}");
    // From then on, every day removes what expired a week before it.
    assert!(removed[8..].iter().all(|rows| *rows > 0), "{report}");
    assert_eq!(overdue, 0, "{report}");
}

/// Expired memories are invisible to every tool. They must not count
/// toward the per-user limit either.
#[tokio::test]
async fn ops_expired_memories_do_not_lock_the_user_out() {
    let rig = Rig::start(Setup {
        world: small_world(),
        ..Setup::default()
    })
    .await;
    for index in 0..500 {
        rig.advisor
            .remember(
                rig.user,
                NewMemory {
                    text: format!("This week I am in the mood for thing {index}"),
                    rule: None,
                    source: MemorySource::Conversation,
                    expires_at: Some(NOW + 7 * 86_400),
                },
            )
            .await
            .expect("remember");
    }
    rig.clock.advance(90 * 86_400);
    let mut session = Session::start(&rig).await;
    let listed = session.ok("list_memories", json!({})).await;
    assert_eq!(
        listed.structured.as_ref().expect("structured")["memories"]
            .as_array()
            .map(Vec::len),
        Some(0),
        "all of them expired three months ago"
    );
    let saved = session
        .call("save_memory", json!({ "text": "I like roguelikes" }))
        .await;
    assert!(
        !saved.is_error,
        "the user has no visible memories and cannot save one: {}",
        saved.text
    );
}

/// Two server processes on one database file (two MCP clients each
/// launching the stdio server): both write memories and cache entries.
#[tokio::test]
async fn ops_two_processes_share_one_database_file() {
    let rig = Rig::start(Setup {
        world: small_world(),
        ..Setup::default()
    })
    .await;
    let second = Database::open(rig.database_path(), rig.clock.clone())
        .await
        .expect("a second process opens the same file");
    let other_memories = Arc::new(SqliteMemoryStore::new(second.clone()));
    let other_cache = Arc::new(SqliteCache::new(second));
    let entries: Vec<(String, String)> = (0..200)
        .map(|index| (format!("k{index}"), "{\"v\":1}".repeat(50)))
        .collect();

    let mut tasks = Vec::new();
    for round in 0..40u32 {
        let (mine, theirs) = (rig.memories.clone(), other_memories.clone());
        let (my_cache, their_cache) = (rig.cache.clone(), other_cache.clone());
        let entries = entries.clone();
        let user = rig.user;
        tasks.push(tokio::spawn(async move {
            let budget = |cents| {
                note(Rule::Budget {
                    max_price_cents: cents,
                    currency: "USD".into(),
                })
            };
            let (a, b, c, d) = tokio::join!(
                mine.save(user, budget(1000 + u64::from(round))),
                theirs.save(user, budget(2000 + u64::from(round))),
                my_cache.put_many("test.ns", &entries, 60),
                their_cache.put_many("test.ns", &entries, 60),
            );
            [a.err(), b.err(), c.err(), d.err()]
        }));
    }
    let mut failures = Vec::new();
    for task in tasks {
        failures.extend(task.await.expect("task").into_iter().flatten());
    }
    assert!(failures.is_empty(), "{failures:?}");
    let budgets = rig
        .memories
        .list(rig.user, &MemoryFilter::default())
        .await
        .expect("list");
    assert_eq!(
        budgets.len(),
        1,
        "one memory per dedup key across processes"
    );
    // The other process sees it without restarting.
    let seen = other_memories
        .list(rig.user, &MemoryFilter::default())
        .await
        .expect("list");
    assert_eq!(seen, budgets);
}

/// A bad or revoked Steam key: Steam answers 403 to everything.
#[tokio::test]
async fn ops_a_rejected_api_key_is_named_as_such() {
    let mut world = small_world();
    for path in e2e_support::WEB_API_PATHS {
        world.broken.insert(path, 403);
    }
    let rig = Rig::start(Setup {
        world,
        ..Setup::default()
    })
    .await;
    let mut session = Session::start(&rig).await;
    session.tour().await;
    session.dump("tour_bad_key.txt");
    let profile = session.outcome("get_profile");
    assert!(
        profile.is_error && profile.text.contains("STEAM_API_KEY"),
        "{}",
        profile.text
    );
    // The store host is up and needs no key.
    let search = session.outcome("search_games");
    assert!(!search.is_error, "{}", search.text);
    // Whatever needs the batch API must name the key, not blame the game.
    for tool in ["get_game", "get_buy_advice"] {
        let outcome = session.outcome(tool);
        assert!(
            !outcome.is_error || outcome.text.contains("STEAM_API_KEY"),
            "{tool}: {}",
            outcome.text
        );
    }
}
