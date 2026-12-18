//! Post comments through Reddit's Android GraphQL API. The anonymous JSON
//! comments endpoint returns HTML with HTTP 403, including encoded paths.
//!
//! Adapted from polak14's GraphQL implementation (AGPL-3.0-only):
//! https://github.com/polak14/redlib/commit/a63460b4ac29c27401e3e2aaab34b68dca02991e
//! The RTJSON renderer and comment conversion retain that implementation's design.

use crate::client::{error_is_upstream, json_fresh, CLIENT, OAUTH_CLIENT};
use crate::utils::{format_url, param};
use base64::{
	engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
	Engine as _,
};
use cached::proc_macro::cached;
use chrono::DateTime;
use futures_lite::future::Boxed;
use futures_lite::FutureExt;
use regex::Regex;
use serde_json::{json as json_value, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::LazyLock;
use std::time::Duration;

const GQL_HOSTS: [&str; 2] = ["https://gql-fed.reddit.com/", "https://cf.gql-fed.reddit.com/"];
// Android PostComments persisted operation; raw GraphQL queries are rejected.
// https://github.com/Amqx/reddit-gql/blob/main/src/operations.ts
const POST_COMMENTS_HASH: &str = "314f29c2494fd78c7844ef2c6b09acb4bef5b37ab50b4ddc01691d6d5c8433f8";
// Android UserProfile persisted operation, from com.reddit.frontpage 2026.43.0.
const USER_PROFILE_HASH: &str = "a05c628c5469c6b107c85988a8b1d0b79a2e7b6150ebd3a449c67e226e975ddc";
// Android SubredditInfoByName persisted operation, same APK.
const SUBREDDIT_INFO_HASH: &str = "8c1815b07b762aee3c086cc84306f14b3907018e9ee152046c8e4d08ad4c7b88";
const SUBREDDIT_WIKI_HASH: &str = "32f9314683f033a76812f772bbba771958760286c5cd28c558071a3ff4eb231f";
const SUBREDDIT_FEED_HASH: &str = "97046e2a48050f10a507db354a8da60955ffccb586dcf63163bdfc6610d5cf7a";
const POPULAR_FEED_HASH: &str = "728c0f9a4d12c17b8cffe07669bb1a8770b0f2ec0c84e040485f8fad2d9c417f";
const POSTS_BY_IDS_HASH: &str = "0e471495bcba33554b6c540b3cf1cae23dd5432a8b741dddc7fd6717dc2520a7";
const DUPLICATES_HASH: &str = "bce3523d2f221bc90447c79b131eeff478eb3fa98d5cdd19a6ded37c2c046b87";
const USER_POSTS_HASH: &str = "78a213c02a340db4a707d4bcd375ce34f733b75893379603acb4ec20388fafe6";
const USER_COMMENTS_HASH: &str = "e1b37f521fb40af2120946b70e7fbf6a3d924db2abaf28ff2164d4cfacca28db";
const COMMENTS_BY_IDS_HASH: &str = "51ab9f2e0eb87b6dac9aac02012ba7046049e516ec55ec442abfed0f19c6f311";
const DYNAMIC_SEARCH_HASH: &str = "4acac653e5aac2ae2f08114d07ba7582e852464a57e324547c259ea3ef2ebd40";
const COMMENT_COUNT: u32 = 200;
const MAX_DEPTH: u32 = 10;
const PAGE_SIZE: usize = 25;
const MAX_CURSOR_LEN: usize = 8192;
const FEED_SORTS: [&str; 6] = ["hot", "new", "top", "rising", "controversial", "best"];
const USER_SORTS: [&str; 4] = ["new", "hot", "top", "controversial"];
const RANGES: [&str; 6] = ["hour", "day", "week", "month", "year", "all"];

/// A Redditor's profile. The anonymous `/user/{name}/about.json` endpoint
/// answers 403, so user pages read the same GraphQL surface the app uses.
/// `Ok(None)` means Reddit has no Redditor by that name.
pub async fn user(name: String) -> Result<Option<Value>, String> {
	let key = format!("gql:user:{name}");
	match user_fresh(name).await {
		Ok(Some(info)) => Ok(Some(info)),
		Ok(None) => Ok(None),
		Err(e) if error_is_upstream(&e) => crate::stale::load(&key, false).map_or_else(|| Err(e), |info| Ok(Some(info))),
		Err(e) => Err(e),
	}
}

#[cached(size = 200, time = 60, result = true)]
async fn user_fresh(name: String) -> Result<Option<Value>, String> {
	let key = format!("gql:user:{name}");
	let body = json_value!({
	 "operationName": "UserProfile",
	 "variables": { "name": name, "includePremiumAvatarTreatment": false },
	 "extensions": { "persistedQuery": { "version": 1, "sha256Hash": USER_PROFILE_HASH } }
	});
	let response = query(&body).await?;
	let info = &response["data"]["redditorInfoByName"];
	if info.is_null() {
		return Ok(None);
	}
	let info = info.clone();
	crate::stale::store(&key, false, &info);
	Ok(Some(info))
}

/// Subreddit metadata. `/r/{name}/about.json` still answers, but no longer
/// reports active users, so the sidebar's numbers come from the operation the
/// Android client uses. `Ok(None)` means the JSON endpoint should answer
/// instead (unknown, banned, quarantined or multi-subreddit names).
pub async fn subreddit(name: String) -> Result<Option<Value>, String> {
	let key = format!("gql:subreddit:{name}");
	match subreddit_fresh(name).await {
		Ok(Some(info)) => Ok(Some(info)),
		Ok(None) => Ok(None),
		Err(e) if error_is_upstream(&e) => crate::stale::load(&key, false).map_or_else(|| Err(e), |info| Ok(Some(info))),
		Err(e) => Err(e),
	}
}

#[cached(size = 200, time = 60, result = true)]
async fn subreddit_fresh(name: String) -> Result<Option<Value>, String> {
	let key = format!("gql:subreddit:{name}");
	let body = json_value!({
	 "operationName": "SubredditInfoByName",
	 "variables": {
		"subredditName": name,
		"includeRecapFields": false,
		"includeDevvitData": false
	 },
	 "extensions": { "persistedQuery": { "version": 1, "sha256Hash": SUBREDDIT_INFO_HASH } }
	});
	let response = query(&body).await?;
	let info = &response["data"]["subredditInfoByName"];
	// Banned and quarantined communities answer an UnavailableSubreddit object.
	if info.is_null() || info["__typename"] != "Subreddit" {
		return Ok(None);
	}
	let info = info.clone();
	crate::stale::store(&key, false, &info);
	Ok(Some(info))
}

/// Preserve the existing two-Listing response consumed by post::item. Fetch
/// metadata first, so missing/private/quarantined posts retain their API errors.
/// Falls back to Reddit's JSON comments API and then logged-out shreddit HTML;
/// when Reddit is blocked, the caller's stale cache can serve the last good copy.
///
/// Entries hold a whole thread payload (tens to hundreds of KB, much more for a
/// large thread), so the count is deliberately small: the cache exists to absorb
/// the burst of requests a page load generates, not to be a store.
pub async fn thread(path: String, quarantine: bool) -> Result<Value, String> {
	match thread_fresh(path.clone(), quarantine).await {
		Ok(value) => Ok(value),
		Err(msg) if error_is_upstream(&msg) => crate::stale::load(&path, quarantine).ok_or(msg),
		Err(msg) => Err(msg),
	}
}

#[cached(size = 20, time = 30, result = true)]
async fn thread_fresh(path: String, quarantine: bool) -> Result<Value, String> {
	let loads = crate::stale::load_count();
	let (id, path_comment) = parse_path(&path).ok_or("Invalid post path")?;
	// Callers that know the focused comment (the web routes, the REST API and the MCP
	// tool) pass it as `comment=`, so a title segment can never be mistaken for an id.
	let comment_id = focused_comment(&path).or(path_comment);
	let post = json_fresh(format!("/by_id/t3_{id}.json?raw_json=1"), quarantine).await?;
	let metadata = post["data"]["children"].as_array().and_then(|p| p.first()).ok_or("Post not found")?;
	let sort = param(&path, "sort")
		.filter(|s| !s.is_empty())
		.or_else(|| metadata["data"]["suggested_sort"].as_str().filter(|s| sort_type(s).is_some()).map(str::to_owned))
		.unwrap_or_else(|| "confidence".to_string());

	let comments = match gql_comments(&id, comment_id.as_deref(), &path, &sort).await {
		Ok(comments) => comments,
		Err(e) if !error_is_upstream(&e) => return Err(e),
		Err(gql_error) => fallback_comments(&path, metadata, &id, comment_id.as_deref(), &sort, quarantine, gql_error).await?,
	};
	let mut comments = comments;
	if comments["data"]["sort"].is_null() {
		comments["data"]["sort"] = if sort == "best" { "confidence".into() } else { sort.clone().into() };
	}
	let value = json_value!([post, comments]);
	if crate::stale::load_count() == loads {
		crate::stale::store(&path, quarantine, &value);
	}
	Ok(value)
}

async fn gql_comments(id: &str, comment_id: Option<&str>, path: &str, sort: &str) -> Result<Value, String> {
	let variables = variables(id, comment_id, path, sort)?;
	let body = json_value!({
	 "operationName": "PostComments", "variables": variables,
	 "extensions": { "persistedQuery": { "version": 1, "sha256Hash": POST_COMMENTS_HASH } }
	});
	let response = query(&body).await?;
	let mut comments = comment_listing(&response, id)?;
	if let Some(comment_id) = comment_id {
		let context = param(path, "context").and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
		if context > 0 && param(path, "cursor").is_none() {
			let children = comments["data"]["children"].as_array().ok_or("Invalid comments listing")?;
			let (mut depth, mut focused) = focused_branch(children, comment_id).ok_or("Comment not found")?;
			while depth > context {
				focused = focused["data"]["replies"]["data"]["children"][0].take();
				depth -= 1;
			}
			comments = listing(vec![focused]);
		}
	}
	comments["data"]["sort"] = if sort == "best" { "confidence".into() } else { sort.into() };
	Ok(comments)
}

async fn fallback_comments(path: &str, metadata: &Value, id: &str, comment_id: Option<&str>, sort: &str, quarantine: bool, gql_error: String) -> Result<Value, String> {
	let json_error = match json_fresh(path.to_string(), quarantine).await {
		Ok(value) if value.as_array().is_some_and(|value| value.len() >= 2 && value[1]["data"]["children"].is_array()) => return Ok(value[1].clone()),
		Ok(_) => "Failed to parse page JSON data: invalid thread response".to_string(),
		Err(e) => e,
	};
	if !error_is_upstream(&json_error) {
		return Err(json_error);
	}
	if crate::config::enable_scrape_fallback() {
		let subreddit = metadata["data"]["subreddit"].as_str().unwrap_or_default();
		let cursor = param(path, "cursor");
		let context = param(path, "context").and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
		let focus = if cursor.is_none() { comment_id } else { None };
		match crate::scraped::thread_comments(subreddit, id, focus, sort, context, cursor.as_deref()).await {
			Ok(mut comments) => {
				comments["data"]["sort"] = if sort == "best" { "confidence".into() } else { sort.into() };
				return Ok(comments);
			}
			Err(e) => log::warn!("Scraped comment fallback failed for {path}: {e} (GraphQL: {gql_error})"),
		}
	}
	Err(json_error)
}

fn sort_type(sort: &str) -> Option<&'static str> {
	Some(match sort {
		"confidence" | "best" => "CONFIDENCE",
		"top" => "TOP",
		"new" => "NEW",
		"controversial" => "CONTROVERSIAL",
		"old" => "OLD",
		"qa" => "QA",
		_ => return None,
	})
}

