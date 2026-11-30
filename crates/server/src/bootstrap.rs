//! The composition root: where the server meets the outside world.
//!
//! Everything else in this crate works against [`Advisor`] and never learns
//! what is behind it. This module is the one place that builds the real
//! thing from a [`Config`]: Steam and price clients, storage under
//! `config.data_dir`, the advisor on top, and the configured account as a
//! [`SteamId`] (a vanity name costs one Steam Web API call, made here).
//!
//! [`build_services_with`] takes [`Overrides`] for the few things a test
//! of the whole composition has to replace: where the upstream services
//! live, how patiently they are asked, and the clock.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use steam_mcp_client::openid::{OpenIdVerifier, STEAM_OPENID_ENDPOINT};
use steam_mcp_client::{BaseUrls, SteamClients};
use steam_mcp_core::advisor::Advisor;
use steam_mcp_core::ports::{Clock, KeyValueCache, MemoryStore, PlayerData, SystemClock};
use steam_mcp_core::{AdvisorConfig, Error, SteamAdvisor, SteamId};
use steam_mcp_storage::{AuthStore, Database, SqliteAuthStore, SqliteCache, SqliteMemoryStore};
use url::Url;

use crate::config::{AuthSetting, Config, Transport, UserRef};
use crate::http::oauth::cimd::{GuardedFetcher, MetadataFetcher};
use crate::http::oauth::ratelimit::Limits;
use crate::http::oauth::{LoginPolicy, OAuthParts, OAuthServer};
use crate::http::origin::PublicUrl;
use crate::identity::PendingUser;
use crate::maintenance::Maintenance;

/// File name of the SQLite database inside the data directory.
const DATABASE_FILE: &str = "steam.db";

/// Wait before the first repeated lookup of a vanity name that could not
/// be resolved at startup. Doubles after every failure, up to
/// [`VANITY_RETRY_MAX`].
const VANITY_RETRY_FIRST: Duration = Duration::from_secs(2);
const VANITY_RETRY_MAX: Duration = Duration::from_secs(60);

/// What a test of the whole composition replaces. The default is the real
/// world: Steam's hosts and the wall clock.
#[derive(Clone)]
pub struct Overrides {
    /// Where the Steam Web API, the Steam store and IsThereAnyDeal live.
    pub base_urls: BaseUrls,
    pub clock: Arc<dyn Clock>,
    /// Stands in for Steam's OpenID endpoint: browsers are sent there to
    /// sign in, and sign-ins are confirmed there.
    #[cfg(any(test, feature = "testing"))]
    pub openid_endpoint: Option<Url>,
    /// Replaces the guarded HTTPS fetch of client metadata documents.
    #[cfg(any(test, feature = "testing"))]
    pub metadata_fetcher: Option<Arc<dyn MetadataFetcher>>,
    /// Replaces the default rate limits of the authorization server.
    #[cfg(any(test, feature = "testing"))]
    pub oauth_limits: Option<Limits>,
    /// Replaces the timeouts and the retry policy of the Steam clients, so
    /// that a test of a failing upstream does not sit out real backoffs.
    #[cfg(any(test, feature = "testing"))]
    pub http: Option<steam_mcp_client::HttpConfig>,
    /// Replaces the client-side rate limits of the Steam clients.
    #[cfg(any(test, feature = "testing"))]
    pub rate_limits: Option<steam_mcp_client::RateLimits>,
}

impl Default for Overrides {
    fn default() -> Self {
        Overrides {
            base_urls: BaseUrls::default(),
            clock: Arc::new(SystemClock),
            #[cfg(any(test, feature = "testing"))]
            openid_endpoint: None,
            #[cfg(any(test, feature = "testing"))]
            metadata_fetcher: None,
            #[cfg(any(test, feature = "testing"))]
            oauth_limits: None,
            #[cfg(any(test, feature = "testing"))]
            http: None,
            #[cfg(any(test, feature = "testing"))]
            rate_limits: None,
        }
    }
}

/// The account of `STEAM_ID`, as far as it is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfiguredUser {
    /// No account was configured (`http --auth oauth` only).
    Absent,
    Known(SteamId),
    /// A vanity name that Steam could not be asked about yet. A background
    /// task keeps trying and fills it in.
    Pending(PendingUser),
}

