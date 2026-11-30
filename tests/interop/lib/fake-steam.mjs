// A stand-in for Steam, in this process: the Web API (api.steampowered.com),
// the store (store.steampowered.com) and the OpenID provider
// (steamcommunity.com/openid/login) behind one loopback port.
//
// The answers are the recorded and hand-built responses the Rust client is
// tested against (crates/client/tests/fixtures), read from there and never
// copied, so the two suites cannot drift apart. What this file adds is the
// part a recording cannot do: answer for whichever account or app is asked
// about, fail on request, and hold an answer back.
import { createServer } from 'node:http';
import { readFileSync } from 'node:fs';
import { randomBytes } from 'node:crypto';
import { fileURLToPath } from 'node:url';

const FIXTURES = new URL('../../../crates/client/tests/fixtures/', import.meta.url);
const fixture = (name) => JSON.parse(readFileSync(new URL(name, FIXTURES), 'utf8'));
const clone = (value) => structuredClone(value);

/** Where the fixtures are read from, for the README and error messages. */
export const FIXTURE_DIR = fileURLToPath(FIXTURES);

// The fixture account: the profile of player_summaries_public.json, who owns
// the two games of owned_games.json and wishes for the two of wishlist.json.
export const ROBIN = '76561197960435530';
// Two more accounts for the multi-user tests. They share the library
// fixtures; what tells them apart is who they are.
export const GABE = '76561197960287930';
export const STRANGER = '76561197960287932';

// Facts of the fixtures that the tests assert on.
export const PORTAL_2 = { appId: 620, name: 'Portal 2' };
export const ELDEN_RING = { appId: 1245620, name: 'ELDEN RING' };
export const CYBERPUNK = { appId: 1091500, name: 'Cyberpunk 2077' };

const OPENID_NS = 'http://specs.openid.net/auth/2.0';
// What the server insists on: assertions name the real Steam endpoint and
// a claimed id under it, whoever the server was pointed at.
const STEAM_OP_ENDPOINT = 'https://steamcommunity.com/openid/login';
const SIGNED_FIELDS = 'signed,op_endpoint,claimed_id,identity,return_to,response_nonce,assoc_handle';
/** The cookie by which this stand-in knows which account a browser is signed in to. */
export const STEAM_SESSION_COOKIE = 'steamLoginSecure';

const data = {
  summariesPublic: fixture('synthetic/player_summaries_public.json'),
  summariesPrivate: fixture('synthetic/player_summaries_private.json'),
  summariesUnknown: fixture('synthetic/player_summaries_unknown.json'),
  ownedGames: fixture('synthetic/owned_games.json'),
  recentlyPlayed: fixture('synthetic/recently_played.json'),
  wishlist: fixture('synthetic/wishlist.json'),
  achievements: fixture('synthetic/player_achievements.json'),
  achievementsPrivate: fixture('synthetic/player_achievements_private.json'),
  empty: fixture('synthetic/empty_response.json'),
  vanityFound: fixture('synthetic/resolve_vanity_found.json'),
  mostPlayed: fixture('synthetic/most_played.json'),
  tagList: fixture('synthetic/tag_list_store.json'),
  popularTags: fixture('populartags_english_first25.json'),
  featured: fixture('featuredcategories.json'),
  search: fixture('storesearch_portal.json'),
  appdetails: {
    ...fixture('appdetails_multi_price_overview.json'),
    ...fixture('appdetails_1091500_discounted.json'),
    ...fixture('appdetails_440_free.json'),
  },
  appdetailsUnknown: fixture('appdetails_invalid_appid.json'),
};

