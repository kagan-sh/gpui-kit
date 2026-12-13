//! The transport `fetch` and `download` share: one client shape, one redirect
//! shape, one loopback pin.
//!
//! Policy stays with the callers — `fetch` re-checks `Capabilities` and
//! header replay, `download` re-checks its host grants — so a second policy
//! here would be a second policy to keep in step with the first.

use std::time::Duration;

/// What `fetch` and the download below send when the script names no
/// `User-Agent`. Some APIs — GitHub's among them — refuse a request without one.
pub(crate) const USER_AGENT: &str = concat!("gpui-shell/", env!("CARGO_PKG_VERSION"));

/// The default `User-Agent` sits on the client rather than in the request's
/// headers: a header the script sets still replaces it, and it does not count
/// as a caller-supplied header that `fetch` keeps on its origin.
pub(crate) fn client_builder() -> reqwest::blocking::ClientBuilder {
    reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
}

pub(crate) fn http_client_for(
    url: &reqwest::Url,
) -> std::result::Result<reqwest::blocking::Client, String> {
    let mut builder = client_builder();
    let host = url.host_str().unwrap_or_default();
    if is_loopback_host(host) {
        builder = pin_loopback(builder, host);
    }
    builder
        .build()
        .map_err(|error| format!("creating HTTP client failed: {error}"))
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_end_matches('.');
    let dns = bare.to_ascii_lowercase();
    dns == "localhost" || dns.ends_with(".localhost") || is_loopback_literal(host)
}

/// True for `127.0.0.0/8`, `0.0.0.0`, `::1`, `::`, and IPv4-mapped forms such as
/// `[::ffff:127.0.0.1]` and `[::ffff:0:0]` that dial this computer once brackets
/// are stripped.
fn is_loopback_literal(raw: &str) -> bool {
    let address = raw.trim_start_matches('[').trim_end_matches(']');
    match address.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Ok(std::net::IpAddr::V6(ip)) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|ip| ip.is_loopback() || ip.is_unspecified())
        }
        Err(_) => false,
    }
}

/// Loopback hops must not leave the machine through a proxy or through a
/// `localhost` DNS answer that points elsewhere. The request host is pinned too
/// when it is a name (`localhost.`, `foo.localhost`), so a poisoned DNS answer
/// cannot send it off this computer. IP literals need no DNS pin.
pub(crate) fn pin_loopback(
    builder: reqwest::blocking::ClientBuilder,
    host: &str,
) -> reqwest::blocking::ClientBuilder {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    let loopback = [
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
    ];
    debug_assert!(loopback.iter().all(|addr| addr.ip().is_loopback()));
    let builder = builder.no_proxy().resolve_to_addrs("localhost", &loopback);
    if host.eq_ignore_ascii_case("localhost") || is_loopback_literal(host) {
        builder
    } else {
        builder.resolve_to_addrs(host, &loopback)
    }
}

pub(crate) fn follows_location(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::MOVED_PERMANENTLY
            | reqwest::StatusCode::FOUND
            | reqwest::StatusCode::SEE_OTHER
            | reqwest::StatusCode::TEMPORARY_REDIRECT
            | reqwest::StatusCode::PERMANENT_REDIRECT
    )
}

pub(crate) fn rewrite_redirect_request(
    status: reqwest::StatusCode,
    method: &mut reqwest::Method,
    headers: &mut reqwest::header::HeaderMap,
    body: &mut Vec<u8>,
) {
    let becomes_get = ((status == reqwest::StatusCode::MOVED_PERMANENTLY
        || status == reqwest::StatusCode::FOUND)
        && *method == reqwest::Method::POST)
        || (status == reqwest::StatusCode::SEE_OTHER && *method != reqwest::Method::HEAD);
    if becomes_get {
        *method = reqwest::Method::GET;
        body.clear();
        headers.remove(reqwest::header::CONTENT_LENGTH);
        headers.remove(reqwest::header::CONTENT_TYPE);
    }
}

