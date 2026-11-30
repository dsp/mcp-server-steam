//! The HTML pages of the sign-in flow.
//!
//! Four small pages, written as string templates: an error, the "this
//! server is private" refusal, the consent form, and the page that sends
//! the browser back to the client. They contain no JavaScript and load
//! nothing from anywhere; the response headers forbid both.
//!
//! Every value that is not a literal in this file goes through [`escape`]
//! (the functions take plain text and escape it themselves, so a caller
//! cannot forget). Text that a client chose is additionally cleaned and
//! shortened by [`display_text`] before it is shown.

use axum::response::{IntoResponse, Response};
use http::{HeaderValue, StatusCode, header};
use steam_mcp_core::SteamId;
use url::Url;

use super::redirect::{RedirectKind, RedirectUri};
use super::urls::DECISION_PATH;

/// Longest client name shown, in characters.
pub(crate) const MAX_CLIENT_NAME_CHARS: usize = 80;
/// Longest Steam persona name shown, in characters.
const MAX_PERSONA_CHARS: usize = 64;

/// No scripts, no external resources, no framing, and forms that can only
/// post back here.
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; style-src 'unsafe-inline'; \
                                       form-action 'self'; frame-ancestors 'none'; base-uri 'none'";

const STYLE: &str = "\
:root{color-scheme:light dark;--bg:#f4f5f7;--card:#fff;--text:#1b1f24;--muted:#5c6570;\
--line:#d9dde3;--accent:#1f6feb;--accent-text:#fff;--warn-bg:#fff4d6;--warn-text:#5c4400}\
@media (prefers-color-scheme:dark){:root{--bg:#0f1216;--card:#191e25;--text:#e7eaee;\
--muted:#9aa4b1;--line:#2c333d;--accent:#4c8dff;--accent-text:#0b0e12;--warn-bg:#3a2f0c;\
--warn-text:#f3dd9a}}\
*{box-sizing:border-box}\
body{margin:0;padding:24px 16px;background:var(--bg);color:var(--text);\
font:16px/1.5 system-ui,-apple-system,'Segoe UI',Roboto,sans-serif}\
main{max-width:30rem;margin:0 auto;background:var(--card);border:1px solid var(--line);\
border-radius:12px;padding:24px}\
h1{font-size:1.3rem;line-height:1.3;margin:0 0 16px}\
p{margin:0 0 14px}\
dl{margin:0 0 16px;border-top:1px solid var(--line)}\
dt{color:var(--muted);font-size:.85rem;padding-top:10px}\
dd{margin:0;padding-bottom:10px;border-bottom:1px solid var(--line);overflow-wrap:anywhere}\
ul{margin:0 0 16px;padding-left:1.2rem}\
.note{color:var(--muted);font-size:.85rem}\
.warn{background:var(--warn-bg);color:var(--warn-text);border-radius:8px;padding:10px 12px;\
font-size:.9rem}\
.actions{display:flex;gap:12px;flex-wrap:wrap;margin:20px 0 4px}\
button,.button{flex:1 1 8rem;font:inherit;font-weight:600;text-align:center;\
text-decoration:none;padding:12px 16px;border-radius:8px;border:1px solid var(--line);\
background:transparent;color:var(--text);cursor:pointer}\
button.primary,.button.primary{background:var(--accent);border-color:var(--accent);\
color:var(--accent-text)}\
footer{max-width:30rem;margin:16px auto 0;text-align:center;color:var(--muted);font-size:.8rem}";

const FOOTER: &str = "This site is not affiliated with Valve or Steam.";

/// Escapes text for HTML element content and for quoted attribute values.
pub(crate) fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#x27;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Makes untrusted text safe to *read*: control characters and the
/// invisible characters that reorder or hide text are removed, runs of
/// white space become one space, and the result is cut to `max_chars`.
/// (Making it safe to embed is [`escape`]'s job.)
pub(crate) fn display_text(raw: &str, max_chars: usize) -> String {
    let visible = raw.chars().filter(|c| !c.is_control() && !is_invisible(*c));
    let mut cleaned = String::new();
    let mut pending_space = false;
    let mut count = 0;
    for character in visible {
        if character.is_whitespace() {
            pending_space = !cleaned.is_empty();
            continue;
        }
        if count + usize::from(pending_space) >= max_chars {
            cleaned.push('\u{2026}');
            return cleaned;
        }
        if pending_space {
            cleaned.push(' ');
            count += 1;
            pending_space = false;
        }
        cleaned.push(character);
        count += 1;
    }
    cleaned
}

