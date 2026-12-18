//! Pages scraped from the HTML reddit.com serves logged-out visitors.
//!
//! Comment trees: Reddit's API can block or retire the comments endpoints, but
//! its web frontend ("shreddit") serves HTML fragments of comment trees. This
//! module crawls those fragments and converts them into the API's `Listing`
//! JSON, so comment parsing and rendering stay unchanged.
//!
//! Combined and r/all feeds: when the GraphQL feed and JSON API both fail, the
//! old listing page still gives the post IDs in page order and the next cursor;
//! the posts themselves are loaded through `/by_id`.
//!
//! Adapted from Nachtalb's redlib scraped backend (AGPL-3.0-only).

use crate::client::{json_backends, ALTERNATIVE_REDDIT_URL_BASE, DESKTOP_CLIENT};
use crate::utils::rewrite_urls;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chrono::DateTime;
use log::{trace, warn};
use scraper::{ElementRef, Html, Selector};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use wreq::cookie::Jar;
use wreq::header as wreq_header;

const MORE_COMMENTS_PATH_PREFIX: &str = "/svc/shreddit/more-comments/";
const SHREDDIT_PATH_PREFIX: &str = "/svc/shreddit/";
// Asks for the bare fragment instead of a full page shell, roughly halving the response.
const SHREDDIT_PARTIAL_ACCEPT: &str = "text/vnd.reddit.partial+html, text/html;q=0.9";
// Reddit answers rate-limited shreddit requests with this reCAPTCHA page and a 200 status.
const SHREDDIT_CHALLENGE_TITLE: &str = "<title>Reddit - Prove your humanity</title>";
const MAX_MORE_TARGETS: usize = 16;
const MAX_MORE_QUERY_LEN: usize = 1024;
const MAX_MORE_CURSOR_LEN: usize = 4096;
const MAX_CURSOR_LEN: usize = 8192;

// Logged-out reddit.com session shared by shreddit requests. Reddit challenges
// cookieless clients after about ten requests, but gives each session a budget
// of a couple hundred requests. It is kept apart from the OAuth API requests on purpose.
static SHREDDIT_SESSION: LazyLock<Arc<Jar>> = LazyLock::new(Arc::default);
// Leaves room for the requests already in flight when the session is rotated.
const SHREDDIT_RATELIMIT_ROTATE_BELOW: f32 = 20.0;

