//! Rate limits and caps with bounded memory.
//!
//! The limits exist to bound what an anonymous caller can make the server
//! do (database writes, sign-in round trips to Steam, metadata fetches,
//! log lines). Two rules shape all of them:
//!
//! - **They never refuse somebody who has shown something valid.** A
//!   request with a current access token, a refresh token that rotates, a
//!   code that redeems, or the cookie of a sign-in under way is served
//!   whatever anybody else did from the same address. Behind a proxy that
//!   does not report callers, every request comes from one address, and a
//!   limit that refused by address alone would let any stranger lock the
//!   owner out.
//! - **Running out of room is never a refusal.** When a table or a cap is
//!   full, the oldest entry makes room for the new one. A cap that refuses
//!   when full is a switch anybody can flip by filling it.
//!
//! [`RateLimiter`] is a fixed-window counter per caller. It is
//! deliberately simple: the burst a fixed window allows at its edge does
//! not matter for bounding work. Callers are counted by
//! [`CallerKey`]: an IPv4 address or an IPv6 /56.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};

use steam_mcp_core::model::UnixSeconds;
use steam_mcp_core::ports::Clock;

use crate::http::client_ip::CallerKey;

/// How many requests one caller may make in one window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rule {
    pub max: u32,
    pub window_seconds: u32,
}

impl Rule {
    pub const fn per_minute(max: u32) -> Self {
        Rule {
            max,
            window_seconds: 60,
        }
    }
}

/// The limits of the authorization server. [`Limits::default`] is what
/// the binary runs with; tests lower them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// `/authorize`: each request may create a pending authorization and
    /// fetch a client metadata document.
    pub authorize: Rule,
    /// Requests to the sign-in callback, the consent page and the decision
    /// that do not belong to a sign-in of the browser that sends them.
    pub login: Rule,
    /// `/register`.
    pub register: Rule,
    /// Requests to `/token` and `/revoke` that fail.
    pub token: Rule,
    /// Bearer tokens presented to `/mcp` that turned out to be invalid.
    pub failed_bearer: Rule,
    /// Client metadata documents one caller may make the server fetch.
    /// Not applied when callers cannot be told apart.
    pub metadata_fetches_per_caller: Rule,
    /// Client metadata documents fetched, over all callers.
    pub metadata_fetches: Rule,
    /// Authorizations that may be waiting for a sign-in at once, over all
    /// callers. One more replaces the oldest.
    pub max_pending_authorizations: usize,
    /// And for one caller. Not applied when callers cannot be told apart.
    pub max_pending_per_caller: usize,
    /// Callers tracked per limit. One more replaces the oldest.
    pub max_tracked_callers: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            authorize: Rule::per_minute(30),
            login: Rule::per_minute(60),
            register: Rule::per_minute(20),
            token: Rule::per_minute(60),
            failed_bearer: Rule::per_minute(20),
            metadata_fetches_per_caller: Rule::per_minute(10),
            metadata_fetches: Rule::per_minute(120),
            max_pending_authorizations: 10_000,
            max_pending_per_caller: 20,
            max_tracked_callers: 10_000,
        }
    }
}

/// The caller is over a limit; how many seconds until the window ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limited {
    pub retry_after_seconds: u32,
}

#[derive(Debug, Clone, Copy)]
struct Window {
    started: UnixSeconds,
    count: u32,
    /// Order of creation, to find the oldest window among equals.
    serial: u64,
}

#[derive(Default)]
struct Windows {
    by_caller: HashMap<CallerKey, Window>,
    next_serial: u64,
}

/// One limit, counted per caller.
pub(crate) struct RateLimiter {
    rule: Rule,
    max_callers: usize,
    clock: Arc<dyn Clock>,
    windows: Mutex<Windows>,
}

impl RateLimiter {
    pub(crate) fn new(rule: Rule, max_callers: usize, clock: Arc<dyn Clock>) -> Self {
        RateLimiter {
            rule,
            max_callers: max_callers.max(1),
            clock,
            windows: Mutex::new(Windows::default()),
        }
    }

