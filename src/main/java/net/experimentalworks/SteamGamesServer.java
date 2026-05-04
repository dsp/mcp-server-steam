package net.experimentalworks;

import java.util.Map;

import org.json.JSONArray;
import org.json.JSONObject;

import io.modelcontextprotocol.json.McpJsonMapper;
import io.modelcontextprotocol.json.jackson3.JacksonMcpJsonMapperSupplier;
import io.modelcontextprotocol.server.McpAsyncServer;
import io.modelcontextprotocol.server.McpServer;
import io.modelcontextprotocol.server.McpServerFeatures;
import io.modelcontextprotocol.spec.McpSchema.CallToolResult;
import io.modelcontextprotocol.spec.McpSchema.ServerCapabilities;
import io.modelcontextprotocol.spec.McpSchema.Tool;
import io.modelcontextprotocol.spec.McpServerTransportProvider;
import reactor.core.publisher.Mono;

public class SteamGamesServer {

  private static final String STEAM_API_KEY = System.getenv("STEAM_API_KEY");
  private static final String STEAM_ID = System.getenv("STEAM_ID");
  private static final String TOOL_PREFIX = getenvOrDefault("TOOL_PREFIX", "");
  private static final McpJsonMapper JSON_MAPPER = new JacksonMcpJsonMapperSupplier().get();

  private final McpAsyncServer server;

  private static String getenvOrDefault(String key, String defaultValue) {
    String value = System.getenv(key);
    return value != null ? value : defaultValue;
  }

  public SteamGamesServer(McpServerTransportProvider transport) {
    String version = getClass().getPackage().getImplementationVersion();
    if (version == null) {
      version = "1.0.0";
    }
    this.server =
        McpServer.async(transport)
            .serverInfo("steam-games", version)
            .capabilities(ServerCapabilities.builder().tools(true).logging().build())
            .tools(createGetGamesTool(), createGetRecentGamesTool())
            .build();
  }

  public Mono<Void> run() {
    return Mono.never();
  }

  private static McpServerFeatures.AsyncToolSpecification createGetGamesTool() {
    var schema = """
        {"type":"object","properties":{}}
        """;

    var tool =
        Tool.builder()
            .name(TOOL_PREFIX + "get-games")
            .description(
                """
                Get a comprehensive list of all games owned by the specified Steam user, including \
                their total playtime in minutes. Includes all games in their Steam library, both \
                installed and uninstalled, free and purchased. Returns game name, AppID, and total \
                playtime. NOTE: playtime is in minutes.\
                """)
            .inputSchema(JSON_MAPPER, schema)
            .build();

    return new McpServerFeatures.AsyncToolSpecification(
        tool,
        (exchange, request) -> handleGetGames(request.arguments()));
  }

  private static Mono<CallToolResult> handleGetGames(Map<String, Object> args) {
    return Mono.fromCallable(
        () -> {
          var steamGames = new SteamGames(STEAM_API_KEY);
          var games = steamGames.getGames(STEAM_ID);

          var json =
              new JSONObject()
                  .put("owner", STEAM_ID)
                  .put("description", "Played games by the given steam id")
                  .put("all_games", new JSONArray(games));

          return CallToolResult.builder().addTextContent(json.toString()).build();
        });
  }

  private static McpServerFeatures.AsyncToolSpecification createGetRecentGamesTool() {
    var schema = """
        {"type":"object","properties":{}}
        """;

    var tool =
        Tool.builder()
            .name(TOOL_PREFIX + "get-recent-games")
            .description(
                """
                Retrieve a list of recently played games for the specified Steam user, including \
                playtime details from the last 2 weeks. Returns game names, AppIDs, and recent \
                playtime statistics in minutes. NOTE: playtime is in minutes.\
                """)
            .inputSchema(JSON_MAPPER, schema)
            .build();

    return new McpServerFeatures.AsyncToolSpecification(
        tool,
        (exchange, request) -> handleGetRecentGames(request.arguments()));
  }

  private static Mono<CallToolResult> handleGetRecentGames(Map<String, Object> args) {
    return Mono.fromCallable(
        () -> {
          var steamGames = new SteamGames(STEAM_API_KEY);
          var games = steamGames.getRecentlyGames(STEAM_ID);

          var json =
              new JSONObject()
                  .put("owner", STEAM_ID)
                  .put("description", "Recently played games by the given steam id")
                  .put("recent_games", new JSONArray(games));

          return CallToolResult.builder().addTextContent(json.toString()).build();
        });
  }
}
