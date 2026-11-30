//! Where Steam lives, for the interoperability test build only.
//!
//! The suite in `tests/interop` drives the built binary with the official
//! TypeScript client, and the binary has to talk to stand-ins for Steam
//! while it does. This module is the one place that lets it: it reads
//! where the Steam Web API, the Steam store, IsThereAnyDeal and Steam's
//! OpenID endpoint are from the environment.
//!
//! It is compiled only with the `interop` Cargo feature, which is off by
//! default and which no release artifact enables. Without the feature the
//! module does not exist: the variables are not looked at, their names are
//! not in the binary, and `tests/interop_gate.rs` holds the build to that.
//! A binary built with the feature says so in `--version`.
//!
//! Even with the feature, a variable can only point at this machine: a
//! value that is not a plain `http` URL on a loopback address stops the
//! start. A test build that ended up somewhere it should not be still
//! cannot be told to send an API key or a sign-in to another host.

use anyhow::{Context, bail};
use steam_mcp_client::BaseUrls;
use url::{Host, Url};

use crate::bootstrap::Overrides;

/// What every variable of this module starts with.
pub const PREFIX: &str = "STEAM_MCP_INTEROP_";

/// Stands in for `https://api.steampowered.com`.
pub const STEAM_WEB_API_VAR: &str = "STEAM_MCP_INTEROP_STEAM_WEB_API_URL";
/// Stands in for `https://store.steampowered.com`.
pub const STEAM_STORE_VAR: &str = "STEAM_MCP_INTEROP_STEAM_STORE_URL";
/// Stands in for `https://api.isthereanydeal.com`.
pub const ITAD_VAR: &str = "STEAM_MCP_INTEROP_ITAD_URL";
/// Stands in for `https://steamcommunity.com/openid/login`: browsers are
/// sent there to sign in, and sign-ins are confirmed there.
pub const STEAM_OPENID_VAR: &str = "STEAM_MCP_INTEROP_STEAM_OPENID_URL";

/// The overrides the environment asks for; the real world where it asks
/// for nothing.
pub fn overrides(env: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<Overrides> {
    let mut overrides = Overrides::default();
    let mut redirected = Vec::new();
    {
        let BaseUrls {
            steam_web_api,
            steam_store,
            itad,
        } = &mut overrides.base_urls;
        for (name, target) in [
            (STEAM_WEB_API_VAR, steam_web_api),
            (STEAM_STORE_VAR, steam_store),
            (ITAD_VAR, itad),
        ] {
            if let Some(url) = loopback_url(env, name)? {
                *target = url;
                redirected.push(name);
            }
        }
    }
    if let Some(url) = loopback_url(env, STEAM_OPENID_VAR)? {
        overrides.openid_endpoint = Some(url);
        redirected.push(STEAM_OPENID_VAR);
    }
    if !redirected.is_empty() {
        tracing::warn!(
            variables = redirected.join(", "),
            "interop test build: Steam traffic is redirected to stand-ins on this machine. \
             Never run this build for real users"
        );
    }
    Ok(overrides)
}

/// The value of `name` as a URL on this machine; `None` when unset or
/// blank.
fn loopback_url(env: &dyn Fn(&str) -> Option<String>, name: &str) -> anyhow::Result<Option<Url>> {
    let Some(value) = env(name).filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    let url = Url::parse(value.trim()).with_context(|| format!("{name} is not a URL"))?;
    let loopback = match url.host() {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if url.scheme() != "http" || !loopback {
        bail!(
            "{name} must be an http URL on a loopback address (127.0.0.1, [::1] or localhost): \
             the interop test build only talks to stand-ins on this machine"
        );
    }
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        bail!("{name} must not carry credentials or a fragment");
    }
    Ok(Some(url))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn nothing_set_means_the_real_steam() {
        let overrides = overrides(&env(&[])).expect("overrides");
        assert_eq!(overrides.base_urls, BaseUrls::default());
        assert_eq!(overrides.openid_endpoint, None);

        // Blank counts as unset, like every other optional variable.
        let overrides = overrides_of(&[(STEAM_WEB_API_VAR, "  "), (STEAM_OPENID_VAR, "")]);
        assert_eq!(overrides.base_urls, BaseUrls::default());
        assert_eq!(overrides.openid_endpoint, None);
    }

    fn overrides_of(pairs: &[(&str, &str)]) -> Overrides {
        overrides(&env(pairs)).expect("overrides")
    }

    #[test]
    fn each_variable_moves_one_upstream() {
        let overrides = overrides_of(&[
            (STEAM_WEB_API_VAR, "http://127.0.0.1:4001"),
            (STEAM_STORE_VAR, "http://localhost:4002"),
            (ITAD_VAR, "http://[::1]:4003"),
            (STEAM_OPENID_VAR, "http://127.0.0.1:4004/openid/login"),
        ]);
        assert_eq!(
            overrides.base_urls.steam_web_api.as_str(),
            "http://127.0.0.1:4001/"
        );
        assert_eq!(
            overrides.base_urls.steam_store.as_str(),
            "http://localhost:4002/"
        );
        assert_eq!(overrides.base_urls.itad.as_str(), "http://[::1]:4003/");
        assert_eq!(
            overrides.openid_endpoint.as_ref().map(Url::as_str),
            Some("http://127.0.0.1:4004/openid/login")
        );

        let only_store = overrides_of(&[(STEAM_STORE_VAR, "http://127.0.0.1:4002")]);
        assert_eq!(
            only_store.base_urls.steam_web_api,
            BaseUrls::default().steam_web_api
        );
        assert_eq!(only_store.openid_endpoint, None);
    }

    #[test]
    fn only_this_machine_can_stand_in_for_steam() {
        for value in [
            "https://steam.example.com",
            "http://steam.example.com",
            "http://192.168.1.10:8080",
            "http://10.0.0.1",
            // TLS on loopback is not what the stand-ins speak, and
            // accepting https would accept any host next.
            "https://127.0.0.1:4001",
            "http://localhost.example.com",
            "http://user:secret@127.0.0.1:4001",
            "http://127.0.0.1:4001/#fragment",
            "file:///etc/passwd",
            "not a url",
        ] {
            for name in [
                STEAM_WEB_API_VAR,
                STEAM_STORE_VAR,
                ITAD_VAR,
                STEAM_OPENID_VAR,
            ] {
                let error = match overrides(&env(&[(name, value)])) {
                    Ok(_) => panic!("{name}={value} was accepted"),
                    Err(error) => format!("{error:#}"),
                };
                assert!(error.contains(name), "{error}");
            }
        }
    }

    #[test]
    fn every_variable_carries_the_prefix_the_gate_test_looks_for() {
        for name in [
            STEAM_WEB_API_VAR,
            STEAM_STORE_VAR,
            ITAD_VAR,
            STEAM_OPENID_VAR,
        ] {
            assert!(name.starts_with(PREFIX), "{name}");
        }
    }
}
