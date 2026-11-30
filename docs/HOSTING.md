# Hosting the server for remote clients

This guide is for running `mcp-server-steam http --auth oauth`: a server on the internet that hosted MCP clients can connect to, where every user signs in with their own Steam account.

If you only use the server from programs on your own machine, you do not need any of this. Use the default `stdio` transport.

## What you get

Users add `https://your-host/mcp` to their MCP client. The client finds out by itself that it has to sign in, opens a browser, and the user signs in through Steam. Steam tells the server which account it is. The server then shows a consent page that names the application and the account, and after the user allows it, the application gets a token for that account. The server never sees a Steam password.

You decide who may sign in:

- **Private.** Only the Steam accounts you list. This is the right mode when the server is yours and has to be reachable from the internet only because the client you use runs in the cloud. Everybody else can open the sign-in page and sign in at Steam, and is then told that the server is private. They never get a token.
- **Public.** Anyone with a Steam account. Each account gets its own library view and its own saved memories. Read "Running a public server" below before you choose this.

There is no default. If you configure neither, the server refuses to start. If you configure both, it refuses as well.

## Before you start

You need:

1. **A host name with TLS**, for example `steam.example.com`. The server speaks plain HTTP and expects a reverse proxy in front of it that terminates TLS.
2. **A Steam Web API key** from <https://steamcommunity.com/dev/apikey>. The key belongs to the server. It is never sent to clients or users.
3. **The SteamID64 of every account that may sign in** (private mode only).
4. **A directory that survives restarts** for the database.

### Finding a SteamID64

A SteamID64 is a 17-digit number that starts with `7656119`.

- Open your Steam profile in a browser. If the address is `https://steamcommunity.com/profiles/76561198000000000`, the number is your SteamID64.
- If the address has a name instead (`/id/yourname`), open the Steam client, click your account name at the top right, and choose "Account details". The line "Steam ID" under your account name is the number.
- Or try to sign in to your own server once. The "This server is private" page shows the SteamID64 of the account that was refused.

## Private mode

```sh
export STEAM_API_KEY=...                       # the server's own key
export STEAM_ALLOWED_IDS=76561198000000000     # comma-separated for several accounts
export STEAM_MCP_DATA_DIR=/var/lib/mcp-server-steam

mcp-server-steam http \
  --auth oauth \
  --public-url https://steam.example.com \
  --listen 127.0.0.1:8080 \
  --client-ip-header X-Forwarded-For
```

If `STEAM_ID` is set, that account may sign in too, so a single-user setup can keep using `STEAM_ID` alone. `STEAM_ID` has no other effect in this mode: nobody is signed in by default, and every request needs a token.

Everything that says who may sign in has to be a SteamID64, the 17-digit number. A custom profile name (`/id/yourname`) is refused in this mode, for `STEAM_ID` as well as for the list, and the server does not start with one. A name does not stay with an account: if you rename your profile, or lose the name, somebody else can take it, and a server that looked the name up at every start would then let that account in instead of yours. In the other modes (`stdio`, `--auth none`, `--auth token`) a name is still accepted for `STEAM_ID`, where it only says whose library a single-user server reads. The number is the safer choice there too.

To remove somebody, take their id off the list and restart the server. Their tokens stop working at once and cannot be refreshed.

## Public mode

```sh
export STEAM_API_KEY=...
export STEAM_MCP_DATA_DIR=/var/lib/mcp-server-steam

mcp-server-steam http \
  --auth oauth \
  --oauth-public \
  --public-url https://steam.example.com \
  --listen 127.0.0.1:8080 \
  --client-ip-header X-Forwarded-For
```

Do not set `STEAM_ID` or `STEAM_ALLOWED_IDS` together with `--oauth-public`. The server treats that as a contradiction and does not start.

### Running a public server

- The Steam Web API terms of use apply to you. They require that you keep the key secret and that you publish a privacy policy when you offer a service to others. They do not allow you to suggest that Valve endorses the service. The sign-in pages carry the line "This site is not affiliated with Valve or Steam."
- All users share your API key and its daily request quota.
- Steam has no way for a user to grant a third party access to private data. A user's library and playtime are visible to the server only if the "Game details" setting of their Steam profile is public. The server notices when they are not and explains it to the user.
- You store data about other people. See "What is stored".

