package net.experimentalworks;

import io.modelcontextprotocol.json.jackson3.JacksonMcpJsonMapperSupplier;
import io.modelcontextprotocol.server.transport.StdioServerTransportProvider;

/** Hello world! */
public class App {

  public static void main(String[] args) {
    var jsonMapper = new JacksonMcpJsonMapperSupplier().get();
    var transport = new StdioServerTransportProvider(jsonMapper);
    var server = new SteamGamesServer(transport);
    server.run().block();
  }
}
