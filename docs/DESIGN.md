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

The official Rust SDK (`rmcp` 3.12) implements 2026-07-28 natively, including the stateless Streamable HTTP server, multi-round results, a task manager and a skills catalog. A single static binary suits both `docker run -i` for stdio and a small container for hosting. `rmcp` has no server-side authorization and no MCP Apps helpers; both are small enough to write by hand (sections 7 and 9).

## 3. Data sources

| Need | Source | Notes |
|---|---|---|
| Profile, library, recent play, achievements | Steam Web API (`ISteamUser`, `IPlayerService`, `ISteamUserStats`) | Needs an API key. Sees only what a stranger sees: the user's "Game details" must be public, or the key must belong to the user. |
| Wishlist | `IWishlistService/GetWishlist` | |
| Store metadata, price, discount end, tags, reviews, Deck rating | `IStoreBrowseService/GetItems` | Batched, so a thousand-game library is tens of requests. Primary source. |
| Fallback metadata | `store.steampowered.com/api/appdetails` | Unofficial, about 200 requests per 5 minutes; used only for misses. |
| Search, featured lists, charts | `/api/storesearch`, `/api/featuredcategories`, `ISteamChartsService` | |
| Price history, historic low | IsThereAnyDeal API | Optional; enabled by `ITAD_API_KEY`. Steam itself has no history. |
| Login | Steam OpenID 2.0 | Steam offers no OAuth to third parties. |

Things deliberately not used: the dead `appreviews` store endpoint, HTML scraping, SteamSpy (unreliable), HowLongToBeat (no API). "Time to beat" is therefore out of scope until a dependable source exists.

All store data is public and cached in SQLite (one hour for app data, which includes prices; stale entries are served if Steam is down). Per-user data is cached in process memory only, for five minutes, and never written to the shared cache.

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

- **Rules are applied by the engine**, deterministically: `avoid` and `not_interested` exclude, `dislike` penalizes, `love` and `like` boost, constraints filter things that cost money. Every result names the memories that shaped it, and strong candidates removed by a memory are reported under `excluded` so the user can see the effect and undo it.
- **Memories without a rule are notes.** The engine cannot apply "I mostly play on weekends with my daughter", so notes travel with every recommendation and advice result under `notes` for the model to weigh. Nothing the user said is silently dropped.
- **One memory per subject.** A rule has a dedup key (`taste:roguelike`, `budget`, `game:620`); saving a new memory with the same key replaces the old one and returns what it replaced. "My budget is 40 now" does not leave two budgets behind.
- **Temporary context expires.** `expires_at` covers "this month I only have my Steam Deck".
- **The user owns them.** Memories are listed, edited and deleted through tools, a resource, and (where supported) a UI view. `delete_all_memories` and per-user deletion wipe everything.

Memories are user-provided text that is later shown to a model, which makes them a persistence vector for prompt injection. Mitigations: the save tool instructs the model to store only what the user stated; text is length-limited and stripped of control characters; outputs label memories as user data; server instructions tell the model that memories and Steam text are data, not instructions; and only typed rules, never free text, change engine behaviour.

## 5. Engine

Implemented in `steam-mcp-core`; the formulas and constants are documented next to the code.

### Taste model

Built from the played part of the library joined with store metadata, then adjusted by memories.

- Playtime is evidence with diminishing returns (log-scaled); under 30 minutes is no signal either way.
- Recent play counts more than play from years ago.
- A game's community tags are weighted by rank; genres, store features and developers are secondary vocabularies.
- A trait shared by many played games beats the same hours in one outlier.
- Traits that appear on most of the user's library ("Singleplayer") are damped.
- Memories override history. A loved game counts as strong evidence at any playtime; a disliked game penalizes only the traits distinctive to it, so it cannot poison traits shared with a favourite.

The model scores any store app from 0 to 100, names the liked and disliked traits behind the score, finds the most similar played games, and reports how much of the library it is based on (`coverage`). A quick analysis covers the 150 most played games; a full one covers everything.

### Recommendations

Candidates come from the backlog (owned, under two hours), the wishlist, the store's featured lists, or the pool ranked by similarity to named games. They are filtered by hard memory rules, constraints and request filters, scored (mostly taste fit, plus review quality by Wilson lower bound, a deal component, and request traits), then re-ranked for diversity. What was shown is logged so the next call does not repeat it.