    /// Counts one request by `caller`, or refuses it when the caller has
    /// used up the window.
    ///
    /// A caller is only ever refused for its own count. When the table is
    /// full, the window that started longest ago is dropped to make room.
    /// Its caller starts afresh, which at worst lets somebody who can come
    /// from more addresses than the table holds exceed a limit they could
    /// exceed anyway by using those addresses.
    pub(crate) fn hit(&self, caller: IpAddr) -> Result<(), Limited> {
        let now = self.clock.now();
        let key = CallerKey::from(caller);
        let mut windows = self.lock();
        if let Some(window) = windows
            .by_caller
            .get_mut(&key)
            .filter(|window| self.is_live(window, now))
        {
            if window.count >= self.rule.max {
                return Err(self.limited(window, now));
            }
            window.count += 1;
            return Ok(());
        }
        if self.rule.max == 0 {
            return Err(Limited {
                retry_after_seconds: self.rule.window_seconds,
            });
        }
        if !windows.by_caller.contains_key(&key) && windows.by_caller.len() >= self.max_callers {
            windows
                .by_caller
                .retain(|_, window| self.is_live(window, now));
            if windows.by_caller.len() >= self.max_callers {
                let oldest = windows
                    .by_caller
                    .iter()
                    .min_by_key(|(_, window)| window.serial)
                    .map(|(key, _)| *key);
                if let Some(oldest) = oldest {
                    windows.by_caller.remove(&oldest);
                }
            }
        }
        let serial = windows.next_serial;
        windows.next_serial += 1;
        windows.by_caller.insert(
            key,
            Window {
                started: now,
                count: 1,
                serial,
            },
        );
        Ok(())
    }

    /// A window counts from its first request for `window_seconds`. A
    /// clock that went backwards ends it, so a caller cannot stay blocked
    /// for longer than one window by any clock adjustment.
    fn is_live(&self, window: &Window, now: UnixSeconds) -> bool {
        now >= window.started && now - window.started < i64::from(self.rule.window_seconds)
    }

