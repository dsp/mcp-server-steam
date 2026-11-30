//! Rate limits with bounded memory.
//!
//! A fixed-window counter per client address. It is deliberately simple:
//! the limits exist to bound what an anonymous caller can make the server
//! do (database writes, sign-in round trips to Steam, metadata fetches,
//! log lines), not to shape traffic, so the burst a fixed window allows at
//! its edge does not matter.
//!
//! Memory is bounded twice over: IPv6 callers are counted per /64, which
//! is what one subscriber controls, and the table has a hard cap. When the
//! cap is reached and no window has lapsed, callers not yet in the table
//! are refused, which fails closed for the duration of one window.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};

use steam_mcp_core::model::UnixSeconds;
use steam_mcp_core::ports::Clock;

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
    /// The sign-in callback, the consent page and the decision: three
    /// requests per honest sign-in.
    pub login: Rule,
    /// `/register`.
    pub register: Rule,
    /// `/token` and `/revoke`.
    pub token: Rule,
    /// Bearer tokens presented to `/mcp` that turned out to be invalid.
    pub failed_bearer: Rule,
    /// Client metadata documents fetched, over all callers.
    pub metadata_fetches: Rule,
    /// Authorizations that may be waiting for a sign-in at once, over all
    /// callers.
    pub max_pending_authorizations: usize,
    /// And for one caller.
    pub max_pending_per_caller: usize,
    /// Callers tracked per limit before new ones are refused.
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
            metadata_fetches: Rule::per_minute(30),
            max_pending_authorizations: 1_000,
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

/// What a caller is counted under: an IPv4 address, or the /64 of an IPv6
/// address. IPv4-mapped IPv6 addresses count as their IPv4 address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CallerKey {
    V4([u8; 4]),
    V6Prefix([u8; 8]),
}