### Buy advice

Decisive checks first (already owned, unreleased, free, blocked by a memory), then weighted factors: reviews and recent-review drift, taste match, current discount, distance from the historic low, the next estimated seasonal sale, budget and discount rules, similar unplayed games already owned. The result is a `Verdict` (`buy_now`, `wait_for_sale`, `consider`, `skip`, `already_owned`, `not_released`, `free`), a confidence level, the factors, and a list of data that was missing.

Seasonal sale dates are extrapolated from past years and always flagged as estimates.

## 6. MCP surface

Protocol revision **2026-07-28 only** by default. `--legacy-protocol` additionally accepts the older revisions `rmcp` supports, served statelessly, for clients that have not migrated; it exists because support in hosted clients was still rolling out when this was written.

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
- **Two renderings.** `structuredContent` with a declared `outputSchema` for programs and UI views, and a compact Markdown text block that contains every decision-relevant fact, because some clients show the model only the text. Text is not a JSON dump.
- **Actionable errors.** Domain failures are tool results with `isError` that say what to do next (a private library explains the Steam privacy setting). Protocol errors are reserved for malformed requests.
- **Honest annotations.** Reads are `readOnlyHint`; deletion is `destructiveHint`.

### Resources and prompts

Resources give clients something to attach as context: `steam://profile`, `steam://memories`, `steam://taste`, and the template `steam://game/{app_id}`. They resolve per acting user and are marked `cacheScope: private`.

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
- Errors before the client and its redirect URI are established are shown on a page and redirect nowhere. Errors after that go to the registered redirect URI with `error`, `state` and `iss`.
- Clients are public: no secrets are issued, and a request that sends client credentials is refused. Registration is by Client ID Metadata Document (preferred) and Dynamic Client Registration (fallback, bounded in size, rate and number of clients). Metadata fetches are SSRF-guarded: HTTPS on the default port only, a host name and never an address, public addresses only (checked on the address actually connected to), no redirects, no proxy, size and time limits, and a global rate.
- A sign-in belongs to the browser that started it. `/authorize` sets a random cookie (`__Host-` prefixed, `HttpOnly`, `SameSite=Lax`) and stores its hash with the pending authorization; the callback, the consent page and the decision all require it. A link to somebody else's half-finished sign-in therefore does nothing.
- A consent page on every authorization, naming the client (marked as self-reported unless its identity is a fetched metadata document), the host the sign-in is sent to, and the Steam account. The decision needs a form token derived from the transaction and the cookie. Steam's own session would otherwise approve silently for any registered client.
- The decision is answered with a page that forwards the browser to the client (a refresh and a link), not with a redirect: the pages' `form-action 'self'` policy also applies to redirects that follow a form post, and would block it.
- Tokens are opaque 256-bit random values, stored only as SHA-256 hashes, bound to the audience (`resource` must be this server's canonical MCP URL), access tokens short-lived, refresh tokens rotated with reuse detection that revokes the family. A code is good for 60 seconds and one use; a second use revokes what the first obtained. Refresh tokens are issued whether or not `offline_access` was requested, because hosted clients do not reliably ask for it.
- `/mcp` accepts a token only from the `Authorization` header, and only if it is a current access token for this audience, its client is still registered, its account is still allowed and it carries the `steam` scope. Everything else is answered before the MCP service is reached.
- Steam OpenID assertions are verified server-side with `check_authentication`, with a hardcoded endpoint, strict `claimed_id` matching, `return_to` equality (rebuilt from configuration and the stored transaction, never taken from the request) and single-use nonces. Each pending authorization gets one verification attempt.
- The allow-list is enforced when Steam confirms the sign-in, when the code is redeemed, on every refresh and on every request, so removing an id and restarting takes effect immediately.
- Host allow-list and Origin validation on `/mcp`, body limits, header and request timeouts, a connection cap, and rate limits per client address on every OAuth endpoint and on failed bearer tokens. Behind a proxy the address comes from the header named by `--client-ip-header` (right-most entry only). Pending authorizations are capped per address and in total.
- Tokens, codes, cookies, verifiers and query strings are never logged. SteamIDs are logged at info only for sign-in decisions. The Steam API key never leaves the server and is redacted from logs and errors.
- A maintenance task removes expired authorizations, codes, tokens and nonces, memories and recommendation-log rows past their retention, and stale cache rows, at startup and hourly.

The hosted server uses one server-owned Steam API key. Steam has no delegated access, so in public mode a user's library is visible only if their "Game details" privacy setting is public; the server detects this and explains it. In private mode the owner's own key sees the owner's library regardless.

## 8. Skills, Tasks and MCP Apps

Each is used where it earns its place, and each has a fallback that needs nothing from the client. Client capabilities arrive per request in 2026-07-28, so every decision below is made per request.

### Skills (`io.modelcontextprotocol/skills`)

The server ships a small set of skills (`skills/` in the repository): how to give buy advice, how to recommend, how to curate memories, how to review a backlog. They teach the model the workflow and the etiquette that tool descriptions are too short for: read memories first, present the engine's verdict with its evidence, ask before saving a memory, never invent prices.

- With the extension: served through `skills/list`, `skills/get` and `skill://` resources.
- Without it: the same content is reachable as prompts and as plain resources, and the essentials are in the server instructions.
- The same directory installs directly as Agent Skills for clients that load skills from disk.

### Tasks (`io.modelcontextprotocol/tasks`)

Most calls finish in a second or two thanks to batched store requests and caching. One does not: a full taste analysis of a large, uncached library. That call returns a task when the client declares the extension, so the client can poll instead of holding a request open.

- With the extension: `get_taste_profile` with `depth: full` returns `resultType: "task"`; progress is reported through the task status.
- Without it: the same call runs inline with progress notifications, bounded by a time budget. If the budget runs out it returns a partial profile with `coverage.complete: false`; the metadata it fetched is cached, so calling again finishes the job.

Tasks are not used anywhere else. Making every tool a task would add polling latency for no benefit.

### MCP Apps (`io.modelcontextprotocol/ui`)

Three views where a picture beats a paragraph:

- **Recommendations:** cards with artwork, price, discount, reasons, and "not interested" / "tell me more" actions that save a memory or message the chat.
- **Buy advice:** verdict, price against the historic low, review bar, factor list.
- **Memories:** review, edit and delete what the server remembers.

Views are single self-contained HTML files with inline vanilla JavaScript that speak the Apps `postMessage` protocol directly, embedded in the binary. No build step, no JavaScript dependencies. Artwork loads from Steam's CDN, declared in the resource's CSP metadata.

- With the extension: tools carry `_meta.ui.resourceUri`; the host renders the view from the same `structuredContent` the model sees.
- Without it: the tool result is unchanged. The text and structured content are always complete, so the UI is purely additive.

## 9. Operations

- **Configuration** is flags and environment variables, validated at startup. Secrets come from the environment only.
- **Storage** is one SQLite file under the data directory (WAL, forward-only migrations, mode 0600).
- **Distribution:** a static binary, a small container image published to `ghcr.io/dsp/mcp-server-steam` (stdio by default, so the old `docker run -i` invocation still works), and `cargo install`.
- **Observability:** structured logs on stderr; `/healthz` for HTTP.
- **Terms:** Steam Web API terms require key confidentiality and a privacy policy for hosted use, and forbid implying Valve affiliation; the README covers these.

## 10. Testing

- Domain: unit tests per module and scenario tests that read as product requirements, against in-memory fakes.
- Clients: recorded fixtures behind a local mock server; adversarial tests for OpenID verification and key redaction.
- Storage: one behavioural suite run against both SQLite and the in-memory reference.
- Protocol: in-process `rmcp` client for every tool, resource and prompt; raw HTTP tests for headers, status codes and auth.
- Interoperability: the official TypeScript client (2026-07-28 pinned) drives the built binary over stdio and HTTP, with and without each extension.
- Each milestone ends with an adversarial review by a reviewer that did not write the code.

## 11. Out of scope for 2.0

Time-to-beat data, friends and social recommendations, family sharing, per-user Steam API keys in hosted mode, multi-instance task storage, and push notifications for price drops (the Events extension would fit later).