    fn limited(&self, window: &Window, now: UnixSeconds) -> Limited {
        let ends = window.started + i64::from(self.rule.window_seconds);
        Limited {
            retry_after_seconds: u32::try_from(ends - now).unwrap_or(1).max(1),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Windows> {
        // Nothing panics while the lock is held, so a poisoned lock still
        // guards a consistent table.
        self.windows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.lock().by_caller.len()
    }
}

struct PendingEntry {
    expires_at: UnixSeconds,
    caller: CallerKey,
    /// Order of creation.
    serial: u64,
    /// Whether the user has come back from Steam: the one confirmation
    /// with Steam this authorization gets has been started.
    returned_from_steam: bool,
}

#[derive(Default)]
struct Pending {
    by_id: HashMap<String, PendingEntry>,
    next_serial: u64,
}

impl Pending {
    /// Removes the entry that is cheapest to lose among those `matching`:
    /// the oldest one nobody has come back from Steam for, and only when
    /// there is none, the oldest of the others. Somebody who is on the
    /// consent page has typed a password and maybe a second factor;
    /// somebody who has not come back yet has at most clicked a link, and
    /// most such entries are nobody at all.
    fn evict_one(&mut self, matching: impl Fn(&PendingEntry) -> bool) -> Option<String> {
        let victim = self
            .by_id
            .iter()
            .filter(|(_, entry)| matching(entry))
            .min_by_key(|(_, entry)| (entry.returned_from_steam, entry.serial))
            .map(|(id, _)| id.clone())?;
        self.by_id.remove(&victim);
        Some(victim)
    }
}

/// Bounds the authorizations that are waiting for a sign-in.
///
/// The auth store keeps pending authorizations until they expire, and
/// every anonymous `/authorize` request creates one. This caps how many
/// exist at once, in total and (where callers can be told apart) per
/// caller. A new one is never refused: when a cap is reached, the oldest
/// one that has not come back from Steam is ended instead. To push out a
/// sign-in that is under way, an attacker therefore has to start as many
/// as the cap holds while the user is at Steam, from their own address
/// when the per-caller cap applies; filling the cap once achieves
/// nothing.
///
/// It also hands out the single attempt each authorization has to confirm
/// a sign-in with Steam. The confirmation goes through a budget shared by
/// all users (Steam throttles it), so a caller must not be able to spend
/// it faster than they can start authorizations.
///
/// The gauge lives in memory. After a restart, authorizations started
/// before it are unknown here and have to be started again.
pub(crate) struct PendingGauge {
    cap: usize,
    cap_per_caller: Option<usize>,
    clock: Arc<dyn Clock>,
    pending: Mutex<Pending>,
}

impl PendingGauge {
    /// `cap_per_caller` is `None` when requests cannot be told apart by
    /// address: a cap per caller would then be a much smaller cap for
    /// everybody, filled by anybody.
    pub(crate) fn new(cap: usize, cap_per_caller: Option<usize>, clock: Arc<dyn Clock>) -> Self {
        PendingGauge {
            cap: cap.max(1),
            cap_per_caller: cap_per_caller.map(|cap| cap.max(1)),
            clock,
            pending: Mutex::new(Pending::default()),
        }
    }

    /// Makes room for a new pending authorization until `expires_at` and
    /// records it. Returns the authorizations that had to end for it; the
    /// caller removes them from the store.
    #[must_use]
    pub(crate) fn reserve(&self, id: &str, caller: IpAddr, expires_at: UnixSeconds) -> Vec<String> {
        let now = self.clock.now();
        let caller = CallerKey::from(caller);
        let mut pending = self.lock();
        pending.by_id.retain(|_, entry| entry.expires_at > now);
        let mut evicted = Vec::new();
        if let Some(cap_per_caller) = self.cap_per_caller {
            let of_caller = |entry: &PendingEntry| entry.caller == caller;
            let mut count = pending.by_id.values().filter(|e| of_caller(e)).count();
            while count >= cap_per_caller {
                match pending.evict_one(of_caller) {
                    Some(id) => evicted.push(id),
                    None => break,
                }
                count -= 1;
            }
        }
        while pending.by_id.len() >= self.cap {
            match pending.evict_one(|_| true) {
                Some(id) => evicted.push(id),
                None => break,
            }
        }
        let serial = pending.next_serial;
        pending.next_serial += 1;
        pending.by_id.insert(
            id.to_owned(),
            PendingEntry {
                expires_at,
                caller,
                serial,
                returned_from_steam: false,
            },
        );
        evicted
    }

    /// Claims the one confirmation with Steam that authorization `id`
    /// gets. `false` when it was claimed before, or when the authorization
    /// is not known here (it expired, ended, or made room for another).
    pub(crate) fn start_verification(&self, id: &str) -> bool {
        let now = self.clock.now();
        match self.lock().by_id.get_mut(id) {
            Some(entry) if entry.expires_at > now && !entry.returned_from_steam => {
                entry.returned_from_steam = true;
                true
            }
            _ => false,
        }
    }

    /// Frees the slot of an authorization that was completed or abandoned.
    pub(crate) fn release(&self, id: &str) {
        self.lock().by_id.remove(id);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    fn holds(&self, id: &str) -> bool {
        self.lock().by_id.contains_key(id)
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::sync::atomic::{AtomicI64, Ordering};

    use super::*;

    struct TestClock(AtomicI64);

    impl Clock for TestClock {
        fn now(&self) -> UnixSeconds {
            self.0.load(Ordering::SeqCst)
        }
    }

    fn clock() -> Arc<TestClock> {
        Arc::new(TestClock(AtomicI64::new(1_000_000)))
    }

    fn v4(last: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(203, 0, 113, last))
    }

    #[test]
    fn a_caller_gets_its_quota_per_window() {
        let clock = clock();
        let limiter = RateLimiter::new(Rule::per_minute(3), 100, clock.clone());
        for _ in 0..3 {
            assert_eq!(limiter.hit(v4(1)), Ok(()));
        }
        assert_eq!(
            limiter.hit(v4(1)),
            Err(Limited {
                retry_after_seconds: 60
            })
        );
        clock.0.fetch_add(45, Ordering::SeqCst);
        assert_eq!(
            limiter.hit(v4(1)),
            Err(Limited {
                retry_after_seconds: 15
            })
        );
        // Other callers are unaffected.
        assert_eq!(limiter.hit(v4(2)), Ok(()));
        // The window ends 60 seconds after its first request.
        clock.0.fetch_add(15, Ordering::SeqCst);
        assert_eq!(limiter.hit(v4(1)), Ok(()));
    }

    #[test]
    fn refused_requests_do_not_extend_the_block() {
        let clock = clock();
        let limiter = RateLimiter::new(Rule::per_minute(1), 100, clock.clone());
        assert_eq!(limiter.hit(v4(1)), Ok(()));
        for _ in 0..50 {
            clock.0.fetch_add(1, Ordering::SeqCst);
            assert!(limiter.hit(v4(1)).is_err());
        }
        clock.0.fetch_add(10, Ordering::SeqCst);
        assert_eq!(limiter.hit(v4(1)), Ok(()));
    }

    #[test]
    fn a_clock_that_goes_backwards_does_not_block_forever() {
        let clock = clock();
        let limiter = RateLimiter::new(Rule::per_minute(1), 100, clock.clone());
        assert_eq!(limiter.hit(v4(1)), Ok(()));
        clock.0.fetch_sub(10_000, Ordering::SeqCst);
        assert_eq!(limiter.hit(v4(1)), Ok(()));
    }

    #[test]
    fn ipv6_is_counted_per_subscriber_prefix() {
        let limiter = RateLimiter::new(Rule::per_minute(2), 100, clock());
        // 2001:db8:1:20xx::/56 is one home line, whatever its /64s.
        let host = |subnet: u16, suffix: u16| {
            IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, subnet, 0, 0, 0, suffix))
        };
        assert_eq!(limiter.hit(host(0x2000, 1)), Ok(()));
        assert_eq!(limiter.hit(host(0x2001, 2)), Ok(()));
        assert!(
            limiter.hit(host(0x20ff, 3)).is_err(),
            "same /56, same quota"
        );
        assert_eq!(limiter.hit(host(0x2100, 1)), Ok(()), "the next /56");
        assert_eq!(limiter.tracked(), 2);
    }

    #[test]
    fn mapped_addresses_share_the_ipv4_quota() {
        let limiter = RateLimiter::new(Rule::per_minute(1), 100, clock());
        let mapped = IpAddr::V6(Ipv4Addr::new(203, 0, 113, 1).to_ipv6_mapped());
        assert_eq!(limiter.hit(v4(1)), Ok(()));
        assert!(limiter.hit(mapped).is_err());
    }

    #[test]
    fn a_full_table_makes_room_and_refuses_nobody_for_it() {
        let clock = clock();
        let limiter = RateLimiter::new(Rule::per_minute(2), 3, clock.clone());
        for caller in 1..=3 {
            assert_eq!(limiter.hit(v4(caller)), Ok(()));
        }
        // A fourth caller is served; the oldest window made room.
        assert_eq!(limiter.hit(v4(4)), Ok(()), "a new caller is never refused");
        assert_eq!(limiter.tracked(), 3);
        // Callers that are tracked keep their count: 2 used one, 4 used one.
        assert_eq!(limiter.hit(v4(2)), Ok(()));
        assert!(limiter.hit(v4(2)).is_err(), "its own limit still holds");
        assert_eq!(limiter.hit(v4(4)), Ok(()));
        assert!(limiter.hit(v4(4)).is_err());
        // However many strangers pass through, each is served.
        for caller in 10..200 {
            assert_eq!(limiter.hit(v4(caller)), Ok(()), "{caller}");
        }
        assert_eq!(limiter.tracked(), 3);
        // Lapsed windows go first.
        clock.0.fetch_add(60, Ordering::SeqCst);
        assert_eq!(limiter.hit(v4(1)), Ok(()));
        assert_eq!(limiter.tracked(), 1);
    }

    #[test]
    fn a_zero_quota_refuses_everything() {
        let limiter = RateLimiter::new(Rule::per_minute(0), 100, clock());
        assert!(limiter.hit(v4(1)).is_err());
        assert_eq!(limiter.tracked(), 0);
    }

    #[test]
    fn a_new_sign_in_is_never_refused_and_replaces_the_oldest_unreturned_one() {
        let clock = clock();
        let now = clock.now();
        let gauge = PendingGauge::new(3, None, clock.clone());
        assert!(gauge.reserve("a", v4(1), now + 600).is_empty());
        assert!(gauge.reserve("b", v4(1), now + 600).is_empty());
        assert!(gauge.reserve("c", v4(1), now + 600).is_empty());
        // "a" is the oldest, but its user is back from Steam.
        assert!(gauge.start_verification("a"));
        assert_eq!(gauge.reserve("d", v4(2), now + 600), ["b"]);
        assert_eq!(gauge.reserve("e", v4(2), now + 600), ["c"]);
        assert_eq!(gauge.reserve("f", v4(2), now + 600), ["d"]);
        assert!(gauge.holds("a") && gauge.holds("e") && gauge.holds("f"));
        // An ended one cannot be verified any more.
        assert!(!gauge.start_verification("b"));
        // Only when everybody is back from Steam does one of those go.
        assert!(gauge.start_verification("e"));
        assert!(gauge.start_verification("f"));
        assert_eq!(gauge.reserve("g", v4(3), now + 600), ["a"]);
    }

    #[test]
    fn completed_and_expired_sign_ins_free_their_slots() {
        let clock = clock();
        let now = clock.now();
        let gauge = PendingGauge::new(2, None, clock.clone());
        assert!(gauge.reserve("a", v4(1), now + 600).is_empty());
        assert!(gauge.reserve("b", v4(2), now + 300).is_empty());
        gauge.release("a");
        assert!(gauge.reserve("c", v4(3), now + 600).is_empty());
        clock.0.fetch_add(300, Ordering::SeqCst);
        assert!(
            gauge.reserve("d", v4(4), now + 900).is_empty(),
            "b expired and made room"
        );
        assert!(gauge.holds("c") && gauge.holds("d") && !gauge.holds("b"));
    }

    #[test]
    fn one_caller_replaces_only_its_own_sign_ins() {
        let clock = clock();
        let now = clock.now();
        let gauge = PendingGauge::new(10, Some(2), clock.clone());
        assert!(gauge.reserve("victim", v4(9), now + 600).is_empty());
        assert!(gauge.reserve("a", v4(1), now + 600).is_empty());
        assert!(gauge.reserve("b", v4(1), now + 600).is_empty());
        assert_eq!(gauge.reserve("c", v4(1), now + 600), ["a"]);
        assert_eq!(gauge.reserve("d", v4(1), now + 600), ["b"]);
        for n in 0..50 {
            let evicted = gauge.reserve(&format!("flood-{n}"), v4(1), now + 600);
            assert_eq!(evicted.len(), 1);
            assert_ne!(evicted[0], "victim");
        }
        assert!(gauge.holds("victim"));
        // The same without a cap per caller: only the total counts.
        let shared = PendingGauge::new(3, None, clock.clone());
        for id in ["a", "b", "c"] {
            assert!(shared.reserve(id, v4(1), now + 600).is_empty());
        }
        assert_eq!(shared.reserve("d", v4(1), now + 600), ["a"]);
    }

    #[test]
    fn each_pending_authorization_gets_one_verification() {
        let clock = clock();
        let now = clock.now();
        let gauge = PendingGauge::new(10, Some(10), clock.clone());
        assert!(!gauge.start_verification("unknown"));
        assert!(gauge.reserve("a", v4(1), now + 600).is_empty());
        assert!(gauge.start_verification("a"));
        assert!(!gauge.start_verification("a"), "only once");
        assert!(gauge.reserve("b", v4(1), now + 600).is_empty());
        clock.0.fetch_add(600, Ordering::SeqCst);
        assert!(!gauge.start_verification("b"), "not after it expired");
        gauge.release("a");
        assert!(!gauge.start_verification("a"));
    }
}
