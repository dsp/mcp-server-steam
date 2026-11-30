// `--auth oauth`: the complete sign-in, driven by the OAuth support of the
// TypeScript SDK itself. The test supplies what a host supplies (storage, a
// loopback address for the answer, a browser) and nothing of the protocol:
// discovery from the 401 challenge, the two metadata documents, dynamic
// client registration, PKCE, the `resource` parameter, the token request
// and the refresh are all the SDK's doing, and are observed, not scripted.
import assert from 'node:assert/strict';
import { UnauthorizedError } from '@modelcontextprotocol/client';
import { Browser } from './lib/browser.mjs';
import { connectHttp, recordingFetch, rpc } from './lib/clients.mjs';
import { GABE, ROBIN, STEAM_SESSION_COOKIE, STRANGER } from './lib/fake-steam.mjs';
import { scenario } from './lib/scenario.mjs';
import { callOk, DELETE_ALL, smoke } from './lib/smoke.mjs';

/** A person with a browser in which they are signed in to Steam. */
function person(steam, steamId) {
  return new Browser().setCookie(steam.origin, STEAM_SESSION_COOKIE, steamId);
}

/**
 * The first half of a sign-in: the SDK is refused, finds out by itself how
 * to sign in, registers, and asks the host to open a browser. Returns the
 * host, the wire as the SDK used it, and the transport that will redeem the
 * code.
 */
async function startSignIn(world, server) {
  const host = await world.oauthHost();
  const wire = recordingFetch();
  const refused = await connectHttp(server.url, { authProvider: host, fetch: wire }).then(() => undefined, (error) => error);
  assert.ok(refused instanceof UnauthorizedError, `the first connection is refused: ${refused?.constructor.name} ${refused?.message}`);
  assert.equal(host.authorizationUrls.length, 1, 'the SDK asked the host to open a browser');
  return { host, wire, transport: refused.transport, authorizationUrl: host.authorizationUrls[0] };
}

/** The browser half, allowed by the user: from the authorization URL to the client's loopback address. */
async function allowInBrowser(browser, signIn) {
  const consent = await browser.open(signIn.authorizationUrl);
  assert.equal(consent.heading, 'Allow access to your Steam data?', consent.text);
  const landed = await browser.submit(consent, 'allow');
  assert.equal(new URL(landed.url).origin + new URL(landed.url).pathname, signIn.host.redirectUrl, 'the browser ends at the client');
  return { consent, landed };
}

/** A whole sign-in of `steamId`: a connected, authorized SDK client. */
async function signIn(world, server, steam, steamId) {
  const started = await startSignIn(world, server);
  const browser = person(steam, steamId);
  const pages = await allowInBrowser(browser, started);
  const answer = await started.host.nextCallback();
  assert.equal(answer.get('state'), started.host.expectedState, 'the state the SDK sent comes back');
  await started.transport.finishAuth(answer);
  const { client } = await world.connect(server.url, { authProvider: started.host, fetch: started.wire });
  return { ...started, ...pages, browser, client };
}