fn variables(id: &str, comment_id: Option<&str>, path: &str, sort: &str) -> Result<Value, String> {
	let sort = sort_type(sort).ok_or("Unsupported comment sort")?;
	let mut variables = json_value!({
	 "id": format!("t3_{id}"), "sortType": sort, "count": COMMENT_COUNT,
	 "maxDepth": MAX_DEPTH, "includeConsistencyToken": false, "includePremiumAvatarTreatment": false
	});
	if let Some(comment_id) = comment_id.filter(|_| param(path, "cursor").is_none()) {
		// A continuation cursor already identifies its parent. Combining it with
		// focusedCommentContext makes Reddit return DEPENDENCY_FAILURE.
		// With context=..., Reddit also includes ancestors of the focused comment.
		let context = param(path, "context").and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
		variables["focusedCommentContext"] = json_value!({
		 "commentId": format!("t1_{comment_id}"), "isFocusedThreadOnly": context == 0
		});
	}
	if let Some(cursor) = param(path, "cursor") {
		if cursor.len() > 8192 {
			return Err("Invalid comments cursor".into());
		}
		let cursor = URL_SAFE_NO_PAD
			.decode(cursor)
			.ok()
			.and_then(|c| String::from_utf8(c).ok())
			.ok_or("Invalid comments cursor")?;
		variables["after"] = cursor.into();
	}
	Ok(variables)
}

async fn query(body: &Value) -> Result<Value, String> {
	let mut last_error = String::from("Reddit GraphQL request failed");
	// gql-fed answers both hostnames identically; the Cloudflare one keeps
	// working when the primary host is unreachable.
	for _ in 0..2 {
		for host in GQL_HOSTS {
			match request(host, body).await {
				Ok(response) => {
					// Upstream sometimes times out individual fields while returning HTTP 200.
					if response["errors"].as_array().is_some_and(|errors| !errors.is_empty()) {
						last_error = format!("Reddit GraphQL API error: {}", response["errors"]);
					} else {
						return Ok(response);
					}
				}
				Err(e) => last_error = e,
			}
		}
	}
	Err(last_error)
}

/// Runs a persisted GraphQL query.
async fn query_op(operation: &str, hash: &str, variables: &Value) -> Result<Value, String> {
	let body = json_value!({
		"operationName": operation,
		"variables": variables,
		"extensions": { "persistedQuery": { "version": 1, "sha256Hash": hash } }
	});
	query(&body).await
}

async fn request(host: &str, body: &Value) -> Result<Value, String> {
	let mut builder = CLIENT.post(host).timeout(Duration::from_secs(20));
	// Reddit answers the GraphQL host with 403 over HTTP/2 in some environments.
	builder = builder.version(wreq::Version::HTTP_11);
	if let Some(operation) = body["operationName"].as_str() {
		builder = builder.header("X-APOLLO-OPERATION-NAME", operation);
	}
	if let Some(hash) = body["extensions"]["persistedQuery"]["sha256Hash"].as_str() {
		builder = builder.header("X-APOLLO-OPERATION-ID", hash);
	}
	builder = builder.header("Accept", "application/json");
	for (key, value) in &OAUTH_CLIENT.load_full().headers_map {
		if !key.eq_ignore_ascii_case("content-type") {
			builder = builder.header(key, value);
		}
	}
	let response = builder.json(body).send().await.map_err(|e| format!("Reddit request failed: {e}"))?;
	let status = response.status();
	if !status.is_success() {
		return Err(format!("Reddit request returned {status}"));
	}
	response.json().await.map_err(|_| "Reddit returned an invalid response".to_string())
}

fn comment_listing(response: &Value, post_id: &str) -> Result<Value, String> {
	let trees = response["data"]["postInfoById"]["commentForest"]["trees"]
		.as_array()
		.ok_or("Reddit returned no comment forest")?;
	let after = trees
		.iter()
		.find(|t| is_next_page(t))
		.and_then(|t| t["more"]["cursor"].as_str())
		.map(|cursor| URL_SAFE_NO_PAD.encode(cursor));
	let children = nest(trees.iter().filter(|t| !is_next_page(t)).filter_map(|t| item(t, post_id)).collect());
	let mut result = listing(children);
	result["data"]["after"] = after.into();
	Ok(result)
}

fn is_next_page(tree: &Value) -> bool {
	tree["depth"] == 0 && tree["parentId"].is_null() && !tree["more"].is_null()
}

/// Retain the ancestor chain of a focused comment without unrelated siblings.
fn focused_branch(comments: &[Value], id: &str) -> Option<(usize, Value)> {
	for comment in comments {
		if comment["data"]["id"] == id {
			return Some((0, comment.clone()));
		}
		if let Some(replies) = comment["data"]["replies"]["data"]["children"].as_array() {
			if let Some((depth, child)) = focused_branch(replies, id) {
				let mut parent = comment.clone();
				parent["data"]["replies"] = listing(vec![child]);
				return Some((depth + 1, parent));
			}
		}
	}
	None
}

fn listing(children: Vec<Value>) -> Value {
	json_value!({ "kind": "Listing", "data": { "children": children } })
}

fn parse_path(path: &str) -> Option<(String, Option<String>)> {
	let base = path.split('?').next()?.strip_suffix(".json")?;
	let tail = if let Some(tail) = base.strip_prefix("/comments/") {
		tail
	} else {
		// `/r/<sub>`, `/u/<name>` and `/user/<name>` all prefix the same
		// `comments/<id>` permalink shape; only the trailing id matters here.
		let mut segments = base.trim_start_matches('/').splitn(3, '/');
		let scope = segments.next()?;
		let owner = segments.next()?;
		if !matches!(scope, "r" | "u" | "user") || owner.is_empty() {
			return None;
		}
		segments.next()?.strip_prefix("comments/")?
	};
	let parts: Vec<_> = tail.trim_end_matches('/').split('/').collect();
	if parts.len() > 3 || !valid_id(parts[0]) {
		return None;
	}
	let comment = parts.get(2).copied().filter(|s| !s.is_empty());
	if comment.is_some_and(|s| !valid_id(s)) {
		return None;
	}
	Some((parts[0].into(), comment.map(str::to_owned)))
}

