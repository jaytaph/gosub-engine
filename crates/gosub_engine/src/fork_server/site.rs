//! The unit renderer processes are keyed by.

use cow_utils::CowUtils as _;
use psl::Psl as _;
use url::Url;

/// The "site" of a URL, Chromium's definition: scheme plus registrable domain
/// (eTLD+1), so `https://news.example.co.uk` and `https://example.co.uk` are
/// one site while `http://` and `https://` are two. Hosts with no registrable
/// portion (IP addresses, `localhost`, unknown suffixes) are their own site.
/// URLs without a host (`about:`, `data:`) key on the scheme alone. The host is in
/// lowercase, also where `url` keeps it as written.
pub fn site_of(url: &Url) -> String {
    let scheme = url.scheme();
    let Some(host) = url.host_str() else {
        return format!("{scheme}:");
    };
    // `url` lowercases a name and recognises an IPv4 address for the special
    // schemes only; under gopher, gemini or finger the host is as written.
    let host: &str = &host.cow_to_ascii_lowercase();
    // Only a domain goes through the suffix list: it happily reads `127.0.0.1`
    // as the domain `0.1`, and `a.co.uk..` as `uk..`.
    let registrable = if is_domain(host) {
        psl::List
            .domain(host.as_bytes())
            .and_then(|d| std::str::from_utf8(d.as_bytes()).ok())
            .unwrap_or(host)
    } else {
        host
    };
    format!("{scheme}://{registrable}")
}

/// Whether `host`, in lowercase, is a name the resolver takes, without an empty label and
/// not ending in a number: the last labels of `a.127.1` are an address. A number is what the
/// URL Standard's "ends in a number checker" says, and what the sockets read as one (`+1`).
fn is_domain(host: &str) -> bool {
    if !matches!(gosub_dns::Host::parse(host), Ok(gosub_dns::Host::Name(_))) {
        return false;
    }
    let host = host.strip_suffix('.').unwrap_or(host);
    let last = host.rsplit('.').next().unwrap_or(host);
    let number = last.bytes().all(|b| b.is_ascii_digit())
        || last
            .strip_prefix("0x")
            .is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
        || gosub_dns::parse_ip_literal(last).is_some();
    !number && !host.split('.').any(str::is_empty)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(s: &str) -> String {
        site_of(&Url::parse(s).expect("test url"))
    }

    #[test]
    fn subdomains_share_a_site_but_schemes_do_not() {
        assert_eq!(site("https://news.example.co.uk/x"), "https://example.co.uk");
        assert_eq!(site("https://example.co.uk/"), "https://example.co.uk");
        assert_ne!(site("http://example.com/"), site("https://example.com/"));
        // one trailing dot is part of a valid name, and is kept
        assert_eq!(site("gemini://news.example.co.uk./"), "gemini://example.co.uk.");
    }

    #[test]
    fn hosts_without_a_registrable_domain_stand_alone() {
        assert_eq!(site("http://localhost:8080/"), "http://localhost");
        assert_eq!(site("http://127.0.0.1/"), "http://127.0.0.1");
        assert_eq!(site("about:blank"), "about:");
    }

    #[test]
    fn an_address_stands_alone_under_any_scheme() {
        assert_eq!(site("gopher://192.168.0.1/"), "gopher://192.168.0.1");
        assert_ne!(site("gopher://203.0.0.1/"), site("gopher://192.168.0.1/"));
        assert_ne!(site("gemini://203.0.0.1/"), site("gemini://127.0.0.1/"));
        assert_ne!(site("finger://203.0.1.1/"), site("finger://192.168.1.1/"));
        // hex and trailing-dot forms are addresses to the sockets as well
        assert_ne!(site("gopher://0xcb.0.0.1/"), site("gopher://0xC0.0xA8.0.1/"));
        assert_ne!(site("gopher://203.0.0.1./"), site("gopher://192.168.0.1./"));
        assert_eq!(site("gemini://[::1]/"), "gemini://[::1]");
        // spellings only a proxy is asked for
        assert_ne!(site("gopher://203.0.0.1../"), site("gopher://192.168.0.1../"));
        assert_ne!(site("http://203.0.0.1../"), site("http://192.168.0.1../"));
        assert_ne!(site("gopher://203.0.0.+1/"), site("gopher://192.168.0.+1/"));
    }

    #[test]
    fn a_host_that_ends_in_a_number_does_not_share_the_site_of_an_address() {
        assert_ne!(site("gopher://evil.127.1/"), site("gopher://127.1/"));
        assert_ne!(site("gopher://evil.127.1./"), site("gopher://127.1./"));
        assert_ne!(site("gopher://evil.1.0X1/"), site("gopher://1.0X1/"));
        assert_ne!(site("gemini://x.192.168.1/"), site("gemini://168.1/"));
        for last in ["+1", "0+1", "0x+1", "+1."] {
            for scheme in ["gopher", "http"] {
                let address = site(&format!("{scheme}://127.{last}/"));
                assert_ne!(site(&format!("{scheme}://evil.127.{last}/")), address);
            }
        }
        assert_eq!(site("gemini://a.example.x1/"), "gemini://example.x1");
    }

    #[test]
    fn a_name_is_looked_up_in_lowercase_under_any_scheme() {
        assert_eq!(site("gemini://news.example.co.UK/x"), "gemini://example.co.uk");
        assert_eq!(site("gemini://Example.CO.UK/"), site("gemini://example.co.uk/"));
        assert_ne!(site("gopher://evil.co.UK/"), site("gopher://victim.co.UK/"));
        assert_ne!(site("gopher://a.github.IO/"), site("gopher://b.github.IO/"));
        assert_eq!(site("finger://LocalHost/"), "finger://localhost");
        assert_eq!(site("http://evil.co.UK/"), "http://evil.co.uk");
    }

    /// None of these resolves here, but a proxy can be handed the host as written.
    #[test]
    fn a_host_that_is_no_valid_name_stands_alone() {
        assert_ne!(site("gemini://evil.co.uk../"), site("gemini://bank.co.uk../"));
        assert_ne!(site("http://evil.co.uk../"), site("http://bank.co.uk../"));
        // the suffix `\u{516c}\u{53f8}.cn`, which `url` percent-encodes here
        assert_ne!(
            site("gemini://evil.\u{516c}\u{53f8}.cn/"),
            site("gemini://bank.\u{516c}\u{53f8}.cn/")
        );
        assert_ne!(site("gopher://evil..co.uk/"), site("gopher://bank..co.uk/"));
    }
}