impl ConfiguredUser {
    /// The account, when there is one and it is known by now.
    pub fn known(&self) -> Option<SteamId> {
        match self {
            ConfiguredUser::Absent => None,
            ConfiguredUser::Known(user) => Some(*user),
            ConfiguredUser::Pending(pending) => pending.get(),
        }
    }
}

/// What the outside world contributes to a running server.
pub struct Backend {
    /// The domain service, wired to Steam and to local storage.
    pub advisor: Arc<dyn Advisor>,
    /// The configured account, with a vanity name resolved when Steam
    /// could be reached.
    pub user: ConfiguredUser,
    /// Account data straight from Steam, for the sign-in flow.
    pub players: Arc<dyn PlayerData>,
    /// OAuth clients, codes and tokens.
    pub auth_store: Arc<dyn AuthStore>,
    /// Kept so the maintenance task can purge expired rows.
    pub memory_store: Arc<SqliteMemoryStore>,
    /// Kept so the maintenance task can purge expired rows.
    pub cache: Arc<SqliteCache>,
    pub clock: Arc<dyn Clock>,
    /// Test replacements for the authorization server; all `None` in a
    /// normal build.
    openid_endpoint: Option<Url>,
    metadata_fetcher: Option<Arc<dyn MetadataFetcher>>,
    oauth_limits: Option<Limits>,
}

impl Backend {
    /// The authorization server of `--auth oauth` on this backend.
    /// `callers_are_told_apart` says whether the address a request is
    /// counted under identifies its caller (a proxy reports it).
    pub fn oauth_server(
        &self,
        public_url: PublicUrl,
        policy: LoginPolicy,
        callers_are_told_apart: bool,
    ) -> anyhow::Result<Arc<OAuthServer>> {
        let steam_login_endpoint = match &self.openid_endpoint {
            Some(endpoint) => endpoint.clone(),
            None => Url::parse(STEAM_OPENID_ENDPOINT).context("the Steam OpenID endpoint")?,
        };
        let metadata_fetcher = match &self.metadata_fetcher {
            Some(fetcher) => fetcher.clone(),
            None => Arc::new(GuardedFetcher::system()),
        };
        let parts = OAuthParts {
            public_url,
            policy,
            store: self.auth_store.clone(),
            players: self.players.clone(),
            clock: self.clock.clone(),
            verifier: verifier(self.openid_endpoint.as_ref(), self.clock.clone())
                .context("cannot set up the Steam sign-in check")?,
            steam_login_endpoint,
            metadata_fetcher,
            limits: self.oauth_limits.unwrap_or_default(),
            callers_are_told_apart,
        };
        Ok(OAuthServer::new(parts)?)
    }

    /// The task that removes expired rows from every store.
    pub fn maintenance(&self) -> Maintenance {
        Maintenance {
            auth_store: self.auth_store.clone(),
            memory_store: self.memory_store.clone(),
            cache: self.cache.clone(),
            clock: self.clock.clone(),
        }
    }
}

/// The check of sign-ins against Steam, or against the endpoint a test
/// put in its place.
fn verifier(endpoint: Option<&Url>, clock: Arc<dyn Clock>) -> Result<OpenIdVerifier, Error> {
    #[cfg(any(test, feature = "testing"))]
    if let Some(endpoint) = endpoint {
        return OpenIdVerifier::with_endpoint_for_tests(endpoint.clone(), clock);
    }
    // Without the test seam compiled in there is only Steam.
    let _ = endpoint;
    OpenIdVerifier::new(clock)
}

/// Builds the backend for `config`: opens (or creates) the database, wires
/// the Steam clients to its cache, and resolves the configured account.
pub async fn build_services(config: &Config) -> anyhow::Result<Backend> {
    build_services_with(config, Overrides::default()).await
}

