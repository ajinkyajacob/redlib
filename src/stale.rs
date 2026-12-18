//! The last good copy of each Reddit response, for when Reddit stops serving
//! it. RAM only and brotli-compressed, bounded by `REDLIB_STALE_CACHE_MB` and
//! `REDLIB_STALE_CACHE_MAX_AGE` (minutes).
//!
//! Adapted from Nachtalb's redlib stale backend (AGPL-3.0-only).

use brotli::enc::{BrotliCompress, BrotliEncoderParams};
use log::{debug, warn};
use serde_json::Value;
use std::cell::Cell;
use std::collections::HashMap;
use std::future::Future;
use std::io::Read;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const ENTRY_OVERHEAD: usize = 96;
const MAX_ENTRIES: usize = 512;
const MAX_UNCOMPRESSED: usize = 32 * 1024 * 1024;

type Key = (String, bool);

struct Entry {
	body: Vec<u8>,
	stored: Instant,
	last_used: u64,
}

impl Entry {
	fn size(&self, key: &Key) -> usize {
		self.body.len() + key.0.len() + ENTRY_OVERHEAD
	}
}

struct Store {
	entries: HashMap<Key, Entry>,
	bytes: usize,
	budget: usize,
	max_age: Duration,
	tick: u64,
}

impl Store {
	fn new(budget: usize, max_age: Duration) -> Self {
		Self {
			entries: HashMap::new(),
			bytes: 0,
			budget,
			max_age,
			tick: 0,
		}
	}

	fn put(&mut self, key: Key, mut entry: Entry) {
		let size = entry.size(&key);
		if let Some(old) = self.entries.remove(&key) {
			self.bytes = self.bytes.saturating_sub(old.size(&key));
		}
		if self.budget == 0 || size > self.budget {
			return;
		}
		self.tick += 1;
		entry.last_used = self.tick;
		self.bytes += size;
		self.entries.insert(key, entry);
		self.evict();
	}

	fn evict(&mut self) {
		while self.bytes > self.budget || self.entries.len() > MAX_ENTRIES {
			let Some(oldest) = self.entries.iter().min_by_key(|(_, entry)| entry.last_used).map(|(key, _)| key.clone()) else {
				break;
			};
			if let Some(old) = self.entries.remove(&oldest) {
				self.bytes = self.bytes.saturating_sub(old.size(&oldest));
			}
		}
	}

	fn get(&mut self, key: &Key, now: Instant) -> Option<(Vec<u8>, Duration)> {
		let age = now.saturating_duration_since(self.entries.get(key)?.stored);
		if age > self.max_age {
			if let Some(old) = self.entries.remove(key) {
				self.bytes = self.bytes.saturating_sub(old.size(key));
			}
			return None;
		}
		self.tick += 1;
		let tick = self.tick;
		let entry = self.entries.get_mut(key)?;
		entry.last_used = tick;
		Some((entry.body.clone(), age))
	}

	fn remove(&mut self, key: &Key) {
		if let Some(old) = self.entries.remove(key) {
			self.bytes = self.bytes.saturating_sub(old.size(key));
		}
	}
}

static STORE: LazyLock<Option<Mutex<Store>>> = LazyLock::new(|| {
	let mb = crate::config::stale_cache_mb();
	let minutes = crate::config::stale_cache_max_age_minutes();
	(mb > 0 && minutes > 0).then(|| Mutex::new(Store::new(mb * 1024 * 1024, Duration::from_secs(minutes * 60))))
});

fn compress(raw: &[u8]) -> Option<Vec<u8>> {
	let mut compressed = Vec::new();
	let mut input = raw;
	let params = BrotliEncoderParams { quality: 3, ..Default::default() };
	BrotliCompress(&mut input, &mut compressed, &params).ok()?;
	Some(compressed)
}

fn decompress(body: &[u8]) -> Option<Vec<u8>> {
	let mut reader = brotli::Decompressor::new(body, 4096).take(MAX_UNCOMPRESSED as u64 + 1);
	let mut raw = Vec::new();
	reader.read_to_end(&mut raw).ok()?;
	if raw.len() > MAX_UNCOMPRESSED {
		return None;
	}
	Some(raw)
}

/// Keeps `json` as the last good response for `path`.
pub fn store(path: &str, quarantine: bool, json: &Value) {
	let Some(store) = STORE.as_ref() else { return };
	let Ok(raw) = serde_json::to_vec(json) else { return };
	let Some(body) = compress(&raw) else { return };
	debug!("Keeping {path} for the stale cache: {} of {} bytes", body.len(), raw.len());
	let entry = Entry {
		body,
		stored: Instant::now(),
		last_used: 0,
	};
	if let Ok(mut store) = store.lock() {
		store.put((path.to_string(), quarantine), entry);
	}
}

/// The last good response for `path`, marking the current page as stale.
pub fn load(path: &str, quarantine: bool) -> Option<Value> {
	let now = Instant::now();
	let (body, age) = {
		let mut store = STORE.as_ref()?.lock().ok()?;
		let key = (path.to_string(), quarantine);
		let found = store.get(&key, now);
		if found.is_none() {
			store.remove(&key);
		}
		found?
	};
	let Some(raw) = decompress(&body) else {
		if let Ok(mut store) = STORE.as_ref()?.lock() {
			store.remove(&(path.to_string(), quarantine));
		}
		return None;
	};
	let json = serde_json::from_slice(&raw).ok()?;
	warn!("Serving {path} from the stale cache, {}s old", age.as_secs());
	let _ = SERVED_AGE.try_with(|served| served.set(Some(served.get().map_or(age, |current| current.max(age)))));
	let _ = LOAD_COUNT.try_with(|count| count.set(count.get().saturating_add(1)));
	Some(json)
}

