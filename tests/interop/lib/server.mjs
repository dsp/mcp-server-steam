// The server under test: the built binary, started the way a host or an
// operator starts it. Nothing here builds it.
import { spawn, spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, rmSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

export const REPO_ROOT = fileURLToPath(new URL('../../../', import.meta.url));

/** The variable that names the binary under test. */
export const BINARY_VAR = 'MCP_SERVER_STEAM_BIN';
/** Set to 1 to run only what needs no stand-in for Steam against a release binary. */
export const PLAIN_BINARY_VAR = 'INTEROP_ALLOW_PLAIN_BINARY';

const INTEROP_BUILD = 'cargo build -p mcp-server-steam --features interop';
/** What `--version` of a binary built with the `interop` feature contains. */
const INTEROP_MARKER = 'interop test build';

// Every tool call acts as this account unless a test signs somebody in.
export const STEAM_ID = '76561197960435530';
// Sent to the stand-in only; Steam has never seen it.
export const STEAM_API_KEY = '0123456789ABCDEF0123456789ABCDEF';

let inspected;

/**
 * The binary under test: its path, and whether it is an interop build
 * (one that can be pointed at the stand-in for Steam).
 *
 * Throws, with what to do about it, when there is no binary.
 */
export function binary() {
  if (inspected) return inspected;
  const configured = process.env[BINARY_VAR];
  const path = configured
    ? resolve(configured)
    : join(REPO_ROOT, 'target', 'debug', process.platform === 'win32' ? 'mcp-server-steam.exe' : 'mcp-server-steam');
  if (!existsSync(path)) {
    throw new Error(
      `There is no server binary at ${path}. This suite builds nothing itself: run \`${INTEROP_BUILD}\` in `
      + `${REPO_ROOT} first, or set ${BINARY_VAR} to the binary to test`
      + (configured ? ` (it is set to "${configured}").` : ' (it is not set, so the default path was used).'),
    );
  }
  const probe = spawnSync(path, ['--version'], { encoding: 'utf8', env: {}, timeout: 30_000 });
  if (probe.status !== 0) {
    throw new Error(`${path} --version failed (${probe.error?.message ?? `exit status ${probe.status}`}): ${probe.stderr}`);
  }
  const version = probe.stdout.trim();
  inspected = { path, version, interop: version.includes(INTEROP_MARKER) };
  return inspected;
}

/**
 * Why a test that needs the stand-in for Steam cannot run, or `false` when
 * it can. A release binary only talks to the real Steam, and this suite
 * never sends it there.
 */
export function withoutFakes() {
  if (binary().interop) return false;
  return `refused: ${binary().path} is not an interop build (\`--version\` says "${binary().version}"), so it cannot be `
    + `pointed at the stand-in for Steam. Build it with \`${INTEROP_BUILD}\`.`;
}

/** Whether running against a release binary was asked for. */
export const plainBinaryAllowed = () => ['1', 'true'].includes(process.env[PLAIN_BINARY_VAR] ?? '');

// ---------------------------------------------------------------------------
// Clean-up: no server and no data directory outlives the test process.
// ---------------------------------------------------------------------------

const cleanups = new Set();
const cleanUpNow = () => {
  for (const cleanup of [...cleanups]) {
    try { cleanup(); } catch { /* the next one still runs */ }
  }
};
process.once('exit', cleanUpNow);
for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
  process.once(signal, () => { cleanUpNow(); process.exit(1); });
}

/** A data directory of its own for one server, removed with it. */
function freshDataDir() {
  const path = mkdtempSync(join(tmpdir(), 'steam-mcp-interop-'));
  const remove = () => { cleanups.delete(remove); rmSync(path, { recursive: true, force: true, maxRetries: 3 }); };
  cleanups.add(remove);
  return { path, remove };
}

/**
 * The environment of a server: exactly this, nothing inherited. No proxy
 * settings, no real key, and the stand-in's addresses only when there is one.
 */
function serverEnv({ fake, dataDir, steamId, apiKey = STEAM_API_KEY, env = {} }) {
  if (fake && !binary().interop) throw new Error(withoutFakes());
  return {
    ...(steamId && { STEAM_ID: steamId }),
    // Without a stand-in there is no key either: a tool that needs Steam
    // then says it is not configured instead of calling Steam.
    ...(fake && apiKey && { STEAM_API_KEY: apiKey }),
    STEAM_MCP_DATA_DIR: dataDir,
    LOG_LEVEL: 'info',
    ...(fake?.env ?? {}),
    ...env,
  };
}

// ---------------------------------------------------------------------------
// stdio
// ---------------------------------------------------------------------------

/**
 * What `StdioClientTransport` needs to start the server, and how to tidy up
 * after it. The transport owns the process: closing the client ends it.
 */