## The reverse proxy

### Caddy

```
steam.example.com {
	reverse_proxy 127.0.0.1:8080
}
```

That is the whole configuration. Caddy obtains the certificate, passes the `Host` header through unchanged, and writes the address of the caller into `X-Forwarded-For`. In its default configuration it discards any `X-Forwarded-For` value sent by the caller, which is what `--client-ip-header X-Forwarded-For` relies on.

### Telling callers apart: `--client-ip-header`

The server limits how much any one caller can ask of it, and it knows callers by their address. Behind a proxy every connection comes from the proxy, so the server has to be told where the proxy writes the address of the real caller.

**With `--client-ip-header NAME`** the server reads that header and counts each caller separately. An IPv6 caller is counted by its /56 network, the block a provider gives to one line. One caller can then:

- start 30 sign-ins and register 20 applications a minute, and have 20 unfinished sign-ins at a time;
- send 20 invalid tokens to `/mcp` and 60 failing requests to `/token` and to the sign-in pages a minute before further ones are answered with `429`;
- cause 10 fetches of application metadata a minute;
- have 64 requests in progress at once.

What one caller uses up is not missing for anybody else.

**Without it** every request counts as coming from the proxy, and the same numbers are one budget for all callers together. Somebody who sends 30 requests a minute to `/authorize` uses up the sign-in starts of everybody for that minute. The limit on requests in progress per caller is off, because it would be a limit for everybody. The server logs a warning at startup when it runs behind a public URL like this.

In both cases, what is valid is never refused because of what somebody else sent:

- A request to `/mcp` with a valid token is always served. Invalid tokens from the same address do not lock it out.
- A refresh token that is valid is always exchanged, and a code that is valid is always redeemed.
- A sign-in that has started continues. Its requests carry its own cookie.
- When the table of unfinished sign-ins is full, the oldest one that nobody has come back from Steam for is dropped. A new sign-in is never refused for lack of room.

So without the header a flood can delay people who want to start signing in, for as long as it lasts. It cannot disturb people who are signed in or in the middle of signing in. Set the header whenever there is a proxy.

**Which entry of the header is used.** A proxy appends the address it saw to whatever the header already contained, so the entries further left are whatever the caller sent and cannot be trusted. The server reads exactly one entry:

- By default the last one. That is correct for one proxy in front of the server.
- With `--client-ip-hops N`, the entry N from the end, for N proxies of yours in a row. With a CDN in front of your proxy use `--client-ip-hops 2`: the last entry is then the CDN's address as your proxy saw it, and the one before it is the caller as the CDN saw it.
- If the header has fewer entries than that, the last one is used. If the header is missing, or the chosen entry is not an address, the address of the connection is used.

Set the hop count too high and callers can choose their own address by sending the header themselves. Set it too low and all callers count as your CDN. To check from outside, send 25 requests within a minute from one machine, each with a different made-up value in the header:

```sh
for n in $(seq 1 25); do
  curl -s -o /dev/null -w '%{http_code}\n' -X POST https://steam.example.com/mcp \
    -H 'Authorization: Bearer x' -H "X-Forwarded-For: 203.0.113.$n"
done
```

The first 20 answers are `401` and the rest must be `429`. If all 25 are `401`, the made-up values are being believed.

With a CDN there is a simpler arrangement that needs no counting: let the proxy next to the server write a header of its own with the true client address and name that header. Most CDNs pass the client address in a header of their own (Cloudflare uses `CF-Connecting-IP`). Have your proxy accept that header only from the CDN's addresses, copy it into a header such as `X-Real-IP`, remove any `X-Real-IP` that arrived from outside, and start the server with `--client-ip-header X-Real-IP`. The header then has one entry, written by your proxy.

Whatever you choose, it only holds if nobody can reach the server, or the inner proxy, without passing the proxies in front.

### Any other proxy

Check each of these:

- [ ] It terminates TLS for the host in `--public-url` and forwards everything to the address in `--listen`. The server must be reachable at the root of the host. A path prefix such as `https://example.com/steam` is not supported, and `--public-url` rejects it.
- [ ] It passes the original `Host` header. The server answers only requests whose `Host` is the public host, `localhost` or the listen address. With `--listen 0.0.0.0:PORT` there is no listen address to match, so the public URL is the only name it answers to from outside.
- [ ] It passes the `Authorization` request header and the `WWW-Authenticate` response header unchanged. Clients find the sign-in through the latter.
- [ ] It does not cache responses and does not rewrite redirects or cookies.
- [ ] It forwards these paths: `/mcp`, `/authorize`, `/authorize/consent`, `/authorize/decision`, `/auth/steam/callback`, `/token`, `/register`, `/revoke`, everything under `/.well-known/`, and `/healthz` if you monitor it.
- [ ] Its timeout for a response is longer than the server's request timeout (120 seconds unless you changed `--request-timeout`).
- [ ] It reports the address of the caller in a header, as the last entry of that header, and you named the header with `--client-ip-header`. If the proxy appends to a value the caller sent, that is fine: the server reads only the last entry. If there is a CDN or a second proxy in front, read "Telling callers apart" above.
- [ ] Nobody can reach the server except through the proxy. Keep `--listen` on `127.0.0.1`, or on a network only the proxy is in. Somebody who can reach the server directly can write the client address header themselves and so escape the rate limits.

If you run the server in a container, listen on `0.0.0.0:8080` inside it and publish the port only to the proxy. See "In a container" below.

## In a container

The image starts the stdio transport unless the command says `http`, so name it. Setting `MCP_AUTH` or `MCP_LISTEN` alone does not start the HTTP server.

```sh
docker run -d --name steam-mcp --restart unless-stopped \
  -p 127.0.0.1:8080:8080 \
  -v steam-mcp-data:/data \
  -e STEAM_API_KEY=... \
  -e STEAM_ALLOWED_IDS=76561198000000000 \
  ghcr.io/dsp/mcp-server-steam:2.0.0-alpha.1 \
  http --listen 0.0.0.0:8080 --auth oauth \
  --public-url https://steam.example.com \
  --client-ip-header X-Forwarded-For
```

- `-p 127.0.0.1:8080:8080` publishes the port to the machine only, where the proxy reaches it. Do not publish it to the internet.
- The database is in `/data`. A named volume, as above, works as it is. The server runs as user 65532 and has no root rights, so a directory of the host mounted there must belong to that user first: `sudo chown 65532:65532 /srv/steam-mcp`. Otherwise the server stops with "Permission denied".
- Name a version. `latest` moves only with releases that are not pre-releases.

## Options

Every option can be given on the command line or through the environment variable next to it.

| Option | Environment | Meaning |
|---|---|---|
| `--auth oauth` | `MCP_AUTH=oauth` | Turns this mode on. |
| `--public-url URL` | `MCP_PUBLIC_URL` | Required. The https URL users reach the server by, without a path. It becomes the issuer of the tokens, and `URL/mcp` is the address clients connect to. Plain `http` is accepted only for `localhost` and loopback addresses, for trying things out. |
| (none) | `STEAM_API_KEY` | Required. Environment only, so that it does not show up in process listings. |
| `--allowed-steam-id ID` | `STEAM_ALLOWED_IDS` | Private mode: the accounts that may sign in. Repeat the option or separate ids with commas; spaces after the commas are fine. Only SteamID64 numbers are accepted. |
| `--steam-id ID` | `STEAM_ID` | Optional. Adds this account to the allowed accounts. Only a SteamID64 number is accepted in this mode. |
| `--oauth-public` | `MCP_OAUTH_PUBLIC=1` | Public mode: any Steam account may sign in. |
| `--listen ADDR` | `MCP_LISTEN` | Where the server listens for the proxy. Default `127.0.0.1:8080`. |
| `--client-ip-header NAME` | `MCP_CLIENT_IP_HEADER` | The header in which your proxy reports the caller. Without it, all callers share one rate limit budget. See "Telling callers apart". |
| `--client-ip-hops N` | `MCP_CLIENT_IP_HOPS` | Which entry of that header to use, counted from the end. Default 1, the last entry. Use 2 with a CDN in front of your proxy. |
| `--allowed-origin ORIGIN` | `MCP_ALLOWED_ORIGINS` | Web origins whose pages may call `/mcp` from a browser. Not needed for hosted clients, which call from their servers. |
| `--max-connections N` | `MCP_MAX_CONNECTIONS` | Open connections accepted at once. Default 1024. |
| `--request-timeout SECONDS` | `MCP_REQUEST_TIMEOUT` | Time limit for one request. Default 120. |
| `--strict-protocol` | `MCP_STRICT_PROTOCOL=1` | Serve MCP revision 2026-07-28 only. By default clients of older revisions are served too. |
| `--tool-prefix TEXT` | `TOOL_PREFIX` | Put this in front of every tool name, for example `steam_`. |
| `--data-dir DIR` | `STEAM_MCP_DATA_DIR` | Where the database lives. |
| `--log-level LEVEL` | `LOG_LEVEL` | `info` by default. |