scenario('oauth private: the SDK discovers the sign-in, registers, signs in through Steam and calls tools', { steam: true }, async (world) => {
  const steam = await world.steam();
  const server = await world.http({ auth: 'oauth', args: ['--allowed-steam-id', ROBIN] });
  const resource = server.url;
  const issuer = server.origin;

  // -- refused, and told where to go -------------------------------------------
  const started = await startSignIn(world, server);
  const { host, wire } = started;
  const [probe] = wire.to('/mcp');
  assert.equal(probe.status, 401);
  assert.equal(
    probe.wwwAuthenticate,
    `Bearer resource_metadata="${issuer}/.well-known/oauth-protected-resource/mcp", scope="steam"`,
  );

  // -- what the SDK did with that, in order --------------------------------------
  assert.deepEqual(
    wire.calls.map((call) => `${call.method} ${call.path} ${call.status}`),
    [
      'POST /mcp 401',
      'GET /.well-known/oauth-protected-resource/mcp 200',
      'GET /.well-known/oauth-authorization-server 200',
      'POST /register 201',
    ],
  );
  const protectedResource = await (await fetch(`${issuer}/.well-known/oauth-protected-resource/mcp`)).json();
  assert.equal(protectedResource.resource, resource);
  assert.deepEqual(protectedResource.authorization_servers, [issuer]);
  const metadata = await (await fetch(`${issuer}/.well-known/oauth-authorization-server`)).json();
  assert.equal(metadata.issuer, issuer);
  assert.equal(metadata.authorization_endpoint, `${issuer}/authorize`);
  assert.equal(metadata.token_endpoint, `${issuer}/token`);
  assert.equal(metadata.registration_endpoint, `${issuer}/register`);
  assert.deepEqual(metadata.code_challenge_methods_supported, ['S256']);
  assert.deepEqual(metadata.token_endpoint_auth_methods_supported, ['none'], 'clients are public');
  assert.equal(metadata.authorization_response_iss_parameter_supported, true);
  assert.equal(metadata.client_id_metadata_document_supported, true);

  // Dynamic client registration: a public client, no secret.
  const registered = host.stored.clientInformation;
  assert.ok(registered.client_id);
  assert.equal(registered.client_secret, undefined);
  assert.deepEqual(registered.redirect_uris, [host.redirectUrl]);
  assert.equal(registered.token_endpoint_auth_method, 'none');

  // The authorization request: code flow, PKCE S256, bound to this server.
  const asked = started.authorizationUrl;
  assert.equal(asked.origin + asked.pathname, `${issuer}/authorize`);
  assert.equal(asked.searchParams.get('response_type'), 'code');
  assert.equal(asked.searchParams.get('client_id'), registered.client_id);
  assert.equal(asked.searchParams.get('redirect_uri'), host.redirectUrl);
  assert.equal(asked.searchParams.get('code_challenge_method'), 'S256');
  assert.match(asked.searchParams.get('code_challenge'), /^[A-Za-z0-9_-]{43}$/);
  assert.equal(asked.searchParams.get('resource'), resource);
  assert.equal(asked.searchParams.get('state'), host.expectedState);
  assert.ok(asked.searchParams.get('scope').split(' ').includes('steam'));

  // -- the browser: Steam, back, consent, allow, on to the client ----------------
  const browser = person(steam, ROBIN);
  const consent = await browser.open(started.authorizationUrl);
  assert.equal(consent.heading, 'Allow access to your Steam data?', consent.text);
  // The sign-in belongs to this browser: one cookie of the server, named after this sign-in,
  // gone once the question is answered.
  const signinCookies = Object.keys(browser.cookies(issuer));
  assert.equal(signinCookies.length, 1, signinCookies.join(', '));
  assert.match(signinCookies[0], /^steam-mcp-signin-[A-Za-z0-9_-]+$/);
  const landed = await browser.submit(consent, 'allow');
  assert.deepEqual(Object.keys(browser.cookies(issuer)), []);
  assert.deepEqual(
    browser.history.map((entry) => { const [method, url] = entry.split(' '); return `${method} ${new URL(url).origin}${new URL(url).pathname}`; }),
    [
      `GET ${issuer}/authorize`,
      `GET ${steam.openidEndpoint}`,
      `GET ${issuer}/auth/steam/callback`,
      `GET ${issuer}/authorize/consent`,
      `POST ${issuer}/authorize/decision`,
      `GET ${host.redirectUrl}`,
    ],
  );
  // The server asked Steam itself whether the sign-in was genuine, once.
  assert.deepEqual(steam.confirmations, [{ steamId: ROBIN, valid: true }]);
  // The consent page names the application, where the sign-in goes, and the account.
  assert.match(consent.text, /An application calling itself "Steam MCP interop suite" \(unverified\)/);
  assert.ok(consent.text.includes(new URL(host.redirectUrl).host), 'the redirect host is shown');
  assert.match(consent.text, new RegExp(`Robin \\(SteamID ${ROBIN}\\)`));
  assert.match(consent.text, /not affiliated with Valve or Steam/);
  assert.equal(consent.headers.get('cache-control'), 'no-store');
  assert.equal(consent.headers.get('x-frame-options'), 'DENY');
  assert.equal(landed.url.split('?')[0], host.redirectUrl);

  // -- the answer, and the SDK redeeming it ----------------------------------------
  const answer = await host.nextCallback();
  assert.deepEqual([...answer.keys()].sort(), ['code', 'iss', 'state']);
  assert.equal(answer.get('state'), host.expectedState);
  assert.equal(answer.get('iss'), issuer, 'RFC 9207');
  await started.transport.finishAuth(answer);

  const [exchange] = wire.to('/token');
  assert.equal(exchange.status, 200);
  assert.equal(exchange.body.get('grant_type'), 'authorization_code');
  assert.equal(exchange.body.get('code'), answer.get('code'));
  assert.equal(exchange.body.get('code_verifier'), host.stored.codeVerifier, 'PKCE');
  assert.equal(exchange.body.get('resource'), resource, 'RFC 8707');
  assert.equal(exchange.body.get('client_id'), registered.client_id);
  assert.equal(exchange.body.get('client_secret'), null);
  const tokens = host.stored.tokens;
  assert.equal(tokens.token_type, 'Bearer');
  assert.equal(tokens.expires_in, 3600);
  assert.ok(tokens.refresh_token, 'a refresh token is issued');
  assert.ok(tokens.scope.split(' ').includes('steam'));

  // -- authorized: the same surface as everywhere else, as the signed-in account ----
  const { client } = await world.connect(server.url, { authProvider: host, fetch: wire });
  await smoke(client, { user: ROBIN, persona: 'Robin' });
  assert.ok(wire.to('/mcp').slice(1).every((call) => call.authorization === `Bearer ${tokens.access_token}` && call.status === 200));

  // A code works once. Presenting it again cancels what the first use obtained.
  const replay = await fetch(`${issuer}/token`, { method: 'POST', body: exchange.body });
  assert.equal(replay.status, 400);
  assert.equal((await replay.json()).error, 'invalid_grant');
  assert.equal((await rpc(server.url, 'tools/list', {}, { token: tokens.access_token })).status, 401);

  // Nothing secret is in the log.
  const log = server.log();
  for (const secret of [tokens.access_token, tokens.refresh_token, answer.get('code'), host.stored.codeVerifier]) {
    assert.ok(!log.includes(secret), 'tokens, codes and verifiers are never logged');
  }
});