fn valid_id(id: &str) -> bool {
	!id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The focused comment arrives as `comment=<id>` from the web routes, the REST API
/// and the MCP tool. An unrecognisable value is ignored: focus is presentation, and
/// the post itself must still render.
fn focused_comment(path: &str) -> Option<String> {
	param(path, "comment")
		.map(|comment| comment.strip_prefix("t1_").unwrap_or(&comment).to_owned())
		.filter(|comment| valid_id(comment))
}

/// Only HTTP(S) and local links may appear in rendered comment attributes.
fn url_attr(value: Option<&str>) -> String {
	let value = value.unwrap_or_default().trim();
	if value.chars().any(char::is_control) {
		return String::new();
	}
	let local = value.starts_with('/') && !value.starts_with("//") && !value.contains('\\');
	let web = url::Url::parse(value).is_ok_and(|u| matches!(u.scheme(), "http" | "https"));
	if !local && !web {
		return String::new();
	}
	htmlescape::encode_minimal(&format_url(value))
}

/// Converts one entry of the comment forest to an item of the JSON API, with its depth.
fn item(tree: &Value, post_id: &str) -> Option<(u64, Value)> {
	let depth = tree["depth"].as_u64()?;
	let post_fullname = format!("t3_{post_id}");
	let parent = tree["parentId"].as_str().filter(|p| p.starts_with("t1_")).unwrap_or(&post_fullname).to_string();

	let more = &tree["more"];
	if !more.is_null() {
		let count = more["count"].as_i64().unwrap_or_default();
		let cursor = more["cursor"].as_str().map(|c| URL_SAFE_NO_PAD.encode(c)).unwrap_or_default();
		return Some((depth, json_value!({ "kind": "more", "data": { "id": cursor, "count": count, "parent_id": parent } })));
	}

	let node = &tree["node"];
	let fullname = node["id"].as_str().unwrap_or_default();
	if node["__typename"] != "DeletedComment" && !fullname.strip_prefix("t1_").is_some_and(valid_id) {
		return None;
	}
	let author = node["authorInfo"]["name"].as_str().unwrap_or("[unknown]");
	let content = &node["content"];

	// The JSON API's representation of deleted and removed comments, which post.rs looks for
	let (author, body, body_html) = if node["__typename"] == "DeletedComment" {
		("[deleted]", "[deleted]", "<p>[deleted]</p>".to_string())
	} else if node["isAdminTakedown"] == true {
		(author, "[ Removed by Reddit ]", String::new())
	} else if node["isRemoved"] == true {
		("[deleted]", "[removed]", String::new())
	} else {
		let richtext: Value = content["richtext"].as_str().and_then(|r| serde_json::from_str(r).ok()).unwrap_or_default();
		let html = if richtext["document"].is_array() {
			render(&richtext["document"], &content["richtextMedia"])
		} else {
			format!("<p>{}</p>", htmlescape::encode_minimal(content["markdown"].as_str().unwrap_or_default()))
		};
		(author, content["markdown"].as_str().unwrap_or_default(), html)
	};

	let flair = &node["authorFlair"];
	let flair_richtext: Value = flair["richtext"].as_str().and_then(|r| serde_json::from_str(r).ok()).unwrap_or_default();
	let flair_type = if flair_richtext.as_array().is_some_and(|r| !r.is_empty()) {
		"richtext"
	} else if flair["text"].as_str().is_some_and(|t| !t.is_empty()) {
		"text"
	} else {
		""
	};

	let awards: Vec<Value> = node["awardings"]
		.as_array()
		.into_iter()
		.flatten()
		.map(|a| json_value!({ "name": a["award"]["name"], "count": a["total"], "resized_icons": [{ "url": a["award"]["static_icon_16"]["url"] }] }))
		.collect();

	Some((
		depth,
		json_value!({
			"kind": "t1",
			"data": {
				"id": fullname.strip_prefix("t1_").unwrap_or(fullname),
				"name": fullname,
				"author": author,
				"body": body,
				"body_html": format!("<div class=\"md\">{body_html}</div>"),
				"created_utc": timestamp(&node["createdAt"]).unwrap_or_default(),
				"edited": timestamp(&node["editedAt"]).map_or(Value::Bool(false), Value::from),
				"score": node["score"].as_i64().unwrap_or_default(),
				"score_hidden": node["isScoreHidden"] == true,
				"stickied": node["isStickied"] == true,
				"distinguished": node["distinguishedAs"].as_str().map(str::to_lowercase),
				"author_flair_type": flair_type,
				"author_flair_richtext": flair_richtext,
				"author_flair_text": flair["text"],
				"author_flair_background_color": flair["template"]["backgroundColor"],
				"author_flair_text_color": flair["textColor"].as_str().map(str::to_lowercase),
				"all_awardings": awards,
				"parent_id": parent,
				"replies": "",
			}
		}),
	))
}

fn timestamp(value: &Value) -> Option<f64> {
	DateTime::parse_from_str(value.as_str()?, "%Y-%m-%dT%H:%M:%S%.f%z").ok().map(|t| t.timestamp() as f64)
}

/// Builds the reply tree from items in depth-first order. Goes by depth rather
/// than parent IDs, as deleted comments have no ID.
fn nest(items: Vec<(u64, Value)>) -> Vec<Value> {
	let mut top = Vec::new();
	let mut open: Vec<(u64, Value)> = Vec::new();
	for (depth, item) in items {
		while open.last().is_some_and(|(d, _)| *d >= depth) {
			close(&mut open, &mut top);
		}
		open.push((depth, item));
	}
	while !open.is_empty() {
		close(&mut open, &mut top);
	}
	top
}

/// Attaches the innermost open item to its parent, or to the top level.
fn close(open: &mut Vec<(u64, Value)>, top: &mut Vec<Value>) {
	let Some((_, item)) = open.pop() else { return };
	let Some((_, parent)) = open.last_mut() else {
		top.push(item);
		return;
	};
	let replies = &mut parent["data"]["replies"];
	if !replies.is_object() {
		*replies = listing(Vec::new());
	}
	if let Some(children) = replies["data"]["children"].as_array_mut() {
		children.push(item);
	}
}

/// Renders richtext (RTJSON) nodes as the HTML of the JSON API's `body_html`.
fn render(nodes: &Value, media: &Value) -> String {
	nodes.as_array().into_iter().flatten().map(|node| element(node, media)).collect()
}

fn element(node: &Value, media: &Value) -> String {
	let children = || render(&node["c"], media);
	match node["e"].as_str().unwrap_or_default() {
		// A paragraph of only images is a figure, like the JSON API's
		"par" if node["c"].as_array().is_some_and(|c| c.iter().all(|c| matches!(c["e"].as_str(), Some("img" | "gif")))) => children(),
		"par" => format!("<p>{}</p>", children()),
		"text" => formatted(node),
		"br" => "<br>".to_string(),
		"hr" => "<hr>".to_string(),
		"h" => {
			let level = node["l"].as_u64().unwrap_or(1).clamp(1, 6);
			format!("<h{level}>{}</h{level}>", children())
		}
		"blockquote" => format!("<blockquote>{}</blockquote>", children()),
		"list" => {
			let tag = if node["o"] == true { "ol" } else { "ul" };
			format!("<{tag}>{}</{tag}>", children())
		}
		"li" => format!("<li>{}</li>", children()),
		"code" => {
			let lines: Vec<&str> = node["c"].as_array().into_iter().flatten().map(|line| line["t"].as_str().unwrap_or_default()).collect();
			format!("<pre><code>{}</code></pre>", htmlescape::encode_minimal(&lines.join("\n")))
		}
		"spoilertext" => format!("<span class=\"md-spoiler-text\">{}</span>", children()),
		"link" => {
			let title = node["a"].as_str().map(|a| format!(" title=\"{}\"", htmlescape::encode_minimal(a))).unwrap_or_default();
			format!("<a href=\"{}\"{title}>{}</a>", url_attr(node["u"].as_str()), formatted(node))
		}
		kind @ ("r/" | "u/") => {
			let name = htmlescape::encode_minimal(node["t"].as_str().unwrap_or_default());
			let slash = if node["l"] == true { "/" } else { "" };
			format!("<a href=\"/{kind}{name}\">{slash}{kind}{name}</a>")
		}
		"img" | "gif" => {
			let Some(item) = media.as_array().and_then(|m| m.iter().find(|m| m["id"] == node["id"])) else {
				return String::new();
			};
			let src = url_attr(item["url"].as_str());
			format!("<figure><a href=\"{src}\"><img src=\"{src}\" loading=\"lazy\"></a></figure>")
		}
		"table" => table(node, media),
		// Unknown elements: keep their content
		_ if node["c"].is_array() => children(),
		_ => htmlescape::encode_minimal(node["t"].as_str().unwrap_or_default()),
	}
}

/// RTJSON format bits and their tags
const FORMATS: [(u64, &str); 6] = [(1, "strong"), (2, "em"), (8, "del"), (16, "sub"), (32, "sup"), (64, "code")];

/// Text with format ranges (`[bits, start, length]` in characters) as HTML.
fn formatted(node: &Value) -> String {
	let text: Vec<char> = node["t"].as_str().unwrap_or_default().chars().collect();
	let mut bits = vec![0u64; text.len()];
	for range in node["f"].as_array().into_iter().flatten() {
		let (Some(format), Some(start), Some(len)) = (range[0].as_u64(), range[1].as_u64(), range[2].as_u64()) else {
			continue;
		};
		for b in bits.iter_mut().skip(start as usize).take(len as usize) {
			*b |= format;
		}
	}

	let mut out = String::new();
	let mut start = 0;
	while start < text.len() {
		let end = (start..text.len()).find(|&i| bits[i] != bits[start]).unwrap_or(text.len());
		let tags: Vec<&str> = FORMATS.iter().filter(|(bit, _)| bits[start] & bit != 0).map(|(_, tag)| *tag).collect();
		tags.iter().for_each(|tag| out += &format!("<{tag}>"));
		out += &htmlescape::encode_minimal(&text[start..end].iter().collect::<String>());
		tags.iter().rev().for_each(|tag| out += &format!("</{tag}>"));
		start = end;
	}
	out
}

fn table(node: &Value, media: &Value) -> String {
	let align = |header: Option<&Value>| match header.and_then(|h| h["a"].as_str()) {
		Some("L") => " align=\"left\"",
		Some("C") => " align=\"center\"",
		Some("R") => " align=\"right\"",
		_ => "",
	};
	let headers = node["h"].as_array().map(Vec::as_slice).unwrap_or_default();

	let mut out = "<table><thead><tr>".to_string();
	for header in headers {
		out += &format!("<th{}>{}</th>", align(Some(header)), render(&header["c"], media));
	}
	out += "</tr></thead><tbody>";
	for row in node["c"].as_array().into_iter().flatten() {
		out += "<tr>";
		for (i, cell) in row.as_array().into_iter().flatten().enumerate() {
			out += &format!("<td{}>{}</td>", align(headers.get(i)), render(&cell["c"], media));
		}
		out += "</tr>";
	}
	out + "</tbody></table>"
}

static WIKI_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/r/([^/]+)/wiki/(.+)\.json$").unwrap());
static SUBREDDIT_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/r/([^/]+)/([A-Za-z0-9_]+)\.json$").unwrap());
static USER_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/user/([^/]+)/([A-Za-z0-9_]+)\.json$").unwrap());
static DUPLICATES_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:/r/[^/]+)?/duplicates/([A-Za-z0-9_]+)").unwrap());
static HEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<h([1-6])>(.*?)</h[1-6]>").unwrap());
static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]*>").unwrap());

