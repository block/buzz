//! Minimal HTML landing page served at `GET /` for browser requests.
//!
//! Machine clients (including Nostr clients requesting `application/nostr+json`
//! and HTTP clients sending no `Accept` header or `*/*`) continue to receive
//! the NIP-11 JSON document.

use axum::{
    http::{header, HeaderValue},
    response::{Html, IntoResponse, Response},
};
use url::Url;

use crate::{nip11::RelayInfo, state::AppState};

const BUZZ_RELEASES_URL: &str = "https://github.com/block/buzz-app/releases";
const DEFAULT_RELAY_NAME: &str = "Buzz Relay";

#[rustfmt::skip]
const LANDING_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; img-src https: http:; base-uri 'none'; frame-ancestors 'none'; form-action 'none'";

/// Returns `true` when the `Accept` header explicitly asks for `text/html`
/// (with a positive quality value), does not accept `application/nostr+json`
/// (any positive `q`), and does not prefer `application/json` equally or higher.
///
/// Wildcards (`*/*`, `text/*`) and missing headers return `false` so existing
/// machine clients keep receiving the NIP-11 JSON document at `/`.
pub(crate) fn wants_html(accept: &str) -> bool {
    let mut html_q: Option<f32> = None;
    let mut nostr_json_q: Option<f32> = None;
    let mut json_q: Option<f32> = None;

    for raw_item in accept.split(',') {
        let mut parts = raw_item.split(';');
        let Some(media_range) = parts.next().map(str::trim) else {
            continue;
        };
        if media_range.is_empty() {
            continue;
        }

        let mut q = 1.0_f32;
        for param in parts {
            let Some((key, value)) = param.split_once('=') else {
                continue;
            };
            if key.trim().eq_ignore_ascii_case("q") {
                q = match value.trim().parse::<f32>() {
                    Ok(v) if v.is_finite() && (0.0..=1.0).contains(&v) => v,
                    _ => 0.0,
                };
                break;
            }
        }

        if media_range.eq_ignore_ascii_case("text/html") {
            html_q = Some(html_q.map_or(q, |prev| prev.max(q)));
        } else if media_range.eq_ignore_ascii_case("application/nostr+json") {
            nostr_json_q = Some(nostr_json_q.map_or(q, |prev| prev.max(q)));
        } else if media_range.eq_ignore_ascii_case("application/json") {
            json_q = Some(json_q.map_or(q, |prev| prev.max(q)));
        }
    }

    let Some(hq) = html_q else {
        return false;
    };
    if hq <= 0.0 {
        return false;
    }
    if nostr_json_q.is_some_and(|nq| nq > 0.0) {
        return false;
    }
    if json_q.is_some_and(|jq| jq >= hq) {
        return false;
    }
    true
}

