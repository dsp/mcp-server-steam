//! MCP Apps views (extension `io.modelcontextprotocol/ui`).
//!
//! Three tools have an interactive view: a self-contained HTML document
//! embedded in the binary and served as a `ui://` resource. A host that
//! supports MCP Apps finds the view through the tool's `_meta`, reads the
//! resource and renders it from the same `structuredContent` the model
//! gets. rmcp has no helpers for this extension; it is plain `_meta` and a
//! resource, written out here.
//!
//! What is advertised to whom:
//!
//! - **Tool `_meta` is the same for every client.** `tools/list` has no
//!   per-client variants, so it stays cacheable by anyone, and a host that
//!   does not know the key ignores it. Hosts normally keep `_meta` away
//!   from the model, so it costs no context.
//! - **`resources/read` works for every client.** A host renders a view by
//!   reading the URI it found on the tool; whether it declared the
//!   extension on that particular request must not matter.
//! - **`resources/list` shows the views only when the request declares the
//!   extension.** Resource lists are what clients offer users to attach as
//!   context, and 30 KB of HTML is noise there. The Apps specification
//!   lets servers leave UI-only resources out of the list, and a host
//!   never needs the list to render a view. Because the list differs by
//!   what a request declares, it is marked for the asking client's cache
//!   only (`cacheScope: "private"`), never for one shared between clients.
//!
//! The wiring (URIs, owning tools, CSP) is duplicated in
//! `ui/resources.json` for the browser tests of the views; `tests/
//! extensions.rs` checks that the two agree.
//!
//! The views call tools through the host, by name. Where an operator set a
//! tool prefix (see [`crate::tool_prefix`]), the views have to call the
//! prefixed names. They are not rebuilt for that: every view carries an
//! empty `<meta name="mcp-tool-prefix">`, reads the prefix from it, and
//! the server fills it in when it serves the document.

use std::borrow::Cow;

use rmcp::model::{CacheScope, MetaObject, ReadResourceResult, Resource, ResourceContents};
use rmcp::object;
use serde_json::json;

use crate::tool_prefix::ToolPrefix;

/// The resource MIME type of an MCP Apps view, exactly as hosts match it.
pub const MIME_TYPE: &str = "text/html;profile=mcp-app";

/// Added to the text of a tool result when the client declared that it
/// renders views. That is a capability, not a promise for this result: a
/// host may still show plain text, and the model cannot see which. So the
/// note does not claim that the user is looking at the view. It says what
/// to do in either case, and the rest of the text stays complete.
pub(crate) const VIEW_NOTE: &str = "This result may be shown to the user as an interactive view. \
                                    If it is, add only a short comment instead of repeating it; \
                                    otherwise present it in full.";

/// The Steam CDN origins game artwork is served from. A host builds the
/// view's `img-src` from this list; the views load nothing else.
const ARTWORK_ORIGINS: [&str; 9] = [
    "https://shared.akamai.steamstatic.com",
    "https://shared.fastly.steamstatic.com",
    "https://shared.cloudflare.steamstatic.com",
    "https://shared.steamstatic.com",
    "https://cdn.akamai.steamstatic.com",
    "https://cdn.fastly.steamstatic.com",
    "https://cdn.cloudflare.steamstatic.com",
    "https://steamcdn-a.akamaihd.net",
    "https://media.steampowered.com",
];

/// Views change only with a new server version.
const VIEW_TTL_MS: u64 = 5 * 60 * 1000;

/// Where a view reads the tool prefix from, as it is in the embedded
/// documents: empty.
const PREFIX_SLOT: &str = r#"<meta name="mcp-tool-prefix" content="">"#;

/// The document of a view for a server whose tools carry `prefix`.
/// Without one it is the embedded document, byte for byte.
fn html_for(view: &View, prefix: &ToolPrefix) -> Cow<'static, str> {
    if prefix.is_empty() {
        return Cow::Borrowed(view.html);
    }
    // A prefix is letters, digits, `_` and `-`: nothing to escape.
    let filled = format!(r#"<meta name="mcp-tool-prefix" content="{prefix}">"#);
    Cow::Owned(view.html.replacen(PREFIX_SLOT, &filled, 1))
}

struct View {
    uri: &'static str,
    name: &'static str,
    description: &'static str,
    html: &'static str,
    /// The tool whose result the view renders.
    tool: &'static str,
    /// Whether the view shows game artwork and so needs the CDN origins.
    artwork: bool,
    /// Whether the host should draw a border around the view.
    prefers_border: bool,
}

const VIEWS: [View; 3] = [
    View {
        uri: "ui://steam/recommendations.html",
        name: "Recommendations",
        description: "Recommended games as cards with price, reviews, reasons and actions.",
        html: include_str!("../ui/recommendations.html"),
        tool: "recommend_games",
        artwork: true,
        prefers_border: false,
    },
    View {
        uri: "ui://steam/buy-advice.html",
        name: "Buy advice",
        description: "Verdict, price against the historic low, reviews, taste match and the \
                      evidence for each game.",
        html: include_str!("../ui/buy-advice.html"),
        tool: "get_buy_advice",
        artwork: true,
        prefers_border: false,
    },
    View {
        uri: "ui://steam/memories.html",
        name: "Memories",
        description: "Review, edit and delete what the server remembers about the user.",
        html: include_str!("../ui/memories.html"),
        tool: "list_memories",
        artwork: false,
        prefers_border: true,
    },
];

