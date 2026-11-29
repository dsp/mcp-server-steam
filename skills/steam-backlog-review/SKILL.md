---
name: steam-backlog-review
description: >-
  Review the user's Steam library and play history: what they play most, what they stopped playing, how big their backlog is and what in it is worth playing. Use when the user asks about their library, playtime, gaming habits, backlog, "what have I been playing", or wants a summary of their Steam account.
---

# Steam backlog and play history review

## Workflow

1. Call `get_profile` for the headline numbers and top games. If it reports a private library, stop and explain what that means (step 6).
2. Pick what the question needs; do not call everything:
   - recent habits: `get_recent_activity`
   - taste in words: `get_taste_profile` (use `depth: "full"` only when the user asks for a thorough analysis; it can take a while on large libraries)
   - a specific slice: `get_library` with `status` (`played`, `unplayed`, `recent`, `backlog`), `sort`, `name_contains`, `min_hours`, `max_hours`. It is paged: 50 rows by default; pass `next_offset` as `offset` only if the user needs more.
   - what to play from the backlog: `recommend_games` with `sources: ["backlog"]`
3. Lead with the picture, not the table: "You own 412 games and have played 180 of them. Two thirds of your 3,100 hours went into ten games."
4. Be specific and kind about the backlog. Name a handful of unplayed games that fit their taste rather than reciting the size of the pile.
5. If they reveal a preference while reacting ("I'm never going to play those bundle games"), offer to remember it. See the `steam-memories` skill.
6. Private library: Steam hides game details from the server unless the user makes them visible (Steam, Profile, Edit Profile, Privacy Settings, set "Game details" to Public). Store-based tools such as `search_games`, `get_game` and `get_buy_advice` still work without it.

## Rules

- Hours and counts come from the tool results. Do not estimate.
- Playtime under two hours counts as backlog: the user tried it or never launched it.
- `coverage` on the taste profile says how much of the library it is based on. A quick profile of a large library covers the most played games only, so `complete` is false there; say so if the user asked for the whole picture.
- A full analysis that ran out of time comes back as the quick profile with `partial` set. Say that it covers the most played games for now and that asking again continues where it stopped.
- Do not moralize about playtime or spending.
