//! The reference [`MemoryStore`]: the rules of the SQLite store written as
//! plainly as possible, on a `Vec` per user.
//!
//! The contract and differential tests run every scenario against this and
//! against SQLite, so the SQL cannot quietly drift from the intended
//! behaviour. It follows `steam_mcp_core::testing::InMemoryMemoryStore`
//! except where saving is concerned: a temporary memory is stored next to a
//! lasting one on the same subject instead of replacing it, and memories
//! past their expiry do not count toward the per-user limit.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use steam_mcp_core::memory::{
    MAX_MEMORIES_PER_USER, Memory, MemoryFilter, MemoryId, MemoryPatch, NewMemory,
    RecommendationLogEntry, SavedMemory, validate_text,
};
use steam_mcp_core::model::UnixSeconds;
use steam_mcp_core::ports::{Clock, MemoryStore};
use steam_mcp_core::{Error, Result, SteamId};

pub struct ReferenceMemoryStore<C> {
    clock: C,
    next_id: AtomicU64,
    /// Per user, in the order the memories were saved.
    memories: Mutex<HashMap<SteamId, Vec<Memory>>>,
    log: Mutex<HashMap<SteamId, Vec<RecommendationLogEntry>>>,
}

impl<C: Clock> ReferenceMemoryStore<C> {
    pub fn new(clock: C) -> Self {
        ReferenceMemoryStore {
            clock,
            next_id: AtomicU64::new(1),
            memories: Mutex::new(HashMap::new()),
            log: Mutex::new(HashMap::new()),
        }
    }
}

/// Whether `old` and a new memory with `rule_key` and `text` are about the
/// same subject: the same rule key, or for notes the same sentence.
fn same_subject(old: &Memory, rule_key: Option<&str>, text: &str) -> bool {
    match (rule_key, &old.rule) {
        (Some(key), Some(rule)) => rule.dedup_key() == key,
        (None, None) => old.text.eq_ignore_ascii_case(text),
        _ => false,
    }
}