fn view_of(tool: &str) -> Option<&'static View> {
    VIEWS.iter().find(|view| view.tool == tool)
}

/// True when the result of `tool` has a view.
pub(crate) fn has_view(tool: &str) -> bool {
    view_of(tool).is_some()
}

/// The `_meta` linking `tool` to its view: the current nested key and the
/// deprecated flat one that older hosts still read. Visibility is left at
/// its default (model and app): every tool stays callable by the model,
/// and the views call tools through the host.
pub(crate) fn tool_meta(tool: &str) -> Option<MetaObject> {
    view_of(tool).map(|view| {
        MetaObject(object!({
            "ui": { "resourceUri": view.uri },
            "ui/resourceUri": view.uri,
        }))
    })
}

/// The views, for `resources/list` of a client that renders them.
pub(crate) fn resources(prefix: &ToolPrefix) -> Vec<Resource> {
    VIEWS
        .iter()
        .map(|view| {
            let size = html_for(view, prefix).len() as u64;
            Resource::new(view.uri, view.name)
                .with_description(view.description)
                .with_mime_type(MIME_TYPE)
                .with_size(size)
        })
        .collect()
}

/// One view, for `resources/read`; `None` when `uri` is not a view. The
/// view calls tools under `prefix`.
///
/// The sandbox metadata sits on the content item, where hosts look first.
pub(crate) fn read(uri: &str, prefix: &ToolPrefix) -> Option<ReadResourceResult> {
    let view = VIEWS.iter().find(|view| view.uri == uri)?;
    let ui = if view.artwork {
        json!({
            "csp": { "resourceDomains": ARTWORK_ORIGINS },
            "prefersBorder": view.prefers_border,
        })
    } else {
        json!({ "prefersBorder": view.prefers_border })
    };
    let contents = ResourceContents::text(html_for(view, prefix), view.uri)
        .with_mime_type(MIME_TYPE)
        .with_meta(MetaObject(object!({ "ui": ui })));
    Some(
        ReadResourceResult::new(vec![contents])
            .with_ttl_ms(VIEW_TTL_MS)
            .with_cache_scope(CacheScope::Public),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views_are_self_contained_documents() {
        for view in &VIEWS {
            assert!(view.uri.starts_with("ui://steam/"), "{}", view.uri);
            assert!(view.html.starts_with("<!doctype html>"), "{}", view.uri);
            assert!(read(view.uri, &ToolPrefix::none()).is_some());
            assert!(tool_meta(view.tool).is_some());
        }
        assert!(read("ui://steam/nope.html", &ToolPrefix::none()).is_none());
        assert!(tool_meta("get_profile").is_none());
        assert!(!has_view("get_profile"));
    }

    #[test]
    fn a_view_is_told_the_tool_prefix_when_it_is_served() {
        let prefix: ToolPrefix = "steam_".parse().expect("prefix");
        for view in &VIEWS {
            // One slot in every view, in the head, before any script runs.
            assert_eq!(view.html.matches(PREFIX_SLOT).count(), 1, "{}", view.uri);
            let slot = view.html.find(PREFIX_SLOT).expect("slot");
            assert!(
                slot < view.html.find("<script").expect("script"),
                "{}",
                view.uri
            );
            assert!(
                view.html.contains(r#"meta[name="mcp-tool-prefix"]"#),
                "{} reads the slot",
                view.uri
            );

            // Without a prefix the document is served as embedded.
            assert!(matches!(
                html_for(view, &ToolPrefix::none()),
                Cow::Borrowed(same) if same == view.html
            ));
            let served = html_for(view, &prefix);
            assert_eq!(
                served
                    .matches(r#"<meta name="mcp-tool-prefix" content="steam_">"#)
                    .count(),
                1,
                "{}",
                view.uri
            );
            assert!(!served.contains(PREFIX_SLOT), "{}", view.uri);
            // Nothing else differs.
            assert_eq!(served.len(), view.html.len() + prefix.as_str().len());
            assert_eq!(
                served.replacen(r#"content="steam_">"#, r#"content="">"#, 1),
                view.html
            );
        }
        let read = read(VIEWS[0].uri, &prefix).expect("a view");
        let ResourceContents::TextResourceContents { text, .. } = &read.contents[0] else {
            panic!("text contents");
        };
        assert_eq!(*text, html_for(&VIEWS[0], &prefix));
    }

    #[test]
    fn the_note_is_short_and_claims_nothing_it_cannot_know() {
        assert!(VIEW_NOTE.split_whitespace().count() <= 30);
        // Declaring the extension is not rendering this result: the note
        // covers both cases instead of asserting one.
        assert!(VIEW_NOTE.starts_with("This result may be shown"));
        assert!(VIEW_NOTE.contains("otherwise present it in full"));
        assert!(!VIEW_NOTE.contains("The user sees"));
    }
}
