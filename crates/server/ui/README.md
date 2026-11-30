# MCP Apps views

Three interactive views for hosts that support MCP Apps (extension `io.modelcontextprotocol/ui`,
Apps protocol `2026-01-26`). Each view is one self-contained HTML file: inline CSS, inline vanilla
JavaScript, no framework, no build step, no script or style loaded from anywhere. The server embeds
them with `include_str!` and serves them as `ui://` resources. Hosts without MCP Apps never fetch
them and keep using the text and `structuredContent` of the tool results.

| File | Renders | Opened by |
| --- | --- | --- |
| `recommendations.html` | `RecommendationSet` | `recommend_games` |
| `buy-advice.html` | `{ advice: BuyAdvice[] }` | `get_buy_advice` |
| `memories.html` | `{ memories: Memory[] }` | `list_memories` |

## Resource metadata the server must serve

`resources.json` holds the same data in machine-readable form. The tests check that it agrees with
this file, with the allow-lists inside the views and with the CSP the tests enforce.

Mime type for all three, on the `resources/list` entry and on the `resources/read` content item,
exactly (no space after the semicolon): `text/html;profile=mcp-app`

| | Recommendations | Buy advice | Memories |
| --- | --- | --- | --- |
| URI | `ui://steam/recommendations.html` | `ui://steam/buy-advice.html` | `ui://steam/memories.html` |
| File | `recommendations.html` | `buy-advice.html` | `memories.html` |
| Tool that carries `_meta.ui.resourceUri` | `recommend_games` | `get_buy_advice` | `list_memories` |
| Tools the view calls through the host | `save_memory`, `delete_memory` | none | `list_memories`, `save_memory`, `update_memory`, `delete_memory` |
| `_meta.ui.csp.resourceDomains` | the nine origins below | the nine origins below | omit `csp` entirely |
| `_meta.ui.csp.connectDomains`, `frameDomains`, `baseUriDomains` | omit | omit | omit |
| `_meta.ui.permissions`, `_meta.ui.domain` | omit | omit | omit |
| `_meta.ui.prefersBorder` | `false` | `false` | `true` |

`resourceDomains` for the two game views (images only; the views load nothing else):

```json
[
  "https://shared.akamai.steamstatic.com",
  "https://shared.fastly.steamstatic.com",
  "https://shared.cloudflare.steamstatic.com",
  "https://shared.steamstatic.com",
  "https://cdn.akamai.steamstatic.com",
  "https://cdn.fastly.steamstatic.com",
  "https://cdn.cloudflare.steamstatic.com",
  "https://steamcdn-a.akamaihd.net",
  "https://media.steampowered.com"
]
```

Notes for the Rust side:

- Put `_meta.ui` (`csp`, `prefersBorder`) on the `resources/read` content item; hosts prefer it over
  the list entry. Repeating `prefersBorder` on the list entry is harmless.
- Tag each owning tool with both `_meta.ui.resourceUri` and the deprecated flat key
  `_meta["ui/resourceUri"]`. Leave `visibility` at its default (`["model", "app"]`) for every tool the
  views call: `save_memory`, `update_memory`, `delete_memory` and `list_memories` must stay callable
  by the app.
- The recommendation and buy-advice cards draw their own borders, hence `prefersBorder: false`. The
  memories view is a plain list and reads better inside a host border.
- If the Steam client starts returning artwork from another CDN host, add it in three places:
  `IMAGE_HOSTS` and the `<meta>` CSP in `recommendations.html` (then `npm run sync`), and
  `resources.json`. `static.test.mjs` fails until all of them and this file agree.

## Tool contract the views assume

The views rely on the following and tolerate the variations noted. Anything else falls back to the
result's text. `crates/server/tests/extensions.rs` sends exactly these arguments to the real tools
and reads exactly these fields back, so the two sides cannot drift apart unnoticed.