// GetItems answers by app id. The two fixtures that hold store items come
// first. The store's other recorded answers name more games (the featured
// lists, the search result, the price overview of ELDEN RING); for those a
// plain store item is put together from what the recording says, so that
// the same game has the same name and price whichever endpoint is asked.
const storeItems = new Map();
let unknownItem;
for (const name of ['synthetic/get_items_mixed.json', 'synthetic/get_items_1091500.json']) {
  for (const item of fixture(name).response.store_items) {
    if (item.success === 1 && item.item_type === 0) storeItems.set(item.appid, item);
    else if (item.item_type === 0) unknownItem = item;
  }
}
const plainItem = (appid, name, { final, initial, discount = 0, discountEnds, platforms = {} }) => ({
  item_type: 0,
  id: appid,
  success: 1,
  visible: true,
  name,
  appid,
  type: 0,
  platforms: { windows: platforms.windows ?? true, mac: platforms.mac ?? false, steamos_linux: platforms.linux ?? false },
  best_purchase_option: {
    final_price_in_cents: String(final),
    ...(discount > 0 && { original_price_in_cents: String(initial), discount_pct: discount }),
    ...(discountEnds && { active_discounts: [{ discount_end_date: discountEnds }] }),
  },
});
const derive = (appid, name, facts) => {
  if (!storeItems.has(appid)) storeItems.set(appid, plainItem(appid, name, facts));
};
for (const list of Object.values(data.featured)) {
  for (const item of list?.items ?? []) {
    if (item.type !== 0 || !item.final_price) continue;
    derive(item.id, item.name, {
      final: item.final_price,
      initial: item.original_price,
      discount: item.discount_percent,
      discountEnds: item.discount_expiration,
      platforms: { windows: item.windows_available, mac: item.mac_available, linux: item.linux_available },
    });
  }
}
for (const item of data.search.items) {
  if (item.type === 'app' && item.price) {
    derive(item.id, item.name, { final: item.price.final, initial: item.price.initial, platforms: item.platforms });
  }
}
for (const game of data.ownedGames.response.games) {
  const price = data.appdetails[game.appid]?.data?.price_overview;
  if (price) derive(game.appid, game.name, { final: price.final, initial: price.initial, discount: price.discount_percent });
}

/** An answer with a status other than 200. */
class Refusal {
  constructor(status, body) { this.status = status; this.body = body; }
}

/**
 * Starts the stand-in on an ephemeral loopback port.
 *
 * Accounts are public and own the fixture library unless told otherwise
 * with `account(id, { persona, private })`.
 */
