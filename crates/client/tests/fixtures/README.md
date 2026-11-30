# Test fixtures

Responses the integration tests in `tests/it` replay through a local mock
server. The end-to-end tests of the server crate
(`crates/server/tests/e2e.rs`) serve some of them too. They come in two kinds, and the difference matters when a test
fails against reality.

## Captured from the live service (this directory)

Fetched on 2026-11-29 from `store.steampowered.com`, without a key. The
capture went through an LLM-mediated fetch tool because direct access was
blocked, so these are faithful transcriptions rather than byte-exact
copies: long HTML strings are cut with `...`, some arrays are trimmed, and
whitespace is normalised. Key names, nesting and scalar types are as
returned.

| File | Request |
|---|---|
| `appdetails_1091500_discounted.json` | `/api/appdetails?appids=1091500&cc=us&l=english&filters=basic,price_overview,release_date,genres,categories,metacritic,recommendations,platforms` (Cyberpunk 2077 at 70% off) |
| `appdetails_440_free.json` | `/api/appdetails?appids=440&cc=us&l=english&filters=basic,price_overview,release_date,genres` (free game: no `price_overview`) |
| `appdetails_invalid_appid.json` | `/api/appdetails?appids=999999999` (unknown app: HTTP 200, `success: false`) |
| `appdetails_multi_price_overview.json` | `/api/appdetails?appids=620,1245620,1091500&cc=us&filters=price_overview` |
| `storesearch_portal.json` | `/api/storesearch/?term=portal&cc=us&l=english` (first 3 of 10 items) |
| `featuredcategories.json` | `/api/featuredcategories?cc=us&l=english` (1-3 items per list) |
| `populartags_english_first25.json` | `/tagdata/populartags/english` (first 25 of 429 entries) |

## Hand-built (`synthetic/`)

**Not real responses.** `api.steampowered.com` and `api.isthereanydeal.com`
could not be reached, so these were written by hand. Values are invented.
They pin how the code behaves for the shapes we *believe* the services
return; they are not evidence that the services return them. Confirm with
`cargo run -p steam-mcp-client --example live_smoke` and a real key, and
replace these with captures when you can.

From the research brief (field names from Valve's parameter listings, the
SteamDatabase protobuf dumps and long-standing community documentation):

| File | Stands for |
|---|---|
| `owned_games.json` | `IPlayerService/GetOwnedGames` with `include_appinfo` |
| `empty_response.json` | `{"response":{}}`, the believed answer for a private library, wishlist or recent-games list |
| `recently_played.json` | `IPlayerService/GetRecentlyPlayedGames` |
| `player_summaries_public.json`, `player_summaries_private.json`, `player_summaries_unknown.json` | `ISteamUser/GetPlayerSummaries/v2` |
| `resolve_vanity_found.json`, `resolve_vanity_not_found.json` | `ISteamUser/ResolveVanityURL` |
| `player_achievements.json` | `ISteamUserStats/GetPlayerAchievements` |
| `player_achievements_private.json` | its believed HTTP 403 body for a private profile |
| `player_achievements_no_stats.json` | its believed HTTP 400 body for a game without achievements |
| `wishlist.json` | `IWishlistService/GetWishlist` |
| `get_items_1091500.json` | `IStoreBrowseService/GetItems` for one discounted game |
| `most_played.json` | `ISteamChartsService/GetMostPlayedGames` |

Written for these tests, with the same caveat:

| File | Stands for |
|---|---|
| `get_items_mixed.json` | `GetItems` for a paid game with assets, a free game, a DLC, an unknown id (`success: 42`) and a package |
| `tag_list_store.json` | `IStoreService/GetTagList` covering the tag ids used by the two `GetItems` fixtures (the names are placeholders, not Steam's) |
| `itad_overview_steam.json`, `itad_overview_all_shops.json` | IsThereAnyDeal `POST /games/overview/v2` with and without `shops=61`, shaped after its documentation |
