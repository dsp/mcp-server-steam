// One test, one world: every scenario starts its own stand-in for Steam,
// its own server with a fresh data directory on a port of its own, and its
// own clients, and takes all of it down again whether it passed, failed or
// ran out of time.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { startFakeSteam } from './fake-steam.mjs';
import { connectHttp, connectStdio, OAuthHost } from './clients.mjs';
import { startHttp, stdioServer, withoutFakes } from './server.mjs';

/** How long a scenario may take before it is stopped and cleaned up. */
const SCENARIO_TIMEOUT_MS = 60_000;

class World {
  #cleanups = [];
  #logs = [];
  #fake;

  /** Runs `cleanup` when the scenario ends, last registered first. */
  defer(cleanup) {
    this.#cleanups.push(cleanup);
  }

  /** The stand-in for Steam of this scenario. */
  async steam() {
    if (!this.#fake) {
      this.#fake = await startFakeSteam();
      this.defer(() => this.#fake.close());
    }
    return this.#fake;
  }

  /**
   * A client connected to a server of its own over stdio. `fake: false`
   * starts the server without a stand-in and without an API key, for what
   * needs no Steam.
   */
  async stdio({ fake = true, args, env, steamId, ...clientOptions } = {}) {
    const server = stdioServer({ fake: fake ? await this.steam() : undefined, args, env, steamId });
    this.defer(server.cleanup);
    let connection;
    try {
      connection = await connectStdio(server, clientOptions);
    } catch (error) {
      this.#logs.push(['server (stdio)', () => error.serverLog ?? '']);
      throw error;
    }
    this.#logs.push(['server (stdio)', connection.log]);
    this.defer(connection.close);
    return connection;
  }

  /** A server of its own on HTTP. `fake: false` as for `stdio`. */
  async http({ fake = true, ...options } = {}) {
    const server = await startHttp({ fake: fake ? await this.steam() : undefined, ...options });
    this.#logs.push([`server (http ${options.auth ?? 'none'})`, server.log]);
    this.defer(server.stop);
    return server;
  }

  /** An SDK client connected to `url`. */
  async connect(url, options) {
    const connection = await connectHttp(url, options);
    this.defer(connection.close);
    return connection;
  }

  /** The host side of the SDK's OAuth client, with its loopback callback address. */
  async oauthHost(options) {
    const host = await OAuthHost.start(options);
    this.defer(() => host.close());
    return host;
  }

  /** What the servers of this scenario logged, for the report of a failure. */
  logs() {
    return this.#logs
      .map(([name, read]) => [name, read().trim()])
      .filter(([, text]) => text)
      .map(([name, text]) => `\n--- log of ${name} ---\n${text}`)
      .join('');
  }

  /** A scenario that passed must not have asked the stand-in for anything it has no answer to. */
  verify() {
    if (this.#fake) assert.deepEqual(this.#fake.unexpected, [], 'requests the stand-in for Steam could not answer');
  }

  async close() {
    for (const cleanup of this.#cleanups.reverse()) {
      try { await cleanup(); } catch { /* the others still run */ }
    }
  }
}

/**
 * Defines a test with a world of its own.
 *
 * `steam: true` marks a scenario that needs the stand-in for Steam. Such a
 * scenario is refused, with the reason, when the binary under test is not
 * an interop build.
 */
export function scenario(name, options, body) {
  if (typeof options === 'function') [options, body] = [{}, options];
  const { steam = false, ...testOptions } = options;
  const refused = steam && withoutFakes();
  test(name, { ...testOptions, skip: refused || testOptions.skip, timeout: SCENARIO_TIMEOUT_MS + 15_000 }, async (t) => {
    const world = new World();
    let timer;
    const deadline = new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error(`the scenario did not finish within ${SCENARIO_TIMEOUT_MS} ms`)), SCENARIO_TIMEOUT_MS);
    });
    try {
      await Promise.race([body(world, t), deadline]);
      world.verify();
    } catch (error) {
      if (error && typeof error === 'object' && typeof error.message === 'string') error.message += world.logs();
      throw error;
    } finally {
      clearTimeout(timer);
      await world.close();
    }
  });
}