/// Serve the built-in HTML landing page for a resolved community host.
///
/// Reuses [`crate::nip11::resolve_nip11_document`] so unknown hosts and NIP-FI
/// policy denials fail closed identically to NIP-11 requests.
pub(crate) async fn response(state: &AppState, raw_host: &str) -> Response {
    let mut response = match crate::nip11::resolve_nip11_document(state, raw_host).await {
        Ok(resolved) => {
            let html = render_landing_page(
                &resolved.info,
                &resolved.host,
                &state.config.relay_url,
                resolved.members_only,
            );
            let mut resp = Html(html).into_response();
            resp.headers_mut().insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(LANDING_CSP),
            );
            resp
        }
        Err(err_resp) => err_resp,
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Render a self-contained HTML landing page describing this Buzz relay.
pub(crate) fn render_landing_page(
    info: &RelayInfo,
    host: &str,
    relay_url: &str,
    members_only: bool,
) -> String {
    let ws_scheme = match Url::parse(relay_url)
        .ok()
        .map(|u| u.scheme().to_ascii_lowercase())
        .as_deref()
    {
        Some("wss" | "https") => "wss",
        _ => "ws",
    };

    let relay_ws_url = if host.is_empty() {
        relay_url.to_string()
    } else {
        format!("{ws_scheme}://{host}")
    };

    let connect_href = Url::parse("buzz://connect")
        .map(|mut url| {
            url.query_pairs_mut().append_pair("relay", &relay_ws_url);
            url.to_string()
        })
        .unwrap_or_else(|_| "buzz://connect".to_string());

    let trimmed_name = info.name.trim();
    let custom_name =
        (!trimmed_name.is_empty() && trimmed_name != DEFAULT_RELAY_NAME && trimmed_name != host)
            .then_some(trimmed_name);
    let heading = custom_name.unwrap_or(if host.is_empty() {
        DEFAULT_RELAY_NAME
    } else {
        host
    });

    let escaped_heading = escape_html(heading);
    let escaped_relay_ws = escape_html(&relay_ws_url);
    let escaped_connect_href = escape_html(&connect_href);

    let icon_markup = info
        .icon
        .as_deref()
        .and_then(|raw| Url::parse(raw).ok())
        .filter(|url| matches!(url.scheme(), "https" | "http"))
        .map(|url| {
            format!(
                "<img class=\"icon\" src=\"{}\" alt=\"\" width=\"48\" height=\"48\">\n",
                escape_html(url.as_str())
            )
        })
        .unwrap_or_default();

    let membership_notice = if members_only {
        "This is a closed community. You need an invite link from a member or admin to join."
    } else {
        "Open this relay in the Buzz app to connect, or use an invite link if you have one."
    };

    format!(
        "<!doctype html>\n\
<html lang=\"en\">\n\
<head>\n\
<meta charset=\"utf-8\">\n\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
<title>{escaped_heading} — Buzz</title>\n\
<style>\n\
:root{{color-scheme:light dark}}\n\
body{{margin:0;min-height:100vh;display:grid;place-items:center;padding:1.5rem;\
font-family:system-ui,-apple-system,sans-serif;line-height:1.5;\
background:#f7f7f5;color:#111}}\n\
main{{width:100%;max-width:26rem;background:#fff;border:1px solid #e5e5e0;\
border-radius:1rem;padding:2rem;box-sizing:border-box;text-align:center}}\n\
.icon{{display:block;margin:0 auto 1rem;border-radius:0.75rem;object-fit:cover}}\n\
h1{{margin:0 0 0.5rem;font-size:1.375rem;line-height:1.25;word-break:break-word}}\n\
p{{margin:0.5rem 0;color:#444}}\n\
.relay{{display:inline-block;margin:0.75rem 0 1.25rem;padding:0.25rem 0.625rem;\
border-radius:0.375rem;background:#f2f2ee;color:#111;font-size:0.875rem;\
word-break:break-all}}\n\
.btn{{display:block;width:100%;padding:0.625rem 1rem;border-radius:0.5rem;\
background:#111;color:#fff;text-decoration:none;font-weight:600;\
box-sizing:border-box}}\n\
.btn:hover{{opacity:0.9}}\n\
.notice{{margin-top:1.25rem;font-size:0.875rem}}\n\
.download{{margin-top:1rem;font-size:0.875rem}}\n\
.download a{{color:inherit;font-weight:600}}\n\
@media (prefers-color-scheme:dark){{\n\
body{{background:#111;color:#f5f5f3}}\n\
main{{background:#1a1a18;border-color:#2e2e2a}}\n\
p{{color:#b8b8b2}}\n\
.relay{{background:#262622;color:#f5f5f3}}\n\
.btn{{background:#f5f5f3;color:#111}}\n\
}}\n\
</style>\n\
</head>\n\
<body>\n\
<main>\n\
{icon_markup}\
<h1>{escaped_heading}</h1>\n\
<p>This host is a Buzz relay.</p>\n\
<code class=\"relay\">{escaped_relay_ws}</code>\n\
<a class=\"btn\" href=\"{escaped_connect_href}\">Open in Buzz</a>\n\
<p class=\"notice\">{membership_notice}</p>\n\
<p class=\"download\">Don&#39;t have the app? <a href=\"{BUZZ_RELEASES_URL}\" rel=\"noreferrer\">Download Buzz</a></p>\n\
</main>\n\
</body>\n\
</html>\n"
    )
}

fn escape_html(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nip11::RelayCapabilityFlags;

    fn sample_info(name: &str, icon: Option<&str>) -> RelayInfo {
        let mut info = RelayInfo::build(
            None,
            icon,
            RelayCapabilityFlags::default(),
            65_536,
            None,
            None,
            None,
        );
        info.name = name.to_string();
        info
    }

    #[test]
    fn wants_html_matches_browser_headers_and_preserves_machine_clients() {
        // Browser navigation headers -> HTML
        assert!(wants_html("text/html"));
        assert!(wants_html("TEXT/HTML"));
        assert!(wants_html("text/html; charset=utf-8"));
        assert!(wants_html(
            "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8"
        ));
        assert!(wants_html("text/html;q=0.8, */*;q=0.1"));
        assert!(wants_html("text/html, application/json;q=0.5"));

        // Machine clients & explicit JSON / NIP-11 headers -> NIP-11 JSON
        assert!(!wants_html(""));
        assert!(!wants_html("*/*"));
        assert!(!wants_html("text/*"));
        assert!(!wants_html("text/plain"));
        assert!(!wants_html("application/json"));
        assert!(!wants_html("application/json, */*"));
        assert!(!wants_html("application/nostr+json"));
        assert!(!wants_html("application/nostr+json, text/html"));
        assert!(!wants_html("text/html, application/nostr+json;q=0.5"));
        assert!(!wants_html("application/json, text/html;q=0.8"));
        assert!(!wants_html("application/json, text/html"));
        assert!(!wants_html("text/html;q=0"));
        assert!(!wants_html("text/html; q=0.0, */*;q=0.5"));
        assert!(!wants_html("text/html;q=invalid"));
    }

    #[test]
    fn render_landing_page_shows_host_deep_link_and_closed_community_guidance() {
        let info = sample_info("Buzz Relay", None);
        let html = render_landing_page(&info, "buzz.example.org", "wss://seed.example", true);

        assert!(html.contains("<title>buzz.example.org — Buzz</title>"));
        assert!(html.contains("<h1>buzz.example.org</h1>"));
        assert!(html.contains("This host is a Buzz relay."));
        assert!(html.contains("wss://buzz.example.org"));
        assert!(html.contains("href=\"buzz://connect?relay=wss%3A%2F%2Fbuzz.example.org\""));
        assert!(html.contains("Open in Buzz"));
        assert!(html.contains("invite link"));
        assert!(html.contains("closed community"));
        assert!(!html.contains("seed.example"));
    }

    #[test]
    fn render_landing_page_prefers_custom_workspace_name_and_escapes_html() {
        let info = sample_info(
            "Acme <Team> & Friends",
            Some("https://cdn.example.org/icon.png?a=1&b=2"),
        );
        let html = render_landing_page(&info, "chat.example.org", "ws://localhost:3000", false);

        assert!(html.contains("<title>Acme &lt;Team&gt; &amp; Friends — Buzz</title>"));
        assert!(html.contains("<h1>Acme &lt;Team&gt; &amp; Friends</h1>"));
        assert!(html.contains("ws://chat.example.org"));
        assert!(html.contains("href=\"buzz://connect?relay=ws%3A%2F%2Fchat.example.org\""));
        assert!(html.contains("src=\"https://cdn.example.org/icon.png?a=1&amp;b=2\""));
        assert!(!html.contains("<Team>"));
        assert!(!html.contains("closed community"));
    }

    #[test]
    fn render_landing_page_ignores_non_http_icon_schemes() {
        let info = sample_info("Buzz Relay", Some("javascript:alert(1)"));
        let html = render_landing_page(&info, "chat.example.org", "wss://chat.example.org", false);

        assert!(!html.contains("javascript:"));
        assert!(!html.contains("<img"));
    }
}
