//! Generation of memory ids.

use steam_mcp_core::memory::MemoryId;
use steam_mcp_core::{Error, Result};

/// RFC 4648 base32 in lower case: unambiguous when read aloud or retyped,
/// and safe in URLs and tool arguments without escaping.
const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// 16 symbols of 5 bits each: 80 random bits.
const RANDOM_SYMBOLS: usize = 16;

const PREFIX: &str = "mem_";

/// Returns a fresh random memory id such as `mem_k3v7q2hdx4wa6ybn`.
///
/// Ids are random rather than sequential so that they reveal neither how
/// many memories exist nor in which order they were created, and cannot be
/// guessed across users. Uniqueness is enforced by the database; the caller
/// retries on the practically impossible collision.
pub(crate) fn new_memory_id() -> Result<MemoryId> {
    let mut random = [0u8; RANDOM_SYMBOLS];
    getrandom::fill(&mut random).map_err(|_| {
        Error::Storage("the operating system's random source is unavailable".to_owned())
    })?;
    let mut id = String::with_capacity(PREFIX.len() + RANDOM_SYMBOLS);
    id.push_str(PREFIX);
    // 256 is a multiple of 32, so masking a byte to 5 bits is unbiased.
    id.extend(
        random
            .iter()
            .map(|byte| char::from(ALPHABET[usize::from(byte & 0x1f)])),
    );
    Ok(MemoryId(id))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn ids_have_the_documented_shape() {
        let MemoryId(id) = new_memory_id().expect("random source");
        let random = id.strip_prefix("mem_").expect("prefix");
        assert_eq!(random.len(), 16);
        assert!(random.bytes().all(|b| ALPHABET.contains(&b)), "{id}");
    }

    #[test]
    fn ids_do_not_repeat() {
        let ids: HashSet<_> = (0..2_000)
            .map(|_| new_memory_id().expect("random source"))
            .collect();
        assert_eq!(ids.len(), 2_000);
    }
}