/// Bidirectional controls, zero-width characters and other format
/// characters that can make text read differently from what it says.
fn is_invisible(character: char) -> bool {
    matches!(
        character,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2069}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// The frame around every page. `head` is extra markup for `<head>`,
/// already escaped by the caller.
fn document(title: &str, head: &str, body: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n{head}\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"robots\" content=\"noindex\">\n\
         <title>{title}</title>\n<style>{STYLE}</style>\n</head>\n<body>\n\
         <main>\n{body}</main>\n<footer>{FOOTER}</footer>\n</body>\n</html>\n",
        title = escape(title),
    )
}

/// An HTML response with the headers every page of the flow carries.
pub(crate) fn html(status: StatusCode, document: String) -> Response {
    let headers = [
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        ),
        (
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CONTENT_SECURITY_POLICY),
        ),
        (header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY")),
        (
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ),
        (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        (
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ),
    ];
    (status, headers, document).into_response()
}

/// A page that says what went wrong and what to do about it. Nothing on
/// it leads anywhere: it is what the user sees when the request cannot be
/// trusted enough to send them back to a client.
pub(crate) fn error_page(status: StatusCode, heading: &str, message: &str) -> Response {
    let body = format!("<h1>{}</h1>\n<p>{}</p>\n", escape(heading), escape(message));
    html(status, document(heading, "", &body))
}

/// The refusal a Steam account outside the allow-list gets.
pub(crate) fn private_page(steam_id: SteamId, back: &Url, redirect: &RedirectUri) -> Response {
    let body = format!(
        "<h1>This server is private</h1>\n\
         <p>You signed in through Steam as <strong>{steam_id}</strong>, but this server only \
         serves accounts its operator has listed. Nothing was shared with the application \
         that sent you here.</p>\n\
         <p class=\"note\">If this is your server, add this SteamID to its allowed accounts \
         and restart it.</p>\n\
         <div class=\"actions\"><a class=\"button\" href=\"{back}\">Return to {destination}</a>\
         </div>\n",
        back = escape(back.as_str()),
        destination = escape(&redirect.destination()),
    );
    html(
        StatusCode::FORBIDDEN,
        document("This server is private", "", &body),
    )
}

/// Who asks for access, as shown on the consent page.
pub(crate) struct ClientLabel<'a> {
    /// The name the client gave itself. Untrusted.
    pub name: &'a str,
    /// The host of the client's metadata document, when its identity was
    /// established by fetching that document; `None` for a client that
    /// merely registered a name.
    pub verified_host: Option<&'a str>,
}

/// What the consent page shows and submits.
pub(crate) struct Consent<'a> {
    pub transaction_id: &'a str,
    pub csrf_token: &'a str,
    pub steam_id: SteamId,
    /// The account's display name on Steam, when it could be fetched.
    pub persona: Option<&'a str>,
    pub client: ClientLabel<'a>,
    pub redirect: &'a RedirectUri,
}