| Call | Arguments sent | Result read |
| --- | --- | --- |
| `save_memory` (recommendations, "Not interested") | `{ "text": "Not interested (marked in the recommendations view)", "rule": { "type": "game_feedback", "game": "<app id as a string>", "verdict": "not_interested" } }` (the game is named by its app id only, never by the name the store gave it; the stored rule comes back with `app_id` and `name`) | `structuredContent.memory.id` (falls back to `structuredContent.id`). Without an id the card is still dismissed but offers no undo. |
| `delete_memory` (recommendations undo, memories delete) | `{ "id": "<memory id>" }` | Only success or failure. |
| `save_memory` (memories, "Add note") | `{ "text": "<note>" }` | `structuredContent.memory` (or a bare `Memory`); `structuredContent.replaced.id` is removed from the list. Without a memory the view calls `list_memories`. |
| `update_memory` | `{ "id": "<memory id>", "text": "<new text>" }` | `structuredContent.memory` (or a bare `Memory`). Without one the view keeps its own edited copy. |
| `list_memories` (refresh) | the arguments of the call that opened the view, taken from `tool-input` | `structuredContent.memories` |

`<name>` is the game name with control and format characters removed, whitespace collapsed and
length capped at 120 characters. A tool result with `isError: true` shows its text next to the
control and leaves the control usable.

### Tool prefix

An operator can put a prefix in front of every tool name (`--tool-prefix`, `TOOL_PREFIX`), so that
`save_memory` is listed as `steam_save_memory`. The views are not rebuilt for that. Each file has
one empty slot in its head:

```html
<meta name="mcp-tool-prefix" content="">
```

The server writes the prefix into `content` when it serves the view, and changes nothing else.
Without a prefix it serves the file as it is. The shared block reads the slot once, keeps only
letters, digits, `_` and `-`, and `toolName(name)` puts the prefix in front of a name. The bridge
uses it for every `tools/call`, and the memories view for the tool it names to the model. The
view's own bookkeeping (`data-needs="tool:save_memory"`, refusals per tool) keeps the plain names.
`prefix.test.mjs` runs the views with a prefix.

Money is always `cents / 100` formatted with `Intl.NumberFormat` and the given ISO 4217 code,
because Steam reports hundredths for every currency (JPY 198000 is 1,980 yen). If the client crate
ever normalises zero-decimal currencies differently, `money()` in the shared block must follow.

## Protocol subset used

JSON-RPC 2.0 over `window.parent.postMessage`. The bridge is about 150 lines in the block marked
`shared:js` in each file.

| Direction | Message | Use |
| --- | --- | --- |
| view to host, request | `ui/initialize` | `{ appInfo, appCapabilities: {}, protocolVersion: "2026-01-26" }`; reads `hostCapabilities` and `hostContext`. 10 s timeout. |
| view to host, notification | `ui/notifications/initialized` | Sent once after the initialize result. |
| host to view, notification | `ui/notifications/tool-input` | Only the memories view keeps the arguments, to repeat them on refresh. |
| host to view, notification | `ui/notifications/tool-result` | Renders `structuredContent`. Without it, or when its shape is not the expected one, or when rendering throws, shows the text blocks of `content`. `isError` shows an error state with the text. |
| host to view, notification | `ui/notifications/tool-cancelled` | Shows "Cancelled" and the reason. |
| host to view, notification | `ui/notifications/host-context-changed` | Applies `theme`, `styles.variables` (names starting `--` only) and `safeAreaInsets`. |
| view to host, notification | `ui/notifications/size-changed` | `{ width, height }` from a `ResizeObserver`, debounced by 50 ms, duplicates dropped. |
| view to host, request | `tools/call` | `{ name, arguments }`, only when `hostCapabilities.serverTools` is present. `name` carries the tool prefix, if the server has one. |
| view to host, request | `ui/open-link` | `{ url }`, only when `hostCapabilities.openLinks` is present; otherwise the control is a normal link with `target="_blank"`. |
| view to host, request | `ui/message` | `{ role: "user", content: [{ type: "text", text }] }`, only when `hostCapabilities.message` is present. |
| view to host, request | `ui/update-model-context` | `{ content: [{ type: "text", text }] }`, only when `hostCapabilities.updateModelContext` is present. Each call replaces the previous one, so the text always describes the whole state. Failures are ignored. |
| host to view, request | `ui/resource-teardown` | Answered with `{}`; pending requests are rejected and nothing is sent afterwards. |
| host to view, request | `ping` | Answered with `{}`. Any other request gets `-32601`. |