`mcp-server-steam http --help` prints the same information.

## Connecting clients

The address to give to a client is always the public URL followed by `/mcp`.

The sign-in has been tested with the official MCP client library and a stand-in for Steam, not yet with the hosted clients below. Their steps are written from the clients' documentation. If a menu or a page differs from what is described here, please open an issue.

### Claude.ai

1. Open Settings, then Connectors.
2. Choose "Add custom connector".
3. Enter a name and the URL `https://steam.example.com/mcp`. Leave the advanced OAuth fields empty: the client registers itself.
4. Press "Connect". A browser tab opens with Steam's sign-in page, then the server's consent page. Check the address at the top of it, which is where the sign-in will be sent (`claude.ai` here), and your account, and press "Allow".

### Claude Code

```sh
claude mcp add --transport http steam https://steam.example.com/mcp
```

Then run `/mcp` inside Claude Code, select `steam` and choose to authenticate. The browser opens for the same sign-in. The consent page warns that the sign-in will be handed to a program on your computer. That is expected here, because Claude Code receives it on a local port.

### Other clients

Any client that implements the MCP authorization specification works: it needs OAuth 2.1 with PKCE, and either Client ID Metadata Documents or Dynamic Client Registration. Clients that can only send a fixed header cannot use this mode. Use `--auth token` for those.

## What is stored

Everything is in one SQLite database, `steam.db`, in the data directory, with two companion files (`steam.db-wal`, `steam.db-shm`) while the server runs. The files are created with permissions that let only the server's user read them.

- **Memories.** What users asked the server to remember about their taste, per SteamID. Users can list and delete their memories through the client at any time.
- **A recommendation log.** Which games were recommended to which SteamID, so that the server does not repeat itself. Old rows are removed.
- **A cache** of public store data: game pages, prices and tags. Stale rows are removed. The libraries and play time of signed-in users are not written to the database; they are kept in memory for a few minutes.
- **Registered applications.** The name and the return addresses an application gave when it registered. At most 1,000 are kept.
- **Sign-ins in progress.** Kept for ten minutes at most.
- **Tokens and codes.** Only as SHA-256 hashes. Somebody who reads the database cannot use them. Each is stored with the SteamID, the application and the expiry.

Not stored: Steam passwords (the server never sees them), Steam session data and IP addresses. No memories, tokens or cache entries are created for an account that was refused.

The log names a SteamID when somebody signs in, is refused, or gives or denies consent. It never contains tokens, codes, cookies or the query strings of sign-in requests.

Expired rows are removed when the server starts and once an hour after that. To forget everything, stop the server and delete the data directory. Everybody then has to sign in again.

## How it protects your users

In plain words, what the server does so that a token for a Steam account ends up only with an application its owner agreed to.

