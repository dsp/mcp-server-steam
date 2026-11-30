# Implementation plan and build record

Companion to [DESIGN.md](DESIGN.md). This is the plan version 2 was built to, with what came of each step. The work was split so that independent pieces could be built in parallel against a contract written first, and every milestone ended with an adversarial review by a reviewer that had not written the code and had to prove each finding with a failing test or a transcript.

## Milestone 0: contract

Written first, by one hand, because everything else depends on it.

- Cargo workspace, lints, formatting.
- `steam-mcp-core` contract: ids, domain model, memory model, ports, structured output shapes, the `Advisor` trait, in-memory fakes of every port.

## Milestone 1: the working server

Four tracks in parallel, each coding only against the Milestone 0 contract:

| Track | Crate | Delivered |
|---|---|---|
| A | `steam-mcp-client` | Steam Web API, store and IsThereAnyDeal clients; rate limiting, retries, key redaction; caching; Steam OpenID verification; live smoke example |
| B | `steam-mcp-storage` | SQLite database and migrations; memory store; cache; OAuth record store; per-user deletion |
| C | `steam-mcp-core` | Library analytics, taste model, constraints, sale calendar, recommendations, buy advice, deals |
| D | `mcp-server-steam` | CLI and config; stdio and Streamable HTTP (auth `none` and `token`); all tools with text and structured output; resources; prompts; instructions; error mapping |

Then the tracks were merged and wired together in one composition root.

**Review 1** (four reviewers: engine, clients, storage, server) covered scoring and verdict logic, per-user isolation, secret handling, HTTP hardening, wire format and test quality. About 65 findings, none critical, 13 serious. The serious ones were in judgement, not plumbing: a taste model that over-trusted thin evidence, large backlogs that were only sampled, an outage read as "owns nothing", verdicts given where no advice was possible. All were fixed, each with the reviewer's failing test turned into a regression test.

## Milestone 2: login and extensions

| Track | Delivered |
|---|---|
| E | `oauth` auth mode: protected resource metadata, authorization server metadata, `/authorize`, Steam OpenID federation, consent page, `/token`, `/register`, Client ID Metadata Documents with a guard against server-side request forgery, public mode and the `STEAM_ALLOWED_IDS` private mode, rate limits |
| F | Skills: the `skills/` directory, served through the Skills extension, with resource and prompt fallbacks |
| G | Tasks: the full `get_taste_profile` analysis as a task, with an inline fallback under a time budget |
| H | MCP Apps: recommendation, buy-advice and memory views; a sanitiser shared between server and views; view tests in a headless browser |

**Review 2** (two reviewers: the authorization server as an attacker, the extensions as a hostile client and hostile store page) found no way past the allow-list and no access across users. It did find eleven weaknesses in the sign-in (among them: one sign-in cookie per browser instead of per sign-in, shared rate-limit budgets that let one caller starve the others, an application name shown as if it were verified) and sixteen in the extensions (argument handling that disagreed with the published schemas, unbounded concurrent analyses, text from store pages reaching the model unsanitised in two places). All were fixed.

A further pass went over the seams between the crates: what the user is told when Steam is down, when store data is old, when a game is not sold in their country, and when a library is too large for one call. Twenty-five end-to-end scenarios now play these through the server exactly as the binary builds it.

## Milestone 3: interoperability and release

- Interoperability tests with the official TypeScript client pinned to 2026-07-28, over stdio and HTTP, through the whole OAuth sign-in, with and without each extension.
- Dockerfile (stdio by default), CI (format, lints, tests, minimum Rust version, views, interoperability, image), release workflow publishing to `ghcr.io/dsp/mcp-server-steam`.
- README and [HOSTING.md](HOSTING.md).

**Review 3** built everything from a fresh clone, followed the documentation as a new user would, and checked every claim in it against the code. Everything the README names built and passed. It found three false claims (what `latest` would point at, what `delete_all_memories` removes, deals without an API key) and a list of start-up mistakes with unhelpful messages. The claims were corrected or made true, and the messages fixed.

## What is not done

These are the things no test here could settle. They are also in the README under "Known limits".

- **The live services.** Steam's hosts were not reachable from the build environment. Every Steam Web API and IsThereAnyDeal response in the tests is written by hand from the documentation. `cargo run -p steam-mcp-client --example live_smoke` must be run once with a real key; expect to fix field names.
- **Hosted clients.** The OAuth sign-in has been driven by the official TypeScript client and a stand-in for Steam's login page, never by Claude.ai, ChatGPT or a real browser at Steam.
- **Smaller known gaps.** `save_memory` reports one replaced memory although a lasting rule can replace several. When Steam's batched store endpoint is down, only the first ten games of a call fall back to the slower one. Tasks are kept in the memory of one process.