scenario('oauth private: the SDK refreshes an access token that stopped working, and the call goes through', { steam: true }, async (world) => {
  const steam = await world.steam();
  const server = await world.http({ auth: 'oauth', args: ['--allowed-steam-id', ROBIN] });
  const { host, wire, client } = await signIn(world, server, steam, ROBIN);
  const { tools } = await client.listTools();
  const first = { ...host.stored.tokens };
  assert.equal(host.tokenSaves, 1);

  // The access token expires (here: is lost). The SDK is told 401, uses the
  // refresh token by itself, and repeats the call.
  host.stored.tokens = { ...first, access_token: 'smcp_at_expired-or-never-issued' };
  wire.calls.length = 0;
  const profile = await callOk(client, tools, 'get_profile');
  assert.equal(profile.structured.player.steam_id, ROBIN);

  assert.deepEqual(
    wire.calls.map((call) => `${call.method} ${call.path} ${call.status}`),
    ['POST /mcp 401', 'POST /token 200', 'POST /mcp 200'],
  );
  assert.match(wire.calls[0].wwwAuthenticate, /error="invalid_token"/);
  const refresh = wire.calls[1].body;
  assert.equal(refresh.get('grant_type'), 'refresh_token');
  assert.equal(refresh.get('refresh_token'), first.refresh_token);
  assert.equal(refresh.get('resource'), server.url);

  // The session moved on: new access token, new refresh token (rotation).
  const second = host.stored.tokens;
  assert.equal(host.tokenSaves, 2);
  assert.notEqual(second.access_token, first.access_token);
  assert.notEqual(second.refresh_token, first.refresh_token);
  assert.equal(host.authorizationUrls.length, 1, 'no second trip through the browser');

  // And once more, with the token the refresh returned.
  host.stored.tokens = { ...second, access_token: 'smcp_at_expired-again' };
  assert.equal((await callOk(client, tools, 'list_memories')).structured.memories.length, 0);
  assert.equal(host.tokenSaves, 3);

  // A refresh token that was already used is a stolen one: the session ends.
  const reuse = await fetch(`${server.origin}/token`, { method: 'POST', body: refresh });
  assert.equal(reuse.status, 400);
  assert.equal((await reuse.json()).error, 'invalid_grant');
  assert.equal((await rpc(server.url, 'tools/list', {}, { token: host.stored.tokens.access_token })).status, 401);
});