- **Only Steam says who somebody is.** After the browser comes back from Steam, the server asks Steam directly whether the sign-in is genuine. It accepts an answer only for the sign-in it started, only once, and only for a few minutes.
- **A sign-in stays in the browser that started it.** The server sets a cookie when the sign-in starts and requires it at every later step. A link to a half-finished sign-in is useless in any other browser. This stops an attacker from getting a victim to finish the attacker's sign-in, or the other way round. Every sign-in has a cookie of its own, so starting a second one in the same browser does not break the first.
- **Nothing happens without consent.** Even if you are already signed in at Steam, the server shows a page that names the place the sign-in is sent to, the application, and your account, and waits for you to press "Allow". The button works only on the page the server rendered for your browser.
- **Applications are told apart by where they receive the sign-in.** An application registers its return addresses first. The server sends a sign-in only to a registered address, compared character by character. For programs on your own computer the port may differ, nothing else. A request with any other return address gets an error page and is sent nowhere. The consent page shows that address first and largest, because it is the one thing on the page an application cannot make up. The application's name is shown as a quotation (an application calling itself "..."), reduced to letters and digits and marked as unverified, because anybody can register under any name. An application that identifies itself by a metadata document is named by the host that publishes the document, unless that host is one where anybody can publish.
- **A link to the server leads nowhere by itself.** Anybody can register an application with any return address. The server sends a browser to a return address only after the person in front of it has done something: cancelled at Steam, signed in, or pressed "Allow" or "Deny". A request that is wrong in any way before that gets an error page.
- **A code that was stolen in transit is useless.** The application proves with a secret it made up at the start (PKCE) that it is the one that began the sign-in. A code works once, for one minute. If it is ever presented a second time, the tokens from the first time are cancelled.
- **Tokens are short-lived and replaced as they are used.** An access token lasts one hour. The refresh token that replaces it is exchanged for a new one each time. If an old refresh token shows up again, somebody has a copy, and the whole session is cancelled. Unused, a session ends after 30 days.
- **A token works for this server only.** It is bound to the address of this server's MCP endpoint and is checked on every request, together with the allow-list.
- **Users are separated.** Every tool call acts for the account of its token. There is no way to name another account in a request.
- **Anonymous callers are bounded.** Every endpoint that can be called without a token is rate limited per address, limits the size of what it accepts and gives a request body ten seconds to arrive. The number of unfinished sign-ins and of registered applications is capped. None of these bounds refuses somebody who presents something valid; see "Telling callers apart".
- **The server does not fetch arbitrary addresses.** Applications may identify themselves by an https URL that the server fetches. It fetches only from public internet addresses, follows no redirects, and gives up on large or slow answers.

What it does not protect against:

- Somebody with access to the machine or the database file. They cannot extract tokens, but they can read memories and the cache, and they can read the API key from the environment of the process.
- An application you allowed. It can read what the consent page lists for as long as its session lasts. Remove the connection in the client to end it. The operator can end all sessions by deleting the database.
- A proxy that lets callers choose their own address. See the checklist above.

## Troubleshooting

- **The server does not start.** The message says what is missing. The common ones: `--public-url` is not https, there is no `STEAM_API_KEY`, or neither an allow-list nor `--oauth-public` is set.
- **"This server is private."** The account that signed in is not on the list. The page shows its SteamID64.
- **"This sign-in was started in a different browser."** The sign-in has to be finished in the browser it started in, with cookies enabled. Start again from the client.
- **"The application sent a request this server does not accept."** The client's authorization request is malformed, and the page says in what way. It is shown in the browser because the server does not redirect before a user has acted. This is a bug in the client or in how it was configured.
- **The server refuses a custom profile name for `STEAM_ID`.** In this mode only the SteamID64 is accepted. See "Finding a SteamID64".
- **"This application is not registered with this server."** The client remembered a registration the server no longer has, for example after the database was deleted. Remove the connection in the client and add it again.
- **The client says the server needs no sign-in, or cannot find it.** The proxy is probably removing the `WWW-Authenticate` header, or not passing `/.well-known/`. Check with `curl -i -X POST https://steam.example.com/mcp`: the answer must be `401` with a `WWW-Authenticate: Bearer resource_metadata=...` header.
- **Everybody is rate limited at once.** `--client-ip-header` is missing, so all callers count as the proxy. Or it is set, but all callers count as your CDN: see `--client-ip-hops`.
- **Refused requests do not show up in the log.** Requests answered `401`, `403` or `429` are logged at `debug`, because anybody can send them at any rate. At `info` there is one summary line a minute at most. Run with `--log-level debug` to see each one.
- **In a container, the server exits at once or stops with "Permission denied".** See "In a container": the command has to say `http`, and a mounted directory has to belong to user 65532.
