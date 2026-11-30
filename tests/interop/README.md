# Interoperability tests

This suite proves that the built `mcp-server-steam` binary works with the official TypeScript MCP client. The Rust tests drive the server in process with `rmcp`, which is the library the server is written with, so they cannot notice where the two ends agree with each other and disagree with everybody else. Here the client is `@modelcontextprotocol/client`, the server is the real executable started as a host or an operator starts it, and nothing between them is mocked.

Steam is not contacted. The server talks to stand-ins for Steam that run inside the test process.

## What it proves

Every test starts its own server (a child process on its own loopback port, or on stdio) with a fresh data directory, and its own stand-in for Steam. The client is pinned to protocol revision 2026-07-28 unless a test says otherwise.

| File | What is covered |
| --- | --- |
| `stdio.test.mjs` | `server/discover`; `tools/list` with all 15 tools, each input and output schema compiled by Ajv in strict mode with no warnings; every tool called once against the fixture account, with `structuredContent` validated against the tool's `outputSchema`; the memory lifecycle (save, list, update, delete, delete all); a private profile and a failing Steam (HTTP 500) as tool errors; resources and prompts; cancellation; progress. |
| `http.test.mjs` | Streamable HTTP with `--auth none` on loopback and with `--auth token`: the smoke subset, 401 without a token and with a wrong one (including the `WWW-Authenticate` challenge), the CORS preflight from an allowed origin and the refusal of any other origin, progress over the event stream, cancellation by hanging up, and the start-up refusals (no authentication off loopback, missing or short tokens). |
| `oauth.test.mjs` | `--auth oauth` in private mode (allow-list) and public mode. The SDK's own OAuth client does the protocol: discovery from the 401 challenge, protected-resource and authorization-server metadata, dynamic client registration, PKCE, the `resource` parameter, the token request and the refresh. A scripted browser does what the user does: it follows the redirects to the Steam sign-in, comes back, reads the consent page, posts its form with the CSRF token, and lands on the client's loopback address. Then: authenticated tool calls, a token refresh after the access token stops working, replay of a code and of a refresh token, an account that is not on the allow-list (refused, no code, no token), Deny, and two users of a public server who each see only their own account and memories. |
| `extensions.test.mjs` | A client that declares `io.modelcontextprotocol/ui`, `/skills` and `/tasks` lists and reads the three views, lists the four skills through the SDK's `SkillsClient` and verifies every file against its digest, and runs `get_taste_profile` with `depth: "full"` as a task to completion (and cancels one) through the SDK's tasks extension client. A client that declares nothing gets the same tools with the same schemas, an inline result for the same call, and no task. |
| `legacy.test.mjs` | The SDK client with no version pinned (the `initialize` handshake of the older revisions) completes the smoke subset over stdio and HTTP against a server started with no option for it, also when the former `MCP_LEGACY_PROTOCOL` variable is still set. Against a server started with `--strict-protocol` it is refused with the unsupported-version error (`-32022`, naming the requested and the supported revision). |
| `prefix.test.mjs` | With `--tool-prefix steam_` (or `TOOL_PREFIX`) over stdio, over HTTP and for a client of an older revision: the 15 tools are listed and called as `steam_...`, the name without the prefix is unknown, and error texts, the instructions, the prompts and the views use the prefixed names. A prefix with other characters, or longer than 32, stops the start. |
| `binary.test.mjs` | The binary under test exists, and is the kind of build the suite can test completely. |

The smoke subset (`lib/smoke.mjs`) is shared by all transports and modes: the three listings, a tool and a resource that need Steam, a round trip through storage, and a prompt.

## Running it

The suite builds nothing. Build the test binary first, from the repository root, then run the tests with Node 22 or newer:

```sh
cargo build -p mcp-server-steam --features interop
cd tests/interop
npm ci
npm test
```

`npm test` takes a few seconds; the test files run in parallel.

- `MCP_SERVER_STEAM_BIN` names the binary to test. Without it, `target/debug/mcp-server-steam` in the repository is used. When there is no binary at that path, every test file fails with a message that says so and how to build one.
- `node --test oauth.test.mjs` runs one file, and `node --test --test-name-pattern "refresh"` selects tests by name.
- A failing test prints the log of every server it started.
- A binary built without the `interop` feature cannot be pointed at the stand-ins. The suite then refuses the tests that need Steam or the sign-in through Steam (they are reported as skipped, with the reason), still runs everything else, and fails in `binary.test.mjs` so that the gap cannot go unnoticed. Set `INTEROP_ALLOW_PLAIN_BINARY=1` to run only the rest on purpose, for example against a release binary.

Dependencies are pinned to exact versions in `package.json` and locked in `package-lock.json`.

## The stand-ins for Steam

`lib/fake-steam.mjs` is one plain `node:http` server per test. It plays three parts:

- The Steam Web API and the Steam store. It answers the endpoints the server uses from the JSON fixtures in `crates/client/tests/fixtures/`, which it reads from there at start; nothing is copied. Together they describe a small account: a public profile, a library of two games, recent play, a wishlist, achievements, store data and prices. A test can make an account private, make an endpoint fail with a status of its choice, or hold an answer back until it says so, which is how cancellation, progress and tasks are tested without a sleep.
- IsThereAnyDeal is not configured in any test, so the server never calls it. Its address is redirected to the stand-in all the same, so that a mistake cannot reach the real service.
- Steam's OpenID provider. `GET /openid/login` plays the page where a user signs in: the scripted browser carries a cookie that says which account is signed in to Steam, and the stand-in redirects back with a signed-looking assertion for it. `POST /openid/login` is `check_authentication`: the stand-in confirms an assertion that it issued, once. The server's own verification of the assertion (claimed identity, return address, nonce, endpoint) runs unchanged.

A request the stand-in has no answer for is recorded, and a test that otherwise passed fails on it.

The scripted browser (`lib/browser.mjs`) keeps cookies, follows redirects and page refreshes, and submits the one form of a page. It runs no scripts, and the pages of the server need none.

## How the server is pointed at the stand-ins, and why it is safe

The server sends a Steam Web API key to Steam and trusts Steam's answer about who signed in. A setting that says "Steam is at this address" would therefore be a way to steal the key and to sign in as anybody. The release binary has no such setting: no flag, no environment variable, no configuration file entry. The addresses of Steam are constants.

The test binary differs from the release binary by one Cargo feature of the `mcp-server-steam` crate, `interop`, which is off by default:

```sh
cargo build -p mcp-server-steam --features interop
```

With the feature, the module `crates/server/src/interop.rs` is compiled in. It reads four environment variables:

| Variable | Stands in for |
| --- | --- |
| `STEAM_MCP_INTEROP_STEAM_WEB_API_URL` | `https://api.steampowered.com` |
| `STEAM_MCP_INTEROP_STEAM_STORE_URL` | `https://store.steampowered.com` |
| `STEAM_MCP_INTEROP_ITAD_URL` | `https://api.isthereanydeal.com` |
| `STEAM_MCP_INTEROP_STEAM_OPENID_URL` | `https://steamcommunity.com/openid/login` |

The design has four layers, so that no single mistake turns into an open door:

1. Without the feature the module does not exist. The variables are not read, their names are not in the executable, and setting them changes nothing. This is the property that matters, and `crates/server/tests/interop_gate.rs` holds the default build to it: it searches the built binary for the variable prefix, starts it with every variable set to a foreign address and checks that it runs as if they were not there, checks `--version` and `--help`, and checks in the source that the only path to the overrides is behind `cfg(feature = "interop")`, that the feature is not a default feature, and that neither the workspace manifest nor the `Dockerfile` mentions it. CI runs this test against the default build in the `interop` job, before the feature is switched on.
2. With the feature, a variable is accepted only if it is a plain `http` URL on a loopback address (`127.0.0.1`, `[::1]` or `localhost`) without credentials. Anything else stops the start with an error. A test binary that ended up where it should not be still cannot be told to send a key or a sign-in to another machine.
3. A test binary says what it is. `--version` prints `interop test build, not for release`, and every start with a variable set logs a warning that names the variables. The suite uses the `--version` marker to tell the two kinds of build apart, which is how it knows to refuse the Steam-backed tests against a release binary.
4. The feature is separate from the `testing` feature that the Rust tests use, so building or testing the crate in the ordinary way never produces a binary that honours the variables. The release build and the container image use default features.

Apart from the addresses of Steam, the test binary is the release binary: the same command line, the same checks at start (for example, `--auth none` only on loopback), the same sign-in verification, the same storage. The suite gives each server an environment that contains nothing but what the test sets, and uses an API key that Steam has never seen.

## Layout

```
lib/server.mjs       finds the binary, starts it (stdio or HTTP), waits until it is ready, cleans up
lib/fake-steam.mjs   the stand-ins for the Steam Web API, the store and Steam's OpenID provider
lib/clients.mjs      SDK clients as hosts configure them, the host side of the SDK's OAuth client, raw JSON-RPC
lib/browser.mjs      the scripted browser
lib/scenario.mjs     one test, one world: servers, stand-in and clients of its own, taken down in every case
lib/schema.mjs       Ajv in strict mode
lib/smoke.mjs        the smoke subset and the names the server is expected to list
```

Readiness is never guessed with a sleep. An HTTP server is ready when it logs its address (it listens on port 0 and says which port it got) and `/healthz` answers; a stdio server is ready when it answers the client. The `oauth` mode has to know its public URL before it starts, so its port is chosen first, and the start is repeated if another process took the port in between. Every scenario has a deadline of its own, and servers and data directories are removed when it ends, however it ends, and when the test process exits.
