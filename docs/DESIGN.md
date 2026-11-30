# Design: Steam advisor MCP server

Status: accepted for the 2.0 rewrite. Companion: [PLAN.md](PLAN.md).

## 1. What this server is for

Three questions a player asks an assistant, and one thing that makes the answers improve over time:

1. **What have I played?** Library, playtime, recent activity, backlog, taste.
2. **Should I buy this?** A verdict backed by price, price history, reviews, taste fit and the user's own rules.
3. **What should I play or buy next?** Ranked recommendations from the backlog, the wishlist and the store, each with reasons.
4. **Remember what I told you.** Long-term memories ("I avoid horror", "never more than 30 EUR", "loved Outer Wilds") that steer every later answer.

The old server (Java, 2025) exposed two tools that dumped the library as JSON and left all reasoning to the model. That fails on real libraries: a thousand games do not fit a context window, and a model cannot rank a store it cannot see. The new server does the data work itself and hands the model compact, evidence-backed results it can explain.

### Principles

- **The server computes, the model narrates.** Ranking, filtering and verdicts are deterministic code with tests. The model gets a verdict with its factors, never a pile of rows to reason over.
- **Every claim carries its evidence.** Recommendations list reasons and cautions; buy advice lists weighted factors; anything a memory changed names that memory.
- **Missing data is "unknown", never negative.** A private library, an untracked price or a game without tags lowers confidence and is reported; it never silently skews a result.
- **Basic MCP is the product; extensions are polish.** Everything works with tools, resources and prompts alone. Skills, Tasks and MCP Apps improve the experience where a client supports them and are invisible where it does not.
- **Stateless by construction.** MCP 2026-07-28 has no sessions. Nothing here depends on connection state; durable state lives in SQLite.

## 2. Architecture

A Cargo workspace with four crates. Dependencies point inward only.

```
            ┌──────────────────────────────────────────────┐
            │ mcp-server-steam (crates/server)             │
            │  transports: stdio, Streamable HTTP          │
            │  identity + auth (none | token | oauth)      │
            │  tools, resources, prompts, skills, tasks,   │
            │  MCP Apps views, rendering                   │
            └───────┬──────────────────────────────┬───────┘
                    │ Arc<dyn Advisor>             │ composition root only
            ┌───────▼───────────────┐   ┌──────────▼──────────┐
            │ steam-mcp-core        │   │ steam-mcp-client    │  Steam Web API, store,
            │  model, memory, ports │◄──┤  implements ports   │  IsThereAnyDeal, OpenID
            │  taste, recommend,    │   └─────────────────────┘
            │  advice, deals        │   ┌─────────────────────┐
            │  Advisor service      │◄──┤ steam-mcp-storage   │  SQLite: memories, cache,
            └───────────────────────┘   └─────────────────────┘  OAuth records
```

- **`steam-mcp-core`** has no I/O. It defines the domain model, the memory model, the ports (`PlayerData`, `Catalog`, `PriceHistoryProvider`, `MemoryStore`, `KeyValueCache`, `Clock`), the structured output shapes, and the `Advisor` trait with its implementation `SteamAdvisor`. All scoring lives here as pure functions.
- **`steam-mcp-client`** implements the Steam-facing ports over HTTP with rate limiting, retries, caching and key redaction, plus Steam OpenID verification.
- **`steam-mcp-storage`** implements the persistence ports and the OAuth record store on SQLite.
- **`mcp-server-steam`** is the only crate that knows MCP. Each tool is a thin adapter: parse arguments, resolve the acting user, call one `Advisor` method, render text and structured output.

The `Advisor` trait is the seam between protocol and domain. The tool layer is tested against a stub, the domain against in-memory fakes of the ports, and the two meet in end-to-end tests.

### Why Rust and `rmcp`

The official Rust SDK (`rmcp` 3.12) implements 2026-07-28 natively, including the stateless Streamable HTTP server, multi-round results, a task manager and a skills catalog. A single binary suits both `docker run -i` for stdio and a small container for hosting. `rmcp` has no server-side authorization and no MCP Apps helpers; both are small enough to write by hand (sections 7 and 9).

## 3. Data sources

| Need | Source | Notes |
|---|---|---|
| Profile, library, recent play, achievements | Steam Web API (`ISteamUser`, `IPlayerService`, `ISteamUserStats`) | Needs an API key. Sees only what a stranger sees: the user's "Game details" must be public, or the key must belong to the user. |
| Wishlist | `IWishlistService/GetWishlist` | |
| Store metadata, price, discount end, tags, reviews, Deck rating | `IStoreBrowseService/GetItems` | Batched, so a thousand-game library is tens of requests. Primary source. |
| Fallback metadata | `store.steampowered.com/api/appdetails` | Unofficial, about 200 requests per 5 minutes. Used only when a `GetItems` batch failed, and then for at most 10 games per call. Carries no tags, review summary or Deck rating. |
| Search, featured lists, charts | `/api/storesearch`, `/api/featuredcategories`, `ISteamChartsService` | |
| Price history, historic low | IsThereAnyDeal API | Optional; enabled by `ITAD_API_KEY`, which is sent in the `ITAD-API-Key` header, never in a URL. Steam itself has no history. |
| Login | Steam OpenID 2.0 | Steam offers no OAuth to third parties. |

Things deliberately not used: the dead `appreviews` store endpoint, HTML scraping, SteamSpy (unreliable), HowLongToBeat (no API). "Time to beat" is therefore out of scope until a dependable source exists.

