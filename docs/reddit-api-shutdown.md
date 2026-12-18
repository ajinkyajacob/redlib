# Reddit API shutdown watch

Status: **GraphQL-first coverage implemented 2026-12-17**. Every Reddit surface
that the Android persisted GraphQL endpoint covers now reads from GraphQL first
through `client::json`; the JSON API remains an automatic fallback and can be
forced with `REDLIB_ENABLE_GQL=off`.

`gql-fed.reddit.com` is the official app's internal persisted-query endpoint,
separate from the public API. It is the durable path, but its **persisted
hashes and field shapes change with app releases**, so the operation hash table
and fallback behavior need periodic maintenance.

## Confirmed timeline

From Reddit's r/redditdev announcement, 2026-09-30
(["Moving Data API Apps to the Developer Platform"](https://www.reddit.com/r/redditdev/comments/1wubcvf/moving_data_api_apps_to_the_developer_platform/)):

| Date | What happens |
|---|---|
| 2026-10-31 | New requests for public API access are no longer accepted. |
| 2026-11-13 | Reddit's own RSS feeds retire (does not affect redlib's generated RSS, but the JSON it renders from has the same deadline). |
| 2027-01-12 | API access removed for apps/users that have not registered. |
| 2027-03 | Remaining public API access ends. |

Secondary coverage: [TechCrunch, 2026-09-30](https://techcrunch.com/2026/09/30/reddit-is-killing-rss-feeds-ending-public-api-access-because-of-ai-bots/),
[TechRepublic](https://www.techrepublic.com/article/news-reddit-rss-public-api-shutdown/).

## Coverage

`src/gql.rs::route_extra` routes matching JSON API paths to GraphQL and converts
the responses into the JSON API shapes (listings of `t3` posts, `t1` comments,
`t5` subreddits, `t2` users), so templates and callers stay unchanged.
`src/client.rs::json` is the single choke point: it tries GraphQL first, then
falls back to the JSON API on errors (with a short cooldown for infrastructure
failures).

| Area | GraphQL operation | Notes |
|---|---|---|
| Post comments | `PostComments` | Web, REST, MCP |
| Post metadata / by ID | `PostsByIds` | Replaces `/by_id` JSON |
| Subreddit listings | `SubredditFeedElements` | All sorts (`hot`, `new`, `top`, `rising`, `controversial`, `best`) + `t` / `after` |
| Popular listings | `PopularFeedElements` | All sorts; backfills `geo_filter: GLOBAL` |
| Combined feeds (`r/a+b`) | `SubredditFeedElements` merge | All sorts; per-sub cursors |
| User profile | `UserProfile` | Metadata/about |
| User submissions | `UserSubmittedPosts` | Submitted + overview merge |
| User comments | `SubmittedComments` + `LiveCommentsByIds` | Full comment bodies |
| Search | `DynamicSearch` | Posts, comments, media, communities, people |
| Wiki | `SubredditWiki` | Pages + TOC |
| Subreddit sidebar/about | `SubredditInfoByName` | Sidebar and about JSON |
| Duplicates | `CreatorStats` + `PostsByIds` | Duplicate list |
| RSS | listing path | Inherits GraphQL-backed listings when enabled |
| REST API / MCP | `client::json`, `gql::thread` | Inherit the same paths |

Known residual JSON/session dependency:

- `/r/all/new` and `/r/all/rising` still use Reddit's `/new.json` /
  `/rising.json` through the session-scoped token (`AllFeedSdui` is dead).
- `/r/all` for other sorts uses the `/r/all%2B` JSON mapping.
- If one of these or an uncovered operation fails, the JSON fallback is tried;
  if both are gone, the logged-out HTML scrape fallback serves combined/r/all
  feeds and comment trees (disabled with `REDLIB_ENABLE_SCRAPE_FALLBACK=off`).

## Fallback and configuration

- `REDLIB_ENABLE_GQL` (default `on`): set to `off`, `false`, or `0` to bypass
  GraphQL and use the JSON API only.
- `REDLIB_ENABLE_SCRAPE_FALLBACK` (default `on`): set to `off`, `false`, or `0`
  to disable the logged-out HTML scrape fallback for comments and combined/r/all
  feeds.
- `REDLIB_STALE_CACHE_MB` (default `32`) and `REDLIB_STALE_CACHE_MAX_AGE`
  (minutes, default `360`): RAM budget and maximum age of the last-good
  response cache. A successful response on any read-only page is kept; if
  Reddit then refuses or fails with an upstream error, the last good copy is
  served with a banner saying how old it is. Domain errors (private, banned,
  gated, quarantined, missing post) are never served from stale cache.
- On a covered path, a GraphQL infrastructure/operation failure logs a warning
  and falls back to the existing JSON route. The affected route category enters
  a 5-minute cooldown so a stale persisted hash does not double every request.
  Domain responses (private/gated/missing subreddit, missing post) do not trigger
  the cooldown.
- GraphQL and JSON share the OAuth token. JSON keeps its existing rate-limit
  counter and rollover logic; GraphQL responses come from a separate upstream
  quota, so its rate-limit headers are intentionally not written into the JSON
  counter.
- Rollback without rebuilding: set `REDLIB_ENABLE_GQL=off` in `redlib.env` and
  restart (`systemctl restart redlib` on Oracle, `docker compose up -d` on
  archserver), or restore the previous binary backup.

## Maintaining the persisted hashes

Hashes live at the top of `src/gql.rs`:

- `POST_COMMENTS_HASH`
- `USER_PROFILE_HASH`
- `SUBREDDIT_INFO_HASH`
- `SUBREDDIT_WIKI_HASH`
- `SUBREDDIT_FEED_HASH`
- `POPULAR_FEED_HASH`
- `POSTS_BY_IDS_HASH`
- `DUPLICATES_HASH` (`CreatorStats`)
- `USER_POSTS_HASH`
- `USER_COMMENTS_HASH`
- `COMMENTS_BY_IDS_HASH` (`LiveCommentsByIds`)
- `DYNAMIC_SEARCH_HASH`

To refresh one:

1. Get the current official Android build (APK/APKM).
2. Decompile with jadx (`rea/tools/jadx/lib/jadx-1.5.6-all.jar`, JDK 21).
3. Find the operation class: it has an `a()` method returning the hash and a
   `c()` method returning the full query text.
4. Copy the hash, keep the operation name, and confirm the variable names from
   the query string (`$subredditName`, `$name`, …).
5. Verify against `https://gql-fed.reddit.com/` with an anonymous loid token
   before changing code.

Reddit rejects raw query text; only the persisted hash works, so the hash is
the only thing that needs updating when the app changes its operations.

## Symptom when it breaks

A listing stops rendering with an error page, or `client::json` returns a 403
with Reddit's "blocked" body. Check the app log for `GraphQL route failed for`
warnings to distinguish a stale persisted hash from a JSON-only failure.

## Phase 2 contingencies

The two highest-value safety nets are now implemented:

- `src/scraped.rs`: logged-out HTML fallback for comment trees (shreddit
  fragments) and combined/r/all listing feeds (old listing page IDs + `/by_id`).
- `src/stale.rs`: bounded RAM cache of the last good response for read-only
  pages during upstream outages, with a "how old" banner.

Still deferred if GraphQL hashes become unstable or JSON fallback disappears:

- Session-cookie pool / cookie-file rotation for logged-in JSON and GraphQL.

These remain behind the same `route_extra`/`client::json` seam.