/// [`build_services`] with parts of the outside world replaced.
pub async fn build_services_with(config: &Config, overrides: Overrides) -> anyhow::Result<Backend> {
    let clock = overrides.clock.clone();

    let database_path = config.data_dir.join(DATABASE_FILE);
    let database = Database::open(&database_path, clock.clone())
        .await
        .with_context(|| format!("cannot open the database at {}", database_path.display()))?;
    let memory_store = Arc::new(SqliteMemoryStore::new(database.clone()));
    let cache = Arc::new(SqliteCache::new(database.clone()));
    let auth_store: Arc<dyn AuthStore> = Arc::new(SqliteAuthStore::new(database));

    let shared_cache: Arc<dyn KeyValueCache> = cache.clone();
    let clients = SteamClients::builder(shared_cache, clock.clone())
        .steam_api_key(config.steam_api_key.as_ref().map(|key| key.expose()))
        .itad_api_key(config.itad_api_key.as_ref().map(|key| key.expose()))
        .base_urls(overrides.base_urls.clone());
    #[cfg(any(test, feature = "testing"))]
    let clients = {
        let clients = match overrides.http.clone() {
            Some(http) => clients.http(http),
            None => clients,
        };
        match overrides.rate_limits {
            Some(limits) => clients.rate_limits(limits),
            None => clients,
        }
    };
    let clients = clients.build().context("cannot set up the Steam clients")?;

    let user = resolve_user(
        config.user.as_ref(),
        &clients.players,
        may_start_without_user(&config.transport),
        VANITY_RETRY_FIRST,
    )
    .await?;

    let memories: Arc<dyn MemoryStore> = memory_store.clone();
    let advisor: Arc<dyn Advisor> = Arc::new(SteamAdvisor::new(
        clients.players.clone(),
        clients.catalog,
        clients.price_history,
        memories,
        clock.clone(),
        AdvisorConfig {
            default_region: config.region.clone(),
            region_is_explicit: config.region_explicit,
            ..AdvisorConfig::default()
        },
    ));

    #[cfg(any(test, feature = "testing"))]
    let (openid_endpoint, metadata_fetcher, oauth_limits) = (
        overrides.openid_endpoint,
        overrides.metadata_fetcher,
        overrides.oauth_limits,
    );
    #[cfg(not(any(test, feature = "testing")))]
    let (openid_endpoint, metadata_fetcher, oauth_limits) = (None, None, None);

    Ok(Backend {
        advisor,
        user,
        players: clients.players,
        auth_store,
        memory_store,
        cache,
        clock,
        openid_endpoint,
        metadata_fetcher,
        oauth_limits,
    })
}

/// Whether the server is of use before the configured account is known.
///
/// Where requests act as that account without authenticating (stdio, HTTP
/// without authentication) they can simply fail until it is known. The
/// token mode binds its tokens to the account and the oauth mode puts it
/// on the allow-list, so those need it before the first request.
fn may_start_without_user(transport: &Transport) -> bool {
    match transport {
        Transport::Stdio => true,
        Transport::Http(settings) => matches!(settings.auth, AuthSetting::None),
    }
}

/// Why a vanity name could not be turned into an account.
#[derive(Debug)]
enum LookupFailure {
    /// Steam could not be asked (no network, Steam down, rate limited).
    /// Trying again later may work.
    Unreachable(Error),
    /// Trying again will not help: no such profile, no API key, a
    /// rejected API key.
    Final(anyhow::Error),
}

async fn lookup(name: &str, players: &dyn PlayerData) -> Result<SteamId, LookupFailure> {
    match players.resolve_vanity(name).await {
        Ok(Some(user)) => Ok(user),
        Ok(None) => Err(LookupFailure::Final(anyhow::anyhow!(
            "no Steam profile is named `{name}`; set STEAM_ID to the 17-digit steamid64 instead"
        ))),
        Err(error) if error.is_transient() => Err(LookupFailure::Unreachable(error)),
        Err(error) => Err(LookupFailure::Final(
            anyhow::Error::new(error)
                .context(format!("cannot resolve the Steam vanity name `{name}`")),
        )),
    }
}