Not used: `ui/request-display-mode`, `notifications/message` logging, `tool-input-partial`,
sampling, `resources/read`, `ui/download-file`.

Behaviour worth knowing:

- Messages are accepted only when `event.source === window.parent`. They are posted with target
  origin `"*"` because a sandboxed view has an opaque origin and cannot know the host's; nothing
  secret is ever sent.
- Every request times out after 30 s ("The app did not answer in time."). A timeout leaves the
  action available.
- A control whose capability the host did not declare is hidden. When the host rejects a request
  with a JSON-RPC error, or answers `ui/message` with `isError`, the view shows one message and
  hides that action everywhere for the rest of its life (per tool name for `tools/call`). A refused
  `ui/open-link` turns "Open in Steam" back into a normal link. The rest of the view keeps working.
  The memories view shows a read-only note when it can neither save, update nor delete.

Text sent to the model:

- Recommendations, "Tell me more", as a `user` message: `Should I buy Steam app <id> ("<name>")? Give me buy advice.`
- Recommendations, after each dismissal or undo: `In the recommendations view the user marked these games as not interested (saved as memories): Steam app <id> ("A"), Steam app <id> ("B").`
- Memories, after each change: `The user changed their saved memories in the memories view: <up to eight changes>. <n> memories now. Call list_memories before relying on them.` (with the tool prefix, if the server has one). A change reads `added the note "<text>"`, `edited <id> to "<text>"` or `deleted <id> "<text>"`.

A game name comes from a store page and memory text may come from one, so neither reaches the model
as written. The app id is the reference. Names and memory text are cut to 80 characters and passed
through `sanitize()`, which leaves no quotation mark of any kind in them, and only then put between
double quotes: the quoted value ends where the view closes it.

## Security model

Every string in a tool result is treated as hostile: game names and descriptions come from store
pages anyone can publish, memory text may have been written by a model that read such a page.

- The DOM is built with `createElement` and `textContent` through one helper, `h()`. There is no
  `innerHTML`, `insertAdjacentHTML`, `document.write`, `eval`, `new Function`, inline event-handler
  attribute or `javascript:` URL anywhere; `h()` refuses `on*` attributes and drops any `href` or
  `src` that does not start with `https://`. `static.test.mjs` greps for the banned constructs.
- This matters more than usual: the CSP has to allow inline script because the view is one, so the
  CSP does not stop an injected inline handler. `hostile.test.mjs` starts by proving that its
  detector fires when markup is parsed.
- Images load only when the URL parses as `https:`, has no port or credentials and its host is in
  `IMAGE_HOSTS`. Anything else shows a "No artwork" placeholder.
- "Open in Steam" exists only when the URL parses as `https:` on `store.steampowered.com` or
  `steamcommunity.com` (no port, no credentials); the normalised URL is what gets opened.
- Each file carries its own `<meta>` CSP (`default-src 'none'`, images from the nine origins only,
  no `connect-src`), so the views stay locked down on hosts that ignore `_meta.ui.csp`.
- Text that leaves the view (chat message, model context, accessible names) passes through
  `sanitize()`, a port of `sanitize` in `src/render.rs`: one line, nothing invisible, every
  quotation mark turned into `'`, no heading marker, field separator or memory tag, length capped.
  `tests/sanitize-vectors.json` holds the two implementations to each other: a Rust test and
  `sanitize.test.mjs` both reproduce every vector, so a change to one side fails until the other
  follows. On screen, inline elements carrying untrusted text use `unicode-bidi: isolate`.
- Labels for enum values are looked up with `pick()`, by own keys only. A value such as
  `constructor` is shown as text like any other unknown value.
- Names are clamped to three lines, long strings wrap (`overflow-wrap: anywhere`), so no value can
  cause horizontal scrolling or push controls off screen.

## Theming and accessibility