#[async_trait]
impl<C: Clock> MemoryStore for ReferenceMemoryStore<C> {
    async fn list(&self, user: SteamId, filter: &MemoryFilter) -> Result<Vec<Memory>> {
        let now = self.clock.now();
        let query = filter.query.as_ref().map(|q| q.to_lowercase());
        let all = self.memories.lock().expect("lock");
        let saved = all.get(&user).map(Vec::as_slice).unwrap_or_default();
        // Newest first; among memories of one second, the later save first.
        let mut listed: Vec<(usize, &Memory)> = saved
            .iter()
            .enumerate()
            .filter(|(_, m)| filter.include_expired || m.is_active(now))
            .filter(|(_, m)| filter.kind.is_none_or(|k| m.kind() == k))
            .filter(|(_, m)| {
                query
                    .as_ref()
                    .is_none_or(|q| m.text.to_lowercase().contains(q))
            })
            .collect();
        listed.sort_by(|(a_index, a), (b_index, b)| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b_index.cmp(a_index))
        });
        Ok(listed.into_iter().map(|(_, m)| m.clone()).collect())
    }

    async fn get(&self, user: SteamId, id: &MemoryId) -> Result<Option<Memory>> {
        Ok(self
            .memories
            .lock()
            .expect("lock")
            .get(&user)
            .and_then(|saved| saved.iter().find(|m| &m.id == id).cloned()))
    }

    async fn save(&self, user: SteamId, new: NewMemory) -> Result<SavedMemory> {
        let text = validate_text(&new.text)?;
        let now = self.clock.now();
        let mut all = self.memories.lock().expect("lock");
        let saved = all.entry(user).or_default();

        let key = new.rule.as_ref().map(|rule| rule.dedup_key());
        // A lasting memory supersedes every memory on its subject. A
        // temporary one supersedes only temporary ones that expire no
        // later than it does; the others stay and count again once it
        // has expired.
        let superseded: Vec<usize> = saved
            .iter()
            .enumerate()
            .filter(|(_, old)| same_subject(old, key.as_deref(), &text))
            .filter(|(_, old)| match new.expires_at {
                None => true,
                Some(expires_at) => old.expires_at.is_some_and(|old| old <= expires_at),
            })
            .map(|(index, _)| index)
            .collect();
        // Reported as replaced: the lasting one if there was one,
        // otherwise the temporary one that would have counted longest
        // (the later save among equals).
        let replaced = superseded
            .iter()
            .max_by_key(|index| {
                let expires_at = saved[**index].expires_at;
                (expires_at.is_none(), expires_at, **index)
            })
            .map(|index| saved[*index].clone());
        for index in superseded.iter().rev() {
            saved.remove(*index);
        }

        if replaced.is_none() {
            // Only memories that still count are held against the limit;
            // lapsed ones make room when they fill it.
            let live = saved.iter().filter(|m| m.is_active(now)).count();
            if live >= MAX_MEMORIES_PER_USER {
                return Err(Error::InvalidInput(format!(
                    "memory limit of {MAX_MEMORIES_PER_USER} reached; forget some first"
                )));
            }
            if saved.len() >= MAX_MEMORIES_PER_USER {
                saved.retain(|m| m.is_active(now));
            }
        }

        let memory = Memory {
            id: MemoryId(format!(
                "ref_{:06}",
                self.next_id.fetch_add(1, Ordering::SeqCst)
            )),
            text,
            rule: new.rule,
            source: new.source,
            created_at: replaced.as_ref().map_or(now, |old| old.created_at),
            updated_at: now,
            expires_at: new.expires_at,
        };
        saved.push(memory.clone());
        Ok(SavedMemory { memory, replaced })
    }

    async fn update(
        &self,
        user: SteamId,
        id: &MemoryId,
        patch: MemoryPatch,
    ) -> Result<Option<Memory>> {
        let now = self.clock.now();
        let mut all = self.memories.lock().expect("lock");
        let Some(saved) = all.get_mut(&user) else {
            return Ok(None);
        };
        let Some(index) = saved.iter().position(|m| &m.id == id) else {
            return Ok(None);
        };
        let mut updated = saved[index].clone();
        if let Some(text) = patch.text {
            updated.text = validate_text(&text)?;
        }
        if let Some(rule) = patch.rule {
            updated.rule = rule;
        }
        if let Some(expires_at) = patch.expires_at {
            updated.expires_at = expires_at;
        }
        // Only one lasting memory may exist per subject; temporary ones
        // may sit next to it.
        if let Some(key) = updated
            .rule
            .as_ref()
            .filter(|_| updated.expires_at.is_none())
            .map(|rule| rule.dedup_key())
        {
            let clash = saved.iter().enumerate().any(|(other, m)| {
                other != index
                    && m.expires_at.is_none()
                    && m.rule.as_ref().is_some_and(|rule| rule.dedup_key() == key)
            });
            if clash {
                return Err(Error::InvalidInput(
                    "another memory already covers this subject; update or forget that one".into(),
                ));
            }
        }
        updated.updated_at = now;
        saved[index] = updated.clone();
        Ok(Some(updated))
    }

    async fn delete(&self, user: SteamId, id: &MemoryId) -> Result<Option<Memory>> {
        let mut all = self.memories.lock().expect("lock");
        let Some(saved) = all.get_mut(&user) else {
            return Ok(None);
        };
        Ok(saved
            .iter()
            .position(|m| &m.id == id)
            .map(|index| saved.remove(index)))
    }

    async fn delete_all(&self, user: SteamId) -> Result<u64> {
        self.log.lock().expect("lock").remove(&user);
        Ok(self
            .memories
            .lock()
            .expect("lock")
            .remove(&user)
            .map_or(0, |saved| saved.len() as u64))
    }

    async fn log_recommendations(
        &self,
        user: SteamId,
        entries: &[RecommendationLogEntry],
    ) -> Result<()> {
        self.log
            .lock()
            .expect("lock")
            .entry(user)
            .or_default()
            .extend_from_slice(entries);
        Ok(())
    }

    async fn recommendations_since(
        &self,
        user: SteamId,
        since: UnixSeconds,
    ) -> Result<Vec<RecommendationLogEntry>> {
        let mut entries: Vec<_> = self
            .log
            .lock()
            .expect("lock")
            .get(&user)
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter(|entry| entry.at >= since)
            .cloned()
            .collect();
        // Stable, so entries of one second stay in the order they were logged.
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.at));
        Ok(entries)
    }
}
