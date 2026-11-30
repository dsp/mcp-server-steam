// The clients: the official TypeScript SDK, configured the way hosts
// configure it, plus a raw JSON-RPC path for the few things the SDK client
// will not send or accept.
import { createServer } from 'node:http';
import { randomBytes } from 'node:crypto';
import { Client, StreamableHTTPClientTransport } from '@modelcontextprotocol/client';
import { StdioClientTransport } from '@modelcontextprotocol/client/stdio';

/** The protocol revision the server is written for. */
export const MODERN = '2026-07-28';

export const CLIENT_INFO = { name: 'steam-mcp-interop', version: '1.0.0' };

/** What a client declares for each optional extension. */
export const EXTENSIONS = {
  ui: { 'io.modelcontextprotocol/ui': { mimeTypes: ['text/html;profile=mcp-app'] } },
  skills: { 'io.modelcontextprotocol/skills': {} },
  tasks: { 'io.modelcontextprotocol/tasks': {} },
};
export const ALL_EXTENSIONS = { ...EXTENSIONS.ui, ...EXTENSIONS.skills, ...EXTENSIONS.tasks };

/**
 * An SDK client. `era: 'modern'` pins it to 2026-07-28 (discover or fail);
 * `era: 'legacy'` is the SDK's default: the `initialize` handshake of the
 * older revisions.
 */
export function newClient({ era = 'modern', extensions } = {}) {
  return new Client(CLIENT_INFO, {
    capabilities: extensions ? { extensions } : {},
    ...(era === 'modern' && { versionNegotiation: { mode: { pin: MODERN } } }),
  });
}

/** Starts the server as a child process and connects over its stdin and stdout. */
export async function connectStdio(server, options = {}) {
  const client = newClient(options);
  const transport = new StdioClientTransport(server.params);
  let log = '';
  transport.stderr.setEncoding('utf8').on('data', (chunk) => { log += chunk; });
  const connection = { client, transport, log: () => log, close: () => client.close() };
  try {
    await client.connect(transport);
  } catch (error) {
    await client.close().catch(() => {});
    error.serverLog = log;
    throw error;
  }
  return connection;
}

/**
 * Connects over Streamable HTTP. `token` is a static bearer token;
 * `authProvider` an OAuth client provider (see `OAuthHost`).
 */
export async function connectHttp(url, { token, authProvider, fetch: customFetch, ...options } = {}) {
  const client = newClient(options);
  const transport = new StreamableHTTPClientTransport(new URL(url), {
    ...(token !== undefined && { authProvider: { token: async () => token } }),
    ...(authProvider && { authProvider }),
    ...(customFetch && { fetch: customFetch }),
  });
  try {
    await client.connect(transport);
  } catch (error) {
    await client.close().catch(() => {});
    error.transport = transport;
    throw error;
  }
  return { client, transport, close: () => client.close() };
}

/** The text of a tool result: its one text block. */
export function textOf(result) {
  if (result.content?.length !== 1 || result.content[0].type !== 'text') {
    throw new Error(`expected one text block, got ${JSON.stringify(result.content)}`);
  }
  return result.content[0].text;
}

// ---------------------------------------------------------------------------
// Raw JSON-RPC over HTTP
// ---------------------------------------------------------------------------

let nextId = 1;

/**
 * One 2026-07-28 request as the SDK frames it, sent by hand. Returns the
 * HTTP status, the headers and the JSON-RPC message (or the text when the
 * body is not JSON).
 */
export async function rpc(url, method, params = {}, { token, capabilities = {}, headers = {}, version = MODERN } = {}) {
  const name = params.name ?? params.uri ?? params.taskId;
  const response = await fetch(url, {
    method: 'POST',
    headers: {
      'content-type': 'application/json',
      accept: 'application/json, text/event-stream',
      'mcp-protocol-version': version,
      'mcp-method': method,
      ...(name !== undefined && { 'mcp-name': name }),
      ...(token && { authorization: `Bearer ${token}` }),
      ...headers,
    },
    body: JSON.stringify({
      jsonrpc: '2.0',
      id: nextId++,
      method,
      params: {
        ...params,
        _meta: {
          ...params._meta,
          'io.modelcontextprotocol/protocolVersion': version,
          'io.modelcontextprotocol/clientInfo': CLIENT_INFO,
          'io.modelcontextprotocol/clientCapabilities': capabilities,
        },
      },
    }),
  });
  const text = await response.text();
  let message;
  try { message = JSON.parse(text); } catch { /* not JSON: the caller looks at `text` */ }
  return { status: response.status, headers: response.headers, text, message };
}

/**
 * The raw path the tasks extension client asks its host for: it frames a
 * request itself (envelope and tasks capability included) and wants the
 * answer undecoded, because the SDK `Client` does not accept a result whose
 * `resultType` is `task`. Every exchange is kept in `dispatch.wire`.
 */