export async function startFakeSteam() {
  const accounts = new Map([[ROBIN, { persona: data.summariesPublic.response.players[0].personaname, private: false }]]);
  const issued = [];
  const requests = [];
  const failures = [];
  const holds = [];
  let serial = 0;

  const account = (id) => accounts.get(String(id));
  const json = (response, status, body) => {
    const text = JSON.stringify(body);
    response.writeHead(status, { 'content-type': 'application/json', 'content-length': Buffer.byteLength(text) });
    response.end(text);
  };

  /** The library answers are the same for every public account; a private one gets Steam's empty answer. */
  const library = (id, body) => {
    const who = account(id);
    return !who || who.private ? clone(data.empty) : clone(body);
  };

  const webApi = {
    '/ISteamUser/GetPlayerSummaries/v2/': (query) => {
      const id = query.get('steamids');
      const who = account(id);
      if (!who) return clone(data.summariesUnknown);
      const body = clone(who.private ? data.summariesPrivate : data.summariesPublic);
      Object.assign(body.response.players[0], { steamid: id, personaname: who.persona });
      return body;
    },
    '/ISteamUser/ResolveVanityURL/v1/': () => clone(data.vanityFound),
    '/IPlayerService/GetOwnedGames/v1/': (query) => library(query.get('steamid'), data.ownedGames),
    '/IPlayerService/GetRecentlyPlayedGames/v1/': (query) => library(query.get('steamid'), data.recentlyPlayed),
    '/IWishlistService/GetWishlist/v1/': (query) => library(query.get('steamid'), data.wishlist),
    '/ISteamUserStats/GetPlayerAchievements/v1/': (query) => {
      const who = account(query.get('steamid'));
      if (!who || who.private) return new Refusal(403, clone(data.achievementsPrivate));
      return clone(data.achievements);
    },
    '/IStoreBrowseService/GetItems/v1/': (query) => {
      const asked = JSON.parse(query.get('input_json') ?? '{}').ids ?? [];
      return {
        response: {
          store_items: asked.map(({ appid }) =>
            storeItems.has(appid) ? clone(storeItems.get(appid)) : { ...clone(unknownItem), id: appid, appid }),
        },
      };
    },
    '/IStoreService/GetTagList/v1/': () => clone(data.tagList),
    '/ISteamChartsService/GetMostPlayedGames/v1/': () => clone(data.mostPlayed),
  };

  const store = {
    '/api/appdetails': (query) => {
      const id = query.get('appids');
      return data.appdetails[id] ? { [id]: clone(data.appdetails[id]) } : { [id]: clone(Object.values(data.appdetailsUnknown)[0]) };
    },
    '/api/featuredcategories': () => clone(data.featured),
    '/api/storesearch/': () => clone(data.search),
    '/tagdata/populartags/english': () => clone(data.popularTags),
  };

  const readBody = async (request) => {
    const chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    return Buffer.concat(chunks).toString('utf8');
  };

  /** Steam's sign-in page, for a browser that is already signed in to Steam: straight back with an assertion. */
  const openidLogin = (request, response, query) => {
    const cookies = Object.fromEntries((request.headers.cookie ?? '').split(';').map((pair) => pair.trim().split('=')));
    const steamId = cookies[STEAM_SESSION_COOKIE];
    const returnTo = query.get('openid.return_to');
    const wellFormed = query.get('openid.mode') === 'checkid_setup' && query.get('openid.ns') === OPENID_NS
      && returnTo && query.get('openid.realm') && returnTo.startsWith(query.get('openid.realm'));
    if (!wellFormed) {
      response.writeHead(400, { 'content-type': 'text/plain' }).end('not an OpenID 2.0 checkid_setup request');
      return;
    }
    if (!steamId) {
      response.writeHead(200, { 'content-type': 'text/html' }).end('<h1>Sign in to Steam</h1>');
      return;
    }
    serial += 1;
    const claimedId = `https://steamcommunity.com/openid/id/${steamId}`;
    const assertion = {
      'openid.ns': OPENID_NS,
      'openid.mode': 'id_res',
      'openid.op_endpoint': STEAM_OP_ENDPOINT,
      'openid.claimed_id': claimedId,
      'openid.identity': claimedId,
      'openid.return_to': returnTo,
      'openid.response_nonce': `${new Date().toISOString().slice(0, 19)}Z${randomBytes(9).toString('base64url')}`,
      'openid.assoc_handle': '1234567890',
      'openid.signed': SIGNED_FIELDS,
      'openid.sig': randomBytes(20).toString('base64'),
    };
    issued.push(assertion);
    const target = new URL(returnTo);
    for (const [name, value] of Object.entries(assertion)) target.searchParams.append(name, value);
    response.writeHead(302, { location: target.href }).end();
  };

  /** `check_authentication`: true for an assertion made here, once. */
  const openidConfirm = async (request, response) => {
    const form = new URLSearchParams(await readBody(request));
    const known = issued.findIndex((assertion) =>
      Object.entries(assertion).every(([name, value]) => (name === 'openid.mode' ? true : form.get(name) === value)));
    const valid = known !== -1 && form.get('openid.mode') === 'check_authentication';
    if (valid) issued.splice(known, 1);
    fake.confirmations.push({ steamId: (form.get('openid.claimed_id') ?? '').split('/').pop(), valid });
    response.writeHead(200, { 'content-type': 'text/plain' }).end(`ns:${OPENID_NS}\nis_valid:${valid}\n`);
  };

  const server = createServer(async (request, response) => {
    try {
      const url = new URL(request.url, 'http://fake.invalid');
      const entry = { method: request.method, path: url.pathname, query: url.searchParams, key: request.headers['x-webapi-key'] };
      requests.push(entry);

      if (url.pathname === '/openid/login') {
        if (request.method === 'GET') return openidLogin(request, response, url.searchParams);
        if (request.method === 'POST') return await openidConfirm(request, response);
      }

      const hold = holds.find((candidate) => !candidate.released && url.pathname.startsWith(candidate.prefix));
      if (hold) {
        const dropped = new Promise((resolve) => response.once('close', () => resolve(!response.writableFinished)));
        hold.arrived();
        dropped.then((wasDropped) => wasDropped && hold.dropped());
        await hold.gate;
        if (response.destroyed) return;
      }

      const failure = failures.find((candidate) => url.pathname.startsWith(candidate.prefix));
      if (failure) {
        return json(response, failure.status, { error: 'the stand-in for Steam was told to fail' });
      }

      const answer = (webApi[url.pathname] ?? store[url.pathname])?.(url.searchParams);
      if (answer === undefined) {
        fake.unexpected.push(`${request.method} ${url.pathname}`);
        return json(response, 404, { error: `the stand-in for Steam has no ${url.pathname}` });
      }
      if (answer instanceof Refusal) return json(response, answer.status, answer.body);
      return json(response, 200, answer);
    } catch (error) {
      fake.unexpected.push(`${request.method} ${request.url}: ${error.stack}`);
      if (!response.headersSent) json(response, 500, { error: String(error) });
    }
  });
  await new Promise((resolve, reject) => server.once('error', reject).listen(0, '127.0.0.1', resolve));
  const origin = `http://127.0.0.1:${server.address().port}`;

  const fake = {
    origin,
    host: `127.0.0.1:${server.address().port}`,
    openidEndpoint: `${origin}/openid/login`,
    /** Every request received, oldest first. */
    requests,
    /** Requests nothing here answers: a test that ends with any has found a gap in the stand-in. */
    unexpected: [],
    /** Every `check_authentication` the server sent, with its outcome. */
    confirmations: [],
    /** The environment that points an interop build of the server here. */
    env: {
      STEAM_MCP_INTEROP_STEAM_WEB_API_URL: origin,
      STEAM_MCP_INTEROP_STEAM_STORE_URL: origin,
      STEAM_MCP_INTEROP_ITAD_URL: origin,
      STEAM_MCP_INTEROP_STEAM_OPENID_URL: `${origin}/openid/login`,
    },
    /** Adds or changes an account. */
    account(id, { persona = `player-${String(id).slice(-4)}`, private: isPrivate = false } = {}) {
      accounts.set(String(id), { persona, private: isPrivate });
      return fake;
    },
    /** Answers every path under `prefix` with `status` until `recover()`. */
    fail(prefix, status = 500) {
      failures.push({ prefix, status });
      return fake;
    },
    recover() {
      failures.length = 0;
      return fake;
    },
    /**
     * Holds back the answers to paths under `prefix` until `release()`.
     * `arrived` resolves when the first such request is waiting, `dropped`
     * when the server gave up on one (closed the connection unanswered).
     */
    hold(prefix) {
      const hold = { prefix, released: false };
      hold.gate = new Promise((resolve) => { hold.open = resolve; });
      const arrived = new Promise((resolve) => { hold.arrived = resolve; });
      const dropped = new Promise((resolve) => { hold.dropped = resolve; });
      holds.push(hold);
      return { arrived, dropped, release() { hold.released = true; hold.open(); } };
    },
    /** How many requests were made to paths under `prefix`. */
    count(prefix) {
      return requests.filter((entry) => entry.path.startsWith(prefix)).length;
    },
    async close() {
      for (const hold of holds) { hold.released = true; hold.open(); }
      server.closeAllConnections();
      await new Promise((resolve) => server.close(resolve));
    },
  };
  return fake;
}