pub(crate) fn consent_page(consent: &Consent<'_>) -> Response {
    let name = display_text(consent.client.name, MAX_CLIENT_NAME_CHARS);
    let name = if name.is_empty() {
        "An application without a name".to_owned()
    } else {
        name
    };
    let client = match consent.client.verified_host {
        Some(host) => format!(
            "{} <span class=\"note\">(published at {})</span>",
            escape(&name),
            escape(host)
        ),
        None => format!(
            "{} <span class=\"note\">(self-reported name, not verified)</span>",
            escape(&name)
        ),
    };
    let account = match consent
        .persona
        .map(|persona| display_text(persona, MAX_PERSONA_CHARS))
        .filter(|persona| !persona.is_empty())
    {
        Some(persona) => format!(
            "{} <span class=\"note\">(SteamID {})</span>",
            escape(&persona),
            consent.steam_id
        ),
        None => format!("SteamID {}", consent.steam_id),
    };
    let destination = escape(&consent.redirect.destination());
    let warning = match consent.redirect.kind() {
        RedirectKind::Web => String::new(),
        RedirectKind::Loopback => "<p class=\"warn\">The sign-in will be handed to a program on \
             this computer. Continue only if you started this from an application you are \
             running here.</p>\n"
            .to_owned(),
        RedirectKind::NativeApp => "<p class=\"warn\">The sign-in will be handed to an app \
             installed on this device. Continue only if you started this from that app.</p>\n"
            .to_owned(),
    };
    let body = format!(
        "<h1>Allow access to your Steam data?</h1>\n\
         <dl>\n\
         <dt>Application</dt><dd>{client}</dd>\n\
         <dt>Sign-in will be sent to</dt><dd><strong>{destination}</strong></dd>\n\
         <dt>You signed in through Steam as</dt><dd>{account}</dd>\n\
         </dl>\n\
         {warning}\
         <p>If you allow this, the application can, through this server:</p>\n\
         <ul>\n\
         <li>read your Steam library, play history, wishlist and public profile;</li>\n\
         <li>read and change the preferences this server has saved for you.</li>\n\
         </ul>\n\
         <p class=\"note\">It does not get your Steam password and cannot buy anything or change \
         your Steam account. Only allow this if you started the sign-in yourself.</p>\n\
         <form method=\"post\" action=\"{DECISION_PATH}\">\n\
         <input type=\"hidden\" name=\"tx\" value=\"{tx}\">\n\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\n\
         <div class=\"actions\">\n\
         <button type=\"submit\" name=\"decision\" value=\"deny\">Deny</button>\n\
         <button type=\"submit\" name=\"decision\" value=\"allow\" class=\"primary\">Allow</button>\n\
         </div>\n\
         </form>\n",
        tx = escape(consent.transaction_id),
        csrf = escape(consent.csrf_token),
    );
    // "Sign in through Steam" is the wording Valve asks sites to use.
    html(StatusCode::OK, document("Sign in through Steam", "", &body))
}