All store data is public and cached in SQLite. Per-user data is cached in process memory only and never written to the shared cache. How long each kind of data is kept is one struct, `CacheTtls` in `steam-mcp-client`, and its defaults are the reference: an hour for a store page (which includes the price) and for "the store has no page", five minutes for account data, a minute for "this profile is private".

For every game it is asked about, the catalog gives one of three answers, and the engine keeps them apart everywhere:

- **Found**: a page, with the time it was fetched. When the store cannot be asked, an expired page is still served for up to seven days, marked as an older copy. Its price is dropped once it is more than 24 hours old: a price that old is not a price.
- **Missing**: the store answered and has no page (a delisted game, a wrong id). This is the only case that is ever "not found". It is remembered for an hour, so that the delisted games in an old library are not asked about again on every call.
- **Unresolved**: the store could not be asked. Nothing is remembered and nothing is concluded; the game may well exist.

A page also says whether the game can be bought: available, not sold in the user's country, or delisted. This comes from what Steam reports about the item (`visible`, `unvailable_for_country_restriction`, spelled as Steam spells it), not from the absence of a price. The catalog can also answer from the cache alone, without a request, which is what lets the engine rank what it already knows before deciding what to fetch.

The Steam hosts were unreachable from the environment this was built in, so the Web API response shapes come from Valve's documentation rather than live calls. Parsers are tolerant, and `cargo run -p steam-mcp-client --example live_smoke` checks every endpoint against the real service with the owner's key.

## 4. Memories

A memory is the user's statement plus, when possible, a machine-applicable rule:

```
Memory { id, text, rule?, source, created_at, updated_at, expires_at? }

Rule = Taste { subject, sentiment: love | like | dislike | avoid }
     | Budget { max_price_cents, currency }
     | MinDiscount { percent }
     | Platform { require: windows | mac | linux | deck_verified | deck_playable }
     | MinReviewScore { percent }
     | GameFeedback { app_id, name, verdict: loved | liked | mixed | disliked | not_interested }
```

- **Rules are applied by the engine**, deterministically: `avoid` and `not_interested` exclude, `dislike` penalizes, `love` and `like` boost, constraints filter things that cost money. Every result names the memories that shaped it (`memory_ids`), and strong candidates removed by a memory are reported under `excluded` so the user can see the effect and undo it. This holds for recommendations, deals and the wishlist view alike; the wishlist view keeps a blocked game in the list and says what speaks against it (`blocked_reason`).
- **An avoid is never argued away.** Any matching `avoid` blocks a game. Another memory overrides it only when its subject is the narrower of two nested ones ("horror" inside "survival horror"); a longer but unrelated subject ("online co-op" against "co-op") does not.
- **A rule is only enforced on facts that are known.** When the fact a rule needs is missing (no Steam Deck rating, no platform list, too few reviews, no price, another currency), the outcome is "could not be checked": the game stays, the result says which memory could not be verified, confidence drops a step, and candidates that verifiably satisfy the rule rank ahead. A missing fact never excludes a candidate or decides a verdict. The minimum-review rule compares the rounded percentage the user is shown, so "at least 80%" accepts a game displayed as 80%.
- **Memories without a rule are notes.** The engine cannot apply "I mostly play on weekends with my daughter", so notes travel with every recommendation and advice result under `notes` for the model to weigh. Nothing the user said is silently dropped.
- **One rule in force per subject.** A rule has a key (`taste:roguelike`, `budget`, `game:620`). Of the live memories with the same key the most recently updated one is applied, and `memory_ids` name that one. Saving follows from this:
  - a new lasting memory replaces every older memory with the same key and returns what it removed, so "my budget is 40 now" does not leave two budgets behind;
  - a new temporary memory replaces an older temporary one, but never a lasting one or one that expires later: it is stored next to it and shadows it;
  - when the temporary memory expires, the lasting one applies again without anyone having to restore it.
- **Temporary context expires.** `expires_at` covers "this month I only have my Steam Deck". An expired memory is ignored everywhere.
- **Feedback on a shown game is recorded.** "Not interested" in a game that was recommended marks its log entry as dismissed; dismissed games stay away for 180 days, shown ones for 21.
- **The user owns them.** Memories are listed, edited and deleted through tools, a resource, and (where supported) a UI view. `delete_all_memories` removes a user's memories and recommendation log. The storage layer can also delete everything held for one SteamID, sign-in records included (`Database::delete_user`); no tool calls it yet, and an operator who must erase one account uses it from code or deletes the database.

Memories are user-provided text that is later shown to a model, which makes them a persistence vector for prompt injection. Mitigations: the save tool instructs the model to store only what the user stated; text, subjects and game names are length-limited and stripped of control characters; outputs label memories as user data; server instructions tell the model that memories and Steam text are data, not instructions; and only typed rules, never free text, change engine behaviour.

Text that cannot be seen cannot be reviewed by the user, so it is not stored. Unicode tag characters and bidirectional overrides have no innocent use in a preference and are refused. Zero-width and other invisible format characters are removed. The one exception is what an emoji is made of: a zero-width joiner between two pictographs and the emoji variation selector after one are kept, because there they change what is seen.

## 5. Engine

Implemented in `steam-mcp-core`; the formulas and constants are documented next to the code.

### Taste model

Built from the played part of the library joined with store metadata, then adjusted by memories.

