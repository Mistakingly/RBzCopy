use std::sync::RwLock;

/// Search engine used when the address bar input is not a URL.
static SEARCH_URL: RwLock<&'static str> = RwLock::new("https://www.google.com/search?q=");

/// Sets the search address that queries are appended to.
pub fn set_search_url(url: &'static str) {
    if let Ok(mut current) = SEARCH_URL.write() {
        *current = url;
    }
}

/// Turns what the user typed into the address bar into a URL to load.
///
/// - Text with a scheme (`https://`, `about:`, `file://`) is used as is.
/// - Text that looks like a host (`example.com`, `localhost:8080`) gets `https://`.
/// - Anything else becomes a web search.
pub fn normalize_input(input: &str) -> String {
    let input = input.trim();
    if input.is_empty() {
        return "about:blank".to_string();
    }
    if has_scheme(input) {
        return input.to_string();
    }
    if looks_like_host(input) {
        return format!("https://{input}");
    }
    let search = SEARCH_URL
        .read()
        .map_or("https://www.google.com/search?q=", |s| *s);
    format!("{search}{}", encode_query(input))
}

fn has_scheme(input: &str) -> bool {
    match input.split_once(':') {
        Some((scheme, rest)) => {
            let known = matches!(scheme, "about" | "data" | "file" | "http" | "https");
            known
                || (rest.starts_with("//")
                    && !scheme.is_empty()
                    && scheme
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)))
        }
        None => false,
    }
}

fn looks_like_host(input: &str) -> bool {
    if input.contains(char::is_whitespace) {
        return false;
    }
    let host = input.split(['/', '?', '#']).next().unwrap_or("");
    let name = host.rsplit_once(':').map_or(host, |(name, port)| {
        if port.chars().all(|c| c.is_ascii_digit()) {
            name
        } else {
            host
        }
    });
    name == "localhost" || (name.contains('.') && !name.starts_with('.') && !name.ends_with('.'))
}

fn encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Whether a page at `sender` may report `reported` as its new address after
/// changing it without a page load. Any script on a page can send such a
/// report, so it only counts within the page's own site (scheme, host and
/// port), the same limit browsers put on `history.pushState`. Otherwise a
/// page could show another site's address in the address bar.
pub(crate) fn may_report_url(sender: &str, reported: &str) -> bool {
    // Browsers percent-encode everything else in `location.href`.
    reported.bytes().all(|b| b.is_ascii_graphic())
        && web_origin(reported).is_some_and(|origin| web_origin(sender) == Some(origin))
}

/// The scheme and host (with port) of a web address, in lower case. `None`
/// for other addresses, and for ones that hold a user name, which can be
/// made to look like a host.
fn web_origin(url: &str) -> Option<(String, String)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = rest.split(['/', '\\', '?', '#']).next()?;
    if host.is_empty() || host.contains('@') {
        return None;
    }
    Some((scheme, host.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::{may_report_url, normalize_input};

    #[test]
    fn pages_report_addresses_on_their_own_site() {
        for (sender, reported) in [
            ("https://x.com/home", "https://x.com/user/status/1"),
            ("https://X.com", "https://x.com/?a=b#c"),
            ("http://127.0.0.1:8765/", "http://127.0.0.1:8765/two"),
        ] {
            assert!(may_report_url(sender, reported), "{sender} {reported}");
        }
    }

    #[test]
    fn pages_cannot_report_other_addresses() {
        let sender = "https://evil.example/page";
        for reported in [
            "https://accounts.google.com/signin",
            "http://evil.example/",
            "https://evil.example:8443/",
            "https://evil.example.google.com/",
            "https://accounts.google.com\\@evil.example/",
            "https://accounts.google.com@evil.example/",
            "https://evil.example@accounts.google.com/",
            "https://evil.example/a b",
            "https://evil.example/%a\u{e9}",
            "https://evil.example/\u{202e}moc",
            "file:///C:/secret.txt",
            "about:blank",
            "",
        ] {
            assert!(!may_report_url(sender, reported), "{reported}");
        }
        assert!(!may_report_url("about:blank", "about:blank"));
        assert!(!may_report_url("", "https://evil.example/"));
    }

    #[test]
    fn keeps_urls_with_scheme() {
        assert_eq!(
            normalize_input("https://example.com"),
            "https://example.com"
        );
        assert_eq!(normalize_input("about:blank"), "about:blank");
        assert_eq!(normalize_input("file:///tmp/a.html"), "file:///tmp/a.html");
    }

    #[test]
    fn adds_https_to_hosts() {
        assert_eq!(normalize_input("example.com"), "https://example.com");
        assert_eq!(
            normalize_input(" rust-lang.org/learn "),
            "https://rust-lang.org/learn"
        );
        assert_eq!(normalize_input("localhost:8080"), "https://localhost:8080");
    }

    #[test]
    fn searches_everything_else() {
        assert_eq!(
            normalize_input("rust browser"),
            "https://www.google.com/search?q=rust+browser"
        );
        assert_eq!(
            normalize_input("c++"),
            "https://www.google.com/search?q=c%2B%2B"
        );
        assert_eq!(
            normalize_input("hello"),
            "https://www.google.com/search?q=hello"
        );
    }

    #[test]
    fn empty_input_is_blank_page() {
        assert_eq!(normalize_input("   "), "about:blank");
    }
}
