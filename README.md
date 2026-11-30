# mcp-server-steam

A [Model Context Protocol](https://modelcontextprotocol.io) server that turns an assistant into a Steam advisor. It knows what you have played, tells you whether a game is worth buying right now, and recommends what to play or buy next. It remembers your long-term preferences ("no horror", "never more than 30 euros", "must run on the Steam Deck") and applies them to every answer.

> **Status: alpha.** Version 2 is a ground-up rewrite in Rust. It has not yet been run against the live Steam Web API or a hosted client: read [Known limits](#known-limits) first. Coming from version 1? See [Upgrading from version 1](#upgrading-from-version-1).

Things you can ask once it is connected:

- "Should I buy Hades II now or wait for a sale?"
- "What should I play tonight from my backlog? Something short."
- "Find me deals under 15 euros that fit my taste."
- "What kind of player am I, according to my library?"
- "Remember that I do not like roguelikes with permadeath."

## How it works

The server computes, the model narrates. Verdicts, fit scores and reasons come from a deterministic engine that reads your library, play time, wishlist, store data, review scores, price history and your saved preferences. The model receives the result with its evidence and explains it. It does not have to guess from raw API dumps.

**Preferences that last.** The assistant can save what you tell it as a memory. A memory is a sentence in your words, optionally with a rule the engine enforces: a taste (love, like, dislike, avoid), a budget, a minimum discount, a required platform, a minimum review score, or a verdict on a specific game. Rules filter and re-rank every recommendation, and each result says which memories shaped it. You can list, change and delete memories at any time, or wipe them all.

## Quick start (local)

You need two things from Steam:

1. A Web API key from <https://steamcommunity.com/dev/apikey>.
2. Your SteamID64 (17 digits), your custom profile name, or your profile URL. The number is the safer choice: a custom name can be changed and then taken by another account, and the server would follow the name.

Your profile's "Game details" must be visible to the key for the library tools to work.

### Claude Desktop and other clients that start a local process

With Docker:

```json
{
  "mcpServers": {
    "steam": {
      "command": "docker",
      "args": [
        "run", "-i", "--rm",
        "-v", "mcp-server-steam:/data",
        "-e", "STEAM_ID", "-e", "STEAM_API_KEY",
        "ghcr.io/dsp/mcp-server-steam:2.0.0-alpha.1"
      ],
      "env": {
        "STEAM_ID": "your SteamID64",
        "STEAM_API_KEY": "your key"
      }
    }
  }
}
```

The volume keeps your saved preferences between runs. Name the version: while version 2 is in pre-release, `latest` still points at version 1. The image is published with each release; before the first one, build it yourself with `docker build -t mcp-server-steam .` and use that name.

With a locally built binary:

```sh
cargo install --locked --git https://github.com/dsp/mcp-server-steam mcp-server-steam
```

```json
{
  "mcpServers": {
    "steam": {
      "command": "mcp-server-steam",
      "env": {
        "STEAM_ID": "your SteamID64",
        "STEAM_API_KEY": "your key"
      }
    }
  }
}
```

### Claude Code

```sh
claude mcp add steam -e STEAM_ID=<your SteamID64> -e STEAM_API_KEY=<your key> -- mcp-server-steam
```

### Protocol revision

The server speaks MCP revision **2026-07-28** and also serves clients of older revisions, the ones that start with `initialize`. To accept 2026-07-28 only, add `--strict-protocol` or set `MCP_STRICT_PROTOCOL=1`.

## Hosting it

`mcp-server-steam http` serves the same tools over Streamable HTTP at `/mcp`, so hosted clients such as Claude.ai can use it. There are three ways to protect it:

| Mode | Who can use it | Use it for |
|---|---|---|
| `--auth none` | Anyone who can reach the port. Refused on non-loopback addresses unless you insist. | Local testing |
| `--auth token` | Holders of a bearer token from `MCP_AUTH_TOKENS`. Everyone acts as `STEAM_ID`. | Your own scripts and clients that accept a static token |
| `--auth oauth` | People who sign in through Steam. | Claude.ai and other hosted clients |

OAuth mode has two settings:

- **Private.** The server is reachable from the internet, but only the SteamIDs in `STEAM_ALLOWED_IDS` can sign in. Everyone else is turned away after the Steam login. This is the mode for "my own server that only I can use".
- **Public.** With `--oauth-public`, anyone can sign in through Steam and gets their own library, advice and memories, isolated from everyone else.

```sh
STEAM_API_KEY=... STEAM_ALLOWED_IDS=<your SteamID64> \
  mcp-server-steam http --listen 127.0.0.1:8080 \
  --auth oauth --public-url https://steam.example.com \
  --client-ip-header X-Forwarded-For
```

The server speaks plain HTTP and expects a reverse proxy in front of it that terminates TLS. [docs/HOSTING.md](docs/HOSTING.md) has the full walkthrough: reverse proxy setup, running it in a container, every option, connecting from Claude.ai and Claude Code, and the security model.

## Tools

| Tool | What it answers |
|---|---|
| `get_profile` | Who the user is on Steam and a summary of the library |
| `get_library` | Owned games, filtered and sorted (unplayed, most played, recently played, by name) |
| `get_recent_activity` | What was played in the last two weeks |
| `get_taste_profile` | Which tags, genres and traits the user gravitates to, from play time |
| `search_games` | Find games in the store by name |
| `get_game` | Store facts for one game: price, reviews, platforms, Deck status, ownership |
| `get_buy_advice` | Buy now, wait for a sale, or skip, with the factors behind the verdict |
| `get_wishlist` | The wishlist with current prices and what is on sale |
| `find_deals` | Discounted games ranked by fit, within budget and discount rules |
| `recommend_games` | What to play from the backlog or buy next, with reasons and exclusions |
| `save_memory`, `list_memories`, `update_memory`, `delete_memory`, `delete_all_memories` | Long-term preferences |

Every tool returns a compact text answer and the same data as structured content with an output schema. Games can be referenced by app id, store URL or name.

The server also offers resources (`steam://profile`, `steam://memories`, `steam://taste`, `steam://game/{app_id}`) and prompts (`buy-advice`, `what-to-play`, `backlog-review`, `deal-hunt`, `taste-interview`).

### Optional protocol extensions

Each of these improves the experience in clients that support it. Clients that do not support them lose nothing: the tools behave the same.

- **MCP Apps.** Recommendations, buy advice and the memory list come with interactive views: game cards with prices and reasons, one-click "not interested", and an editor for saved preferences.
- **Skills.** The server ships skills that teach a model how to give good buy advice, recommendations and backlog reviews with these tools. The same guidance is available as prompts.
- **Tasks.** A full taste analysis of a very large library runs as a background task with progress. Without task support it runs inline within a time budget and says so if the result is partial.

## Configuration

Nearly every option is also an environment variable. Run `mcp-server-steam --help` and `mcp-server-steam http --help` for the authoritative list.

| Variable | Meaning |
|---|---|
| `STEAM_API_KEY` | Steam Web API key. Needed for library, play history and wishlist. Store search, game facts, buy advice, deals and store recommendations work without it and say that ownership and taste are unknown. Environment only. |
| `STEAM_ID` | The Steam account to act as: SteamID64, custom profile name or profile URL. Prefer the SteamID64, which stays with the account. Ids written as `STEAM_0:0:1` or `[U:1:2]` are converted. A custom profile name needs `STEAM_API_KEY` to be looked up. Required except in OAuth mode, where only the SteamID64 is accepted. |
| `ITAD_API_KEY` | Optional [IsThereAnyDeal](https://isthereanydeal.com) key. Adds price history ("lowest price ever", "usual sale price") to buy advice and deals. Environment only. |
| `STEAM_COUNTRY` | Two-letter store region for prices, such as `DE` or `GB` (not `UK`). Default: the country on the Steam profile, or `US` when the profile does not say. |
| `STEAM_LANGUAGE` | Store language as Steam names it (`german`, not `de`). Default `english`. |
| `STEAM_MCP_DATA_DIR` | Where preferences and caches are stored. Default: the platform data directory. `/data` in the container image. |
| `LOG_LEVEL` | `error`, `warn`, `info` (default), `debug`, `trace`. Logs go to stderr. An unknown value logs at `info`. |
| `MCP_STRICT_PROTOCOL` | Accept MCP revision 2026-07-28 only. By default older revisions are served too. |
| `TOOL_PREFIX` | Text put in front of every tool name, for example `steam_`, for when names collide with another server. At most 32 letters, digits, `_` or `-`. |
| `MCP_LISTEN` | HTTP listen address. Default `127.0.0.1:8080`. |
| `MCP_PUBLIC_URL` | The URL clients use to reach the server. Required behind a proxy and in OAuth mode. |
| `MCP_AUTH` | `none`, `token` or `oauth`. |
| `MCP_AUTH_TOKENS` | Bearer tokens for token mode, comma separated, at least 32 characters each. Environment only. |
| `STEAM_ALLOWED_IDS` | SteamID64s that may sign in, in private OAuth mode. |
| `MCP_ALLOWED_ORIGINS` | Extra browser origins allowed to call `/mcp`. |

## Your data

- **What is stored.** A SQLite database in the data directory (`steam.db`, with its `-wal` and `-shm` companions while the server runs) holds your saved preferences, a log of past recommendations (so they are not repeated) and a cache of public store data. In OAuth mode it also holds the registered client applications, sign-ins in progress and hashed login tokens. Library and play-time data is fetched from Steam when needed and kept in memory for a short time only.
- **What leaves the machine.** The server sends requests to Steam (`api.steampowered.com`, `store.steampowered.com`, `steamcommunity.com`) and, if you set a key, to IsThereAnyDeal. In OAuth mode it also fetches the metadata document of a client application that identifies itself by a URL. There is no telemetry. The interactive views, where a client shows them, load game artwork from Steam's image servers directly in that client.
- **Deleting it.** `delete_all_memories` removes your saved preferences and your recommendation history. Login tokens expire by themselves, or when you remove the connection in your client. Deleting the data directory removes everything for everyone.
- **Keys.** API keys are read from the environment, never from the command line, and are never logged or returned to clients.

This project is not affiliated with Valve or Steam. Steam and the Steam logo are trademarks of Valve Corporation. Use of the Steam Web API is subject to the [Steam Web API Terms of Use](https://steamcommunity.com/dev/apiterms).

## Development

```sh
cargo test --workspace --all-features     # unit, integration and protocol tests
cargo clippy --workspace --all-targets --all-features -- -D warnings
cd crates/server/ui/tests && npm ci && npx playwright install chromium && npm test   # MCP Apps views in a headless browser
cargo build -p mcp-server-steam --features interop && (cd tests/interop && npm ci && npm test)   # the built binary against the official TypeScript client
```

The last line builds a test binary that must never be released: see [tests/interop/README.md](tests/interop/README.md).

The workspace has four crates: `crates/core` (domain model and the advisor engine, no I/O), `crates/client` (Steam and IsThereAnyDeal clients), `crates/storage` (SQLite) and `crates/server` (the MCP server, CLI and HTTP layer). [docs/DESIGN.md](docs/DESIGN.md) explains the design and [docs/PLAN.md](docs/PLAN.md) how it was built.

To check the Steam clients against the live services with your own key:

```sh
STEAM_API_KEY=... STEAM_ID=... cargo run -p steam-mcp-client --example live_smoke
```

## Known limits

- **Never run against the live services.** The place this was built could not reach Steam. A few public store responses in the tests are transcriptions of real ones; every Steam Web API and IsThereAnyDeal response is written by hand from the documentation. The first run with a real key is the first real test: run the live smoke test above once, and please report anything that fails.
- **Never run with a hosted client.** The OAuth sign-in is tested end to end with the official TypeScript client and a stand-in for Steam's login page, not with Claude.ai, ChatGPT or a real Steam login.
- Recommendations draw candidates from your backlog, your wishlist and Steam's featured and top lists. The server does not crawl the whole store.
- Background tasks live in the memory of one process. A restart forgets a running taste analysis, and several instances behind a load balancer are not supported.

## Upgrading from version 1

Version 1 was a Java server with two tools. Version 2 shares the image name and little else:

- The tools `get-games` and `get-recent-games` are now `get_library` and `get_recent_activity`, next to thirteen new ones. The server calls itself `mcp-server-steam` instead of `steam-games`.
- `STEAM_API_KEY`, `STEAM_ID` and `TOOL_PREFIX` mean what they did. The `docker run -i` form still works; add a volume for `/data` to keep saved preferences.

## License

MIT. See [LICENSE](LICENSE).