fn is_name(name: &str) -> bool {
	!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_user_name(name: &str) -> bool {
	!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn choice(value: &str, allowed: &[&str], what: &str) -> Result<String, String> {
	let value = value.to_lowercase();
	if allowed.contains(&value.as_str()) {
		Ok(value)
	} else {
		Err(format!("Unsupported {what}: {value}"))
	}
}

fn range(path: &str) -> Result<Option<String>, String> {
	param(path, "t")
		.filter(|t| !t.is_empty())
		.map(|t| choice(&t, &RANGES, "time range").map(|t| t.to_uppercase()))
		.transpose()
}

fn after(path: &str) -> Result<String, String> {
	let after = param(path, "after").unwrap_or_default();
	if after.len() > MAX_CURSOR_LEN {
		return Err("Invalid cursor".to_string());
	}
	Ok(after)
}

fn listing_after(children: Vec<Value>, after: &str) -> Value {
	let mut result = listing(children);
	result["data"]["after"] = if after.is_empty() { Value::Null } else { after.into() };
	result
}

fn page_from_connection<'a>(connection: &'a Value, pick: impl Fn(&'a Value) -> &'a Value) -> (Vec<Value>, String) {
	let items = connection["edges"]
		.as_array()
		.into_iter()
		.flatten()
		.map(|edge| pick(&edge["node"]))
		.filter(|node| node["id"].as_str().is_some_and(|id| id.starts_with("t3_")))
		.map(convert)
		.collect();
	(items, next_cursor(connection))
}

/// Routes JSON API paths that GraphQL answers, returning the JSON API's shape.
/// `None` leaves paths GraphQL cannot serve, such as r/all's non-GraphQL sorts,
/// to the JSON path.
pub fn route_extra(path: String, quarantine: bool) -> Boxed<Option<Result<Value, String>>> {
	async move {
		let route = path.split('?').next().unwrap_or_default().to_string();
		if let Some(ids) = route.strip_prefix("/by_id/") {
			let ids: Vec<String> = ids.trim_end_matches(".json").split(',').map(str::to_string).collect();
			if ids.is_empty() || !ids.iter().all(|id| id.strip_prefix("t3_").is_some_and(valid_id)) {
				return Some(Err("Invalid post ID".to_string()));
			}
			return Some(by_id(ids).await.map(|posts| listing_after(posts, "")));
		}
		if route == "/search.json" {
			return Some(search(&path, None, search_pane(&path)).await);
		}
		if route == "/subreddits/search.json" {
			return Some(search(&path, None, "communities").await);
		}
		if route == "/users/search.json" {
			return Some(search(&path, None, "people").await);
		}
		if let Some(caps) = WIKI_PATH.captures(&route) {
			if !is_name(&caps[1]) {
				return Some(Err("Invalid subreddit name".to_string()));
			}
			return Some(wiki(&caps[1], &caps[2]).await);
		}
		if let Some(caps) = DUPLICATES_PATH.captures(&route) {
			if !valid_id(&caps[1]) {
				return Some(Err("Invalid post ID".to_string()));
			}
			return Some(duplicates(&caps[1], &param(&path, "sort").unwrap_or_default()).await);
		}
		if let Some(caps) = USER_PATH.captures(&route) {
			let name = &caps[1];
			if !is_user_name(name) {
				return Some(Err("Invalid user name".to_string()));
			}
			let result = match &caps[2] {
				"about" => user_about(name).await,
				"submitted" => match user_feed(&path, name, &USER_SORTS, "new") {
					Ok(feed) => user_posts(name, &feed).await,
					Err(e) => Err(e),
				},
				"comments" => match user_feed(&path, name, &USER_SORTS, "new") {
					Ok(feed) => user_comments(name, &feed).await,
					Err(e) => Err(e),
				},
				"overview" => user_overview(&path, name).await,
				_ => return None,
			};
			return Some(result);
		}

		let caps = SUBREDDIT_PATH.captures(&route)?;
		let raw = caps[1].replace("%2B", "+").replace("%2b", "+");
		let action = &caps[2];
		if action == "search" {
			return Some(search(&path, Some(&raw), search_pane(&path)).await);
		}
		if action == "about" {
			if raw.contains('+') || !is_name(&raw) {
				return Some(Err("Invalid subreddit name".to_string()));
			}
			return Some(subreddit_about(&raw).await);
		}
		if !FEED_SORTS.contains(&action.to_lowercase().as_str()) {
			return None;
		}
		if raw.eq_ignore_ascii_case("popular") {
			return Some(popular_feed(&path, action).await);
		}
		if raw.eq_ignore_ascii_case("all") {
			if matches!(action, "new" | "rising") {
				return Some(all_feed(&path, action).await);
			}
			return None;
		}
		let subs: Vec<String> = raw.split('+').filter(|s| !s.is_empty()).map(str::to_lowercase).collect();
		if subs.is_empty() || !subs.iter().all(|s| is_name(s)) {
			return Some(Err("Invalid subreddit name".to_string()));
		}
		let result = if subs.len() > 1 {
			combined_feed(&path, &subs, action).await
		} else {
			subreddit_feed(&path, &subs[0], action).await
		};
		Some(result.map_err(|e| match e.as_str() {
			"gated" | "quarantined" if quarantine => format!("r/{raw} is {e}, and Reddit no longer shows it to Redlib"),
			_ => e,
		}))
	}
	.boxed()
}

async fn by_id(ids: Vec<String>) -> Result<Vec<Value>, String> {
	if ids.is_empty() {
		return Ok(Vec::new());
	}
	let variables = json_value!({
		"ids": ids,
		"includePostContentPostHint": true,
		"includePostContentThumbnailEnabled": true
	});
	let response = query_op("PostsByIds", POSTS_BY_IDS_HASH, &variables).await?;
	Ok(
		response["data"]["postsInfoByIds"]
			.as_array()
			.into_iter()
			.flatten()
			.filter(|node| node["id"].is_string())
			.map(convert)
			.collect(),
	)
}

async fn duplicate_ids(id: &str) -> Result<Vec<String>, String> {
	let response = query_op("CreatorStats", DUPLICATES_HASH, &json_value!({ "postId": format!("t3_{id}") })).await?;
	let others = response["data"]["postInfoById"]["otherDiscussions"]["edges"].as_array().cloned().unwrap_or_default();
	Ok(others.iter().filter_map(|edge| edge["node"]["id"].as_str().map(str::to_string)).collect())
}

async fn duplicates(id: &str, sort: &str) -> Result<Value, String> {
	let mut ids = vec![format!("t3_{id}")];
	ids.extend(duplicate_ids(id).await?);
	let mut posts = by_id(ids).await?;
	if posts.first().is_none_or(|post| post["data"]["id"] != id) {
		return Err("Post not found".to_string());
	}
	let mut duplicates = posts.split_off(1);
	posts[0]["data"]["num_duplicates"] = duplicates.len().into();
	let key = if sort == "new" { "created_utc" } else { "num_comments" };
	duplicates.sort_by(|a, b| b["data"][key].as_f64().unwrap_or_default().total_cmp(&a["data"][key].as_f64().unwrap_or_default()));
	Ok(json_value!([listing_after(posts, ""), listing_after(duplicates, "")]))
}

struct UserFeed {
	sort: String,
	range: Option<String>,
	after: String,
}

fn user_feed(path: &str, _name: &str, sorts: &[&str], default_sort: &str) -> Result<UserFeed, String> {
	let sort = choice(&param(path, "sort").filter(|s| !s.is_empty()).unwrap_or_else(|| default_sort.to_string()), sorts, "sort")?;
	Ok(UserFeed {
		sort: sort.to_uppercase(),
		range: range(path)?,
		after: after(path)?,
	})
}

fn user_variables(feed: &UserFeed, after: &str) -> Value {
	let mut variables = json_value!({ "sort": feed.sort, "pageSize": PAGE_SIZE });
	if let Some(range) = &feed.range {
		variables["range"] = range.as_str().into();
	}
	if !after.is_empty() {
		variables["after"] = to_cursor(after).into();
	}
	variables
}

async fn user_posts_items(name: &str, feed: &UserFeed, after: &str) -> Result<(Vec<Value>, String), String> {
	let mut variables = user_variables(feed, after);
	variables["username"] = name.into();
	let response = query_op("UserSubmittedPosts", USER_POSTS_HASH, &variables).await?;
	let post_feed = &response["data"]["postFeed"];
	if post_feed.is_null() {
		return Err(format!("u/{name} doesn't exist"));
	}
	Ok(page_from_connection(&post_feed["posts"], |node| node))
}

async fn user_comments_items(name: &str, feed: &UserFeed, after: &str) -> Result<(Vec<Value>, String), String> {
	let mut variables = user_variables(feed, after);
	variables["name"] = name.into();
	let response = query_op("SubmittedComments", USER_COMMENTS_HASH, &variables).await?;
	let user = &response["data"]["redditorInfoByName"];
	if user.is_null() {
		return Err(format!("u/{name} doesn't exist"));
	}
	let comments = &user["comments"];
	let previews: Vec<&Value> = comments["edges"]
		.as_array()
		.into_iter()
		.flatten()
		.map(|edge| &edge["node"])
		.filter(|node| node["id"].is_string())
		.collect();
	let next = next_cursor(comments);
	if previews.is_empty() {
		return Ok((Vec::new(), next));
	}

	let ids: Vec<&Value> = previews.iter().map(|node| &node["id"]).collect();
	let response = query_op(
		"LiveCommentsByIds",
		COMMENTS_BY_IDS_HASH,
		&json_value!({ "ids": ids, "includePremiumAvatarTreatment": false }),
	)
	.await?;
	let full = response["data"]["commentsByIds"].as_array().cloned().unwrap_or_default();
	let comments = previews
		.iter()
		.filter_map(|preview| full.iter().find(|c| c["id"] == preview["id"]).map(|c| convert_comment(c, &preview["postInfo"]["title"])))
		.collect();
	Ok((comments, next))
}

async fn user_posts(name: &str, feed: &UserFeed) -> Result<Value, String> {
	let (posts, next) = user_posts_items(name, feed, &feed.after).await?;
	Ok(listing_after(posts, &next))
}

async fn user_comments(name: &str, feed: &UserFeed) -> Result<Value, String> {
	let (comments, next) = user_comments_items(name, feed, &feed.after).await?;
	Ok(listing_after(comments, &next))
}

fn user_cursors(after: &str) -> HashMap<String, String> {
	after
		.split(',')
		.filter_map(|c| c.split_once(':'))
		.map(|(key, after)| (key.to_string(), after.to_string()))
		.collect()
}

async fn user_overview(path: &str, name: &str) -> Result<Value, String> {
	let feed = user_feed(path, name, &USER_SORTS, "new")?;
	let cursors = user_cursors(&feed.after);
	let post_after = cursors.get("posts").cloned().unwrap_or_default();
	let comment_after = cursors.get("comments").cloned().unwrap_or_default();
	let (posts, comments) = futures_lite::future::zip(user_posts_items(name, &feed, &post_after), user_comments_items(name, &feed, &comment_after)).await;
	let (posts, _) = posts?;
	let (comments, _) = comments?;
	let (items, after) = merge_feeds(&feed.sort, vec![("posts".to_string(), posts), ("comments".to_string(), comments)], cursors);
	Ok(listing_after(items, &after))
}

fn rank(sort: &str, item: &Value, index: usize, size: usize) -> f64 {
	let data = &item["data"];
	let score = data["score"].as_f64().unwrap_or_default();
	let created = data["created_utc"].as_f64().unwrap_or_default();
	match sort {
		"NEW" => created,
		"TOP" => score,
		"HOT" => score.signum() * score.abs().max(1.0).log10() + (created - 1_134_028_003.0) / 45000.0,
		_ => 1.0 - index as f64 / size as f64,
	}
}

fn merge_feeds(sort: &str, feeds: Vec<(String, Vec<Value>)>, mut cursors: HashMap<String, String>) -> (Vec<Value>, String) {
	let keys: Vec<String> = feeds.iter().map(|(key, _)| key.clone()).collect();
	let mut feeds: Vec<(String, VecDeque<(usize, Value)>)> = feeds.into_iter().map(|(key, items)| (key, items.into_iter().enumerate().collect())).collect();
	let sizes: Vec<usize> = feeds.iter().map(|(_, items)| items.len()).collect();
	let mut items = Vec::new();
	while items.len() < PAGE_SIZE {
		let best = feeds
			.iter()
			.enumerate()
			.filter_map(|(i, (_, feed))| feed.front().map(|(index, item)| (i, rank(sort, item, *index, sizes[i]))))
			.max_by(|a, b| a.1.total_cmp(&b.1));
		let Some((i, _)) = best else { break };
		let (key, feed) = &mut feeds[i];
		if let Some((_, item)) = feed.pop_front() {
			cursors.insert(key.clone(), item["data"]["name"].as_str().unwrap_or_default().to_string());
			items.push(item);
		}
	}
	let after = if items.is_empty() {
		String::new()
	} else {
		keys
			.iter()
			.filter_map(|key| cursors.get(key).map(|after| format!("{key}:{after}")))
			.collect::<Vec<_>>()
			.join(",")
	};
	(items, after)
}

fn convert_comment(node: &Value, link_title: &Value) -> Value {
	let fullname = node["id"].as_str().unwrap_or_default();
	let content = &node["content"];
	let permalink = node["permalink"].as_str().unwrap_or_default();
	let mut segments = permalink.split('/').skip(1);
	let subreddit = match (segments.next(), segments.next()) {
		(Some("r"), Some(sub)) => sub.to_string(),
		(Some("user"), Some(name)) => format!("u_{name}"),
		_ => String::new(),
	};
	let author = &node["authorInfo"];
	json_value!({
		"kind": "t1",
		"data": {
			"id": fullname.strip_prefix("t1_").unwrap_or(fullname),
			"name": fullname,
			"author": author["name"].as_str().or(author["attributes"]["redditHandleInfo"]["username"].as_str()).unwrap_or("[deleted]"),
			"body": content["markdown"],
			"body_html": format!("<div class=\"md\">{}</div>", content_html(content)),
			"score": node["score"].as_i64().unwrap_or_default(),
			"created_utc": timestamp(&node["createdAt"]).unwrap_or_default(),
			"permalink": permalink,
			"link_title": link_title,
			"subreddit": subreddit,
			"distinguished": node["distinguishedAs"].as_str().map(str::to_lowercase),
			"stickied": node["isStickied"] == true,
		}
	})
}

async fn user_about(name: &str) -> Result<Value, String> {
	let info = match user(name.to_owned()).await? {
		Some(info) => info,
		None => return Err(format!("no Redditor named {name}")),
	};
	let profile = &info["profile"];
	let styles = &profile["styles"];
	let icon = styles["legacyIcon"]["url"]
		.as_str()
		.filter(|url| !url.is_empty())
		.or_else(|| styles["icon"].as_str())
		.unwrap_or_default();
	Ok(json_value!({
		"kind": "t2",
		"data": {
			"name": info["name"].as_str().unwrap_or(name),
			"created": timestamp(&profile["createdAt"]).unwrap_or_default(),
			"total_karma": info["karma"]["total"],
			"subreddit": {
				"title": profile["title"],
				"icon_img": icon,
				"banner_img": profile["styles"]["profileBanner"],
				"public_description": profile["publicDescriptionText"],
				"over_18": profile["isNsfw"] == true,
			}
		}
	}))
}

async fn subreddit_about(sub: &str) -> Result<Value, String> {
	let info = match subreddit(sub.to_owned()).await? {
		Some(info) => info,
		None => return Err(format!("r/{sub} is unavailable")),
	};
	let styles = &info["styles"];
	let count = |value: &Value| value.as_i64().or_else(|| value.as_f64().map(|n| n.round() as i64));
	let wiki_enabled = info["wiki"]["indexPage"]["status"].as_str().is_some_and(|status| status != "WIKI_DISABLED");
	Ok(json_value!({
		"kind": "t5",
		"data": {
			"display_name": info["name"],
			"title": info["title"],
			"public_description": info["publicDescriptionText"],
			"description_html": format!("<div class=\"md\">{}</div>", content_html(&info["description"])),
			"subscribers": count(&info["subscribersCount"]),
			"accounts_active": count(&info["communityStats"]["weeklyActiveUsersCount"]),
			"community_icon": styles["icon"],
			"icon_img": styles["legacyIcon"]["url"],
			"wiki_enabled": wiki_enabled,
			"over18": info["isNsfw"] == true,
		}
	}))
}

async fn subreddit_feed(path: &str, sub: &str, sort: &str) -> Result<Value, String> {
	let sort = choice(sort, &FEED_SORTS, "sort")?;
	let range = range(path)?;
	let after = after(path)?;
	let (posts, next) = subreddit_feed_page(sub, &sort.to_uppercase(), range.as_deref(), &after).await?;
	Ok(listing_after(posts, &next))
}

fn search_pane(path: &str) -> &'static str {
	match param(path, "type").as_deref() {
		Some("comment") => "comments",
		Some("media") => "media",
		_ => "posts",
	}
}

fn search_variables(path: &str, text: String, pane: &str) -> Value {
	let nsfw = param(path, "include_over_18").is_some();
	let mut filters = vec![("safe_search", if nsfw { "off" } else { "on" }.to_string())];
	let sort = param(path, "sort").filter(|s| !s.is_empty());
	if let Some(sort) = &sort {
		filters.push(("sort", sort.to_uppercase()));
	}
	if let Some(range) = param(path, "t").filter(|t| !t.is_empty() && !matches!(sort.as_deref(), Some("hot" | "new"))) {
		filters.push(("time_range", range));
	}
	if let Some(types) = param(path, "post_types").filter(|t| !t.is_empty() && t != "all") {
		filters.push(("post_types", types));
	}
	let options = [
		("page_type", "search_results".to_string()),
		("pane", pane.to_string()),
		("pref_allow_nsfw", if nsfw { "1" } else { "0" }.to_string()),
		("is_eligible_for_kwf", "0".to_string()),
		("after", param(path, "after").unwrap_or_default()),
		("treatment", "default".to_string()),
	];
	let inputs = |pairs: &[(&str, String)]| pairs.iter().map(|(key, value)| json_value!({ "key": key, "value": value })).collect::<Vec<_>>();
	let mut hasher = DefaultHasher::new();
	text.hash(&mut hasher);
	let hash = hasher.finish();
	let query_id = format!("00000000-0000-4000-8000-{:012x}", hash & 0xffff_ffff_ffff);
	json_value!({
		"query": text,
		"queryId": query_id,
		"filters": inputs(&filters),
		"options": inputs(&options),
		"includeSubredditUnit": true,
	})
}

async fn search(path: &str, sub: Option<&str>, pane: &str) -> Result<Value, String> {
	let mut text = param(path, "q").unwrap_or_default();
	if let Some(sub) = sub.filter(|_| param(path, "restrict_sr").is_some_and(|r| !r.is_empty())) {
		text = format!("{text} subreddit:{sub}");
	}
	let pane = if pane == "media" && param(path, "post_types").is_some_and(|t| !t.is_empty() && t != "all") {
		"posts"
	} else {
		pane
	};
	let variables = search_variables(path, text, pane);
	let response = query_op("DynamicSearch", DYNAMIC_SEARCH_HASH, &variables).await?;
	let mut listing = search_listing(&response).ok_or_else(|| format!("DynamicSearch returned no results: {}", response["errors"]))?;
	if let Some(children) = listing["data"]["children"].as_array_mut() {
		if param(path, "include_over_18").is_none() {
			children.retain(|child| child["data"]["over_18"] != true);
		}
		if let Some(limit) = param(path, "limit").and_then(|l| l.parse::<usize>().ok()) {
			children.truncate(limit);
		}
	}
	Ok(listing)
}

fn search_listing(response: &Value) -> Option<Value> {
	let main = response["data"]["search"]["dynamic"]["components"]["main"].as_object()?;
	let children: Vec<Value> = main["edges"]
		.as_array()
		.into_iter()
		.flatten()
		.flat_map(|edge| edge["node"]["children"].as_array().into_iter().flatten())
		.filter_map(search_result)
		.collect();
	let page = &main["pageInfo"];
	let after = if page["hasNextPage"] == true { page["endCursor"].clone() } else { Value::Null };
	Some(json_value!({ "kind": "Listing", "data": { "after": after, "children": children } }))
}

fn search_result(result: &Value) -> Option<Value> {
	match result["__typename"].as_str()? {
		"SearchPost" | "SearchMediaPost" => Some(convert(&result["post"])),
		"SearchComment" => search_comment(&result["comment"]),
		"SearchCommunity" => search_community(&result["community"]),
		"SearchAuthor" => search_user(&result["author"]),
		_ => None,
	}
}

fn search_comment(comment: &Value) -> Option<Value> {
	let post = &comment["postInfo"];
	let (_, mut item_result) = item(&json_value!({ "depth": 0, "parentId": post["id"], "node": comment }), "")?;
	let subreddit = post["subreddit"]["name"].as_str().unwrap_or_default();
	let post_id = post["id"].as_str()?.trim_start_matches("t3_");
	let id = item_result["data"]["id"].as_str()?.to_string();
	item_result["data"]["link_title"] = post["title"].clone();
	item_result["data"]["link_id"] = post["id"].clone();
	item_result["data"]["permalink"] = format!("/r/{subreddit}/comments/{post_id}/comment/{id}/").into();
	item_result["data"]["subreddit"] = subreddit.into();
	item_result["data"]["over_18"] = (post["isNsfw"] == true).into();
	Some(item_result)
}

fn search_community(sub: &Value) -> Option<Value> {
	let name = sub["name"].as_str()?;
	Some(json_value!({
		"kind": "t5",
		"data": {
			"display_name": name,
			"url": sub["path"],
			"community_icon": sub["styles"]["icon"],
			"icon_img": sub["styles"]["legacyIcon"]["url"],
			"public_description": sub["publicDescriptionText"],
			"subscribers": sub["subscribersCount"],
		}
	}))
}

fn search_user(author: &Value) -> Option<Value> {
	let profile = &author["profileInfo"];
	Some(json_value!({
		"kind": "t2",
		"data": {
			"name": author["name"].as_str()?,
			"created_utc": timestamp(&profile["createdAt"]),
			"total_karma": author["karma"]["total"],
			"icon_img": author["icon"]["url"],
			"subreddit": { "over_18": profile["isNsfw"] == true },
		}
	}))
}

/// A wiki page as the JSON API's, without `content_html` if it doesn't exist.
pub async fn wiki(sub: &str, page: &str) -> Result<Value, String> {
	let variables = json_value!({
		"subredditName": sub,
		"pageName": page,
		"includePage": true,
		"includePageContent": true,
		"includeMediaFragment": true,
		"includeIsRevisable": false,
		"includeRevisionsCount": false,
		"includePageTitle": false,
	});
	let response = query_op("SubredditWiki", SUBREDDIT_WIKI_HASH, &variables).await?;
	let info = &response["data"]["subredditInfoByName"];
	if info["__typename"] != "Subreddit" {
		return Err(format!("r/{sub} is unavailable"));
	}
	let page = &info["wiki"]["page"];
	if page["status"] != "VALID" {
		return Ok(json_value!({ "reason": page["status"] }));
	}
	let content = &page["content"];
	let richtext: Value = content["richtext"].as_str().and_then(|r| serde_json::from_str(r).ok()).unwrap_or_default();
	let html = format!("<div class=\"md wiki\">{}</div>", wiki_toc(&render(&richtext["document"], &content["richtextMedia"])));
	Ok(json_value!({ "kind": "wikipage", "data": { "content_html": html } }))
}

/// Gives the headings the ids Reddit's wiki gives them and puts its table of
/// contents in front, nested like Reddit nests it.
fn wiki_toc(html: &str) -> String {
	let mut seen: HashMap<String, usize> = HashMap::new();
	let mut lists: Vec<(usize, String)> = vec![(0, String::new())];
	let mut previous = 0;
	let body = HEADING.replace_all(html, |caps: &regex::Captures| {
		let text = htmlescape::decode_html(&TAG.replace_all(&caps[2], "")).unwrap_or_default();
		if text.is_empty() {
			return caps[0].to_string();
		}
		let mut id = "wiki_".to_string();
		for byte in text.replace(' ', "_").to_lowercase().bytes() {
			match byte {
				b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'.' | b'-' => id.push(byte as char),
				_ => id += &format!(".{byte:02X}"),
			}
		}
		let count = seen.entry(id.clone()).or_default();
		*count += 1;
		if *count > 1 {
			id += &count.to_string();
		}

		let level = caps[1].parse().unwrap_or(1);
		if previous != 0 && level > previous {
			lists.push((level, String::new()));
		} else {
			while lists.len() > 1 && lists.last().is_some_and(|(l, _)| *l > level) {
				close_toc_list(&mut lists);
			}
		}
		previous = level;
		if let Some((_, list)) = lists.last_mut() {
			*list += &format!("<li class=\"{id}\"><a href=\"#{id}\">{}</a></li>", htmlescape::encode_minimal(&text));
		}
		format!("<h{level} id=\"{id}\">{}</h{level}>", &caps[2])
	});
	if previous == 0 {
		return html.to_string();
	}
	while lists.len() > 1 {
		close_toc_list(&mut lists);
	}
	format!("<div class=\"toc\"><ul>{}</ul></div>{body}", lists[0].1)
}

fn close_toc_list(lists: &mut Vec<(usize, String)>) {
	if let Some((_, list)) = lists.pop() {
		if let Some((_, parent)) = lists.last_mut() {
			*parent += &format!("<li class=\"toc_child\"><ul>{list}</ul></li>");
		}
	}
}

fn is_fullname(cursor: &str) -> bool {
	cursor.starts_with("t3_") || cursor.starts_with("t1_")
}

fn to_cursor(after: &str) -> String {
	if is_fullname(after) {
		STANDARD.encode(after)
	} else {
		after.to_string()
	}
}

fn from_cursor(cursor: &str) -> String {
	STANDARD
		.decode(cursor)
		.ok()
		.and_then(|c| String::from_utf8(c).ok())
		.filter(|c| is_fullname(c))
		.unwrap_or_else(|| cursor.to_string())
}

fn next_cursor(connection: &Value) -> String {
	let has_next = connection["pageInfo"]["hasNextPage"] != false;
	connection["pageInfo"]["endCursor"].as_str().filter(|_| has_next).map(from_cursor).unwrap_or_default()
}

/// A comment's, post's or page's `content` as HTML: its richtext, else its
/// markdown as escaped plain text.
fn content_html(content: &Value) -> String {
	let richtext: Value = content["richtext"].as_str().and_then(|r| serde_json::from_str(r).ok()).unwrap_or_default();
	if richtext["document"].is_array() {
		return render(&richtext["document"], &content["richtextMedia"]);
	}
	match content["markdown"].as_str().filter(|m| !m.is_empty()) {
		Some(markdown) => format!("<p>{}</p>", htmlescape::encode_minimal(markdown)),
		None => String::new(),
	}
}

fn flair_parts(flair: &Value) -> (&'static str, Value) {
	let richtext: Value = flair["richtext"].as_str().and_then(|r| serde_json::from_str(r).ok()).unwrap_or_default();
	let kind = if richtext.as_array().is_some_and(|r| !r.is_empty()) {
		"richtext"
	} else if flair["text"].as_str().is_some_and(|t| !t.is_empty()) {
		"text"
	} else {
		""
	};
	(kind, richtext)
}

fn awards(awardings: &Value) -> Vec<Value> {
	awardings
		.as_array()
		.into_iter()
		.flatten()
		.map(|a| {
			let award = &a["award"];
			let icon = award["static_icon_16"]["url"].as_str().or(award["icon_16"]["url"].as_str());
			json_value!({ "name": award["name"], "count": a["total"], "resized_icons": [{ "url": icon }] })
		})
		.collect()
}

fn source(media: &Value) -> Value {
	json_value!({ "url": media["url"], "width": media["dimensions"]["width"], "height": media["dimensions"]["height"] })
}

/// Converts a GraphQL post to an item of the JSON API's listing shape.
fn convert(node: &Value) -> Value {
	let fullname = node["id"].as_str().unwrap_or_default();
	let content = &node["content"];
	let (selftext, selftext_html) = if content.is_object() {
		(content["markdown"].clone(), format!("<div class=\"md\">{}</div>", content_html(content)))
	} else {
		(Value::Null, String::new())
	};
	let author = &node["authorInfo"];
	let author_flair = &node["authorFlair"];
	let (author_flair_type, author_flair_richtext) = flair_parts(author_flair);
	let flair = &node["flair"];
	let (link_flair_type, link_flair_richtext) = flair_parts(flair);
	let domain = node["domain"].as_str().unwrap_or_default();
	let is_self = node["isSelfPost"] == true;

	let mut data = json_value!({
		"id": fullname.strip_prefix("t3_").unwrap_or(fullname),
		"name": fullname,
		"title": node["title"].as_str().or(node["postTitle"].as_str()),
		"subreddit": node["subreddit"]["name"],
		"author": author["name"].as_str().or(author["displayName"].as_str()).unwrap_or("[deleted]"),
		"author_flair_type": author_flair_type,
		"author_flair_richtext": author_flair_richtext,
		"author_flair_text": author_flair["text"],
		"author_flair_background_color": author_flair["template"]["backgroundColor"],
		"author_flair_text_color": author_flair["textColor"].as_str().map(str::to_lowercase),
		"link_flair_type": link_flair_type,
		"link_flair_richtext": link_flair_richtext,
		"link_flair_text": flair["text"],
		"link_flair_background_color": flair["template"]["backgroundColor"],
		"link_flair_text_color": flair["textColor"].as_str().map(str::to_lowercase),
		"distinguished": node["distinguishedAs"].as_str().map(str::to_lowercase),
		"removed_by_category": node["removedByCategory"].as_str().map(str::to_lowercase),
		"selftext": selftext,
		"selftext_html": selftext_html,
		"score": node["score"].as_i64().unwrap_or_default(),
		"hide_score": node["isScoreHidden"] == true,
		"upvote_ratio": node["upvoteRatio"],
		"created_utc": timestamp(&node["createdAt"]).unwrap_or_default(),
		"edited": timestamp(&node["editedAt"]).map_or(Value::Bool(false), Value::from),
		"num_comments": node["commentCount"].as_i64().unwrap_or_default(),
		"over_18": node["isNsfw"] == true,
		"spoiler": node["isSpoiler"] == true,
		"stickied": node["isStickied"] == true,
		"locked": node["isLocked"] == true,
		"archived": node["isArchived"] == true,
		"permalink": node["permalink"],
		"url": node["url"],
		"url_overridden_by_dest": if is_self { Value::Null } else { node["url"].clone() },
		"domain": domain,
		"is_self": is_self,
		"is_reddit_media_domain": domain == "i.redd.it" || domain == "v.redd.it",
		"post_hint": node["postHint"].as_str().map(|hint| hint.to_lowercase().replace('_', ":")),
		"thumbnail": node["thumbnail"]["url"].as_str().unwrap_or_default(),
		"thumbnail_width": node["thumbnail"]["dimensions"]["width"],
		"thumbnail_height": node["thumbnail"]["dimensions"]["height"],
		"all_awardings": awards(&node["awardings"]),
	});

	data["suggested_sort"] = node["suggestedCommentSort"].as_str().map(str::to_lowercase).into();

	let media = &node["media"];
	let still = &media["still"]["source"];
	if still.is_object() {
		let mut image = json_value!({ "source": source(still), "variants": {} });
		let mp4 = &media["animated"]["mp4_source"];
		if mp4.is_object() {
			image["variants"]["mp4"] = json_value!({ "source": source(mp4) });
		}
		data["preview"] = json_value!({ "images": [image] });
	}
	let streaming = &media["streaming"];
	if streaming.is_object() {
		let mp4 = media["packagedMedia"]["muxedMp4s"]["recommended"]["url"].as_str().or(media["download"]["url"].as_str());
		let hls = streaming["hlsUrl"].as_str().filter(|url| url.contains(".m3u8"));
		data["secure_media"] = json_value!({ "reddit_video": { "fallback_url": mp4, "hls_url": hls, "is_gif": streaming["isGif"] == true } });
	}

	if let Some(items) = node["gallery"]["items"].as_array() {
		let items: Vec<&Value> = items.iter().filter(|item| item["media"]["id"].is_string()).collect();
		data["is_gallery"] = true.into();
		data["gallery_data"] = json_value!({
			"items": items
				.iter()
				.map(|item| json_value!({ "media_id": item["media"]["id"], "caption": item["caption"], "outbound_url": item["outboundUrl"] }))
				.collect::<Vec<_>>()
		});
		data["media_metadata"] = items
			.iter()
			.filter_map(|item| {
				let media = &item["media"];
				let image = json_value!({ "u": media["url"], "gif": media["url"], "x": media["width"], "y": media["height"] });
				Some((media["id"].as_str()?.to_string(), json_value!({ "m": media["mimetype"], "s": image })))
			})
			.collect::<serde_json::Map<_, _>>()
			.into();
	}

	let poll = &node["poll"];
	if poll.is_object() {
		let options: Vec<Value> = poll["options"]
			.as_array()
			.into_iter()
			.flatten()
			.map(|option| json_value!({ "id": option["id"], "text": option["text"], "vote_count": option["voteCount"] }))
			.collect();
		data["poll_data"] = json_value!({
			"options": options,
			"total_vote_count": poll["totalVoteCount"],
			"voting_end_timestamp": timestamp(&poll["votingEndsAt"]).map(|t| t * 1000.0),
		});
	}

	let crosspost = &node["crosspostRoot"]["post"];
	if crosspost["id"].is_string() {
		data["crosspost_parent_list"] = json_value!([convert(crosspost)["data"]]);
	}

	json_value!({ "kind": "t3", "data": data })
}

async fn subreddit_feed_page(sub: &str, sort: &str, range: Option<&str>, after: &str) -> Result<(Vec<Value>, String), String> {
	let mut variables = json_value!({
		"subredditName": sub,
		"sort": sort,
		"pageSize": PAGE_SIZE,
		"includeSubredditInPosts": true,
	});
	if let Some(range) = range {
		variables["range"] = range.into();
	}
	if !after.is_empty() {
		variables["after"] = to_cursor(after).into();
	}
	let response = query_op("SubredditFeedElements", SUBREDDIT_FEED_HASH, &variables).await?;
	let feed = &response["data"]["postFeed"];
	if feed["__typename"] == "UnavailableSubreddit" {
		let reason = feed["forbiddenReason"].as_str().map(str::to_lowercase);
		return Err(match reason.as_deref() {
			Some(reason @ ("gated" | "quarantined" | "private" | "banned")) => reason.to_string(),
			_ => format!("r/{sub} is unavailable"),
		});
	}
	if feed["__typename"] != "Subreddit" {
		return Err(format!("r/{sub} doesn't exist"));
	}
	let elements = &feed["elements"];
	let posts = elements["edges"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|edge| {
			let node = &edge["node"];
			node["id"].as_str().filter(|id| id.starts_with("t3_")).map(|_| convert(node))
		})
		.collect();
	Ok((posts, next_cursor(elements)))
}

async fn popular_feed(path: &str, sort: &str) -> Result<Value, String> {
	let sort_upper = sort.to_uppercase();
	let range = param(path, "t").filter(|t| !t.is_empty()).map(|t| t.to_uppercase());
	let after = param(path, "after").unwrap_or_default();
	let mut variables = json_value!({ "sort": sort_upper, "pageSize": PAGE_SIZE });
	if let Some(range) = &range {
		variables["range"] = range.as_str().into();
	}
	if !after.is_empty() {
		variables["after"] = to_cursor(&after).into();
	}
	let response = query_op("PopularFeedElements", POPULAR_FEED_HASH, &variables).await?;
	let elements = &response["data"]["popular"]["elements"];
	let posts = elements["edges"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|edge| {
			let node = &edge["node"]["postInfo"];
			node["id"].as_str().filter(|id| id.starts_with("t3_")).map(|_| convert(node))
		})
		.collect();
	let after = next_cursor(elements);
	let mut result = listing(posts);
	result["data"]["after"] = if after.is_empty() { Value::Null } else { after.into() };
	result["data"]["geo_filter"] = "GLOBAL".into();
	Ok(result)
}

fn decode_combined_cursor(raw: &str) -> HashMap<String, String> {
	URL_SAFE_NO_PAD
		.decode(raw)
		.ok()
		.and_then(|bytes| String::from_utf8(bytes).ok())
		.map(|text| {
			text
				.split(',')
				.filter_map(|pair| pair.split_once(':').map(|(key, value)| (key.to_string(), value.to_string())))
				.collect()
		})
		.unwrap_or_default()
}

async fn combined_feed(path: &str, subs: &[String], sort: &str) -> Result<Value, String> {
	let sort_upper = sort.to_uppercase();
	let range = param(path, "t").filter(|t| !t.is_empty()).map(|t| t.to_uppercase());
	let cursors = decode_combined_cursor(&param(path, "after").unwrap_or_default());
	let mut feeds: Vec<(String, Vec<Value>, String)> = Vec::new();
	for sub in subs {
		let after = cursors.get(sub).cloned().unwrap_or_default();
		let (posts, next) = subreddit_feed_page(sub, &sort_upper, range.as_deref(), &after).await?;
		feeds.push((sub.clone(), posts, next));
	}

	let mut children: Vec<Value>;
	match sort_upper.as_str() {
		"NEW" => {
			children = feeds.iter().flat_map(|(_, posts, _)| posts.iter().cloned()).collect();
			children.sort_by(|a, b| {
				b["data"]["created_utc"]
					.as_f64()
					.unwrap_or_default()
					.total_cmp(&a["data"]["created_utc"].as_f64().unwrap_or_default())
			});
		}
		"TOP" => {
			children = feeds.iter().flat_map(|(_, posts, _)| posts.iter().cloned()).collect();
			children.sort_by(|a, b| b["data"]["score"].as_f64().unwrap_or_default().total_cmp(&a["data"]["score"].as_f64().unwrap_or_default()));
		}
		"HOT" => {
			children = feeds.iter().flat_map(|(_, posts, _)| posts.iter().cloned()).collect();
			children.sort_by(|a, b| rank("HOT", b, 0, 1).total_cmp(&rank("HOT", a, 0, 1)));
		}
		_ => {
			let max_len = feeds.iter().map(|(_, posts, _)| posts.len()).max().unwrap_or(0);
			children = Vec::new();
			for i in 0..max_len {
				for (_, posts, _) in &feeds {
					if let Some(post) = posts.get(i) {
						children.push(post.clone());
					}
				}
			}
		}
	}
	let mut seen = HashSet::new();
	children.retain(|post| post["data"]["name"].as_str().is_none_or(|name| seen.insert(name.to_string())));

	let cursor_pairs: Vec<String> = feeds
		.into_iter()
		.filter(|(_, _, next)| !next.is_empty())
		.map(|(sub, _, next)| format!("{sub}:{next}"))
		.collect();
	let after = if cursor_pairs.is_empty() {
		String::new()
	} else {
		URL_SAFE_NO_PAD.encode(cursor_pairs.join(","))
	};
	let mut result = listing(children);
	result["data"]["after"] = if after.is_empty() { Value::Null } else { after.into() };
	Ok(result)
}

async fn all_feed(path: &str, sort: &str) -> Result<Value, String> {
	let page = if sort.eq_ignore_ascii_case("new") { "new" } else { "rising" };
	let mut query = String::from("raw_json=1");
	if let Some(after) = param(path, "after").filter(|a| !a.is_empty()) {
		query.push('&');
		query.push_str(&url::form_urlencoded::Serializer::new(String::new()).append_pair("after", &after).finish());
	}
	crate::client::json_fresh(format!("/{page}.json?{query}"), false).await
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn post_paths_do_not_confuse_titles_or_queries_with_ids() {
		for path in [
			"/r/unixporn/comments/1xdp2ww/title/.json?sort=new",
			"/comments/1xdp2ww.json",
			"/r/comments/comments/1xdp2ww/.json",
		] {
			assert_eq!(parse_path(path), Some(("1xdp2ww".into(), None)));
		}
		assert_eq!(
			parse_path("/r/unixporn/comments/1xdp2ww/title/abc/.json?context=3"),
			Some(("1xdp2ww".into(), Some("abc".into())))
		);
		for path in [
			"/r/rust/hot.json",
			"/user/a/comments.json",
			"/r//comments/abc.json",
			"/comments/.json",
			"/comments/a/title/b/extra.json",
			"/comments/a%2fb.json",
			"/search/comments/abc.json",
			"/r/rust/abc.json",
		] {
			assert_eq!(parse_path(path), None, "{path}");
		}
	}

	/// User profile permalinks used to be rejected outright, so `/u/<name>/comments/<id>`
	/// and `/user/<name>/comments/<id>` rendered "Invalid post path".
	#[test]
	fn user_permalinks_resolve_to_the_post_id() {
		for path in ["/u/spez/comments/1xdp2ww.json", "/user/spez/comments/1xdp2ww/.json", "/u/spez/comments/1xdp2ww/title/.json"] {
			assert_eq!(parse_path(path), Some(("1xdp2ww".into(), None)), "{path}");
		}
		assert_eq!(parse_path("/user/spez/comments/1xdp2ww/title/abc.json"), Some(("1xdp2ww".into(), Some("abc".into()))));
		for path in ["/u/spez/comments/.json", "/user/spez/comments/ab-cd.json", "/u//comments/abc.json"] {
			assert_eq!(parse_path(path), None, "{path}");
		}
	}

	#[test]
	fn focused_comment_comes_from_the_query_parameter() {
		assert_eq!(focused_comment("/comments/abc.json?comment=t1_def"), Some("def".into()));
		assert_eq!(focused_comment("/comments/abc.json?comment=def"), Some("def".into()));
		assert_eq!(focused_comment("/comments/abc.json?comment=bad-id"), None);
		assert_eq!(focused_comment("/comments/abc.json?sort=top"), None);
	}

	#[test]
	fn sorts_focus_and_opaque_cursor_are_preserved() {
		let cursor = URL_SAFE_NO_PAD.encode("opaque:+/= cursor");
		let path = format!("/comments/abc/title/def.json?context=3&cursor={cursor}");
		for (sort, expected) in [
			("confidence", "CONFIDENCE"),
			("best", "CONFIDENCE"),
			("top", "TOP"),
			("new", "NEW"),
			("controversial", "CONTROVERSIAL"),
			("old", "OLD"),
			("qa", "QA"),
		] {
			let vars = variables("abc", Some("def"), &path, sort).unwrap();
			assert_eq!(vars["id"], "t3_abc");
			assert_eq!(vars["sortType"], expected);
			assert_eq!(vars["after"], "opaque:+/= cursor");
			assert!(vars["focusedCommentContext"].is_null());
		}
		assert_eq!(
			variables("abc", Some("def"), "?context=3", "top").unwrap()["focusedCommentContext"],
			json_value!({"commentId": "t1_def", "isFocusedThreadOnly": false})
		);
		assert_eq!(variables("abc", Some("def"), "?", "top").unwrap()["focusedCommentContext"]["isFocusedThreadOnly"], true);
		assert!(variables("abc", None, "?cursor=%FF", "top").is_err());
		assert!(variables("abc", None, "?", "invalid").is_err());
	}

	#[test]
	fn listing_distinguishes_empty_comments_from_upstream_failure() {
		assert!(comment_listing(&json_value!({"errors": [{"message":"blocked"}]}), "p").is_err());
		assert!(comment_listing(&json_value!({"data":{"postInfoById":null}}), "p").is_err());
		let listing = comment_listing(&json_value!({"data":{"postInfoById":{"commentForest":{"trees":[]}}}}), "p").unwrap();
		assert_eq!(listing["data"]["children"], json_value!([]));
		assert!(listing["data"]["after"].is_null());
	}

	#[test]
	fn pagination_is_separate_from_reply_placeholders() {
		let response = json_value!({"data":{"postInfoById":{"commentForest":{"trees":[
			{"depth":0,"node":{"id":"t1_a","__typename":"Comment"}},
			{"depth":1,"parentId":"t1_a","more":{"cursor":"nested","count":7}},
			{"depth":0,"more":{"cursor":"opaque:+/= cursor","count":30}}
		]}}}});
		let listing = comment_listing(&response, "p").unwrap();
		assert_eq!(listing["data"]["children"].as_array().unwrap().len(), 1);
		assert_eq!(listing["data"]["children"][0]["data"]["replies"]["data"]["children"][0]["data"]["parent_id"], "t1_a");
		assert_eq!(listing["data"]["children"][0]["data"]["replies"]["data"]["children"][0]["data"]["count"], 7);
		let cursor = listing["data"]["after"].as_str().unwrap();
		assert_eq!(variables("p", None, &format!("?cursor={cursor}"), "new").unwrap()["after"], "opaque:+/= cursor");
		assert_eq!(
			listing["data"]["children"][0]["data"]["replies"]["data"]["children"][0]["data"]["id"],
			URL_SAFE_NO_PAD.encode("nested")
		);
	}

	#[test]
	fn focused_context_retains_ancestors_and_replies_without_siblings() {
		let response = json_value!({"data":{"postInfoById":{"commentForest":{"trees":[
			{"depth":0,"node":{"id":"t1_a","__typename":"Comment"}},
			{"depth":1,"parentId":"t1_a","node":{"id":"t1_b","__typename":"Comment"}},
			{"depth":2,"parentId":"t1_b","node":{"id":"t1_c","__typename":"Comment"}},
			{"depth":1,"parentId":"t1_a","node":{"id":"t1_sibling","__typename":"Comment"}},
			{"depth":0,"node":{"id":"t1_other","__typename":"Comment"}}
		]}}}});
		let listing = comment_listing(&response, "p").unwrap();
		let children = listing["data"]["children"].as_array().unwrap();
		let (depth, branch) = focused_branch(children, "b").unwrap();
		assert_eq!(depth, 1);
		assert_eq!(branch["data"]["id"], "a");
		let replies = branch["data"]["replies"]["data"]["children"].as_array().unwrap();
		assert_eq!(replies.len(), 1);
		assert_eq!(replies[0]["data"]["id"], "b");
		assert_eq!(replies[0]["data"]["replies"]["data"]["children"][0]["data"]["id"], "c");
		assert!(focused_branch(children, "missing").is_none());
	}

	#[test]
	fn comments_keep_metadata_and_plain_text_fallback_is_escaped() {
		let tree = json_value!({"depth":0,"node":{
			"id":"t1_a","__typename":"Comment","authorInfo":{"name":"alice"},
			"content":{"markdown":"<script>x</script> & text"},
			"createdAt":"2026-10-20T17:00:53.706000+0000", "editedAt":"2026-10-20T17:01:53.000000+0000",
			"score":18,"isStickied":true,"isScoreHidden":true,"distinguishedAs":"MODERATOR",
			"authorFlair":{"text":"flair","textColor":"DARK","template":{"backgroundColor":"#fff"}}
		}});
		let (_, comment) = item(&tree, "p").unwrap();
		let data = &comment["data"];
		assert_eq!(data["id"], "a");
		assert_eq!(data["parent_id"], "t3_p");
		assert_eq!(data["body_html"], "<div class=\"md\"><p>&lt;script&gt;x&lt;/script&gt; &amp; text</p></div>");
		assert_eq!(data["created_utc"], 1792515653.0);
		assert_eq!(data["edited"], 1792515713.0);
		assert_eq!(data["score"], 18);
		assert_eq!(data["distinguished"], "moderator");
		assert_eq!(data["stickied"], true);
		assert_eq!(data["score_hidden"], true);
		assert_eq!(data["author_flair_text"], "flair");
		let mut removed = tree;
		removed["node"]["isRemoved"] = true.into();
		assert_eq!(item(&removed, "p").unwrap().1["data"]["body"], "[removed]");
	}

	#[test]
	fn unsafe_urls_never_reach_html_attributes() {
		for url in [
			"javascript:alert(1)",
			"JaVaScRiPt:alert(1)",
			"java\nscript:alert(1)",
			"data:text/html,<script>x</script>",
			"//evil.test/x",
			"/\\evil.test",
			"vbscript:msgbox(1)",
		] {
			assert!(url_attr(Some(url)).is_empty(), "{url}");
		}
		assert_eq!(url_attr(Some("/r/rust?a=1&b=2")), "/r/rust?a=1&amp;b=2");
	}

	#[test]
	fn test_render() {
		let doc = json_value!([
			{ "e": "par", "c": [
				{ "e": "text", "t": "a <b> ünï bold", "f": [[1, 10, 4], [3, 12, 2]] },
				{ "e": "link", "t": "x", "u": "javascript:alert(1)", "a": "t\"" },
				{ "e": "r/", "t": "rust", "l": true },
				{ "e": "spoilertext", "c": [{ "e": "text", "t": "s" }] },
			]},
			{ "e": "par", "c": [{ "e": "gif", "id": "giphy|g" }, { "e": "img", "id": "missing" }] },
			{ "e": "code", "c": [{ "e": "raw", "t": "<x>" }, { "e": "raw", "t": "y" }] },
			{ "e": "list", "o": true, "c": [{ "e": "li", "c": [{ "e": "par", "c": [{ "e": "text", "t": "i" }] }] }] },
			{ "e": "table", "h": [{ "a": "R", "c": [{ "e": "text", "t": "H" }] }, { "c": [] }], "c": [[{ "c": [{ "e": "text", "t": "1" }] }, { "c": [] }]] },
			{ "e": "future", "c": [{ "e": "text", "t": "kept" }] },
		]);
		let media = json_value!([{ "id": "giphy|g", "url": "https://external-preview.redd.it/g.gif?s=1&a=2" }]);
		assert_eq!(
			render(&doc, &media),
			concat!(
				r#"<p>a &lt;b&gt; ünï <strong>bo</strong><strong><em>ld</em></strong><a href="" title="t&quot;">x</a><a href="/r/rust">/r/rust</a><span class="md-spoiler-text">s</span></p>"#,
				r#"<figure><a href="/preview/external-pre/g.gif?s=1&amp;a=2"><img src="/preview/external-pre/g.gif?s=1&amp;a=2" loading="lazy"></a></figure>"#,
				"<pre><code>&lt;x&gt;\ny</code></pre>",
				"<ol><li><p>i</p></li></ol>",
				r#"<table><thead><tr><th align="right">H</th><th></th></tr></thead><tbody><tr><td align="right">1</td><td></td></tr></tbody></table>"#,
				"kept",
			)
		);
	}

	#[test]
	fn test_tree() {
		let comment = |id: &str, depth: u64, parent: Option<&str>| json_value!({ "depth": depth, "parentId": parent, "node": { "__typename": "Comment", "id": id, "authorInfo": { "name": "a" } } });
		let trees = [
			comment("t1_a", 0, None),
			// Deleted comments have no ID; their replies nest by depth
			json_value!({ "depth": 1, "parentId": "t1_a", "node": { "__typename": "DeletedComment" } }),
			comment("t1_c", 2, Some("t1_x")),
			json_value!({ "depth": 1, "parentId": "t1_a", "more": { "count": 5, "cursor": "c1" } }),
			comment("t1_d", 0, None),
			json_value!({ "depth": 0, "parentId": null, "more": { "count": 90, "cursor": "c2" } }),
		];
		let comments = nest(trees.iter().filter_map(|t| item(t, "p")).collect());
		assert_eq!(comments.len(), 3);

		let a = &comments[0]["data"];
		assert_eq!(a["parent_id"], "t3_p");
		let replies = a["replies"]["data"]["children"].as_array().unwrap();
		assert_eq!(replies.len(), 2);
		assert_eq!(replies[0]["data"]["author"], "[deleted]");
		assert_eq!(replies[0]["data"]["replies"]["data"]["children"][0]["data"]["id"], "c");
		assert_eq!(replies[1]["kind"], "more");
		assert_eq!(replies[1]["data"]["parent_id"], "t1_a");
		assert_eq!(replies[1]["data"]["count"], 5);

		assert_eq!(comments[1]["data"]["replies"], "");
		assert_eq!(comments[2]["kind"], "more");
	}

	#[test]
	fn test_route_helpers_and_validation() {
		assert_eq!(choice("Top", &FEED_SORTS, "sort"), Ok("top".to_string()));
		assert!(choice("bad\"", &FEED_SORTS, "sort").is_err());
		assert_eq!(range("?t=week"), Ok(Some("WEEK".to_string())));
		assert_eq!(range("?t="), Ok(None));
		assert!(range("?t=decade").is_err());
		assert!(after(&format!("?after={}", "a".repeat(MAX_CURSOR_LEN + 1))).is_err());
		assert!(is_user_name("some-user"));
		assert!(!is_user_name("some.user"));
		assert_eq!(search_pane("/search?q=rust&type=comment"), "comments");
		assert_eq!(search_pane("/search?q=rust&type=media"), "media");
		assert_eq!(search_pane("/search?q=rust"), "posts");

		let route = |path: &str| futures_lite::future::block_on(route_extra(path.to_string(), false));
		assert!(matches!(route("/by_id/t3_../x.json"), Some(Err(_))));
		assert!(matches!(route("/r/a..b/hot.json"), Some(Err(_))));
		assert!(matches!(route("/user/../submitted.json"), Some(Err(_))));
		assert!(route("/r/all/hot.json").is_none());
		assert!(route("/unknown.json").is_none());
	}

	#[test]
	fn test_search_variables_shape() {
		let vars = search_variables("/search?q=rust&type=comment&sort=top&t=week&include_over_18=on", "rust".into(), "comments");
		assert_eq!(vars["query"], "rust");
		assert_eq!(vars["filters"].as_array().unwrap().len(), 3);
		assert_eq!(vars["filters"][0]["key"], "safe_search");
		assert_eq!(vars["filters"][0]["value"], "off");
		assert_eq!(vars["filters"][1]["value"], "TOP");
		assert_eq!(vars["filters"][2]["value"], "week");
		assert!(vars["options"].as_array().unwrap().iter().any(|o| o["key"] == "pane" && o["value"] == "comments"));
	}

	#[test]
	fn test_convert_comment_and_merge_order() {
		let comment = json_value!({
			"id": "t1_abc",
			"content": { "markdown": "hello" },
			"authorInfo": { "name": "alice" },
			"score": 12,
			"createdAt": "2026-12-17T00:00:00.000000+0000",
			"permalink": "/r/rust/comments/xyz/title/abc/",
			"distinguishedAs": "MODERATOR",
			"isStickied": true
		});
		let converted = convert_comment(&comment, &json_value!("Title"));
		assert_eq!(converted["kind"], "t1");
		assert_eq!(converted["data"]["id"], "abc");
		assert_eq!(converted["data"]["subreddit"], "rust");
		assert_eq!(converted["data"]["distinguished"], "moderator");
		assert!(converted["data"]["stickied"] == true);
		assert!(converted["data"]["body_html"].as_str().unwrap().contains("hello"));

		let item = |name: &str, created: f64| json_value!({ "data": { "name": name, "created_utc": created, "score": 1 } });
		let feeds = vec![("posts".to_string(), vec![item("t3_old", 100.0)]), ("comments".to_string(), vec![item("t1_new", 200.0)])];
		let (items, cursor) = merge_feeds("NEW", feeds, HashMap::new());
		assert_eq!(items[0]["data"]["name"], "t1_new");
		assert_eq!(items[1]["data"]["name"], "t3_old");
		assert_eq!(cursor, "posts:t3_old,comments:t1_new");
	}
}