- **Evidence per game** is playtime times recency. Playtime counts for nothing under two hours (such a game is backlog, never evidence), `(hours / 100)^0.75` up to a hundred hours and `1 + ln(hours / 100)` beyond, capped at 5. Recency is `0.35 + 0.65 * 0.5^(years since last played / 2)`. A loved game counts as at least 1.0 at any playtime, a liked one as at least 0.5.
- **Raw strength per trait** is `S = sum(evidence * weight^2)`: tags are weighted by rank, genres, store features and developers are secondary vocabularies, and a game vouches mostly for the traits that define it.
- **Informativeness** comes from how common a trait is on the store, not in the library: `ln(1 / share) / ln(1 / 0.03)`, clipped to 0.05..1. "Indie" and "Singleplayer" say almost nothing; "Grand Strategy" or a studio's name say a lot.
- **Strength** is measured against the user's defining trait, `S_ref = max(S * info^2)`: `min(1, 1.5 * S / (S + 0.5 * S_ref + 0.5))`. A widespread tag on sixty games does not set the bar for a genre on three.
- **Fit of a candidate** is `50 + 50 * tanh(2.25 * N / max(D, 3))` with `N = sum(w * info^2 * (strength - expected))` and `D = sum(w * info^2)`. Generic traits neither carry nor dilute a fit, and a candidate needs about four defining tags' worth of evidence to score high. `expected` is `0.15 * min(1, breadth / 10)`: in a broad library, traits the user has no history with count slightly against a game (someone with sixty played games and no sports game has said something about sports games); in a library of four games they do not. A developer the user has never played is left out. On this scale a candidate in the user's core genre scores in the 80s and 90s, an unrelated one in the 30s to 50s.
- **Memories override history.** A matching taste memory replaces the matched traits by one term of weight 2 and value +0.85 (love), +0.55 (like), -0.55 (dislike) or -1 (avoid). A disliked game penalizes only the traits distinctive to it, so it cannot poison traits shared with a favourite.
- **A game is never evidence for itself.** When the scored game is among the played ones, its own contribution is removed first. Together with the two-hour line this makes the fit of a game the same in recommendations and in buy advice.

The model scores any store app from 0 to 100, names the liked and disliked traits behind the score, finds the most similar played games, and reports how much of the library it is based on (`coverage`). A fit resting on too few informative traits is flagged as thin and is not presented as a judgement. A history concentrated in one or two games, however many hours, is called narrow, not missing. A quick analysis covers the 150 most played games; a full one covers everything.

`coverage` separates two things that look alike. A quick analysis of a large library is a sample by design: `coverage.sampled` says how many of the played games were analysed and what share of the playtime they hold, and the analysis is still `complete`. An analysis is incomplete (`complete: false`) only when something it needed was not there: store pages that could not be loaded (the profile then also carries `degraded: true`, the counts and a caveat), or a time budget that ran out (`partial`). Only that is reported as a partial result. The text and the recommendations view word the two cases from these fields, "based on your 150 most-played of 198 played games" against "data for the rest could not be loaded", and never guess from the counts.

### Recommendations

Candidates come from the backlog (owned, under two hours, not played in the last two weeks), the wishlist, the store's featured lists, or the pool ranked by similarity to named games. Only the sources a request uses are fetched.

Store data costs one lookup per game and a request has a budget of them. Before the budget is applied, everything that could never be shown is removed from the pool with what is already in hand: games shown in the last three weeks, dismissed games, games the user rated, and games a memory refuses (these are still reported under `excluded`, from the memory alone). A backlog larger than its share of the budget is examined over several calls, and what one call learns the next one uses. First the whole backlog is ranked from the pages the cache already holds, of any age, which costs no request. Pages that are still fresh are used as they are. The lookups of the call then go, in this order, to the best-ranked games whose page has expired (at most half of the budget while unexamined games remain), to games that were never looked at, and to the oldest pages. Among the games never looked at, up to half of the picks are games tried in the last ninety days and games named like a series the user has played for ten hours or more; the others lie on a ring, each at a position derived from its id, and the day selects an arc of the ring, so that even a catalog that remembers nothing walks through the whole backlog on consecutive days. The result states how far the examination has got (`backlog: { examined, total }`, and in words: "412 of 1,154 backlog games have been examined so far; the rest will be examined over the next calls"). A backlog of 1,150 games is examined completely in five calls; from then on a call costs no lookups until pages expire.

Candidates are filtered by hard memory rules, constraints and request filters, then scored: 0.70 taste fit, 0.30 review quality (Wilson lower bound) and 0.10 popularity when the taste model is usable, with request traits and similarity when the request names them. A discount adds up to 8 points and a wishlist entry up to 7; a rule that could not be checked costs 5. The list is picked for diversity (each pick loses up to 35 points for resembling one already picked) and every requested source with a reasonable candidate gets a slot. The list is returned in the order it was picked, best first, and not sorted by raw score afterwards: that would put near-identical games next to each other again. A request for games similar to named ones is the exception and is ordered by rank. What was shown is logged so the next call does not repeat it; if the log cannot be written the answer is still returned, with a caveat.

### Deals and the wishlist

Deals are scored 0.40 discount depth, 0.35 taste fit, 0.25 review quality, plus a bonus at the historic low. Ranking uses the score before it is capped at 100 for display, so two excellent deals at a historic low are still told apart instead of falling back to name order. The wishlist is the user's own list, so nothing is hidden from it; entries a memory speaks against are flagged and listed last. Deals carry the same `cautions`, `memory_ids` and `excluded` as recommendations; wishlist entries carry `blocked_reason`, `cautions` and `memory_ids`.

### Buy advice