/// Turns the configured account reference into a steamid64.
///
/// A vanity name costs one Steam Web API call, made at startup so that a
/// typo or a missing API key fails here with a clear message instead of on
/// the first tool call. When Steam cannot be reached at all and
/// `may_wait` is set, the server starts anyway (hosts start stdio servers
/// at login, often before the network is up): a background task repeats
/// the lookup, and requests have no user until it succeeds.
async fn resolve_user(
    user: Option<&UserRef>,
    players: &Arc<dyn PlayerData>,
    may_wait: bool,
    first_retry: Duration,
) -> anyhow::Result<ConfiguredUser> {
    let name = match user {
        None => return Ok(ConfiguredUser::Absent),
        Some(UserRef::Id(id)) => return Ok(ConfiguredUser::Known(*id)),
        Some(UserRef::Vanity(name)) => name,
    };
    match lookup(name, players.as_ref()).await {
        Ok(user) => Ok(ConfiguredUser::Known(user)),
        Err(LookupFailure::Final(error)) => Err(error),
        Err(LookupFailure::Unreachable(error)) if may_wait => {
            tracing::warn!(
                %error,
                "cannot resolve the Steam vanity name `{name}` right now; starting anyway and \
                 trying again in the background. Tools report that no user is bound until it \
                 succeeds. Set STEAM_ID to the 17-digit steamid64 to avoid the lookup"
            );
            let pending = PendingUser::new();
            tokio::spawn(keep_resolving(
                name.clone(),
                players.clone(),
                pending.clone(),
                first_retry,
            ));
            Ok(ConfiguredUser::Pending(pending))
        }
        Err(LookupFailure::Unreachable(error)) => Err(anyhow::Error::new(error).context(format!(
            "cannot resolve the Steam vanity name `{name}`, and this mode needs the account \
             before it can serve; set STEAM_ID to the 17-digit steamid64 to start without the \
             lookup"
        ))),
    }
}

