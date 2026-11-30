//! The dictionary from community tag ids to tag names.
//!
//! `GetItems` describes an app's tags by id only. The dictionary changes a
//! few times a year, so it is fetched once per language and then kept: in
//! process, and in the shared persistent cache when one is configured (it is
//! public data), so a restart does not cost a request either.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use steam_mcp_core::model::UnixSeconds;
use steam_mcp_core::ports::{Clock, KeyValueCache, SystemClock};
use steam_mcp_core::{Error, Result};
use tokio::sync::Mutex;

use crate::de;
use crate::http::{ApiKey, Request, Upstream};
use crate::text;
use crate::web_api::KEY_HEADER;

pub(crate) type TagNames = HashMap<u32, String>;

/// Cache namespace; the suffix changes whenever the stored format does.
/// `v2`: names are cleaned and the dictionary is bounded before storing.
const NAMESPACE: &str = "steam.tags.v2";

/// Most tags kept per language. Steam has a few hundred; the bound keeps
/// a misbehaving answer from filling memory and the cache.
const MAX_TAGS: usize = 4_000;

/// How long a stale dictionary is reused before the upstream is asked
/// again, so an outage is not hammered by every catalog request.
const RETRY_AFTER_FAILURE: UnixSeconds = 300;

pub(crate) const DEFAULT_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Deserialize)]
struct TagListEnvelope {
    #[serde(default, deserialize_with = "de::lenient")]
    response: Option<TagList>,
}

#[derive(Deserialize)]
struct TagList {
    #[serde(default, deserialize_with = "de::lenient_vec")]
    tags: Vec<WireTag>,
}

#[derive(Deserialize)]
struct WireTag {
    #[serde(default, deserialize_with = "de::opt_u32")]
    tagid: Option<u32>,
    #[serde(default, deserialize_with = "de::opt_string")]
    name: Option<String>,
}

struct Memo {
    names: Arc<TagNames>,
    use_until: UnixSeconds,
}

pub(crate) struct TagDirectory {
    api: Arc<Upstream>,
    store: Arc<Upstream>,
    key: Option<ApiKey>,
    clock: Arc<dyn Clock>,
    persistent: Option<Arc<dyn KeyValueCache>>,
    ttl: Duration,
    /// One async lock per language so a cold fetch for one language does not
    /// block warm reads for other languages.
    memo: std::sync::Mutex<HashMap<String, Arc<Mutex<Option<Memo>>>>>,
}

impl TagDirectory {
    pub(crate) fn new(api: Arc<Upstream>, store: Arc<Upstream>, key: Option<ApiKey>) -> Self {
        TagDirectory {
            api,
            store,
            key,
            clock: Arc::new(SystemClock),
            persistent: None,
            ttl: DEFAULT_TTL,
            memo: std::sync::Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn persist_in(
        &mut self,
        cache: Arc<dyn KeyValueCache>,
        clock: Arc<dyn Clock>,
        ttl: Duration,
    ) {
        self.persistent = Some(cache);
        self.clock = clock;
        self.ttl = ttl;
    }

    fn language_slot(&self, language: &str) -> Arc<Mutex<Option<Memo>>> {
        let mut map = self
            .memo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.entry(language.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone()
    }

    /// Tag names in `language`, which must already be validated.
    ///
    /// Fails only when the dictionary has never been obtained: an app whose
    /// tags silently come back empty would poison every cache above this
    /// layer with a page that looks complete.
    pub(crate) async fn names(&self, language: &str) -> Result<Arc<TagNames>> {
        let slot = self.language_slot(language);
        let mut memo = slot.lock().await;
        let now = self.clock.now();
        if let Some(known) = memo.as_ref()
            && known.use_until > now
        {
            return Ok(known.names.clone());
        }

        let mut stale = memo.as_ref().map(|known| known.names.clone());
        if let Some(cache) = &self.persistent {
            match cache.get(NAMESPACE, language).await {
                Ok(Some(entry)) => {
                    if let Ok(names) = serde_json::from_str::<TagNames>(&entry.value)
                        && !names.is_empty()
                        && names.len() <= MAX_TAGS
                    {
                        let names = Arc::new(names);
                        if entry.is_fresh(now) {
                            *memo = Some(Memo {
                                names: names.clone(),
                                use_until: entry.expires_at,
                            });
                            return Ok(names);
                        }
                        stale = Some(names);
                    }
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "could not read the tag list from the cache"),
            }
        }

        match self.fetch(language).await {
            Ok(names) => {
                if let Some(cache) = &self.persistent {
                    let stored = match serde_json::to_string(&names) {
                        Ok(json) => {
                            cache
                                .put(NAMESPACE, language, &json, self.ttl.as_secs())
                                .await
                        }
                        Err(error) => Err(Error::Storage(error.to_string())),
                    };
                    if let Err(error) = stored {
                        tracing::warn!(%error, "could not store the tag list in the cache");
                    }
                }
                let names = Arc::new(names);
                *memo = Some(Memo {
                    names: names.clone(),
                    use_until: now.saturating_add_unsigned(self.ttl.as_secs()),
                });
                Ok(names)
            }
            Err(error) => {
                let names = stale.ok_or(error)?;
                tracing::warn!(
                    language,
                    "the tag list could not be refreshed; using a stale copy"
                );
                *memo = Some(Memo {
                    names: names.clone(),
                    use_until: now.saturating_add(RETRY_AFTER_FAILURE),
                });
                Ok(names)
            }
        }
    }

    /// Downloads the dictionary: the official list first (when a Web API key
    /// is configured), then the store's keyless "popular tags" page, which is
    /// smaller but was verified live.
    async fn fetch(&self, language: &str) -> Result<TagNames> {
        let to_map = |tags: Vec<WireTag>| -> TagNames {
            tags.into_iter()
                .filter_map(|tag| {
                    Some((
                        tag.tagid?,
                        text::clean_opt(tag.name, text::MAX_LABEL_CHARS)?,
                    ))
                })
                .take(MAX_TAGS)
                .collect()
        };

        let official = async {
            let request = Request::get("/IStoreService/GetTagList/v1/")
                .query("language", language)
                .key_header(KEY_HEADER, self.key.as_ref());
            let reply = self.api.send(&request).await?.success()?;
            let tags = reply
                .json::<TagListEnvelope>()?
                .response
                .map(|list| list.tags)
                .unwrap_or_default();
            let map = to_map(tags);
            if map.is_empty() {
                return Err(reply.unexpected("the tag list has no usable tags"));
            }
            Ok(map)
        };
        match official.await {
            Ok(map) => return Ok(map),
            Err(error) => {
                tracing::debug!(%error, "GetTagList failed; trying the store's popular tags");
            }
        }

        let request = Request::get(format!("/tagdata/populartags/{language}"));
        let reply = self.store.send(&request).await?.success()?;
        let tags = reply.json::<serde_json::Value>()?;
        let tags: Vec<WireTag> = match tags {
            serde_json::Value::Array(items) => items
                .into_iter()
                .filter_map(|item| WireTag::deserialize(item).ok())
                .collect(),
            _ => Vec::new(),
        };
        let map = to_map(tags);
        if map.is_empty() {
            return Err(reply.unexpected("the popular tag list has no usable tags"));
        }
        Ok(map)
    }
}