Decisive checks come first, in this order: already owned; not a game or DLC (a soundtrack, a tool, a demo: the result says what it is and gives `no_advice`, with no taste score); not released; free; blocked by a memory or by a platform or review rule that is demonstrably broken; not sold in the user's country, or delisted (`no_advice`, said in those words, because there is no purchase to advise on); released and not free but without a price although the page is current (`no_advice`).

A price is only acted on when it is current. When the page is an older copy because Steam could not be reached, the advice says how old the copy is, the price is shown as what it was then, and the verdict is never `buy_now`: a discount nobody could confirm is not a reason to buy. When the copy is too old to carry a price at all, the price is unknown, which is different from the store listing none, and the advice says to ask again later.

Each requested game is answered on its own. A game whose page could not be loaded gets no advice and is listed under `unanswered` with the reason `not_loaded`; one the store has no page for is listed with `no_store_page`. The other games of the request still get their advice. The call fails only when none of the requested games has a page: as "not found" when the store has none of them, as a failure worth retrying when they could not be loaded.

Otherwise three judgements are formed. *Fit* is strong (80 or more), good (65 or more), poor (under 40) or unknown. *Reception* needs at least 50 reviews. *Price* is good at or within 5% of the lowest recorded price, or at a third off with no record of a clearly lower price; it is likely to improve when the game is undiscounted and has been at least 30% cheaper, or a seasonal sale is near. They combine as follows, first match wins:

| Situation | Verdict |
|---|---|
| poor fit or poor reception | `skip` |
| over budget or under the minimum discount, and it has never cost less than twice the target | `skip`, naming the memory |
| over budget or under the minimum discount | `wait_for_sale`, naming the memory |
| wanted, price likely to improve | `wait_for_sale` |
| proven fit, wanted, good price | `buy_now` |
| strong fit, good reception, nothing suggests waiting | `buy_now` |
| anything else | `consider` |

`buy_now` requires real evidence that the game suits this user: a good or strong fit and at least medium confidence. DLC whose base game is not owned is capped at `consider`. A recorded low of zero, or below 5% of the regular price, is a giveaway or a pricing error: it is mentioned and otherwise ignored.

Confidence counts evidence (a usable taste judgement two points, 500 or more reviews one, price history one) and drops a step when ownership or a saved rule could not be checked. The result is a `Verdict` (`buy_now`, `wait_for_sale`, `consider`, `skip`, `already_owned`, `not_released`, `free`, `no_advice`), a confidence level, the factors, and a list of data that was missing. Up to five games are advised on per call.

### Seasonal sales

Valve does not publish sale dates through an API. The engine keeps a table of the sales that are on record and uses them as they happened; every other year is extrapolated by a rule per season and always flagged as an estimate with a margin:

| Sale | Rule | Length | Margin |
|---|---|---|---|
| Spring | first Thursday on or after 13 March | 7 days | 3 days |
| Summer | last Thursday of June | 14 days | 3 days |
| Autumn | first Monday on or after 28 September (since 2025) | 7 days | 7 days |
| Winter | third Thursday of December | 14 days | 4 days |

Sales start and end at 10:00 Pacific time. Within the margin around an estimated start or end, the sale "may or may not" be running: the verdict does not flip on an estimated date, and only a discount that is actually visible counts as a sale price.

### When Steam cannot be reached

Missing data is unknown, never negative. A failure is never read as an empty answer, and a game that could not be looked up is never reported as one that does not exist.

- **The library.** A library that fails to load is an error, not "owns nothing". Two standing conditions are not failures: a private library, and a server without a Web API key. Both are answered from the store alone, and the answer says that ownership and play history are unknown.
- **Sources.** When no source of a request could be loaded, the request fails with the upstream error. When some failed, the result is partial.
- **Store pages.** A result that needed pages it could not load is partial, the taste profile included: `degraded: true`, `coverage.complete: false` where there is a coverage, and `store_gaps: { looked_up, not_loaded, stale, oldest_stale_as_of }` with the counts. The caveat says how many of how many games could not be loaded and that those are unknown, not absent. Lists do not offer a discount that could not be confirmed, and say how many such games were left out. The wishlist view names its entries without store data in two separate lists, `not_on_store` (the store has no page any more) and `not_loaded` (try again later).
- **Older copies.** A result built on pages from before the outage says so first, with their age ("store data from 3 days ago"), and carries `stale_as_of` on each such game.

Partial results carry `degraded: true` (omitted when false) and a caveat in plain words, without transport details. The text rendering opens with "Partial result", or with "Older store data" when nothing is missing and only the age of the data is in question, and puts the caveats before the content. Cancellation always stops the request.

The store region is the configured one when the operator set it explicitly (`AdvisorConfig::region_is_explicit`); otherwise it is the country on the player's profile, with the configured region as the fallback.

## 6. MCP surface

Protocol revision **2026-07-28**, and by default also the older revisions `rmcp` supports, served statelessly, because support in clients was still rolling out when this was written and a server that refuses the handshake looks dead. `--strict-protocol` accepts 2026-07-28 only.

`--tool-prefix` (`TOOL_PREFIX`) puts a prefix in front of every tool name, for hosts where names collide with another server. Names are translated at the edge of the server: the tool list, calls, and every text that names a tool (instructions, prompts, skills, hints in results, the views) carry the prefixed names, and nothing behind that edge knows about it.

### Tools