impl From<IpAddr> for CallerKey {
    fn from(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(v4) => CallerKey::V4(v4.octets()),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => CallerKey::V4(v4.octets()),
                None => {
                    let mut prefix = [0u8; 8];
                    prefix.copy_from_slice(&v6.octets()[..8]);
                    CallerKey::V6Prefix(prefix)
                }
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Window {
    started: UnixSeconds,
    count: u32,
}

/// One limit, counted per caller.
pub(crate) struct RateLimiter {
    rule: Rule,
    max_callers: usize,
    clock: Arc<dyn Clock>,
    windows: Mutex<HashMap<CallerKey, Window>>,
}

impl RateLimiter {
    pub(crate) fn new(rule: Rule, max_callers: usize, clock: Arc<dyn Clock>) -> Self {
        RateLimiter {
            rule,
            max_callers: max_callers.max(1),
            clock,
            windows: Mutex::new(HashMap::new()),
        }
    }

    /// Counts one request by `caller`, or refuses it when the caller has
    /// used up the window.
    pub(crate) fn hit(&self, caller: IpAddr) -> Result<(), Limited> {
        let now = self.clock.now();
        let key = CallerKey::from(caller);
        let mut windows = self.lock();
        if let Some(window) = windows.get_mut(&key).filter(|w| self.is_live(w, now)) {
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
        if windows.len() >= self.max_callers {
            windows.retain(|_, window| self.is_live(window, now));
            if windows.len() >= self.max_callers {
                return Err(Limited {
                    retry_after_seconds: self.rule.window_seconds,
                });
            }
        }
        windows.insert(
            key,
            Window {
                started: now,
                count: 1,
            },
        );
        Ok(())
    }

    /// Whether `caller` has used up its window, without counting anything.
    pub(crate) fn is_exhausted(&self, caller: IpAddr) -> Option<Limited> {
        let now = self.clock.now();
        let windows = self.lock();
        windows
            .get(&CallerKey::from(caller))
            .filter(|window| self.is_live(window, now) && window.count >= self.rule.max)
            .map(|window| self.limited(window, now))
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

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<CallerKey, Window>> {
        // Nothing panics while the lock is held, so a poisoned lock still
        // guards a consistent table.
        self.windows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.lock().len()
    }
}

/// Why a new pending authorization was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingFull {
    /// This caller already has as many sign-ins in progress as one caller
    /// may have.
    Caller,
    /// The server as a whole has.
    Server,
}

struct PendingEntry {
    expires_at: UnixSeconds,
    caller: CallerKey,
    /// Whether the one confirmation with Steam this authorization gets
    /// has been started.
    verification_started: bool,
}

/// Bounds the authorizations that are waiting for a sign-in.
///
/// The auth store keeps pending authorizations until they expire, and
/// every anonymous `/authorize` request creates one. This caps how many
/// exist at once, per caller and in total, so neither one address nor
/// many can grow the table without limit, and one address cannot use up
/// the total on its own.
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
    cap_per_caller: usize,
    clock: Arc<dyn Clock>,
    pending: Mutex<HashMap<String, PendingEntry>>,
}

impl PendingGauge {
    pub(crate) fn new(cap: usize, cap_per_caller: usize, clock: Arc<dyn Clock>) -> Self {
        PendingGauge {
            cap,
            cap_per_caller,
            clock,
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// Reserves a slot for a new pending authorization until `expires_at`.
    pub(crate) fn reserve(
        &self,
        id: &str,
        caller: IpAddr,
        expires_at: UnixSeconds,
    ) -> Result<(), PendingFull> {
        let now = self.clock.now();
        let caller = CallerKey::from(caller);
        let mut pending = self.lock();
        pending.retain(|_, entry| entry.expires_at > now);
        if pending.len() >= self.cap {
            return Err(PendingFull::Server);
        }
        let by_caller = pending
            .values()
            .filter(|entry| entry.caller == caller)
            .count();
        if by_caller >= self.cap_per_caller {
            return Err(PendingFull::Caller);
        }
        pending.insert(
            id.to_owned(),
            PendingEntry {
                expires_at,
                caller,
                verification_started: false,
            },
        );
        Ok(())
    }

    /// Claims the one confirmation with Steam that authorization `id`
    /// gets. `false` when it was claimed before, or when the authorization
    /// is not known here.
    pub(crate) fn start_verification(&self, id: &str) -> bool {
        let now = self.clock.now();
        match self.lock().get_mut(id) {
            Some(entry) if entry.expires_at > now && !entry.verification_started => {
                entry.verification_started = true;
                true
            }
            _ => false,
        }
    }

    /// Frees the slot of an authorization that was completed or abandoned.
    pub(crate) fn release(&self, id: &str) {
        self.lock().remove(id);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, PendingEntry>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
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
            limiter.is_exhausted(v4(1)).map(|l| l.retry_after_seconds),
            Some(60)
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
        assert_eq!(limiter.is_exhausted(v4(2)), None);
        // The window ends 60 seconds after its first request.
        clock.0.fetch_add(15, Ordering::SeqCst);
        assert_eq!(limiter.is_exhausted(v4(1)), None);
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
        let host = |suffix: u16| IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 0, 0, 0, suffix));
        assert_eq!(limiter.hit(host(1)), Ok(()));
        assert_eq!(limiter.hit(host(2)), Ok(()));
        assert!(limiter.hit(host(3)).is_err(), "same /64, same quota");
        let neighbour = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 3, 0, 0, 0, 1));
        assert_eq!(limiter.hit(neighbour), Ok(()));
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
    fn the_table_is_bounded_and_fails_closed_when_full() {
        let clock = clock();
        let limiter = RateLimiter::new(Rule::per_minute(5), 3, clock.clone());
        for caller in 1..=3 {
            assert_eq!(limiter.hit(v4(caller)), Ok(()));
        }
        assert!(limiter.hit(v4(4)).is_err(), "no room for a new caller");
        assert_eq!(limiter.hit(v4(1)), Ok(()), "known callers keep their quota");
        assert_eq!(limiter.tracked(), 3);
        // Lapsed windows make room again.
        clock.0.fetch_add(60, Ordering::SeqCst);
        assert_eq!(limiter.hit(v4(4)), Ok(()));
        assert_eq!(limiter.tracked(), 1);
    }

    #[test]
    fn a_zero_quota_refuses_everything() {
        let limiter = RateLimiter::new(Rule::per_minute(0), 100, clock());
        assert!(limiter.hit(v4(1)).is_err());
        assert_eq!(limiter.tracked(), 0);
    }

    #[test]
    fn pending_authorizations_are_capped_until_they_end() {
        let clock = clock();
        let now = clock.now();
        let gauge = PendingGauge::new(2, 2, clock.clone());
        assert_eq!(gauge.reserve("a", v4(1), now + 600), Ok(()));
        assert_eq!(gauge.reserve("b", v4(2), now + 300), Ok(()));
        assert_eq!(
            gauge.reserve("c", v4(3), now + 600),
            Err(PendingFull::Server)
        );
        gauge.release("a");
        assert_eq!(
            gauge.reserve("c", v4(3), now + 600),
            Ok(()),
            "a completed one frees its slot"
        );
        assert_eq!(
            gauge.reserve("d", v4(4), now + 600),
            Err(PendingFull::Server)
        );
        clock.0.fetch_add(300, Ordering::SeqCst);
        assert_eq!(
            gauge.reserve("d", v4(4), now + 900),
            Ok(()),
            "an expired one frees its slot"
        );
    }

    #[test]
    fn one_caller_cannot_take_every_pending_slot() {
        let clock = clock();
        let now = clock.now();
        let gauge = PendingGauge::new(10, 2, clock.clone());
        assert_eq!(gauge.reserve("a", v4(1), now + 600), Ok(()));
        assert_eq!(gauge.reserve("b", v4(1), now + 600), Ok(()));
        assert_eq!(
            gauge.reserve("c", v4(1), now + 600),
            Err(PendingFull::Caller)
        );
        assert_eq!(gauge.reserve("c", v4(2), now + 600), Ok(()));
        gauge.release("a");
        assert_eq!(gauge.reserve("d", v4(1), now + 600), Ok(()));
    }

    #[test]
    fn each_pending_authorization_gets_one_verification() {
        let clock = clock();
        let now = clock.now();
        let gauge = PendingGauge::new(10, 10, clock.clone());
        assert!(!gauge.start_verification("unknown"));
        assert_eq!(gauge.reserve("a", v4(1), now + 600), Ok(()));
        assert!(gauge.start_verification("a"));
        assert!(!gauge.start_verification("a"), "only once");
        assert_eq!(gauge.reserve("b", v4(1), now + 600), Ok(()));
        clock.0.fetch_add(600, Ordering::SeqCst);
        assert!(!gauge.start_verification("b"), "not after it expired");
        gauge.release("a");
        assert!(!gauge.start_verification("a"));
    }
}