scenario('oauth private: an account that is not on the allow-list is turned away and gets no token', { steam: true }, async (world) => {
  const steam = await world.steam();
  steam.account(STRANGER, { persona: 'Mallory' });
  const server = await world.http({ auth: 'oauth', args: ['--allowed-steam-id', ROBIN] });
  const started = await startSignIn(world, server);

  // Steam confirms who they are; the server says no, on a page, and sends the browser nowhere.
  const browser = person(steam, STRANGER);
  const page = await browser.open(started.authorizationUrl);
  assert.equal(page.status, 403);
  assert.equal(page.heading, 'This server is private');
  assert.ok(page.text.includes(STRANGER), 'the page names the account that was refused');
  assert.equal(new URL(page.url).origin, server.origin, 'the browser stays with the server');
  assert.equal(page.refresh, undefined);
  assert.throws(() => page.form, /expected one form/, 'no consent form');
  assert.deepEqual(steam.confirmations, [{ steamId: STRANGER, valid: true }]);

  // No code reached the client, so there is nothing to redeem.
  assert.equal(started.host.pendingCallbacks, 0);
  assert.ok(browser.history.every((entry) => !entry.includes(started.host.redirectUrl)));
  assert.equal(started.wire.to('/token').length, 0);
  assert.equal(started.host.stored.tokens, undefined);

  // Guessing does not help: a made-up code is not a grant.
  await assert.rejects(started.transport.finishAuth('smcp_ac_made-up', server.origin));
  assert.equal(started.host.stored.tokens, undefined);
  const again = await connectHttp(server.url, { authProvider: started.host, fetch: started.wire }).then(() => 'connected', (error) => error);
  assert.ok(again instanceof UnauthorizedError, 'still not connected');

  // Nothing was read from Steam on behalf of the stranger beyond their name.
  assert.equal(steam.count('/IPlayerService/'), 0);
  assert.match(server.log(), new RegExp(`steam_id=${STRANGER}`), 'the refusal is logged with the account');

  // The owner is not affected by any of it.
  const owner = await signIn(world, server, steam, ROBIN);
  const { tools } = await owner.client.listTools();
  assert.equal((await callOk(owner.client, tools, 'get_profile')).structured.player.steam_id, ROBIN);
});

scenario('oauth private: a user who presses Deny sends the client an error and no code', { steam: true }, async (world) => {
  const steam = await world.steam();
  const server = await world.http({ auth: 'oauth', args: ['--allowed-steam-id', ROBIN] });
  const started = await startSignIn(world, server);

  const browser = person(steam, ROBIN);
  const consent = await browser.open(started.authorizationUrl);
  await browser.submit(consent, 'deny');

  const answer = await started.host.nextCallback();
  assert.equal(answer.get('error'), 'access_denied');
  assert.equal(answer.get('code'), null);
  assert.equal(answer.get('state'), started.host.expectedState);
  assert.equal(answer.get('iss'), server.origin);
  assert.equal(started.host.stored.tokens, undefined);
});