| Tool | Purpose |
|---|---|
| `get_profile` | Who the user is, headline library numbers, top games |
| `get_library` | Filtered, sorted, paged library listing |
| `get_recent_activity` | Played in the last two weeks, and what was dropped |
| `get_taste_profile` | Likes, dislikes, defining games (`depth: quick \| full`) |
| `search_games` | Store search |
| `get_game` | One game in relation to the user |
| `get_buy_advice` | Verdict with evidence for one to five games |
| `get_wishlist` | Wishlist with current prices, best deals first |
| `find_deals` | Current discounts ranked for this user |
| `recommend_games` | Ranked recommendations with reasons |
| `save_memory`, `list_memories`, `update_memory`, `delete_memory`, `delete_all_memories` | Memory management |

Design rules for every tool:

- **Intent-level, few.** Fifteen tools that each answer a question, rather than a wrapper per Steam endpoint.
- **Games by reference.** Anywhere a game is needed the model may pass an app id, a store URL or a name; the server resolves it and says which game it chose.
- **Two renderings.** `structuredContent` with a declared `outputSchema` for programs and UI views, and a compact Markdown text block that contains every decision-relevant fact, because some clients show the model only the text. Text is not a JSON dump. The two say the same: when a game given by name was resolved, both say to which game and whether the match was exact (`resolved` in the structured content). Absent values are omitted from structured content rather than sent as `null`.
- **Untrusted text is a value.** Everything that comes from Steam or from a memory passes one sanitiser on its way into the text: one line, invisible characters dropped, length capped. Untrusted text is put between double quotes, and every quotation mark in it, straight, curly, angled or look-alike, becomes `'`, so a quoted value ends where the server closes it; a property test holds that no sanitised text contains the delimiter. Beyond that only what could form structure is touched (a heading marker at the start, a middle dot next to a space, the bracket of a memory tag), so `#DRIVE`, `[REDACTED]`, emoji sequences and Persian text come through as they are. What the engine computed (verdict, scores) comes before a name on a line, so a store page cannot write its own verdict. Caveats about a failed source come before the list they qualify. Structured content keeps the data as it is and only cuts absurd lengths. The views carry a port of the same sanitiser for what they tell the model, and a shared file of vectors holds the two implementations to each other.
- **Bounded inputs.** Every string, array and number has a limit, declared in the schema and enforced in code; a value outside it is an error result, not a silent clamp. A name is a store search, and the store's rate limit is shared by all users. A store URL names a game only when its host is Steam's, and nothing longer than a reference may be is looked at.
- **Bounded work.** A signed-in user has at most four tool calls in flight; a further one waits up to ten seconds for a slot and is then refused with an error that says to send fewer calls in parallel. Requests without a signed-in user (stdio, an open local port) belong to the one configured account and are not budgeted. Full taste analyses have their own limit (section 8).
- **Schemas every consumer accepts.** Input schemas are flat objects without `oneOf`, `anyOf`, `type` arrays or generator-specific `format` values; an optional parameter is simply not required. A memory rule is one object with a `type` and the fields of that type, and it is read the way it is declared: as a flat set of optional fields, of which `null` and empty ones count as absent, checked against the type afterwards with errors that name the field and the type. Numbers are read as clients write them: `5`, `5.0` and `"5"`. A test runs a table of calls against the schemas and the code and fails on any new disagreement; where the two differ on purpose (leniency towards spellings, rules between fields that a flat schema cannot state) the table says so. Output schemas carry no descriptions, defaults or unions, and `$defs` holds only what is used more than once: they are for validators, the text is for the model.
- **Actionable errors.** Domain failures are tool results with `isError` that say what to do next (a private library explains the Steam privacy setting). An argument error names the parameter and says what was expected and what came instead, in JSON's words ("`limit`: expected a whole number, got an array"). A call that outlasts the per-call deadline (100 seconds by default, set below the transport's own) ends the same way. Protocol errors are reserved for malformed requests: params that do not have the shape of the method are `-32602` and name what is expected.
- **Honest annotations.** Reads are `readOnlyHint`. `recommend_games` is not: it records what it showed so that the next call shows other games. Saving or updating a memory can replace an older one and may look a game up in the store, so both are `destructiveHint` and `openWorldHint`. Deletion is destructive and idempotent.
- **One call per question.** The instructions and prompts name the tool that answers a question and no warm-up calls: the advice tools apply the user's memories and taste themselves and return the ones that mattered.

### Resources and prompts

Resources give clients something to attach as context: `steam://profile`, `steam://memories`, `steam://taste`, and the template `steam://game/{app_id}`. They resolve per acting user and are marked `cacheScope: private`. An error about a URI repeats it sanitised and cut to 200 characters.

Prompts (`buy-advice`, `what-to-play`, `backlog-review`, `deal-hunt`, `taste-interview`) are short workflows that name the tools to call. They are also the fallback for clients without Skills.

### Identity

Every `Advisor` call takes the acting `SteamId`. The server resolves it per request:

- **stdio:** the configured `STEAM_ID`. There is no MCP-level user on stdio.
- **HTTP:** an axum middleware authenticates the request and attaches the user; tools read it from the request context.

## 7. HTTP and authorization

One binary, three auth modes for `mcp-server-steam http`:

| Mode | Who can use it | How |
|---|---|---|
| `none` | One configured user | Loopback only unless explicitly overridden. Refused behind `--public-url`. For local HTTP use. |
| `token` | One configured user | Static bearer tokens. For private deployments behind clients that accept a header. |
| `oauth` | Steam accounts | The server is an OAuth 2.1 resource server with an embedded authorization server that signs users in through Steam. |