/// Whether the current task has loaded a stale response, and how many times.
pub fn load_count() -> u32 {
	LOAD_COUNT.try_with(Cell::get).unwrap_or_default()
}

tokio::task_local! {
	static SERVED_AGE: Cell<Option<Duration>>;
	static LOAD_COUNT: Cell<u32>;
}

/// Runs a request handler, so pages it renders can tell they used stale data.
pub async fn track<F: Future>(handler: F) -> F::Output {
	SERVED_AGE.scope(Cell::new(None), LOAD_COUNT.scope(Cell::new(0), handler)).await
}

/// How old the oldest stale response on the current page is, e.g. "12 min ago".
pub fn served_age() -> Option<String> {
	let age = SERVED_AGE.try_with(Cell::get).ok().flatten()?;
	Some(age_text(age))
}

fn age_text(age: Duration) -> String {
	let secs = age.as_secs();
	if secs < 60 {
		"less than a minute ago".to_string()
	} else if secs < 3600 {
		format!("{} min ago", secs / 60)
	} else if secs < 86400 {
		format!("{} h ago", secs / 3600)
	} else {
		format!("{} d ago", secs / 86400)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn entry(len: usize, stored: Instant) -> Entry {
		Entry {
			body: vec![0; len],
			stored,
			last_used: 0,
		}
	}

	fn block<F: Future>(future: F) -> F::Output {
		tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(future)
	}

	#[test]
	fn test_least_recently_used_entries_go_first_when_over_budget() {
		let now = Instant::now();
		let mut store = Store::new(3 * (100 + 1 + ENTRY_OVERHEAD), Duration::from_secs(60));
		for key in ["a", "b", "c"] {
			store.put((key.into(), false), entry(100, now));
		}
		assert!(store.get(&("a".into(), false), now).is_some());
		store.put(("d".into(), false), entry(100, now));
		assert!(store.get(&("b".into(), false), now).is_none());
		for key in ["a", "c", "d"] {
			assert!(store.get(&(key.into(), false), now).is_some(), "{key}");
		}
		assert_eq!(store.bytes, 3 * (100 + 1 + ENTRY_OVERHEAD));
	}

	#[test]
	fn test_entries_older_than_the_max_age_are_dropped() {
		let now = Instant::now();
		let mut store = Store::new(1 << 20, Duration::from_secs(60));
		store.put(("a".into(), false), entry(10, now));
		assert!(store.get(&("a".into(), false), now + Duration::from_secs(59)).is_some());
		assert!(store.get(&("a".into(), false), now + Duration::from_secs(61)).is_none());
		assert_eq!(store.bytes, 0);
	}

	#[test]
	fn test_replacing_an_entry_keeps_the_byte_count_right() {
		let now = Instant::now();
		let mut store = Store::new(1 << 20, Duration::from_secs(60));
		store.put(("a".into(), true), entry(500, now));
		store.put(("a".into(), true), entry(10, now));
		store.put(("a".into(), false), entry(10, now));
		assert_eq!(store.bytes, 2 * (10 + 1 + ENTRY_OVERHEAD));
	}

	#[test]
	fn test_zero_budget_disables_the_store() {
		let now = Instant::now();
		let mut store = Store::new(0, Duration::from_secs(60));
		store.put(("a".into(), false), entry(10, now));
		assert!(store.get(&("a".into(), false), now).is_none());
		assert_eq!(store.bytes, 0);
	}

	#[test]
	fn test_stale_responses_mark_the_page() {
		let json = serde_json::json!({ "data": { "children": [1, 2, 3] } });
		let page = block(track(async {
			assert_eq!(served_age(), None);
			assert_eq!(load_count(), 0);
			store("/r/stale_test", false, &json);
			let loaded = load("/r/stale_test", false);
			(loaded, served_age(), load_count())
		}));
		assert_eq!(page, (Some(json), Some("less than a minute ago".to_string()), 1));
		assert_eq!(block(track(async { served_age() })), None);
	}

	#[test]
	fn test_quarantine_responses_are_kept_apart() {
		let allowed = serde_json::json!({ "ok": true });
		let hidden = serde_json::json!({ "ok": false });
		let result = block(track(async {
			store("/r/stale_q", false, &allowed);
			store("/r/stale_q", true, &hidden);
			(load("/r/stale_q", false), load("/r/stale_q", true))
		}));
		assert_eq!(result, (Some(allowed), Some(hidden)));
	}

	#[test]
	fn test_served_age_formats_minutes_hours_and_days() {
		assert_eq!(age_text(Duration::from_secs(5)), "less than a minute ago");
		assert_eq!(age_text(Duration::from_secs(120)), "2 min ago");
		assert_eq!(age_text(Duration::from_secs(3 * 3600)), "3 h ago");
		assert_eq!(age_text(Duration::from_secs(2 * 86400)), "2 d ago");
	}
}