/// Sends the browser on to the client's redirect URI.
///
/// This is a page and not a `303` on purpose. It answers the consent
/// form, and browsers apply the page's `form-action 'self'` policy to
/// every redirect that follows a form submission, so a redirect to the
/// client would be blocked. A refresh is a new navigation and is not.
/// The link is there for browsers that do not follow the refresh.
pub(crate) fn redirect_page(target: &Url, redirect: &RedirectUri) -> Response {
    let url = escape(target.as_str());
    let destination = escape(&redirect.destination());
    let body = format!(
        "<h1>Returning to {destination}</h1>\n\
         <p>You can close this page once the application has taken over.</p>\n\
         <div class=\"actions\"><a class=\"button primary\" href=\"{url}\">Continue</a></div>\n"
    );
    let refresh = format!("<meta http-equiv=\"refresh\" content=\"0;url={url}\">\n");
    let document = document("Returning to the application", &refresh, &body);
    html(StatusCode::OK, document)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body_of(response: Response) -> String {
        let bytes = futures_util::FutureExt::now_or_never(axum::body::to_bytes(
            response.into_body(),
            1 << 20,
        ))
        .expect("the body is in memory")
        .expect("body");
        String::from_utf8(bytes.to_vec()).expect("utf-8")
    }

    fn user() -> SteamId {
        SteamId::new(76_561_197_960_287_930).expect("valid id")
    }

    fn redirect(raw: &str) -> RedirectUri {
        RedirectUri::parse(raw).expect("redirect uri")
    }

    #[test]
    fn escaping_covers_every_character_that_can_leave_its_context() {
        assert_eq!(
            escape("<script>alert(\"x\" + 'y') & more</script>"),
            "&lt;script&gt;alert(&quot;x&quot; + &#x27;y&#x27;) &amp; more&lt;/script&gt;"
        );
        assert_eq!(escape("&amp;"), "&amp;amp;");
        assert_eq!(escape("plain text 123"), "plain text 123");
        assert_eq!(escape(""), "");
    }

    #[test]
    fn display_text_removes_what_cannot_be_seen_and_bounds_the_length() {
        assert_eq!(display_text("  Claude \t\r\n  Code  ", 80), "Claude Code");
        assert_eq!(display_text("a\u{0}b\u{7}c\u{1b}[31m", 80), "abc[31m");
        // Right-to-left override, zero-width space, byte-order mark.
        assert_eq!(
            display_text("Claude\u{202E}edoC\u{200B}\u{FEFF}", 80),
            "ClaudeedoC"
        );
        assert_eq!(display_text("abcdefghij", 5), "abcde\u{2026}");
        assert_eq!(display_text("abcde", 5), "abcde");
        assert_eq!(display_text("ab cd ef", 5), "ab cd\u{2026}");
        assert_eq!(display_text("\u{200B}\u{202E}", 80), "");
        // Markup is left alone here; `escape` deals with it.
        assert_eq!(display_text("<b>x</b>", 80), "<b>x</b>");
    }

    #[test]
    fn every_page_carries_the_strict_headers() {
        let response = error_page(StatusCode::BAD_REQUEST, "Nope", "Try again.");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let headers = response.headers();
        assert_eq!(
            headers[header::CONTENT_SECURITY_POLICY],
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; \
             frame-ancestors 'none'; base-uri 'none'"
        );
        assert_eq!(headers[header::X_FRAME_OPTIONS], "DENY");
        assert_eq!(headers[header::REFERRER_POLICY], "no-referrer");
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        let body = body_of(response);
        assert!(body.contains("<h1>Nope</h1>"), "{body}");
        assert!(body.contains("This site is not affiliated with Valve or Steam."));
    }

    #[test]
    fn pages_contain_no_script_and_load_nothing() {
        let redirect = redirect("https://claude.ai/api/mcp/auth_callback");
        let target = redirect.with_params(&[("code", "c")]);
        let pages = [
            error_page(StatusCode::BAD_REQUEST, "Error", "Message"),
            private_page(user(), &target, &redirect),
            redirect_page(&target, &redirect),
            consent_page(&Consent {
                transaction_id: "tx",
                csrf_token: "csrf",
                steam_id: user(),
                persona: Some("gabe"),
                client: ClientLabel {
                    name: "Claude",
                    verified_host: None,
                },
                redirect: &redirect,
            }),
        ];
        for page in pages {
            let body = body_of(page).to_ascii_lowercase();
            for forbidden in [
                "<script",
                "javascript:",
                " src=",
                "<link",
                "<img",
                "<iframe",
                "@import",
                "url(",
                " onclick",
                " onload",
                "steamcommunity",
                "valvesoftware",
            ] {
                assert!(!body.contains(forbidden), "found {forbidden:?} in:\n{body}");
            }
        }
    }

    #[test]
    fn the_consent_page_names_everything_the_user_decides_on() {
        let redirect = redirect("https://claude.ai/api/mcp/auth_callback");
        let body = body_of(consent_page(&Consent {
            transaction_id: "TX-ID",
            csrf_token: "CSRF-TOKEN",
            steam_id: user(),
            persona: Some("gabe"),
            client: ClientLabel {
                name: "Claude",
                verified_host: Some("claude.ai"),
            },
            redirect: &redirect,
        }));
        for needle in [
            "Claude <span class=\"note\">(published at claude.ai)</span>",
            "<strong>claude.ai</strong>",
            "gabe <span class=\"note\">(SteamID 76561197960287930)</span>",
            "<title>Sign in through Steam</title>",
            "signed in through Steam",
            "This site is not affiliated with Valve or Steam.",
            "read your Steam library",
            "read and change the preferences",
            "<form method=\"post\" action=\"/authorize/decision\">",
            "<input type=\"hidden\" name=\"tx\" value=\"TX-ID\">",
            "<input type=\"hidden\" name=\"csrf\" value=\"CSRF-TOKEN\">",
            "name=\"decision\" value=\"allow\"",
            "name=\"decision\" value=\"deny\"",
            "prefers-color-scheme:dark",
            "width=device-width",
        ] {
            assert!(body.contains(needle), "missing {needle:?} in:\n{body}");
        }
        assert!(!body.contains("class=\"warn\""), "no warning for a website");
    }

    #[test]
    fn unverified_names_are_labelled_and_local_redirects_warned_about() {
        let loopback = redirect("http://localhost:53124/callback");
        let body = body_of(consent_page(&Consent {
            transaction_id: "tx",
            csrf_token: "csrf",
            steam_id: user(),
            persona: None,
            client: ClientLabel {
                name: "",
                verified_host: None,
            },
            redirect: &loopback,
        }));
        assert!(body.contains("An application without a name"), "{body}");
        assert!(
            body.contains("(self-reported name, not verified)"),
            "{body}"
        );
        assert!(body.contains("<strong>localhost:53124</strong>"), "{body}");
        assert!(
            body.contains("<dd>SteamID 76561197960287930</dd>"),
            "{body}"
        );
        assert!(body.contains("a program on this computer"), "{body}");

        let native = redirect("com.example.app:/cb");
        let body = body_of(consent_page(&Consent {
            transaction_id: "tx",
            csrf_token: "csrf",
            steam_id: user(),
            persona: None,
            client: ClientLabel {
                name: "App",
                verified_host: None,
            },
            redirect: &native,
        }));
        assert!(body.contains("<strong>com.example.app:</strong>"), "{body}");
        assert!(body.contains("an app installed on this device"), "{body}");
    }

    #[test]
    fn hostile_text_cannot_become_markup() {
        let hostile = "\"><script>alert(1)</script><img src=x onerror=alert(1)>'";
        let redirect = redirect("https://example.com/cb?q=%22%3E%3Cscript%3E");
        let body = body_of(consent_page(&Consent {
            transaction_id: hostile,
            csrf_token: hostile,
            steam_id: user(),
            persona: Some(hostile),
            client: ClientLabel {
                name: hostile,
                verified_host: Some(hostile),
            },
            redirect: &redirect,
        }));
        assert!(!body.contains("<script"), "{body}");
        assert!(!body.contains("<img"), "{body}");
        assert!(!body.contains("value=\"\""), "{body}");
        assert!(
            body.contains("&quot;&gt;&lt;script&gt;alert(1)&lt;/script&gt;"),
            "{body}"
        );

        // A long name is cut, so it cannot push the real details away.
        let long = "A".repeat(500);
        let body = body_of(consent_page(&Consent {
            transaction_id: "tx",
            csrf_token: "csrf",
            steam_id: user(),
            persona: None,
            client: ClientLabel {
                name: &long,
                verified_host: None,
            },
            redirect: &redirect,
        }));
        assert!(body.contains(&format!("{}\u{2026} <span", "A".repeat(80))));
        assert!(!body.contains(&"A".repeat(81)));
    }

    #[test]
    fn the_redirect_page_carries_the_target_escaped_in_both_places() {
        let redirect = redirect("https://example.com/cb");
        let target = redirect.with_params(&[("code", "c"), ("state", "a\"b<c>&'d")]);
        let response = redirect_page(&target, &redirect);
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_of(response);
        let url = "https://example.com/cb?code=c&amp;state=a%22b%3Cc%3E%26%27d";
        assert!(
            body.contains(&format!(
                "<meta charset=\"utf-8\">\n<meta http-equiv=\"refresh\" content=\"0;url={url}\">"
            )),
            "{body}"
        );
        assert!(body.contains(&format!("href=\"{url}\"")), "{body}");
        assert!(body.contains("Returning to example.com"), "{body}");
    }

    #[test]
    fn the_private_page_says_so_and_offers_the_way_back() {
        let redirect = redirect("https://claude.ai/api/mcp/auth_callback");
        let back = redirect.with_params(&[("error", "access_denied")]);
        let response = private_page(user(), &back, &redirect);
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = body_of(response);
        assert!(body.contains("<h1>This server is private</h1>"), "{body}");
        assert!(body.contains("76561197960287930"), "{body}");
        assert!(
            body.contains(
                "href=\"https://claude.ai/api/mcp/auth_callback?error=access_denied\">\
                 Return to claude.ai</a>"
            ),
            "{body}"
        );
    }
}
