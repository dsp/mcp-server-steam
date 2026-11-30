//! Finding out who a `client_id` is.
//!
//! Two kinds of client exist, and the id says which: an `https://` URL is
//! a Client ID Metadata Document, fetched and validated by [`super::cimd`];
//! anything else must be an id this server handed out at `/register`.
//! Registered ids are random and never start with `https://`, so the two
//! cannot be confused.
//!
//! The full record is only needed at `/authorize`. What that request
//! takes from it (the name and the redirect URI) is copied into the
//! pending authorization, and codes and tokens carry the client id they
//! were issued to.
//!
//! A registered client must still be registered when it redeems a code,
//! refreshes, or presents an access token (`OAuthServer::client_exists`):
//! what was issued to a registration ends with it. A client identified by
//! a metadata URL has no record here. Its URL is its identity, so it keeps
//! working while its metadata host is down, and its document is only
//! fetched again at the next `/authorize`.

use std::net::IpAddr;

use super::OAuthServer;
use super::cimd::{FetchError, MAX_CLIENT_ID_BYTES, MetadataUrl};

/// How a client's identity was established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClientOrigin {
    /// It registered itself; its name is whatever it claimed.
    Registered,
    /// Its metadata was fetched from this host over HTTPS.
    MetadataDocument { host: String },
}

/// What `/authorize` needs to know about a client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Client {
    pub client_id: String,
    pub name: Option<String>,
    pub redirect_uris: Vec<String>,
    pub origin: ClientOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClientError {
    /// Not registered here (or no longer).
    Unknown,
    /// A metadata URL that could not be used.
    Metadata(FetchError),
    /// The store failed.
    Storage(String),
}

impl OAuthServer {
    /// The client `client_id`, asked for by `caller` (which matters only
    /// for the budget of metadata fetches).
    pub(crate) async fn find_client(
        &self,
        client_id: &str,
        caller: IpAddr,
    ) -> Result<Client, ClientError> {
        if client_id.len() > MAX_CLIENT_ID_BYTES {
            return Err(ClientError::Unknown);
        }
        if MetadataUrl::is_candidate(client_id) {
            let url = MetadataUrl::parse(client_id).map_err(ClientError::Metadata)?;
            let metadata = self
                .documents
                .get(&url, caller)
                .await
                .map_err(ClientError::Metadata)?;
            return Ok(Client {
                client_id: client_id.to_owned(),
                name: metadata.client_name,
                redirect_uris: metadata.redirect_uris,
                origin: ClientOrigin::MetadataDocument {
                    host: url.host().to_owned(),
                },
            });
        }
        match self.store.get_client(client_id).await {
            Ok(Some(client)) => Ok(Client {
                client_id: client.client_id,
                name: client.client_name,
                redirect_uris: client.redirect_uris,
                origin: ClientOrigin::Registered,
            }),
            Ok(None) => Err(ClientError::Unknown),
            Err(error) => Err(ClientError::Storage(error.to_string())),
        }
    }

    /// Marks a client as in use, which protects a registration from being
    /// evicted when the registration table is full, and a metadata
    /// document when the document cache is.
    ///
    /// Called only when tokens are issued, that is, after a user who is
    /// allowed here signed in and consented. Registering, or merely
    /// starting an authorization, does not count: otherwise a flood of
    /// throwaway registrations could mark itself as valuable and push out
    /// the clients people actually use.
    pub(crate) async fn mark_client_used(&self, client_id: &str) {
        if MetadataUrl::is_candidate(client_id) {
            self.documents.mark_used(client_id);
            return;
        }
        if let Err(error) = self.store.touch_client(client_id).await {
            tracing::warn!(%error, "could not record that an OAuth client was used");
        }
    }
}

/// The host a client's metadata document is published on, for the
/// consent page; `None` for a client that registered itself.
pub(crate) fn metadata_host(client_id: &str) -> Option<String> {
    MetadataUrl::is_candidate(client_id)
        .then(|| MetadataUrl::parse(client_id).ok())
        .flatten()
        .map(|url| url.host().to_owned())
}
