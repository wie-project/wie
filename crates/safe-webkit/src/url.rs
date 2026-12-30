//! URL acceptance and completion, as WebKit's `loadRequest:` needs it.
//!
//! WebView2's `Navigate` takes a URL the guest wrote and hands it to the engine.
//! `WKWebView` will not guess: `NSURL::URLWithString:` accepts almost any text
//! and a scheme-less string becomes a *relative* URL that silently loads
//! nothing. So the guess happens here, once, where it is testable: a bare host
//! gets `https://`, a scheme-relative reference gets `https:`, and anything
//! whose scheme is not one a web view renders is refused instead of being turned
//! into a dead navigation.

/// The schemes this crate hands to WebKit.
///
/// Deliberately a closed list. `WKWebView` also has `about:` and `data:` (what
/// `NavigateToString` and inline documents use); a scheme outside this list —
/// `javascript:`, `myscheme:`, a file path with no scheme at all — is refused,
/// because WebKit either ignores it or treats it as a search.
const SUPPORTED_SCHEMES: &[&str] = &["http", "https", "file", "about", "data"];

/// True when `url` already has a scheme this crate will navigate to.
///
/// A scheme is `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )` followed by `:`
/// (RFC 3986 §3.1), which is exactly what this scans for — the same test a
/// browser uses to tell `example.com:8080/x`'s host from a scheme.
#[must_use]
pub fn is_supported_url(url: &str) -> bool {
    match scheme_of(url) {
        Some(scheme) => SUPPORTED_SCHEMES
            .iter()
            .any(|supported| scheme.eq_ignore_ascii_case(supported)),
        None => false,
    }
}

/// Complete `raw` into a URL `WKWebView` can load, or explain why it is not one.
///
/// * `https://example.com`, `about:blank`, `file:///tmp/x.html` — unchanged.
/// * `example.com` — `https://example.com`.
/// * `//example.com/x` — `https://example.com/x`.
/// * `""`, `"   "`, `javascript:alert(1)` — rejected.
pub fn normalize_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("the URL is empty".to_owned());
    }
    if let Some(scheme) = scheme_of(trimmed) {
        if SUPPORTED_SCHEMES
            .iter()
            .any(|supported| scheme.eq_ignore_ascii_case(supported))
        {
            return Ok(trimmed.to_owned());
        }
        return Err(format!("{scheme}: is not a scheme a web view renders"));
    }
    if let Some(rest) = trimmed.strip_prefix("//") {
        return Ok(format!("https://{rest}"));
    }
    Ok(format!("https://{trimmed}"))
}

/// The RFC 3986 scheme of `text`, or `None` when the text is a scheme-less or
/// host-and-port form.
///
/// `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )` then `:` is a scheme, but it also
/// matches a bare host with a port (`example.com:8080/x`, `localhost:8080`).
/// The two are told apart the way a browser's own URL parser resolves the
/// ambiguity in practice: a first label that contains a `.`, or a colon followed
/// by an all-digit port segment, is a host. Everything else — `javascript:`,
/// `mailto:`, `data:` — is a scheme, and then [`SUPPORTED_SCHEMES`] decides
/// whether the view can render it.
fn scheme_of(text: &str) -> Option<&str> {
    let (head, rest) = text.split_once(':')?;
    let mut chars = head.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        return None;
    }
    let host_like = head.contains('.') || is_port_segment(rest);
    (!host_like).then_some(head)
}

/// Whether a WebView2 resource filter covers `url`: `*` stands for any text and
/// `?` for any character.
pub(crate) fn matches_filter(filter: &str, url: &str) -> bool {
    let (filter, url) = (filter.as_bytes(), url.as_bytes());
    let (mut at, mut from) = (0, 0);
    // Where the last `*` was, and how much of `url` it stands for.
    let mut star = None;
    while let Some(byte) = url.get(at) {
        match filter.get(from) {
            Some(b'*') => {
                star = Some((from, at));
                from += 1;
            }
            Some(wanted) if *wanted == b'?' || wanted.eq_ignore_ascii_case(byte) => {
                at += 1;
                from += 1;
            }
            _ => {
                let Some((back, taken)) = star else {
                    return false;
                };
                star = Some((back, taken + 1));
                at = taken + 1;
                from = back + 1;
            }
        }
    }
    filter.iter().skip(from).all(|byte| *byte == b'*')
}

/// True when `rest` (what follows the colon) starts with a numeric port segment,
/// which makes the whole text a host-and-port rather than a scheme.
fn is_port_segment(rest: &str) -> bool {
    let first_segment = rest.split('/').next().unwrap_or_default();
    !first_segment.is_empty() && first_segment.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filter_covers_what_its_wildcards_stand_for() {
        for (filter, url, covered) in [
            (
                "https://tauri.*",
                "https://tauri.localhost/index.html",
                true,
            ),
            (
                "https://tauri.*",
                "https://example.com/?https://tauri.",
                false,
            ),
            ("*", "http://a/", true),
            ("*.png", "https://a/b.png.c.png", true),
            ("*.png", "https://a/b.png?x", false),
            ("https://a/?.js", "https://a/x.js", true),
            ("https://a/", "https://a/b", false),
        ] {
            assert_eq!(matches_filter(filter, url), covered, "{filter} {url}");
        }
    }

    #[test]
    fn absolute_urls_survive_unchanged() {
        for url in [
            "https://example.com",
            "https://example.com/a?b=c#d",
            "http://localhost:8080/x",
            "about:blank",
            "file:///tmp/page.html",
            "data:text/html,<p>hi</p>",
        ] {
            assert_eq!(normalize_url(url).as_deref(), Ok(url));
            assert!(is_supported_url(url), "{url} should be supported");
        }
    }

    #[test]
    fn a_bare_host_gets_the_https_scheme() {
        assert_eq!(
            normalize_url("example.com/a?b=c").as_deref(),
            Ok("https://example.com/a?b=c")
        );
        assert_eq!(
            normalize_url("  example.com  ").as_deref(),
            Ok("https://example.com")
        );
        // A host with a port is not a scheme: the first label has a dot.
        assert_eq!(
            normalize_url("example.com:8080/x").as_deref(),
            Ok("https://example.com:8080/x")
        );
        assert_eq!(
            normalize_url("localhost:8080/x").as_deref(),
            Ok("https://localhost:8080/x")
        );
    }

    #[test]
    fn a_scheme_relative_url_inherits_https() {
        assert_eq!(
            normalize_url("//example.com/x").as_deref(),
            Ok("https://example.com/x")
        );
    }

    #[test]
    fn struts_and_foreign_schemes_are_refused() {
        assert!(normalize_url("").is_err());
        assert!(normalize_url("   ").is_err());
        let refused = normalize_url("javascript:alert(1)").expect_err("script URLs are refused");
        assert!(refused.contains("javascript"));
        assert!(normalize_url("mailto:a@b.c").is_err());
        assert!(!is_supported_url("javascript:alert(1)"));
        assert!(!is_supported_url(""));
        assert!(!is_supported_url("example.com"));
    }
}