scenario('oauth public: anyone signs in, and two users see only their own account and memories', { steam: true }, async (world) => {
  const steam = await world.steam();
  steam.account(GABE, { persona: 'Gabe' });
  const server = await world.http({ auth: 'oauth', args: ['--oauth-public'] });
  assert.match(server.log(), /sign-in through Steam is enabled public=true/);

  const robin = await signIn(world, server, steam, ROBIN);
  const gabe = await signIn(world, server, steam, GABE);
  assert.notEqual(robin.host.stored.clientInformation.client_id, gabe.host.stored.clientInformation.client_id);
  assert.notEqual(robin.host.stored.tokens.access_token, gabe.host.stored.tokens.access_token);

  // The whole smoke subset for one of them, as themselves.
  const { tools } = await smoke(robin.client, { user: ROBIN, persona: 'Robin' });

  // Each acts as the account that signed in.
  const whoIs = async ({ client }) => (await callOk(client, tools, 'get_profile')).structured.player;
  assert.deepEqual([(await whoIs(robin)).steam_id, (await whoIs(gabe)).steam_id], [ROBIN, GABE]);
  assert.deepEqual([(await whoIs(robin)).persona_name, (await whoIs(gabe)).persona_name], ['Robin', 'Gabe']);

  // Each has memories of their own.
  const save = (user, text, rule) => callOk(user.client, tools, 'save_memory', { text, rule });
  const texts = async (user) => (await callOk(user.client, tools, 'list_memories')).structured.memories.map((memory) => memory.text).sort();
  await save(robin, 'Robin avoids horror', { type: 'taste', subject: 'Horror', sentiment: 'avoid' });
  await save(robin, 'Robin never pays more than 20 dollars', { type: 'budget', max_price: 20, currency: 'USD' });
  const gabes = await save(gabe, 'Gabe loves horror', { type: 'taste', subject: 'Horror', sentiment: 'love' });
  assert.deepEqual(await texts(robin), ['Robin avoids horror', 'Robin never pays more than 20 dollars']);
  assert.deepEqual(await texts(gabe), ['Gabe loves horror']);

  // The resource is per user as well, and marked so that nobody caches it for both.
  const resource = await gabe.client.readResource({ uri: 'steam://memories' }, { cacheMode: 'refresh' });
  assert.equal(resource.cacheScope, 'private');
  assert.match(resource.contents[0].text, /Gabe loves horror/);
  assert.doesNotMatch(resource.contents[0].text, /Robin/);

  // One cannot touch the other's memory, even knowing its id ...
  for (const [name, args] of [
    ['update_memory', { id: gabes.structured.memory.id, text: 'Robin was here' }],
    ['delete_memory', { id: gabes.structured.memory.id }],
  ]) {
    const result = await robin.client.callTool({ name, arguments: args });
    assert.equal(result.isError, true, `${name} on another user's memory`);
    assert.match(result.content[0].text, /Not found/);
  }
  assert.deepEqual(await texts(gabe), ['Gabe loves horror']);

  // ... and wiping everything wipes one user's everything.
  assert.equal((await callOk(robin.client, tools, 'delete_all_memories', { confirm: DELETE_ALL })).structured.deleted, 2);
  assert.deepEqual(await texts(robin), []);
  assert.deepEqual(await texts(gabe), ['Gabe loves horror']);

  // A token is the only way in: none, and one for another server's audience, are refused.
  assert.equal((await rpc(server.url, 'tools/list')).status, 401);
  assert.equal((await rpc(server.url, 'tools/list', {}, { token: 'smcp_at_not-a-token' })).status, 401);
});

scenario('oauth: the mode has no default policy and needs its public URL and key', async () => {
  const { runToExit } = await import('./lib/server.mjs');
  const key = { STEAM_API_KEY: '0123456789ABCDEF0123456789ABCDEF' };
  const base = ['http', '--auth', 'oauth', '--listen', '127.0.0.1:0'];
  const url = ['--public-url', 'http://127.0.0.1:1'];
  for (const [args, env, reason] of [
    [[...base, ...url], key, /who may sign in/],
    [[...base, ...url, '--oauth-public', '--allowed-steam-id', ROBIN], key, /--oauth-public/],
    [[...base, '--oauth-public'], key, /--public-url/],
    [[...base, ...url, '--oauth-public'], {}, /STEAM_API_KEY/],
    [[...base, '--public-url', 'http://steam.example.com', '--oauth-public'], key, /https/],
  ]) {
    const refused = runToExit(args, env);
    assert.equal(refused.status, 2, `${args.join(' ')}: ${refused.stderr}`);
    assert.match(refused.stderr, reason);
    assert.equal(refused.stdout, '');
  }
});