export function stdioServer({ fake, args = [], env, steamId = STEAM_ID, apiKey } = {}) {
  const dataDir = freshDataDir();
  return {
    params: {
      command: binary().path,
      args,
      env: serverEnv({ fake, dataDir: dataDir.path, steamId, apiKey, env }),
      stderr: 'pipe',
    },
    dataDir: dataDir.path,
    cleanup: dataDir.remove,
  };
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

const READY = /MCP endpoint ready at (http:\/\/[^\s/]+)\/mcp/;
const START_TIMEOUT_MS = 30_000;

/** A port that was free a moment ago, for the one mode that has to know its address before it starts. */
async function freePort() {
  const probe = createServer();
  await new Promise((done, fail) => probe.once('error', fail).listen(0, '127.0.0.1', done));
  const { port } = probe.address();
  await new Promise((done) => probe.close(done));
  return port;
}

/**
 * Starts `mcp-server-steam http` on a loopback port of its own and waits
 * until it serves: the ready line in its log, then `/healthz`.
 *
 * `auth` is `none`, `token` or `oauth`. The oauth mode has to be told its
 * public URL before it starts, so its port is picked here; the other modes
 * listen on port 0 and say which one they got.
 */
export async function startHttp({ auth = 'none', fake, args = [], env, steamId, apiKey, tokens } = {}) {
  const dataDir = freshDataDir();
  let lastError;
  for (let attempt = 0; attempt < 3; attempt += 1) {
    const port = auth === 'oauth' ? await freePort() : 0;
    const listen = `127.0.0.1:${port}`;
    const child = spawn(
      binary().path,
      ['http', '--listen', listen, '--auth', auth, ...(auth === 'oauth' ? ['--public-url', `http://${listen}`] : []), ...args],
      {
        env: serverEnv({
          fake,
          dataDir: dataDir.path,
          // With sign-in the account comes from Steam, not from the environment.
          steamId: auth === 'oauth' ? steamId : steamId ?? STEAM_ID,
          apiKey,
          env: { ...(tokens && { MCP_AUTH_TOKENS: tokens.join(',') }), ...env },
        }),
        stdio: ['ignore', 'ignore', 'pipe'],
      },
    );
    const kill = () => { if (child.exitCode === null && child.signalCode === null) child.kill('SIGKILL'); };
    cleanups.add(kill);

    let log = '';
    const exited = new Promise((done) => child.once('exit', (code, signal) => done({ code, signal })));
    const ready = new Promise((done) => {
      child.stderr.setEncoding('utf8').on('data', (chunk) => {
        log += chunk;
        const match = READY.exec(log);
        if (match) done(match[1]);
      });
    });
    const timeout = new Promise((done) => { setTimeout(done, START_TIMEOUT_MS, 'timeout').unref(); });
    const outcome = await Promise.race([ready, exited, timeout]);

    if (typeof outcome === 'string' && outcome !== 'timeout') {
      const origin = outcome;
      const stop = async () => {
        if (child.exitCode === null && child.signalCode === null) {
          child.kill('SIGTERM');
          const gone = await Promise.race([exited, new Promise((done) => { setTimeout(done, 5_000, 'stuck').unref(); })]);
          if (gone === 'stuck') kill();
          await exited;
        }
        cleanups.delete(kill);
        dataDir.remove();
      };
      const health = await fetch(`${origin}/healthz`);
      if (!health.ok) {
        await stop();
        throw new Error(`the server said it was ready but /healthz answered ${health.status}:\n${log}`);
      }
      return {
        origin,
        url: `${origin}/mcp`,
        dataDir: dataDir.path,
        /** Everything the server has logged so far. */
        log: () => log,
        /** Resolves when the process is gone, with how it went. */
        exited,
        stop,
      };
    }

    kill();
    await exited;
    cleanups.delete(kill);
    lastError = new Error(
      outcome === 'timeout'
        ? `the server did not report ready within ${START_TIMEOUT_MS} ms:\n${log}`
        : `the server exited before it was ready (${JSON.stringify(outcome)}):\n${log}`,
    );
    // Only a lost race for the port is worth another try.
    if (!(auth === 'oauth' && /cannot listen on/.test(log))) break;
  }
  dataDir.remove();
  throw lastError;
}

/**
 * Runs the binary to completion, for the cases where it is expected not to
 * serve at all.
 */
export function runToExit(args, env = {}) {
  const dataDir = freshDataDir();
  try {
    const result = spawnSync(binary().path, args, {
      encoding: 'utf8',
      env: { STEAM_MCP_DATA_DIR: dataDir.path, ...env },
      input: '',
      timeout: 30_000,
    });
    return { status: result.status, stdout: result.stdout, stderr: result.stderr };
  } finally {
    dataDir.remove();
  }
}