/// Repeats the lookup of `name` until it has an answer, waiting longer
/// after every failure. Ends with the process at the latest.
async fn keep_resolving(
    name: String,
    players: Arc<dyn PlayerData>,
    pending: PendingUser,
    first_retry: Duration,
) {
    let mut delay = first_retry;
    loop {
        tokio::time::sleep(delay).await;
        match lookup(&name, players.as_ref()).await {
            Ok(user) => {
                pending.set(user);
                tracing::info!("resolved the Steam vanity name `{name}`");
                return;
            }
            Err(LookupFailure::Final(error)) => {
                tracing::error!(
                    error = format!("{error:#}"),
                    "giving up on the configured Steam account; fix STEAM_ID and restart"
                );
                return;
            }
            Err(LookupFailure::Unreachable(error)) => {
                tracing::debug!(%error, "Steam is still unreachable");
                delay = (delay * 2).min(VANITY_RETRY_MAX);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use steam_mcp_core::AppId;
    use steam_mcp_core::model::{AchievementProgress, OwnedGame, PlayerSummary, WishlistItem};

    use super::*;
    use crate::config::HttpSettings;

    /// Answers vanity lookups from a script; the last answer repeats.
    struct Scripted {
        answers: Mutex<VecDeque<Result<Option<SteamId>, Error>>>,
    }

    impl Scripted {
        fn answering(answers: Vec<Result<Option<SteamId>, Error>>) -> Arc<dyn PlayerData> {
            Arc::new(Scripted {
                answers: Mutex::new(answers.into()),
            })
        }
    }

    fn unreachable() -> Error {
        Error::Upstream {
            service: "Steam Web API",
            status: None,
            message: "connection refused".to_owned(),
        }
    }

    fn not_asked<T>() -> Result<T, Error> {
        Err(Error::NotConfigured("not part of this test".to_owned()))
    }

    #[async_trait]
    impl PlayerData for Scripted {
        async fn player_summary(&self, _: SteamId) -> Result<PlayerSummary, Error> {
            not_asked()
        }
        async fn owned_games(&self, _: SteamId) -> Result<Vec<OwnedGame>, Error> {
            not_asked()
        }
        async fn recently_played(&self, _: SteamId) -> Result<Vec<OwnedGame>, Error> {
            not_asked()
        }
        async fn wishlist(&self, _: SteamId) -> Result<Vec<WishlistItem>, Error> {
            not_asked()
        }
        async fn achievements(
            &self,
            _: SteamId,
            _: AppId,
        ) -> Result<Option<AchievementProgress>, Error> {
            not_asked()
        }
        async fn resolve_vanity(&self, _: &str) -> Result<Option<SteamId>, Error> {
            let mut answers = self.answers.lock().expect("lock");
            if answers.len() > 1 {
                answers.pop_front().expect("not empty")
            } else {
                match answers.front().expect("at least one answer") {
                    Ok(answer) => Ok(*answer),
                    Err(Error::Upstream { .. }) => Err(unreachable()),
                    Err(_) => not_asked(),
                }
            }
        }
    }

    fn gabe() -> SteamId {
        SteamId::new(76_561_197_960_287_930).expect("id")
    }

    fn vanity() -> UserRef {
        UserRef::Vanity("gabelogannewell".to_owned())
    }

    const SOON: Duration = Duration::from_millis(5);

    #[tokio::test]
    async fn ids_need_no_lookup_and_names_are_resolved_at_startup() {
        let never = Scripted::answering(vec![Err(unreachable())]);
        assert_eq!(
            resolve_user(None, &never, false, SOON).await.expect("ok"),
            ConfiguredUser::Absent
        );
        let id = UserRef::Id(gabe());
        assert_eq!(
            resolve_user(Some(&id), &never, false, SOON)
                .await
                .expect("ok"),
            ConfiguredUser::Known(gabe())
        );
        let steam = Scripted::answering(vec![Ok(Some(gabe()))]);
        assert_eq!(
            resolve_user(Some(&vanity()), &steam, false, SOON)
                .await
                .expect("ok"),
            ConfiguredUser::Known(gabe())
        );
    }

    #[tokio::test]
    async fn a_wrong_name_or_a_missing_key_still_fails_at_startup() {
        let nobody = Scripted::answering(vec![Ok(None)]);
        let error = resolve_user(Some(&vanity()), &nobody, true, SOON)
            .await
            .expect_err("no such profile");
        assert!(
            error.to_string().contains("no Steam profile is named"),
            "{error}"
        );

        let no_key =
            Scripted::answering(vec![Err(Error::NotConfigured("STEAM_API_KEY".to_owned()))]);
        let error = resolve_user(Some(&vanity()), &no_key, true, SOON)
            .await
            .expect_err("no key");
        assert!(format!("{error:#}").contains("not configured"), "{error:#}");

        let bad_key = Scripted::answering(vec![Err(Error::Unauthorized("bad key".to_owned()))]);
        assert!(
            resolve_user(Some(&vanity()), &bad_key, true, SOON)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn without_a_network_the_server_starts_and_resolves_later() {
        let steam = Scripted::answering(vec![
            Err(unreachable()),
            Err(unreachable()),
            Err(Error::RateLimited {
                service: "Steam Web API",
                retry_after: None,
            }),
            Ok(Some(gabe())),
        ]);
        let user = resolve_user(Some(&vanity()), &steam, true, SOON)
            .await
            .expect("starts anyway");
        let ConfiguredUser::Pending(pending) = &user else {
            panic!("expected a pending user, got {user:?}");
        };
        assert_eq!(pending.get(), None, "nobody acts until Steam answered");
        for _ in 0..500 {
            if user.known().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(user.known(), Some(gabe()));
    }

    #[tokio::test]
    async fn modes_that_need_the_account_do_not_start_without_it() {
        let steam = Scripted::answering(vec![Err(unreachable())]);
        let error = resolve_user(Some(&vanity()), &steam, false, SOON)
            .await
            .expect_err("refused");
        assert!(error.to_string().contains("needs the account"), "{error}");
    }

    #[tokio::test]
    async fn a_background_lookup_stops_when_the_name_turns_out_wrong() {
        let steam = Scripted::answering(vec![Err(unreachable()), Ok(None)]);
        let pending = PendingUser::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            keep_resolving("gabelogannewell".to_owned(), steam, pending.clone(), SOON),
        )
        .await
        .expect("gives up instead of retrying for ever");
        assert_eq!(pending.get(), None);
    }

    fn settings(auth: AuthSetting) -> Transport {
        Transport::Http(HttpSettings {
            listen: "127.0.0.1:0".parse().expect("address"),
            public_url: None,
            auth,
            allowed_origins: Vec::new(),
            allow_unauthenticated_remote: false,
            request_timeout: Duration::from_secs(1),
            client_ip_header: None,
            client_ip_hops: 1,
            max_connections: 1,
        })
    }

    #[test]
    fn only_unauthenticated_modes_start_without_the_account() {
        use crate::config::LoginSetting;
        use crate::http::auth::TokenSet;
        use crate::secret::Secret;

        assert!(may_start_without_user(&Transport::Stdio));
        assert!(may_start_without_user(&settings(AuthSetting::None)));
        let tokens =
            TokenSet::new(&[Secret::new("0123456789abcdef0123456789abcdef")]).expect("tokens");
        assert!(!may_start_without_user(&settings(AuthSetting::Token(
            tokens
        ))));
        assert!(!may_start_without_user(&settings(AuthSetting::OAuth(
            LoginSetting::AllowList(Vec::new())
        ))));
    }
}