export function rawDispatch(url, { token } = {}) {
  const wire = [];
  const dispatch = async (request) => {
    const name = request.params?.name ?? request.params?.taskId;
    const response = await fetch(url, {
      method: 'POST',
      headers: {
        'content-type': 'application/json',
        accept: 'application/json, text/event-stream',
        'mcp-protocol-version': MODERN,
        'mcp-method': request.method,
        ...(name !== undefined && { 'mcp-name': name }),
        ...(token && { authorization: `Bearer ${token}` }),
      },
      body: JSON.stringify({ jsonrpc: '2.0', id: `raw-${nextId++}`, ...request }),
    });
    const text = await response.text();
    // The answer is one JSON message, or an event stream that ends with it.
    const message = (response.headers.get('content-type') ?? '').includes('text/event-stream')
      ? text.split(/\r?\n\r?\n/)
        .map((event) => event.split(/\r?\n/).filter((line) => line.startsWith('data:')).map((line) => line.slice(5).trim()).join('\n'))
        .filter(Boolean)
        .map((data) => JSON.parse(data))
        .findLast((candidate) => 'result' in candidate || 'error' in candidate)
      : JSON.parse(text);
    wire.push({ method: request.method, params: request.params, status: response.status, message });
    return message.error ? { kind: 'error', error: message.error } : { kind: 'result', result: message.result };
  };
  dispatch.wire = wire;
  return dispatch;
}

// ---------------------------------------------------------------------------
// OAuth: what a host supplies to the SDK's OAuth client
// ---------------------------------------------------------------------------

/**
 * The host side of the SDK's OAuth support, kept in memory: the storage the
 * SDK asks for (client registration, tokens, PKCE verifier, discovery
 * state), the "open a browser" hook, and the loopback address that
 * receives the authorization response, as a desktop host has one.
 *
 * The SDK does everything else: discovery from the 401 challenge, both
 * metadata documents, dynamic registration, PKCE, the `resource`
 * parameter, the token and refresh requests.
 */
export class OAuthHost {
  #callbackServer;
  #arrived = [];
  #waiting = [];
  /** Where the SDK asked the host to send the user's browser, newest last. */
  authorizationUrls = [];
  /** What the SDK stored; tests read it to see what the server issued. */
  stored = { clientInformation: undefined, tokens: undefined, codeVerifier: undefined, discovery: undefined };
  /** How often the SDK stored tokens: once per sign-in and once per refresh. */
  tokenSaves = 0;
  redirectUrl;
  #state = randomBytes(16).toString('base64url');
  #clientName;

  static async start({ clientName = 'Steam MCP interop suite' } = {}) {
    const host = new OAuthHost();
    host.#clientName = clientName;
    host.#callbackServer = createServer((request, response) => {
      const url = new URL(request.url, host.redirectUrl);
      if (url.pathname !== '/callback') {
        response.writeHead(404).end();
        return;
      }
      response.writeHead(200, { 'content-type': 'text/html' }).end('<h1>You can close this tab</h1>');
      const waiting = host.#waiting.shift();
      if (waiting) waiting(url.searchParams);
      else host.#arrived.push(url.searchParams);
    });
    await new Promise((done, fail) => host.#callbackServer.once('error', fail).listen(0, '127.0.0.1', done));
    host.redirectUrl = `http://127.0.0.1:${host.#callbackServer.address().port}/callback`;
    return host;
  }

  /** The query of the next authorization response delivered to the loopback address. */
  nextCallback() {
    const arrived = this.#arrived.shift();
    return arrived ? Promise.resolve(arrived) : new Promise((resolve) => { this.#waiting.push(resolve); });
  }

  /** Whether an authorization response has arrived that nobody has taken. */
  get pendingCallbacks() {
    return this.#arrived.length;
  }

  async close() {
    this.#callbackServer.closeAllConnections();
    await new Promise((done) => this.#callbackServer.close(done));
  }

  // -- OAuthClientProvider ---------------------------------------------------

  get clientMetadata() {
    return {
      client_name: this.#clientName,
      redirect_uris: [this.redirectUrl],
      grant_types: ['authorization_code', 'refresh_token'],
      response_types: ['code'],
      token_endpoint_auth_method: 'none',
    };
  }

  state() { return this.#state; }
  get expectedState() { return this.#state; }

  clientInformation() { return this.stored.clientInformation; }
  saveClientInformation(information) { this.stored.clientInformation = information; }

  tokens() { return this.stored.tokens; }
  saveTokens(tokens) { this.stored.tokens = tokens; this.tokenSaves += 1; }

  redirectToAuthorization(url) { this.authorizationUrls.push(new URL(url)); }

  saveCodeVerifier(verifier) { this.stored.codeVerifier = verifier; }
  codeVerifier() { return this.stored.codeVerifier; }

  saveDiscoveryState(state) { this.stored.discovery = state; }
  discoveryState() { return this.stored.discovery; }

  invalidateCredentials(scope) {
    if (scope === 'all' || scope === 'client') this.stored.clientInformation = undefined;
    if (scope === 'all' || scope === 'tokens') this.stored.tokens = undefined;
    if (scope === 'all' || scope === 'verifier') this.stored.codeVerifier = undefined;
    if (scope === 'all' || scope === 'discovery') this.stored.discovery = undefined;
  }
}

/** A `fetch` that records every request and response status, for asserting on what the SDK did by itself. */
export function recordingFetch() {
  const calls = [];
  const recording = async (input, init) => {
    const request = new Request(input, init);
    const url = new URL(request.url);
    const body = init?.body instanceof URLSearchParams ? new URLSearchParams(init.body) : typeof init?.body === 'string' ? init.body : undefined;
    const call = { method: request.method, url, path: url.pathname, body, authorization: request.headers.get('authorization') };
    calls.push(call);
    const response = await fetch(input, init);
    call.status = response.status;
    call.wwwAuthenticate = response.headers.get('www-authenticate');
    return response;
  };
  recording.calls = calls;
  recording.to = (path) => calls.filter((call) => call.path === path);
  return recording;
}
