# Implementation plan

Companion to [DESIGN.md](DESIGN.md). The work is split so that independent pieces are built in parallel against a contract written first, and every milestone ends with an adversarial review by a reviewer that did not write the code.

## Milestone 0: contract (sequential)

Written first, by hand, because everything else depends on it.

- Cargo workspace, lints, formatting.
- `steam-mcp-core` contract: ids, domain model, memory model, ports, structured output shapes, the `Advisor` trait, in-memory fakes of every port.

Exit: the workspace builds; the fakes pass their own tests.

## Milestone 1: the working server (four parallel tracks)

| Track | Crate | Delivers |
|---|---|---|
| A | `steam-mcp-client` | Steam Web API, store and IsThereAnyDeal clients; rate limiting, retries, key redaction; caching decorators; Steam OpenID verification; live smoke example |
| B | `steam-mcp-storage` | SQLite database and migrations; memory store; cache; OAuth record store; per-user deletion |
| C | `steam-mcp-core` | Library analytics, taste model, constraints, sale calendar, recommendations, buy advice, deals, `SteamAdvisor` |
| D | `mcp-server-steam` | CLI and config; stdio and Streamable HTTP (auth `none` and `token`); all tools with text and structured output; resources; prompts; instructions; error mapping |

Tracks code only against the Milestone 0 contract, so they cannot block each other. Track D tests against a stub `Advisor`.

Integration (sequential): merge the tracks, write the composition root that wires real clients and stores into `SteamAdvisor`, and add end-to-end tests that drive the real advisor through the MCP layer with fake Steam data.

Exit: `mcp-server-steam stdio` and `mcp-server-steam http` answer every tool against fakes end to end; fmt, clippy and tests are clean.

**Adversarial review 1** covers: correctness of scoring and verdict logic, per-user isolation in storage and tools, secret handling, HTTP hardening, spec conformance of the wire format, and test quality. Findings are fixed before Milestone 2.

## Milestone 2: login and extensions (four parallel tracks)

| Track | Delivers |
|---|---|
| E | `oauth` auth mode: protected resource metadata, authorization server metadata, `/authorize`, Steam OpenID federation, consent page, `/token`, `/register`, Client ID Metadata Documents with SSRF guard, public mode and `STEAM_ALLOWED_IDS` private mode, rate limits |
| F | Skills: the `skills/` directory, serving through the Skills extension, resource and prompt fallbacks |
| G | Tasks: `get_taste_profile` full analysis as a task, inline fallback with time budget and partial results |
| H | MCP Apps: recommendation, buy-advice and memory views; `_meta.ui` wiring; CSP metadata; view tests in a headless browser |

Exit: a browser-driven test completes the full OAuth flow against a fake Steam OpenID endpoint in both public and private mode; each extension works when the client declares it and is invisible when it does not.

**Adversarial review 2** covers: the OAuth server (redirect validation, PKCE, code and refresh-token replay, audience binding, CSRF on consent, allow-list bypass, SSRF in metadata fetch, open-redirect and mix-up attacks), OpenID verification, extension fallbacks, and XSS in the views (all Steam and memory text is untrusted).

## Milestone 3: interoperability and release

- End-to-end interoperability tests with the official TypeScript client pinned to 2026-07-28, over stdio and HTTP, with and without each extension.
- Dockerfile (static binary, stdio by default), CI (fmt, clippy, tests, interoperability), release workflow publishing to `ghcr.io/dsp/mcp-server-steam`.
- README: quick start for stdio, private hosting and public hosting; configuration reference; privacy and Steam terms notes.

**Adversarial review 3** is a final pass over the whole change as a user and as an attacker: fresh-clone build, documentation accuracy, anything the earlier reviews deferred.

## Known limits of this build

- Steam's hosts were not reachable from the build environment. Clients are tested against recorded and documented response shapes; `cargo run -p steam-mcp-client --example live_smoke` must be run once with a real key to confirm them.
- No hosted client was available to test against. The OAuth flow is tested with the reference TypeScript client and a browser, not with Claude or ChatGPT themselves.
