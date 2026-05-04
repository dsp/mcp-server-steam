# MCP Steam Server

A [Model Context Protocol](https://modelcontextprotocol.io) (MCP) server that connects AI assistants to the Steam Web API. It exposes your Steam library and recent play history as MCP tools, letting Claude and other MCP clients answer questions about your games, playtime, and gaming habits.

## Tools

### `get-games`

Returns the complete Steam library for the configured user — every game ever owned, installed or not, free or purchased.

**Input:** none

**Output:**
```json
{
  "owner": "<steam_id>",
  "description": "Played games by the given steam id",
  "all_games": [
    { "appId": 570, "name": "Dota 2", "playtimeForever": 1234.0 },
    ...
  ]
}
```

> Playtime is in **minutes**.

---

### `get-recent-games`

Returns games played in the last two weeks, including both all-time and 2-week playtime breakdowns.

**Input:** none

**Output:**
```json
{
  "owner": "<steam_id>",
  "description": "Recently played games by the given steam id",
  "recent_games": [
    { "appId": 570, "name": "Dota 2", "playtimeForever": 1234.0, "playtime2weeks": 42.0 },
    ...
  ]
}
```

> Playtime is in **minutes**.

---

### Tool prefix

Both tool names can be prefixed by setting `TOOL_PREFIX`. For example, `TOOL_PREFIX=steam_` produces `steam_get-games` and `steam_get-recent-games`. Useful when running multiple MCP servers in the same Claude session to avoid name collisions.

## Configuration

| Variable | Required | Description |
|---|---|---|
| `STEAM_API_KEY` | Yes | Steam Web API key. Get one at [steamcommunity.com/dev/apikey](https://steamcommunity.com/dev/apikey). |
| `STEAM_ID` | Yes | Steam64 ID of the user to query (e.g. `76561198000000000`). Find yours at [steamid.io](https://steamid.io). |
| `TOOL_PREFIX` | No | String prepended to both tool names. Defaults to empty. |

## Installation

### Native (recommended for Claude Code)

**Prerequisites:** Java 21+ and Maven. On Arch/CachyOS:

```sh
sudo pacman -S jdk-openjdk maven
```

**Build:**

```sh
git clone https://github.com/dsp/mcp-server-steam.git
cd mcp-server-steam
mvn package -q
```

This produces `target/mcp-steam-1.0-SNAPSHOT.jar` — a fat JAR with all dependencies bundled.

**Register with Claude Code:**

```sh
claude mcp add-json -s user steam '{
  "command": "/usr/bin/java",
  "args": ["-jar", "/path/to/mcp-server-steam/target/mcp-steam-1.0-SNAPSHOT.jar"],
  "env": {
    "STEAM_API_KEY": "<your_api_key>",
    "STEAM_ID": "<your_steam64_id>"
  }
}'
```

Use `-s user` to make the server available in all your projects, or `-s local` to scope it to the current directory.

**Verify:**

```sh
claude mcp list
```

> Note: `claude mcp get steam` may report "Failed to connect" — this is a health-check limitation (it closes stdin immediately). The server works correctly when a real MCP client connects.

---

### Docker

```sh
docker run --rm -i \
  -e STEAM_API_KEY=<your_api_key> \
  -e STEAM_ID=<your_steam64_id> \
  ghcr.io/dsp/mcp-server-steam:latest
```

**Build locally:**

```sh
docker build -t mcp-server-steam .
```

---

### Claude Desktop

Add to your `claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "steam": {
      "command": "java",
      "args": ["-jar", "/path/to/mcp-steam-1.0-SNAPSHOT.jar"],
      "env": {
        "STEAM_API_KEY": "<your_api_key>",
        "STEAM_ID": "<your_steam64_id>"
      }
    }
  }
}
```

## Architecture

```
stdin/stdout (MCP JSON-RPC)
        │
        ▼
   StdioServerTransport          ← MCP Java SDK 0.7.0
        │
        ▼
   McpAsyncServer                ← reactive MCP server (Project Reactor)
        │
   ┌────┴────┐
   │         │
get-games  get-recent-games      ← MCP tools
   │         │
   └────┬────┘
        │
   SteamGames                   ← Steam Web API wrapper
        │
   SteamWebApiClient            ← com.lukaspradel:steam-web-api:1.9.1
        │
        ▼
   Steam Web API (HTTPS)
```

The server is fully reactive: it never blocks a thread while waiting for Steam API responses. Tools are registered at build time (not dynamically added at runtime), which ensures the MCP handshake completes cleanly before any tool notifications are sent.

### Class overview

| Class | Role |
|---|---|
| `App` | Entry point. Creates `StdioServerTransport` and calls `server.run().block()`. |
| `SteamGamesServer` | Configures the `McpAsyncServer`, registers tools, wires handlers. |
| `SteamGames` | Thin wrapper around `SteamWebApiClient`. Converts raw API responses into `List<Game>`. |
| `Game` | Serializable value object: `appId`, `name`, `playtimeForever`, optional `playtime2weeks`. |

## Development

**Prerequisites:** [devenv.sh](https://devenv.sh) (manages JDK + Maven via Nix).

```sh
# enter the dev shell (sets up Java and Maven automatically)
devenv shell

# compile
mvn compile

# check formatting
mvn spotless:check

# fix formatting
mvn spotless:apply

# build fat JAR
mvn package
```

Code style is enforced by [Spotless](https://github.com/diffplug/spotless) using [Google Java Format](https://github.com/google/google-java-format). The CI `enterTest` hook runs `mvn compile` and `mvn spotless:check` on shell entry.

### Running locally

```sh
STEAM_API_KEY=<key> STEAM_ID=<id> java -jar target/mcp-steam-1.0-SNAPSHOT.jar
```

The server speaks [MCP over stdio](https://modelcontextprotocol.io/specification/2024-11-05/basic/transports#stdio): send JSON-RPC on stdin, receive responses on stdout. Example session:

```sh
# initialize
echo '{"jsonrpc":"2.0","method":"initialize","id":1,"params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}' | \
  STEAM_API_KEY=<key> STEAM_ID=<id> java -jar target/mcp-steam-1.0-SNAPSHOT.jar

# list tools (after initialized notification)
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","method":"tools/list","id":2,"params":{}}
```

## Dependencies

| Artifact | Version | Purpose |
|---|---|---|
| `io.modelcontextprotocol.sdk:mcp` | 0.7.0 | MCP protocol implementation |
| `io.projectreactor:reactor-core` | 3.7.3 | Async/reactive runtime |
| `com.lukaspradel:steam-web-api` | 1.9.1 | Steam Web API client |
| `org.json:json` | 20250107 | JSON serialization |

Build tooling: Java 19+, Maven 3.x, maven-shade-plugin (fat JAR), Spotless (formatting).

## License

MIT
