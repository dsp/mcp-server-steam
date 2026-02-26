package net.experimentalworks;

import io.modelcontextprotocol.json.McpJsonMapper;
import io.modelcontextprotocol.json.McpJsonMapperSupplier;
import io.modelcontextprotocol.server.transport.StdioServerTransportProvider;
import java.util.ServiceLoader;

public class App {

  public static void main(String[] args) {
    McpJsonMapper jsonMapper =
        ServiceLoader.load(McpJsonMapperSupplier.class)
            .findFirst()
            .orElseThrow(() -> new IllegalStateException("No McpJsonMapperSupplier found on classpath"))
            .get();
    var transportProvider = new StdioServerTransportProvider(jsonMapper);
    var server = new SteamGamesServer(transportProvider);
    server.run().block();
  }
}