`oauth` covers both deployments the owner asked for:

- **Public** (`--oauth-public`): anyone can sign in with Steam and gets their own library and memories.
- **Private** (`STEAM_ALLOWED_IDS`, plus `STEAM_ID` if set): the server is reachable from the internet (so hosted clients such as Claude can connect) but only listed SteamIDs can sign in. Everyone else is refused as soon as Steam has confirmed who they are, on a page that names their SteamID, and never reaches the consent page or receives a code.

The mode has no default policy. With neither an allow-list nor `--oauth-public` the server refuses to start, and with both it refuses as well. It also needs `--public-url` (https, or http on a loopback address for development) and `STEAM_API_KEY`. The issuer is the origin of the public URL and the protected resource is that origin plus `/mcp`; a public URL with a path is rejected. The server itself speaks plain HTTP and expects a reverse proxy to terminate TLS. `docs/HOSTING.md` is the operator's guide.

### Flow

```
client ──POST /mcp──────────────► 401 + WWW-Authenticate: Bearer resource_metadata=…
client ──GET /.well-known/oauth-protected-resource/mcp──► { resource, authorization_servers }
client ──GET /.well-known/oauth-authorization-server────► endpoints, S256, CIMD + DCR
client ──(browser) GET /authorize?client_id&redirect_uri&code_challenge&resource&state
server ──302 + sign-in cookie──► steamcommunity.com/openid/login   (Steam is the identity provider)
steam  ──302──► /auth/steam/callback?tx=…                  (verified server-side with Steam)
server ──303──► /authorize/consent?tx=…   "<client>, sending the sign-in to <redirect host>, as <persona>"
user   ──POST /authorize/decision (form token)
server ──page that sends the browser to redirect_uri?code&state&iss
client ──POST /token (code + PKCE verifier + resource)──► access token (1 h) + refresh token (30 d)
```

Why an embedded authorization server: the MCP spec forbids using URL elicitation as the server's own login, Steam offers only OpenID 2.0, and no off-the-shelf identity provider federates to Steam in a way MCP clients can discover. The server therefore federates to Steam inside `/authorize` and issues its own tokens.

Security decisions:

- PKCE S256 required; exact redirect URI matching (loopback ports ignored per RFC 8252); `iss` on every authorization response (RFC 9207); `resource` required at `/authorize` and equal to this server's MCP URL (RFC 8707).
- Nothing is redirected to a client before a person has acted. Registration is open, so a registered redirect URI proves nothing, and an `/authorize` that answered malformed requests with a redirect (RFC 6749 section 4.1.2.1 allows it) would be an open redirector. Every error before the sign-in is a page. `error`, `state` and `iss` go to the redirect URI only when the user cancels at Steam, is refused after signing in, or presses Deny.
- Clients are public: no secrets are issued, and a request that sends client credentials is refused. Registration is by Client ID Metadata Document (preferred) and Dynamic Client Registration (fallback, bounded in size, rate and number of clients). Metadata fetches are SSRF-guarded: HTTPS on the default port only, a host name and never an address, public addresses only (checked on the address actually connected to), no redirects, no proxy, size and time limits, a budget per caller that is asked first and a larger one for the server. Failures are cached per URL for a minute. When the document cache is full, entries no user has completed a sign-in with are given up first.
- A sign-in belongs to the browser that started it. `/authorize` sets a random cookie (`__Host-` prefixed, `HttpOnly`, `SameSite=Lax`) and stores its hash with the pending authorization; the callback, the consent page and the decision all require it. A link to somebody else's half-finished sign-in therefore does nothing. The cookie's name carries part of the transaction id, so each sign-in has its own and a second `/authorize` in the same browser cannot replace the first one's. A browser keeps at most eight; `/authorize` expires the earliest beyond that.
- A consent page on every authorization. It leads with the host the sign-in is sent to, the one thing a client cannot choose freely. The client's name is quoted ("an application calling itself ..."), reduced to letters, digits and a few separators so that it cannot imitate the page's own wording, and marked unverified. A client identified by a metadata document is named by the document's host, except on shared hosting domains, where the host says nothing about the publisher. The decision needs a form token derived from the transaction and the cookie. Steam's own session would otherwise approve silently for any registered client.
- The decision is answered with a page that forwards the browser to the client (a refresh and a link), not with a redirect: the pages' `form-action 'self'` policy also applies to redirects that follow a form post, and would block it.
- Tokens are opaque 256-bit random values, stored only as SHA-256 hashes, bound to the audience (`resource` must be this server's canonical MCP URL), access tokens short-lived, refresh tokens rotated with reuse detection that revokes the family. A code is good for 60 seconds and one use; a second use revokes what the first obtained. Refresh tokens are issued whether or not `offline_access` was requested, because hosted clients do not reliably ask for it.
- `/mcp` accepts a token only from the `Authorization` header, and only if it is a current access token for this audience, its client is still registered, its account is still allowed and it carries the `steam` scope. Everything else is answered before the MCP service is reached.
- Steam OpenID assertions are verified server-side with `check_authentication`, with a hardcoded endpoint, strict `claimed_id` matching, `return_to` equality (rebuilt from configuration and the stored transaction, never taken from the request) and single-use nonces. Each pending authorization gets one verification attempt.
- The allow-list is enforced when Steam confirms the sign-in, when the code is redeemed, on every refresh and on every request, so removing an id and restarting takes effect immediately. It consists of SteamID64 numbers only. A vanity name in `STEAM_ID` is a configuration error in this mode: a name can pass to another account, and an allow-list resolved from it at startup would follow.
- Host allow-list and Origin validation on `/mcp`, body limits, header and request timeouts, ten seconds for a request body to arrive, a connection cap, and rate limits per client address. Two rules shape the limits. First, they never refuse a request that shows something valid: a token is looked up before the limiter is asked and only failures are counted (on `/mcp`, `/token`, `/revoke` and the sign-in pages), so invalid requests from an address cannot lock out a valid one from the same address. Only `/authorize` and `/register`, which are anonymous by nature, count every request. Second, running out of room is never a refusal: a full limiter table evicts its oldest window, and a full table of pending authorizations evicts the oldest one that has not come back from Steam (those that have are evicted last).
- Callers are an IPv4 address or an IPv6 /56. Behind a proxy the address comes from the header named by `--client-ip-header`: one entry, the last by default, the Nth from the end with `--client-ip-hops N`. Without the header all callers share one address, so the caps that are meant per caller (pending authorizations, metadata fetches, requests in progress) are not applied per address, and the server warns at startup. The pending authorization was kept in the store, with eviction, and not moved into a signed cookie: that would need a server key and an AEAD for the pre-Steam stage only, and `state` plus the redirect URI do not reliably fit a cookie.
- Tokens, codes, cookies, verifiers and query strings are never logged. SteamIDs are logged at info only for sign-in decisions. Refused requests (`401`, `403`, `429`, a foreign `Origin`) are logged at debug with a summary at info at most once a minute, since anybody can cause them at any rate. The Steam API key never leaves the server and is redacted from logs and errors.
- A maintenance task removes expired authorizations, codes, tokens and nonces, memories and recommendation-log rows past their retention, and stale cache rows, at startup and hourly.

The hosted server uses one server-owned Steam API key. Steam has no delegated access, so in public mode a user's library is visible only if their "Game details" privacy setting is public; the server detects this and explains it. In private mode the owner's own key sees the owner's library regardless.

## 8. Skills, Tasks and MCP Apps

Each is used where it earns its place, and each has a fallback that needs nothing from the client. Client capabilities arrive per request in 2026-07-28, so every decision below is made per request.

### Skills (`io.modelcontextprotocol/skills`)

The server ships a small set of skills (`skills/` in the repository): how to give buy advice, how to recommend, how to curate memories, how to review a backlog. They teach the model the workflow and the etiquette that tool descriptions are too short for: which tool answers which question, present the engine's verdict with its evidence, ask before saving a memory, never invent prices.

The four files are compiled into the binary. The client declares nothing for this extension, so nothing here depends on the request.

- With the extension: `skills/list` and `skills/get` return each skill with its frontmatter and a manifest (URI, SHA-256 digest, size) of its one file, and the client reads `skill://<name>/SKILL.md` through `resources/read` and verifies it against the manifest. The frontmatter is parsed by a deliberately small reader that refuses any YAML it could read differently from a real parser (tabs, a key without `": "`, anything but plain scalars and block scalars); a test holds the four shipped skills to what a YAML parser makes of them, and a skill that does not pass fails the build's tests, not a client.
- Without it: the essentials are in the server instructions (a few sentences, not the skills pasted in) and the prompts follow the same rules. The files are still readable as plain resources, and a resource template, `skill://{name}/SKILL.md`, names them. They are not entries of `resources/list`: that list is the user's own data, which is what a client offers to attach to a conversation.
- The same directory installs directly as Agent Skills for clients that load skills from disk.

A test checks that every tool and every rule a skill mentions exists, so the prose cannot drift from the server.

### Tasks (`io.modelcontextprotocol/tasks`)

Most calls finish in a second or two thanks to batched store requests and caching: on a library of a thousand games, a cold `recommend_games` costs about 15 requests and a cold quick taste profile 7, and warm calls cost none once the backlog has been examined. One call does not fit that description: a full taste analysis of a large, uncached library. It costs one request per 50 played games (18 requests for 700 played games, 64 for 3,000). The Web API budget allows 120 requests back to back and then one per second, and it is shared by everybody on the server; once the burst is spent, a cold analysis proceeds at about 50 games per second, so a very large library, or several large libraries arriving at once, takes correspondingly longer. That call returns a task when the client declares the extension, so the client can poll instead of holding a request open.

- With the extension: `get_taste_profile` with `depth: full` returns `resultType: "task"`. The analysis runs in the background, its progress is the task's status message, `tasks/get` returns the finished tool result, and `tasks/cancel` stops the work. A client that did not declare the extension never receives a task, and neither does a quick analysis. What can be checked at once is checked before the task starts: bad arguments and a library that cannot be read are answered immediately, as for any other client.
- Without it: the same call runs inline with progress notifications, bounded by a time budget (45 seconds, less when the tool deadline is shorter, so that the fallback always fits). If the budget runs out the call returns the quick profile, says so in the first line of the text, and sets `partial: { reason: "time_budget", message }` in the structured content, next to `coverage`, which says how much of the library the profile rests on. What was fetched is cached, so calling again gets further. A task has a budget too (five minutes) and settles the same way.

A full analysis is the one expensive thing a user can ask for, so one limiter covers both paths: four run on the server at once, one per user, and a user starts at most six in ten minutes. Who finds no room is not refused. An inline call waits up to ten seconds, a task as long as its budget lasts, and then the answer is the quick profile with `partial: { reason: "busy", message }`, where the message says whether to wait for the user's own running analysis, to call again in a minute, or not to ask again for a while. A quick profile of a large library rests on the most played games by design and is described that way ("based on your 150 most-played of 198 played games"), without a suggestion to call again; "data could not be loaded" is said only when it could not.

A task result is a user's data, so the registry is built for that rather than taken from the SDK:

- A task belongs to the user who started it. The id is 192 random bits. For any other user, and for a request without a user, `tasks/get` and `tasks/cancel` answer exactly as for an id that never existed, and the id is not echoed.
- A user asking for the same analysis while one runs gets the running task, so a user has one running task per kind of work. The server holds sixteen unfinished tasks. Past that the call is answered inline, under the same limiter, exactly as for a client without the extension: declaring tasks never makes an answer worse.
- A task lives ten minutes from its creation, finished or not. Then it is removed, result included; a user keeps at most four finished results, and a cancelled task counts as finished. Expiry walks an index by age, so no request pays for a sweep of the whole registry.
- `tasks/get` and `tasks/cancel` without a string `taskId` are invalid params (`-32602`).
- A failure of the tool (a private library) is a completed task whose result has `isError`, as the same call would have returned inline. Only a failure of the server itself is a failed task.
- Task state is in process memory. A restart loses running tasks, and `tasks/get` for a lost id returns the same not-found error as for an expired one, which tells the client to call the tool again. Several server processes behind one address would each see only their own tasks; a deployment like that needs sticky routing or should not declare the extension.

Tasks are not used anywhere else. Making every tool a task would add polling latency for no benefit.

### MCP Apps (`io.modelcontextprotocol/ui`)

Three views where a picture beats a paragraph:

- **Recommendations:** cards with artwork, price, discount, reasons, and "not interested" / "tell me more" actions that save a memory or message the chat.
- **Buy advice:** verdict, price against the historic low, review bar, factor list.
- **Memories:** review, edit and delete what the server remembers.

Views are single self-contained HTML files with inline vanilla JavaScript that speak the Apps `postMessage` protocol directly, embedded in the binary. No build step, no JavaScript dependencies. Artwork loads from Steam's CDN, declared in the resource's CSP metadata.

- With the extension: the host renders the view from the same `structuredContent` the model sees, the three `ui://` resources appear in `resources/list`, and the tool's text starts with a note that the result may be shown as an interactive view: if it is, a short comment is enough, otherwise the model presents the result in full. The server knows what the client declared, not what the host rendered, so the note claims no more. The rest of the text stays complete, because the model does not see the view.
- Without it: the tool result is the plain one. The text and structured content are always complete, so the UI is purely additive.

What is advertised to whom follows from the stateless protocol: `tools/list` is the same for every client and cached publicly, so the three tools always carry `_meta.ui.resourceUri` (and the older flat key). A client that does not know the key ignores it. The views are listed in `resources/list` only for a client that declared the extension, so that other clients do not offer three HTML files as attachable context; they can be read by URI either way. Because that list depends on the request, it is marked `cacheScope: private`, so that no shared cache hands one client's list to another. Each view is served as `text/html;profile=mcp-app` with its CSP and border preference on the content item.

What a view tells the model is held to the same rule as the server's text. A game is named by its app id; its name, and memory text, are only added sanitised, cut short and between double quotes they cannot close. "Not interested" saves a `game_feedback` rule on the app id, without the name. Labels for values from a tool result are looked up by own keys only.

A test holds the views to the server: the tools a view calls exist and are the ones its manifest declares, the arguments it sends are accepted, and the samples it is developed against validate against the tools' output schemas.

## 9. Operations

- **Configuration** is flags and environment variables, validated at startup. Secrets come from the environment only.
- **Storage** is one SQLite file under the data directory (WAL, forward-only migrations, mode 0600).
- **Distribution:** one binary (linked against glibc), a small container image published to `ghcr.io/dsp/mcp-server-steam` (stdio by default, so the `docker run -i` form of version 1 still starts it, with the new tools), and `cargo install`.
- **Observability:** structured logs on stderr; `/healthz` for HTTP. `GET /` names the server, its version and `/mcp`, so that somebody who opens the address in a browser sees what it is.
- **Terms:** Steam Web API terms require key confidentiality and a privacy policy for hosted use, and forbid implying Valve affiliation; the README and [HOSTING.md](HOSTING.md) cover these.

## 10. Testing

- Domain: unit tests per module and scenario tests that read as product requirements, against in-memory fakes.
- Clients: fixtures behind a local mock server (a few transcribed from the live store, the rest written by hand from the documentation; `crates/client/tests/fixtures/README.md` says which); adversarial tests for OpenID verification and key redaction.
- Storage: one behavioural suite run against both SQLite and the in-memory reference.
- Protocol: in-process `rmcp` client for every tool, resource and prompt; raw HTTP tests for headers, status codes and auth.
- End to end: the backend exactly as the binary builds it, against a scriptable stand-in for Steam and IsThereAnyDeal on a local port, with real SQLite storage (`crates/server/tests/e2e.rs`). This is where outages, older copies, region locks and currencies are played through, and where the request counts of the expensive calls are pinned as ceilings.
- Interoperability: the official TypeScript client (2026-07-28 pinned) drives the built binary over stdio and HTTP, with and without each extension.
- Each milestone ends with an adversarial review by a reviewer that did not write the code.

## 11. Out of scope for 2.0

Time-to-beat data, friends and social recommendations, family sharing, per-user Steam API keys in hosted mode, multi-instance task storage, and push notifications for price drops (the Events extension would fit later).