- Colours, fonts and radii come from the host's `styles.variables` (`--color-*`, `--font-*`,
  `--border-radius-*`) with built-in fallbacks. The fallbacks use `light-dark()` and follow
  `hostContext.theme` when given, `prefers-color-scheme` otherwise. System font stack.
- Semantic headings, lists, `<details>` and real buttons; every button has an accessible name that
  includes the game it acts on; visible focus rings; status changes announced through a polite live
  region; pending controls use `aria-disabled` so they keep keyboard focus.
- Colour is never the only carrier: verdicts have labels, factor weights have "Weight n of 3",
  reasons and cautions have text prefixes, discounts have a sign.
- Works from 320 px wide without horizontal scrolling; several games sit side by side when there
  is room.

## Editing the views

The blocks between `shared:css`, `shared:js`, `shared:game-css` and `shared:game-js` markers must
stay byte-identical across the files that carry them (the last two only in the two game views).
Edit them in `recommendations.html`, then copy them over:

```sh
cd crates/server/ui/tests
npm run sync
```

`static.test.mjs` fails when the copies differ. It also rejects invisible and bidi control characters
pasted into the sources; match them with Unicode property classes such as `\p{Cf}` instead.

## Samples

`samples/*.json` are realistic tool results covering the edge cases (free, unreleased, owned, no
price, no reviews, missing artwork, every verdict, every rule variant, expired memories, an empty
list, a private library). `crates/core/tests/ui_samples.rs` deserialises each into the real core
types and checks the round trip, so the views cannot drift from the Rust types unnoticed:

```sh
cargo test -p steam-mcp-core --test ui_samples
```

## Tests

Node's test runner drives headless Chromium through Playwright. Each view runs in an
`<iframe sandbox="allow-scripts">` under the strict CSP a host derives from the metadata above.
The host side is the reference `AppBridge` from `@modelcontextprotocol/ext-apps` (bundled with
esbuild when the tests start, see `tests/host/host.js`), so the views are tested against the
reference implementation of the protocol rather than a hand-written double. Raw `postMessage` is
used only for what `AppBridge` cannot send: `ping`, unknown requests, malformed and spoofed
messages. Artwork requests are answered locally; anything else off the allow-list is aborted and
fails the test.

```sh
cd crates/server/ui/tests
npm ci
npx playwright install chromium   # once, unless a browser is already installed
npm test                          # everything
node --test hostile.test.mjs      # one file
npm run shots -- /some/dir        # screenshots of every view, light and dark, at 2x
```

| File | Covers |
| --- | --- |
| `static.test.mjs` | Shared blocks identical, self-contained files, banned constructs, allow-lists in step with `resources.json` and this README, size budget |
| `protocol.test.mjs` | Handshake, loading, text fallback, error, cancelled, theming, safe areas, size reports, teardown, ping, spoofed messages, timeouts, no host, network allow-list, 320 px |
| `recommendations.test.mjs`, `buy-advice.test.mjs`, `memories.test.mjs` | Rendering of every sample, every action's outgoing request with exact params, host denial paths, keyboard use |
| `hostile.test.mjs` | Markup, script URLs, long strings, bidi overrides, wrong types and hostile URLs in every field; names and memory text that try to leave their quotes |
| `sanitize.test.mjs` | The views' `sanitize()` against the vectors it shares with the server, and its invariants on generated text |

## Known gaps

- The fallback colours need CSS `light-dark()` (Chrome 123, Firefox 120, Safari 17.5). Older
  engines get the host's variables or unstyled defaults.
- No real host (Claude, ChatGPT, VS Code) has rendered these yet; only the reference `AppBridge`.
  How strictly real hosts apply `csp` and `prefersBorder` is unverified.
- The views are English only; numbers, money and dates follow the viewer's locale.
- Each file is 31 to 34 KB, above the 25 KB target, mostly because the bridge, the theme and the
  sanitiser are duplicated per file by design. `static.test.mjs` holds them under 36 KB.
- Undo in the recommendations view exists only while the card is on screen; after a new tool
  result the memory can be removed from the memories view.