static COMMENT: LazyLock<Selector> = LazyLock::new(|| Selector::parse("shreddit-comment").unwrap());
static COMMENT_BODY: LazyLock<Selector> = LazyLock::new(|| Selector::parse(r#"[slot="comment"]"#).unwrap());
static COMMENT_META: LazyLock<Selector> = LazyLock::new(|| Selector::parse(r#"[slot="commentMeta"]"#).unwrap());
static SPAN: LazyLock<Selector> = LazyLock::new(|| Selector::parse("span").unwrap());
static TIMEAGO: LazyLock<Selector> = LazyLock::new(|| Selector::parse("faceplate-timeago[ts]").unwrap());
static MORE_COMMENTS: LazyLock<Selector> = LazyLock::new(|| Selector::parse("faceplate-partial[src]").unwrap());
static CURSOR: LazyLock<Selector> = LazyLock::new(|| Selector::parse(r#"input[name="cursor"]"#).unwrap());
static COUNT: LazyLock<Selector> = LazyLock::new(|| Selector::parse("faceplate-number[number]").unwrap());
static FEED: LazyLock<Selector> = LazyLock::new(|| Selector::parse("#siteTable").unwrap());
static FEED_POST: LazyLock<Selector> = LazyLock::new(|| Selector::parse(r#"#siteTable .thing[data-fullname^="t3_"]"#).unwrap());
static FEED_NEXT: LazyLock<Selector> = LazyLock::new(|| Selector::parse(".next-button a[href]").unwrap());

fn is_name(name: &str) -> bool {
	!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn valid_id(id: &str) -> bool {
	!id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn listing_value(children: Vec<Value>) -> Value {
	json!({ "kind": "Listing", "data": { "children": children } })
}

fn listing_after(children: Vec<Value>, after: Option<String>) -> Value {
	let mut result = listing_value(children);
	result["data"]["after"] = after.map_or(Value::Null, Value::from);
	result
}

/// The combined feed's old listing page for an API `path`, or `None` for other
/// listings: Reddit serves single subreddits as shreddit pages without posts.
pub fn listing_page(path: &str) -> Option<String> {
	let (route, query) = path.split_once('?').unwrap_or((path, ""));
	let route = route.trim_end_matches(".json");
	let segments: Vec<&str> = route.split('/').filter(|s| !s.is_empty()).collect();
	let ["r", subs, sort] = segments.as_slice() else {
		return None;
	};
	if !matches!(*sort, "hot" | "new" | "rising" | "top" | "controversial") {
		return None;
	}
	// The page only exists with a literal `+`
	let subs = subs.replace("%2B", "+").replace("%2b", "+");
	let is_all = subs.eq_ignore_ascii_case("all");
	let is_combined = subs.contains('+') && !subs.split('+').any(str::is_empty) && subs.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+'));
	if !is_all && !is_combined {
		return None;
	}
	let query = url::form_urlencoded::Serializer::new(String::new())
		.extend_pairs(url::form_urlencoded::parse(query.as_bytes()).filter(|(key, value)| ["after", "limit", "t"].contains(&&**key) && !value.is_empty()))
		.finish();
	// Only the bare path is the old page for hot; `/hot/` is a shreddit page
	let sort = if *sort == "hot" { String::new() } else { format!("{sort}/") };
	let page = format!("/r/{subs}/{sort}");
	if query.is_empty() {
		Some(page)
	} else {
		Some(format!("{page}?{query}"))
	}
}

/// The listing for a combined/r/all API `path`: the old listing page gives the
/// post IDs and next cursor, `/by_id` the posts themselves.
pub async fn listing(path: &str, quarantine: bool) -> Result<Option<Value>, String> {
	let Some(page) = listing_page(path) else {
		return Ok(None);
	};
	let html = feed_page(&page).await?;
	let (ids, after) = parse_feed_page(&html).ok_or_else(|| format!("Reddit didn't send the listing page | {page}"))?;
	if ids.is_empty() {
		return Ok(Some(listing_after(Vec::new(), after)));
	}
	let mut posts = json_backends(format!("/by_id/{}.json?raw_json=1", ids.join(",")), quarantine).await?;
	if let Some(children) = posts["data"]["children"].as_array_mut() {
		children.sort_by_key(|post| {
			let id = post["data"]["id"].as_str().unwrap_or_default();
			ids.iter().position(|fullname| fullname.strip_prefix("t3_") == Some(id)).unwrap_or(usize::MAX)
		});
	}
	posts["data"]["after"] = after.map_or(Value::Null, Value::from);
	Ok(Some(posts))
}

/// Fetches a listing page as a visitor who confirmed their age, which Reddit
/// asks logged-out ones for when a subreddit of the feed is NSFW.
async fn feed_page(page: &str) -> Result<String, String> {
	let mut url = format!("{ALTERNATIVE_REDDIT_URL_BASE}{page}");
	// Reddit redirects once, to its own spelling and order of the names
	for _ in 0..2 {
		let response = DESKTOP_CLIENT
			.get(&url)
			.header(wreq_header::ACCEPT, "text/html")
			.header(wreq_header::COOKIE, "over18=1")
			.send()
			.await
			.map_err(|e| format!("Couldn't send request to Reddit: {e} | {page}"))?;
		let status = response.status();
		if status.is_redirection() {
			let location = response.headers().get(wreq_header::LOCATION).and_then(|location| location.to_str().ok());
			let next = location.and_then(|location| {
				if location.starts_with(&format!("{ALTERNATIVE_REDDIT_URL_BASE}/r/")) {
					Some(location.to_string())
				} else if location.starts_with("/r/") {
					Some(format!("{ALTERNATIVE_REDDIT_URL_BASE}{location}"))
				} else {
					None
				}
			});
			match next {
				Some(next) => url = next,
				None => return Err(format!("Reddit redirected the listing page to {location:?} | {page}")),
			}
			continue;
		}
		return match status.as_u16() {
			200 => response.text().await.map_err(|e| format!("Failed receiving body from Reddit: {e} | {page}")),
			403 => Err(format!("Reddit returned 403 Forbidden due to a network policy | {page}")),
			429 => Err(format!("Reddit is rate limiting listing pages (429 Too Many Requests). Try again in a minute. | {page}")),
			code if (500..=599).contains(&code) => Err(format!("Reddit returned {status} | {page}")),
			_ => Err(format!("Reddit returned {status} | {page}")),
		};
	}
	Err(format!("Reddit keeps redirecting the listing page | {page}"))
}

/// The post IDs (`t3_…`) of a listing page in its order and the cursor of the
/// next page, `None` when the page isn't a listing (a challenge, a login wall).
fn parse_feed_page(html: &str) -> Option<(Vec<String>, Option<String>)> {
	let document = Html::parse_document(html);
	document.select(&FEED).next()?;
	let ids = document
		.select(&FEED_POST)
		.filter(|post| post.value().attr("data-promoted") != Some("true"))
		.filter_map(|post| post.value().attr("data-fullname"))
		.filter(|fullname| fullname.strip_prefix("t3_").is_some_and(valid_id))
		.map(str::to_string)
		.collect();
	let after = document.select(&FEED_NEXT).next().and_then(|next| {
		let href = next.value().attr("href")?;
		let (_, query) = href.split_once('?')?;
		url::form_urlencoded::parse(query.as_bytes())
			.find(|(key, _)| key == "after")
			.map(|(_, value)| value.into_owned())
			.filter(|value| !value.is_empty() && value.len() <= MAX_CURSOR_LEN)
	});
	Some((ids, after))
}

/// A "more comments" placeholder to load when its continuation link is followed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct MoreTarget {
	query: String,
	cursor: String,
}

impl From<&MoreComments> for MoreTarget {
	fn from(more: &MoreComments) -> Self {
		Self {
			query: more.query.clone(),
			cursor: more.cursor.clone(),
		}
	}
}

fn invalid_cursor() -> String {
	"Invalid comments cursor".to_string()
}

fn encode_targets(targets: &[MoreTarget]) -> Option<String> {
	if targets.is_empty() {
		return None;
	}
	let mut count = targets.len().min(MAX_MORE_TARGETS);
	while count > 0 {
		let value: Value = targets[..count]
			.iter()
			.map(|target| json!({ "query": target.query, "cursor": target.cursor }))
			.collect::<Vec<_>>()
			.into();
		let Ok(encoded) = serde_json::to_vec(&value).map(|bytes| URL_SAFE_NO_PAD.encode(bytes)) else {
			return None;
		};
		if encoded.len() <= MAX_CURSOR_LEN {
			return Some(encoded);
		}
		count -= 1;
	}
	None
}

fn encode_queue(targets: &[MoreTarget]) -> Value {
	encode_targets(targets).map_or(Value::Null, Value::from)
}

fn decode_targets(cursor: &str) -> Result<Vec<MoreTarget>, String> {
	if cursor.is_empty() || cursor.len() > MAX_CURSOR_LEN {
		return Err(invalid_cursor());
	}
	let bytes = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| invalid_cursor())?;
	let value: Value = serde_json::from_slice(&bytes).map_err(|_| invalid_cursor())?;
	let items = value.as_array().ok_or_else(invalid_cursor)?;
	if items.is_empty() || items.len() > MAX_MORE_TARGETS {
		return Err(invalid_cursor());
	}
	items
		.iter()
		.map(|item| {
			let query = item["query"].as_str().ok_or_else(invalid_cursor)?;
			let target_cursor = item["cursor"].as_str().ok_or_else(invalid_cursor)?;
			if query.len() > MAX_MORE_QUERY_LEN
				|| target_cursor.is_empty()
				|| target_cursor.len() > MAX_MORE_CURSOR_LEN
				|| query.chars().any(char::is_control)
				|| target_cursor.chars().any(char::is_control)
			{
				return Err(invalid_cursor());
			}
			Ok(MoreTarget {
				query: query.to_string(),
				cursor: target_cursor.to_string(),
			})
		})
		.collect()
}

/// The comment tree of a post as a Reddit API comment `Listing`.
///
/// A `cursor` continuation loads one "more comments" placeholder instead of the
/// first page; its comments are returned as top-level comments. When
/// `comment_id` is set, only that comment's thread is returned, preceded by up
/// to `context` ancestors, mirroring the API's comment permalinks.
pub async fn thread_comments(subreddit: &str, post_id: &str, comment_id: Option<&str>, sort: &str, context: usize, cursor: Option<&str>) -> Result<Value, String> {
	if !is_name(subreddit) {
		return Err("Invalid subreddit name".to_string());
	}
	if !valid_id(post_id) {
		return Err("Invalid post ID".to_string());
	}
	if comment_id.is_some_and(|id| !valid_id(id)) {
		return Err("Invalid post path".to_string());
	}
	let post = format!("t3_{post_id}");
	let (html, focus, remaining) = match cursor {
		Some(raw) => {
			let mut targets = decode_targets(raw)?;
			let Some(target) = targets.first().cloned() else {
				return Err(invalid_cursor());
			};
			targets.remove(0);
			let html = shreddit_fragment(more_path(subreddit, post_id, &target.query), Some(target.cursor)).await?;
			(html, None, targets)
		}
		None => {
			let focus = comment_id.map(|id| format!("t1_{id}"));
			let html = shreddit_fragment(comments_path(subreddit, post_id, comment_id, sort), None).await?;
			(html, focus, Vec::new())
		}
	};
	let mut tree = CommentTree::new(post, focus);
	tree.add(parse_fragment(&html));
	Ok(tree.into_listing(context, remaining))
}

/// The query comes from the visitor's URL, so it is parsed and re-encoded
/// rather than pasted into the path.
fn more_path(subreddit: &str, post_id: &str, query: &str) -> String {
	let query = url::form_urlencoded::Serializer::new(String::new())
		.extend_pairs(url::form_urlencoded::parse(query.as_bytes()))
		.finish();
	if query.is_empty() {
		format!("{MORE_COMMENTS_PATH_PREFIX}{subreddit}/t3_{post_id}")
	} else {
		format!("{MORE_COMMENTS_PATH_PREFIX}{subreddit}/t3_{post_id}?{query}")
	}
}

fn comments_path(subreddit: &str, post_id: &str, comment_id: Option<&str>, sort: &str) -> String {
	let mut path = format!("/svc/shreddit/comments/r/{subreddit}/t3_{post_id}");
	if let Some(comment_id) = comment_id {
		path.push_str(&format!("/t1_{comment_id}"));
	}
	if !sort.is_empty() {
		path.push_str(&format!(
			"?{}",
			url::form_urlencoded::Serializer::new(String::new()).append_pair("sort", &sort.to_uppercase()).finish()
		));
	}
	path
}

/// Fetch a server-rendered HTML fragment from Reddit's web frontend.
///
/// These are the fragments reddit.com loads for logged-out visitors, so they
/// are sent without the spoofed OAuth client's headers. A `cursor` turns the
/// request into the form POST used to expand a "more comments" placeholder.
async fn shreddit_fragment(path: String, cursor: Option<String>) -> Result<String, String> {
	if !path.starts_with(SHREDDIT_PATH_PREFIX) || path.contains("://") || path.contains("..") {
		return Err(format!("Refusing to fetch non-shreddit path | {path}"));
	}
	if let Some(body) = shreddit_request(&path, cursor.as_deref()).await? {
		return Ok(body);
	}
	warn!("Reddit rate limited the shreddit session, starting a new one");
	SHREDDIT_SESSION.clear();
	shreddit_request(&path, cursor.as_deref())
		.await?
		.ok_or_else(|| format!("Reddit is rate limiting comment requests. Try refreshing in a few seconds. | {path}"))
}

/// Returns `Ok(None)` when Reddit rate limits or challenges the session.
async fn shreddit_request(path: &str, cursor: Option<&str>) -> Result<Option<String>, String> {
	let url = format!("{ALTERNATIVE_REDDIT_URL_BASE}{path}");
	let builder = match cursor {
		Some(cursor) => DESKTOP_CLIENT
			.post(&url)
			.header(wreq_header::CONTENT_TYPE, "application/x-www-form-urlencoded")
			.body(url::form_urlencoded::Serializer::new(String::new()).append_pair("cursor", cursor).finish()),
		None => DESKTOP_CLIENT.get(&url),
	};
	let response = builder
		.header(wreq_header::ACCEPT, SHREDDIT_PARTIAL_ACCEPT)
		.cookie_provider(Arc::clone(&SHREDDIT_SESSION))
		.send()
		.await
		.map_err(|e| format!("Couldn't send request to Reddit: {e} | {path}"))?;
	let status = response.status();
	if status.as_u16() == 429 {
		return Ok(None);
	}
	if !status.is_success() {
		return Err(format!("Reddit returned {status} | {path}"));
	}
	let remaining = response
		.headers()
		.get("x-ratelimit-remaining")
		.and_then(|value| value.to_str().ok())
		.and_then(|value| value.parse::<f32>().ok());
	if remaining.is_some_and(|remaining| remaining < SHREDDIT_RATELIMIT_ROTATE_BELOW) {
		trace!("Shreddit session rate limit is low ({remaining:?} remaining), starting a new one");
		SHREDDIT_SESSION.clear();
	}
	let body = response.text().await.map_err(|e| format!("Failed receiving body from Reddit: {e} | {path}"))?;
	Ok((!body.contains(SHREDDIT_CHALLENGE_TITLE)).then_some(body))
}

struct ParsedComment {
	id: String,
	parent_id: Option<String>,
	depth: u32,
	position: String,
	parent_positions: String,
	data: Value,
}

struct MoreComments {
	query: String,
	cursor: String,
	count: i64,
	/// Position path of the parent comment; `None` for more top-level comments.
	parent_positions: Option<String>,
}

struct Fragment {
	comments: Vec<ParsedComment>,
	more: Vec<MoreComments>,
}

enum Child {
	Comment(String),
	More(MoreComments),
}

/// Comments accumulated across fragments, keyed by fullname (`t1_...`).
struct CommentTree {
	post: String,
	focus: Option<String>,
	data: HashMap<String, Value>,
	parents: HashMap<String, String>,
	children: HashMap<String, Vec<Child>>,
	/// Shreddit addresses comments by their path of sibling positions, e.g. `0,2`.
	positions: HashMap<String, String>,
	more: Vec<MoreComments>,
}

impl CommentTree {
	fn new(post: String, focus: Option<String>) -> Self {
		Self {
			post,
			focus,
			data: HashMap::new(),
			parents: HashMap::new(),
			children: HashMap::new(),
			positions: HashMap::new(),
			more: Vec::new(),
		}
	}

	fn add(&mut self, fragment: Fragment) {
		for comment in fragment.comments {
			if self.data.contains_key(&comment.id) {
				continue;
			}
			let path = if comment.parent_positions.is_empty() {
				comment.position.clone()
			} else {
				format!("{},{}", comment.parent_positions, comment.position)
			};
			// A parent that isn't loaded (the top of a single loaded
			// placeholder) makes the comment top-level, so it isn't lost.
			let parent = comment
				.parent_id
				.filter(|id| self.data.contains_key(id))
				.or_else(|| (comment.depth > 0).then(|| self.positions.get(&comment.parent_positions).cloned()).flatten())
				.unwrap_or_else(|| self.post.clone());

			let mut data = comment.data;
			data["parent_id"] = Value::String(parent.clone());

			self.positions.insert(path, comment.id.clone());
			self.children.entry(parent.clone()).or_default().push(Child::Comment(comment.id.clone()));
			self.parents.insert(comment.id.clone(), parent);
			self.data.insert(comment.id, data);
		}
		self.more.extend(fragment.more);
	}

	/// `id` followed by its ancestor comments, nearest first.
	fn lineage<'a>(&'a self, id: &'a String) -> impl Iterator<Item = &'a String> {
		std::iter::successors(Some(id), |id| self.parents.get(*id))
			.take_while(|id| **id != self.post)
			// Malformed `parentId` attributes could form a cycle.
			.take(self.data.len() + 1)
	}

	fn placeholder_parent(&self, more: &MoreComments) -> String {
		more
			.parent_positions
			.as_ref()
			.and_then(|positions| self.positions.get(positions))
			.cloned()
			.unwrap_or_else(|| self.post.clone())
	}

	fn into_listing(mut self, context: usize, remaining: Vec<MoreTarget>) -> Value {
		let mut top_targets: Vec<MoreTarget> = Vec::new();
		let more = std::mem::take(&mut self.more);
		for more in more {
			let parent = self.placeholder_parent(&more);
			if parent == self.post && more.parent_positions.is_none() {
				top_targets.push(MoreTarget::from(&more));
			}
			self.children.entry(parent).or_default().push(Child::More(more));
		}

		let thread = self.focus.as_ref().filter(|focus| self.data.contains_key(*focus)).map(|focus| {
			let mut thread: Vec<String> = self.lineage(focus).take(context + 1).cloned().collect();
			thread.reverse();
			thread
		});

		let mut result = match thread.as_deref() {
			Some([root, rest @ ..]) => listing_value(vec![self.child(&self.parents[root], &Child::Comment(root.clone()), rest)]),
			_ => self.listing(&self.post, &[]),
		};
		let mut queue = if thread.is_some() { Vec::new() } else { top_targets };
		queue.extend(remaining);
		result["data"]["after"] = encode_queue(&queue);
		result
	}

	/// Build the `Listing` of `parent`'s replies. While `thread` is non-empty,
	/// only its next comment is kept at each level.
	fn listing(&self, parent: &str, thread: &[String]) -> Value {
		let children = self.children.get(parent).map(Vec::as_slice).unwrap_or_default();
		listing_value(match thread.split_first() {
			Some((next, rest)) => children
				.iter()
				.filter(|child| matches!(child, Child::Comment(id) if id == next))
				.map(|child| self.child(parent, child, rest))
				.collect(),
			None => children.iter().map(|child| self.child(parent, child, &[])).collect(),
		})
	}

	fn child(&self, parent: &str, child: &Child, thread: &[String]) -> Value {
		match child {
			Child::Comment(id) => {
				let mut data = self.data[id].clone();
				let has_replies = self.children.get(id).is_some_and(|replies| !replies.is_empty());
				data["replies"] = if has_replies { self.listing(id, thread) } else { Value::String(String::new()) };
				json!({ "kind": "t1", "data": data })
			}
			Child::More(more) => {
				// A reply placeholder whose parent isn't loaded (the end of a
				// loaded batch of replies) is still a reply.
				let parent = if parent == self.post && more.parent_positions.is_some() { "t1_" } else { parent };
				let id = encode_targets(&[MoreTarget::from(more)]).unwrap_or_default();
				json!({
					"kind": "more",
					"data": {
						"count": more.count,
						"parent_id": parent,
						"id": id,
						"children": [],
					}
				})
			}
		}
	}
}

fn parse_fragment(html: &str) -> Fragment {
	let document = Html::parse_document(html);
	Fragment {
		comments: document.select(&COMMENT).filter_map(parse_comment).collect(),
		more: document.select(&MORE_COMMENTS).filter_map(parse_more_comments).collect(),
	}
}

fn parse_comment(element: ElementRef<'_>) -> Option<ParsedComment> {
	let attr = |name: &str| element.value().attr(name);
	let id = attr("thingid")?.to_string();
	if !id.strip_prefix("t1_").is_some_and(valid_id) {
		return None;
	}
	let author = attr("author").unwrap_or("[deleted]");
	let is_moderator = attr("is-mod-distinguished").is_some();

	let content = comment_content(element, &id);
	let body_html = content.map(|content| rewrite_urls(&content.inner_html())).unwrap_or_default();
	let body_text = content.map(|content| content.text().collect::<String>().trim().to_string()).unwrap_or_default();

	Some(ParsedComment {
		parent_id: attr("parentid").filter(|id| id.starts_with("t1_") || id.starts_with("t3_")).map(str::to_string),
		depth: attr("depth").and_then(|depth| depth.parse().ok()).unwrap_or(0),
		position: attr("comment-position").unwrap_or_default().to_string(),
		parent_positions: attr("comment-parent-positions").unwrap_or_default().trim_matches(['[', ']']).to_string(),
		data: json!({
			"id": id.trim_start_matches("t1_"),
			"name": id,
			"author": author,
			"body": body_text,
			"body_html": format!("<div class=\"md\">{body_html}</div>"),
			"score": attr("score").and_then(|score| score.parse::<i64>().ok()).unwrap_or(0),
			"created_utc": attr("created").and_then(unix_time).unwrap_or_default(),
			"edited": edited_time(element).map_or(Value::Bool(false), Value::from),
			"distinguished": if is_moderator { Value::from("moderator") } else { Value::Null },
			// Shreddit only marks stickied mod comments by collapsing them.
			"stickied": is_moderator && attr("collapsed").is_some(),
			"permalink": attr("permalink").unwrap_or_default(),
		}),
		id,
	})
}

/// The element holding a comment's rendered body, if it has one.
fn comment_content<'a>(element: ElementRef<'a>, id: &str) -> Option<ElementRef<'a>> {
	// A comment without a body would otherwise match the first reply's body.
	let body_id = format!("{id}-comment-rtjson-content");
	let body = element.select(&COMMENT_BODY).next().filter(|body| body.value().id() == Some(body_id.as_str()))?;
	Some(
		body
			.child_elements()
			.find(|child| child.value().id().is_some_and(|child_id| child_id.ends_with("-post-rtjson-content")))
			.unwrap_or(body),
	)
}

fn edited_time(element: ElementRef<'_>) -> Option<f64> {
	element
		.select(&COMMENT_META)
		.next()?
		.select(&SPAN)
		.find(|span| span.text().collect::<String>().trim_start().starts_with("Edited"))?
		.select(&TIMEAGO)
		.next()
		.and_then(|timeago| unix_time(timeago.value().attr("ts")?))
}

fn parse_more_comments(element: ElementRef<'_>) -> Option<MoreComments> {
	let path = element.value().attr("src")?;
	if !path.starts_with(MORE_COMMENTS_PATH_PREFIX) {
		return None;
	}
	let cursor = element.select(&CURSOR).next()?.value().attr("value")?;
	if cursor.is_empty() || cursor.len() > MAX_MORE_CURSOR_LEN {
		return None;
	}
	let query = path.split_once('?').map(|(_, query)| query.to_string()).unwrap_or_default();
	if query.len() > MAX_MORE_QUERY_LEN || query.chars().any(char::is_control) {
		return None;
	}
	let pairs: HashMap<String, String> = url::form_urlencoded::parse(query.as_bytes()).into_owned().collect();
	let count = element
		.select(&COUNT)
		.next()
		.and_then(|count| count.value().attr("number"))
		.or_else(|| pairs.get("comments-remaining").map(String::as_str))
		.and_then(|count| count.parse().ok())
		.unwrap_or(0);

	Some(MoreComments {
		query,
		cursor: cursor.to_string(),
		count,
		parent_positions: pairs.get("commentParentPositions").filter(|positions| !positions.is_empty()).cloned(),
	})
}

/// Parse shreddit's RFC 3339 timestamps (`...Z` or `...+0000`) into Unix seconds.
fn unix_time(timestamp: &str) -> Option<f64> {
	if let Ok(seconds) = timestamp.parse::<f64>() {
		return Some(seconds);
	}
	DateTime::parse_from_rfc3339(timestamp)
		.or_else(|_| DateTime::parse_from_str(timestamp, "%Y-%m-%dT%H:%M:%S%.f%z"))
		.ok()
		.map(|time| time.timestamp_millis() as f64 / 1000.0)
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn test_listing_page_combined_and_all() {
		let page = |path| listing_page(path);
		assert_eq!(page("/r/rust%2Bgolang/new.json?&raw_json=1").as_deref(), Some("/r/rust+golang/new/"));
		assert_eq!(
			page("/r/a+u_b-c/top.json?t=week&after=t3_x&limit=50&raw_json=1&x=1&before=").as_deref(),
			Some("/r/a+u_b-c/top/?t=week&after=t3_x&limit=50")
		);
		assert_eq!(page("/r/a+b/hot.json?limit=5").as_deref(), Some("/r/a+b/?limit=5"));
		assert_eq!(page("/r/all/new.json?after=t3_x").as_deref(), Some("/r/all/new/?after=t3_x"));
		assert_eq!(page("/r/all/hot.json").as_deref(), Some("/r/all/"));
		// Single subreddits and other pages have no old listing page
		for path in [
			"/r/rust/new.json",
			"/r/popular/hot.json",
			"/r/a+b/search.json?q=x",
			"/r/a+b/about.json",
			"/r/a+b/../new.json",
			"/r/a+b?x/new.json",
			"/.json",
			"/r/a+b/best.json",
		] {
			assert_eq!(page(path), None, "{path}");
		}
	}

	/// An old listing page cut down to what is read from it.
	const FEED_PAGE: &str = r#"
<body class="listing-page multi-page new-page"><div class="side"><div class="thing" data-fullname="t5_2s7lj"></div></div>
<div id="siteTable" class="sitetable linklisting">
  <div class=" thing id-t3_c promoted link" data-fullname="t3_c" data-promoted="true"></div>
  <div class=" thing id-t3_a odd link self" data-fullname="t3_a" data-subreddit="rust" data-promoted="false"><a class="title" href="/r/rust/comments/a/x/">A</a></div>
  <div class="clearleft"></div>
  <div class=" thing id-t3_b even link" data-fullname="t3_b" data-subreddit="golang" data-promoted="false"></div>
  <div class="nav-buttons"><span class="nextprev">view more:
    <span class="prev-button"><a href="https://www.reddit.com/r/golang+rust/new/?count=26&amp;before=t3_a" rel="nofollow prev">prev</a></span>
    <span class="next-button"><a href="https://www.reddit.com/r/golang+rust/new/?count=50&amp;after=t3_b" rel="nofollow next">next</a></span>
  </span></div>
</div></body>"#;

	#[test]
	fn test_parse_feed_page() {
		let (ids, after) = parse_feed_page(FEED_PAGE).unwrap();
		assert_eq!(ids, ["t3_a", "t3_b"], "posts in page order, without the ad and the sidebar");
		assert_eq!(after.as_deref(), Some("t3_b"));

		let last = FEED_PAGE.replace("next-button", "gone");
		assert_eq!(parse_feed_page(&last).unwrap().1, None, "the last page has no cursor");
		assert_eq!(parse_feed_page(r#"<div id="siteTable"></div>"#), Some((Vec::new(), None)), "an empty feed");
		assert_eq!(parse_feed_page("<title>Reddit - Prove your humanity</title>"), None, "not a listing page");
	}

	const FRAGMENT: &str = r#"
<shreddit-comment thingId="t1_a" author="alice" depth="0" comment-position="0" comment-parent-positions="[]" score="12" created="2026-10-22T15:44:22.205000+0000" permalink="/r/test/comments/p/comment/a/">
  <details><summary><div slot="commentMeta"><span>alice</span><span>Edited <faceplate-timeago ts="2026-10-22T19:43:36.170Z"></faceplate-timeago></span></div></summary>
  <div id="t1_a-comment-rtjson-content" slot="comment"><div id="t1_a-post-rtjson-content"><p>Hello <a href="https://www.reddit.com/r/rust">r/rust</a></p></div></div>
  <shreddit-comment thingId="t1_b" author="bob" depth="1" parentId="t1_a" comment-position="0" comment-parent-positions="[0]" score="3" created="2026-10-22T16:00:00.000000+0000" is-mod-distinguished collapsed>
    <div id="t1_b-comment-rtjson-content" slot="comment"><div id="t1_b-post-rtjson-content"><p>Reply</p></div></div>
    <faceplate-partial src="/svc/shreddit/more-comments/test/t3_p?startingDepth=2&amp;commentParentPositions=0,0" method="post">
      <input type="hidden" name="cursor" value="c1"><faceplate-number number="7"></faceplate-number> more replies
    </faceplate-partial>
  </shreddit-comment>
  <faceplate-partial src="/svc/shreddit/more-comments/test/t3_p?startingDepth=1&amp;commentPositionOffset=1&amp;commentParentPositions=0" method="post">
    <input type="hidden" name="cursor" value="c2"><faceplate-number number="4"></faceplate-number> more replies
  </faceplate-partial>
  </details>
</shreddit-comment>
<shreddit-comment thingId="t1_c" depth="0" comment-position="1" comment-parent-positions="[]" score="1"></shreddit-comment>
<faceplate-partial src="/svc/shreddit/more-comments/test/t3_p?top-level=1&amp;comments-remaining=40&amp;commentPositionOffset=2" method="post">
  <input type="hidden" name="cursor" value="c3">
</faceplate-partial>
<faceplate-partial src="/svc/shreddit/user-hover-card/alice"></faceplate-partial>
"#;

	const MORE_REPLIES: &str = r#"
<shreddit-comment thingId="t1_d" author="dave" depth="1" comment-position="1" comment-parent-positions="[0]" score="2"></shreddit-comment>
<shreddit-comment thingId="t1_e" author="erin" depth="2" comment-position="0" comment-parent-positions="[0,1]" score="2"></shreddit-comment>
"#;

	fn tree(focus: Option<&str>) -> CommentTree {
		let mut tree = CommentTree::new("t3_p".into(), focus.map(str::to_string));
		tree.add(parse_fragment(FRAGMENT));
		tree
	}

	fn ids(listing: &Value) -> Vec<String> {
		listing["data"]["children"]
			.as_array()
			.unwrap()
			.iter()
			.map(|child| child["data"]["id"].as_str().unwrap().to_string())
			.collect()
	}

	#[test]
	fn test_parse_fragment() {
		let fragment = parse_fragment(FRAGMENT);
		let ids: Vec<&str> = fragment.comments.iter().map(|comment| comment.id.as_str()).collect();
		assert_eq!(ids, ["t1_a", "t1_b", "t1_c"]);

		let alice = &fragment.comments[0].data;
		assert_eq!(alice["id"], "a");
		assert_eq!(alice["body"], "Hello r/rust");
		assert!(alice["body_html"].as_str().unwrap().starts_with(r#"<div class="md"><p>Hello <a href="/r/rust">"#));
		assert_eq!(alice["score"], 12);
		assert_eq!(alice["created_utc"], 1_792_683_862.205);
		assert_eq!(alice["edited"], 1_792_698_216.17);
		assert_eq!(alice["distinguished"], Value::Null);

		let bob = &fragment.comments[1].data;
		assert_eq!(bob["edited"], false);
		assert_eq!(bob["distinguished"], "moderator");
		assert_eq!(bob["stickied"], true);
		assert_eq!(fragment.comments[2].data["author"], "[deleted]");
		assert_eq!(fragment.comments[2].data["body"], "");

		let more: Vec<(&str, i64, Option<&str>)> = fragment
			.more
			.iter()
			.map(|more| (more.cursor.as_str(), more.count, more.parent_positions.as_deref()))
			.collect();
		assert_eq!(more, [("c1", 7, Some("0,0")), ("c2", 4, Some("0")), ("c3", 40, None)]);
	}

	#[test]
	fn test_listing_builds_tree_more_stubs_and_next_cursor() {
		let listing = tree(None).into_listing(0, Vec::new());
		let top = &listing["data"]["children"];
		assert_eq!(top.as_array().unwrap().len(), 3);
		assert_eq!(top[0]["data"]["id"], "a");
		assert_eq!(top[0]["data"]["parent_id"], "t3_p");
		assert_eq!(top[1]["data"]["id"], "c");
		assert_eq!(top[1]["data"]["replies"], "");
		assert_eq!(top[2]["kind"], "more");
		assert_eq!(top[2]["data"]["count"], 40);

		let replies = &top[0]["data"]["replies"]["data"]["children"];
		let replies = replies.as_array().unwrap();
		assert_eq!(replies[0]["data"]["id"], "b");
		assert_eq!(replies[1]["kind"], "more");
		assert_eq!(replies[1]["data"]["parent_id"], "t1_a");
		assert_eq!(replies[1]["data"]["count"], 4);
		let token = replies[1]["data"]["id"].as_str().unwrap();
		let target = &decode_targets(token).unwrap()[0];
		assert_eq!(target.cursor, "c2");
		assert_eq!(target.query, "startingDepth=1&commentPositionOffset=1&commentParentPositions=0");

		let bob_replies = &replies[0]["data"]["replies"]["data"]["children"];
		assert_eq!(bob_replies[0]["kind"], "more");
		assert_eq!(bob_replies[0]["data"]["parent_id"], "t1_b");
		assert_eq!(bob_replies[0]["data"]["count"], 7);
		let token = bob_replies[0]["data"]["id"].as_str().unwrap();
		let target = &decode_targets(token).unwrap()[0];
		assert_eq!(target.cursor, "c1");
		assert_eq!(target.query, "startingDepth=2&commentParentPositions=0,0");

		let after = decode_targets(listing["data"]["after"].as_str().unwrap()).unwrap();
		assert_eq!(after[0].cursor, "c3");
		assert_eq!(after[0].query, "top-level=1&comments-remaining=40&commentPositionOffset=2");
	}

	#[test]
	fn test_focused_thread_and_context() {
		let focused = tree(Some("t1_b")).into_listing(0, Vec::new());
		assert_eq!(focused["data"]["children"].as_array().unwrap().len(), 1);
		assert_eq!(focused["data"]["children"][0]["data"]["id"], "b");

		let with_context = tree(Some("t1_b")).into_listing(3, Vec::new());
		let top = &with_context["data"]["children"];
		assert_eq!(top.as_array().unwrap().len(), 1);
		assert_eq!(top[0]["data"]["id"], "a");
		let replies = &top[0]["data"]["replies"]["data"]["children"];
		assert_eq!(replies.as_array().unwrap().len(), 1);
		assert_eq!(replies[0]["data"]["id"], "b");
	}

	#[test]
	fn test_context_stops_at_top_level() {
		let mut tree = tree(Some("t1_e"));
		tree.add(parse_fragment(MORE_REPLIES));

		let listing = tree.into_listing(9999, Vec::new());
		assert_eq!(ids(&listing), ["a"]);
		let a = &listing["data"]["children"][0]["data"];
		assert_eq!(ids(&a["replies"]), ["d"], "ancestors only keep the thread's branch");
		assert_eq!(ids(&a["replies"]["data"]["children"][0]["data"]["replies"]), ["e"]);
	}

	#[test]
	fn test_context_limits_ancestors() {
		let mut tree = tree(Some("t1_e"));
		tree.add(parse_fragment(MORE_REPLIES));
		assert_eq!(ids(&tree.into_listing(1, Vec::new())), ["d"]);
	}

	#[test]
	fn test_add_deduplicates_and_resolves_parents() {
		let mut tree = tree(None);
		tree.add(parse_fragment(FRAGMENT));
		assert_eq!(tree.data.len(), 3, "comments seen in several fragments are kept once");

		tree.add(parse_fragment(
			r#"<shreddit-comment thingId="t1_orphan" depth="3" comment-position="0" comment-parent-positions="[9,9]"></shreddit-comment>"#,
		));
		assert_eq!(tree.parents["t1_b"], "t1_a", "parentId attribute");
		assert_eq!(tree.parents["t1_c"], "t3_p", "top-level comment");
		assert_eq!(tree.parents["t1_orphan"], "t3_p", "unknown positions fall back to the post");

		tree.add(parse_fragment(MORE_REPLIES));
		assert_eq!(tree.parents["t1_d"], "t1_a", "resolved through comment positions");
		assert_eq!(tree.parents["t1_e"], "t1_d", "resolved through nested comment positions");
	}

	#[test]
	fn test_focus_missing_returns_full_tree() {
		let listing = tree(Some("t1_missing")).into_listing(0, Vec::new());
		let children = listing["data"]["children"].as_array().unwrap();
		assert_eq!(children[0]["data"]["id"], "a");
		assert_eq!(children[1]["data"]["id"], "c");
		assert_eq!(children[2]["kind"], "more");
	}

	#[test]
	fn test_unloaded_parent_makes_comment_top_level() {
		let mut tree = CommentTree::new("t3_p".into(), None);
		tree.add(parse_fragment(
			r#"<shreddit-comment thingId="t1_x" parentId="t1_gone" depth="1"></shreddit-comment>
<shreddit-comment thingId="t1_y" parentId="t1_x" depth="2"></shreddit-comment>"#,
		));
		assert_eq!(tree.parents["t1_x"], "t3_p");
		assert_eq!(tree.parents["t1_y"], "t1_x");
	}

	#[test]
	fn test_parse_comment_edge_cases() {
		let fragment = parse_fragment(
			r#"
<shreddit-comment author="nobody" depth="0"></shreddit-comment>
<shreddit-comment thingId="t1_x" author="xavier" score="many" collapsed>
  <shreddit-comment thingId="t1_y" author="yara" is-mod-distinguished>
    <div id="t1_y-comment-rtjson-content" slot="comment"><p>Outer only</p></div>
  </shreddit-comment>
</shreddit-comment>"#,
		);
		let ids: Vec<&str> = fragment.comments.iter().map(|comment| comment.id.as_str()).collect();
		assert_eq!(ids, ["t1_x", "t1_y"], "comments without an ID are skipped");

		let xavier = &fragment.comments[0];
		assert_eq!(xavier.data["body"], "", "a missing body must not borrow the reply's body");
		assert_eq!(xavier.data["body_html"], r#"<div class="md"></div>"#);
		assert_eq!(xavier.data["score"], 0);
		assert_eq!(xavier.data["created_utc"], 0.0);
		assert_eq!(xavier.data["stickied"], false, "only moderator comments are stickied");
		assert_eq!(xavier.depth, 0);
		assert_eq!(xavier.position, "");
		assert_eq!(xavier.parent_positions, "");

		let yara = &fragment.comments[1];
		assert_eq!(yara.data["body"], "Outer only");
		assert_eq!(yara.data["body_html"], r#"<div class="md"><p>Outer only</p></div>"#);
		assert_eq!(yara.data["distinguished"], "moderator");
		assert_eq!(yara.data["stickied"], false, "uncollapsed moderator comments are not stickied");
	}

	#[test]
	fn test_parse_more_comments_edge_cases() {
		let fragment = parse_fragment(
			r#"
<faceplate-partial src="/svc/shreddit/more-comments/t/t3_p?commentParentPositions=1"></faceplate-partial>
<faceplate-partial src="https://evil.example/svc/shreddit/more-comments/t/t3_p"><input name="cursor" value="evil"></faceplate-partial>
<faceplate-partial src="/svc/shreddit/more-comments/t/t3_p?commentParentPositions=1"><input name="cursor" value="no-count"></faceplate-partial>
<faceplate-partial src="/svc/shreddit/more-comments/t/t3_p"><input name="cursor" value="c+d"><faceplate-number number="x"></faceplate-number></faceplate-partial>"#,
		);
		let more: Vec<(&str, i64, Option<&str>)> = fragment
			.more
			.iter()
			.map(|more| (more.cursor.as_str(), more.count, more.parent_positions.as_deref()))
			.collect();
		assert_eq!(more, [("no-count", 0, Some("1")), ("c+d", 0, None)]);
		assert_eq!(fragment.more[0].query, "commentParentPositions=1");
	}

	#[test]
	fn test_comments_path() {
		assert_eq!(comments_path("rust", "abc", None, ""), "/svc/shreddit/comments/r/rust/t3_abc");
		assert_eq!(comments_path("rust", "abc", None, "new"), "/svc/shreddit/comments/r/rust/t3_abc?sort=NEW");
		assert_eq!(comments_path("rust", "abc", Some("def"), "q&a"), "/svc/shreddit/comments/r/rust/t3_abc/t1_def?sort=Q%26A");
	}

	#[test]
	fn test_more_path_reencodes_query() {
		assert_eq!(
			more_path("rust", "abc", "top-level=1&commentPositionOffset=2"),
			"/svc/shreddit/more-comments/rust/t3_abc?top-level=1&commentPositionOffset=2"
		);
		assert_eq!(more_path("rust", "abc", "a=b c#frag&/x"), "/svc/shreddit/more-comments/rust/t3_abc?a=b+c%23frag&%2Fx=");
		assert_eq!(more_path("rust", "abc", ""), "/svc/shreddit/more-comments/rust/t3_abc");
	}

	#[test]
	fn test_unix_time() {
		assert_eq!(unix_time("1970-01-01T00:00:01.500Z"), Some(1.5));
		assert_eq!(unix_time("1970-01-01T00:00:01.500000+0000"), Some(1.5));
		assert_eq!(unix_time("1970-01-01T01:00:00+01:00"), Some(0.0));
		assert_eq!(unix_time("60"), Some(60.0));
		assert_eq!(unix_time("yesterday"), None);
		assert_eq!(unix_time(""), None);
	}

	#[test]
	fn test_cursor_tokens_validate() {
		let target = MoreTarget {
			query: "top-level=1&comments-remaining=40".into(),
			cursor: "c3".into(),
		};
		let token = encode_targets(std::slice::from_ref(&target)).unwrap();
		assert_eq!(decode_targets(&token), Ok(vec![target]));
		assert!(encode_targets(&[]).is_none());

		for bad in ["", "not base64!!", &"a".repeat(MAX_CURSOR_LEN + 1)] {
			assert!(decode_targets(bad).is_err(), "{bad}");
		}
		for value in [
			json!([]),
			json!({}),
			json!([{ "query": "x" }]),
			json!([{ "query": "x", "cursor": "" }]),
			json!([{ "query": "\u{0}", "cursor": "c" }]),
		] {
			let bytes = serde_json::to_vec(&value).unwrap();
			let token = URL_SAFE_NO_PAD.encode(bytes);
			assert!(decode_targets(&token).is_err(), "{value}");
		}
	}

	#[tokio::test]
	async fn test_thread_comments_rejects_bad_inputs_before_network() {
		assert_eq!(thread_comments("bad name", "abc", None, "", 0, None).await.unwrap_err(), "Invalid subreddit name");
		assert_eq!(thread_comments("rust", "../abc", None, "", 0, None).await.unwrap_err(), "Invalid post ID");
		assert_eq!(thread_comments("rust", "abc", Some("../x"), "", 0, None).await.unwrap_err(), "Invalid post path");
		assert_eq!(thread_comments("rust", "abc", None, "", 0, Some("bad!")).await.unwrap_err(), "Invalid comments cursor");
	}

	#[tokio::test]
	async fn test_shreddit_fragment_rejects_other_paths() {
		for path in ["/api/v1/me", "https://evil.example/svc/shreddit/x", "/svc/shreddit"] {
			let error = shreddit_fragment(path.to_string(), None).await.unwrap_err();
			assert!(error.starts_with("Refusing to fetch non-shreddit path"), "{path}: {error}");
		}
	}
}