/// A client that reaches the test's own loopback listener and nothing else.
/// `pin_loopback` must replace the poisoned resolve below; without the pin the
/// request dials TEST-NET-1 and fails.
#[cfg(test)]
pub(crate) fn direct_test_client() -> std::result::Result<reqwest::blocking::Client, reqwest::Error>
{
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    // Resolve `localhost` to TEST-NET-1 first; `pin_loopback` must replace it.
    // A missing pin dials 192.0.2.1 and the request fails.
    let poisoned = [SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 0)];
    pin_loopback(
        client_builder().resolve_to_addrs("localhost", &poisoned),
        "localhost",
    )
    .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_hosts_are_recognised_by_name_and_address() {
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("LOCALHOST"));
        assert!(is_loopback_host("localhost."));
        assert!(is_loopback_host("foo.localhost"));
        assert!(is_loopback_host("Foo.Localhost."));
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("0.0.0.0"));
        assert!(is_loopback_host("::1"));
        assert!(is_loopback_host("[::1]"));
        assert!(is_loopback_host("::"));
        assert!(is_loopback_host("[::]"));
        assert!(is_loopback_host("::ffff:127.0.0.1"));
        assert!(is_loopback_host("[::ffff:127.0.0.1]"));
        assert!(is_loopback_host("[::ffff:7f00:1]"));
        assert!(is_loopback_host("[::ffff:0:0]"));
        assert!(!is_loopback_host("example.test"));
        assert!(!is_loopback_host("192.168.0.1"));
        assert!(!is_loopback_host("::ffff:c0a8:1"));
    }

    #[test]
    fn a_loopback_client_builds_with_proxy_bypass() {
        let url = reqwest::Url::parse("http://127.0.0.1:9/").expect("URL");
        http_client_for(&url).expect("loopback client");
        let url = reqwest::Url::parse("http://localhost:9/").expect("URL");
        http_client_for(&url).expect("localhost client");
        let url = reqwest::Url::parse("https://[::ffff:127.0.0.1]/").expect("URL");
        http_client_for(&url).expect("mapped loopback client");
    }

    /// Without `pin_loopback`'s `resolve_to_addrs`, the poisoned resolver below
    /// dials TEST-NET-1 (`192.0.2.1`) and the request fails.
    #[test]
    fn pin_loopback_overrides_a_poisoned_localhost_resolve() {
        use std::io::{Read as _, Write as _};
        use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
        use std::thread;
        use std::time::Duration;

        let loopback = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
        let port = loopback.local_addr().expect("loopback address").port();
        let loopback_server = thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = loopback.accept().expect("loopback connection");
                let mut request = [0; 1024];
                let _ = stream.read(&mut request);
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nlocal",
                    )
                    .expect("loopback response");
            }
        });

        let poisoned = [SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 0)];
        let unpinned = client_builder()
            .timeout(Duration::from_millis(400))
            .resolve_to_addrs("localhost", &poisoned)
            .build()
            .expect("poisoned client");
        assert!(
            unpinned
                .get(format!("http://localhost:{port}/pin"))
                .send()
                .is_err(),
            "poisoned localhost resolve reached loopback without a pin"
        );

        for host in ["localhost", "localhost.", "foo.localhost"] {
            let mut builder = client_builder().resolve_to_addrs("localhost", &poisoned);
            if host != "localhost" {
                builder = builder.resolve_to_addrs(host, &poisoned);
            }
            let client = pin_loopback(builder, host).build().expect("pinned client");
            let response = client
                .get(format!("http://{host}:{port}/pin"))
                .send()
                .unwrap_or_else(|error| panic!("{host} fetch: {error}"));
            assert_eq!(response.status(), reqwest::StatusCode::OK, "{host}");
            assert_eq!(response.text().expect("body"), "local", "{host}");
        }
        loopback_server.join().expect("loopback server");
    }
}
