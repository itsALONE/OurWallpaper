//! Shared policy for native HTTP connections, including redirect targets.
use std::net::IpAddr;
use ureq::unversioned::{
    resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver},
    transport::{DefaultConnector, NextTimeout},
};
use ureq::{Agent, Error, config::Config, http::Uri};

fn public_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && a != 0
                && a < 224
                && !(a == 100 && (64..=127).contains(&b))
                && !matches!((a, b, c), (198, 18..=19, _) | (192, 0, 0) | (192, 88, 99))
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            (0x2000..0x4000).contains(&a)
                && a != 0x2002
                && a != 0x3fff
                && !(a == 0x2001 && (b <= 0x1ff || b == 0xdb8))
        }
    }
}

fn allowed(uri: &Uri, updater: bool) -> bool {
    let Some(authority) = uri.authority() else {
        return false;
    };
    if !matches!(uri.scheme_str(), Some("https" | "http"))
        || authority.as_str().contains('@')
        || authority.as_str().ends_with(':')
        || uri.port_u16() == Some(0)
    {
        return false;
    }
    let host = authority.host().trim_end_matches('.').to_ascii_lowercase();
    if updater {
        return uri.scheme_str() == Some("https")
            && uri.port_u16().unwrap_or(443) == 443
            && matches!(
                host.as_str(),
                "github.com"
                    | "api.github.com"
                    | "release-assets.githubusercontent.com"
                    | "objects.githubusercontent.com"
                    | "github-releases.githubusercontent.com"
            );
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        return public_ip(ip);
    }
    host.contains('.')
        && !host.ends_with(".local")
        && !host.ends_with(".localhost")
        && host.split('.').all(|s| {
            !s.is_empty()
                && s.len() <= 63
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && host
            .rsplit('.')
            .next()
            .is_some_and(|s| !s.starts_with("0x") && s.bytes().any(|b| b.is_ascii_alphabetic()))
}

pub(crate) fn valid_link(raw: &str) -> bool {
    raw.len() <= 16384
        && !raw.contains('\\')
        && !raw.chars().any(|c| c.is_control() || c.is_whitespace())
        && raw.parse::<Uri>().is_ok_and(|uri| allowed(&uri, false))
}

#[derive(Debug)]
struct PublicResolver {
    updater: bool,
}
impl Resolver for PublicResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, Error> {
        if !allowed(uri, self.updater) {
            return Err(Error::BadUri(
                "Only public web destinations are allowed".into(),
            ));
        }
        // Check exactly the socket addresses the connector receives, without a second DNS lookup.
        let addrs = DefaultResolver::default().resolve(uri, config, timeout)?;
        if addrs.iter().any(|addr| !public_ip(addr.ip())) {
            return Err(Error::HostNotFound);
        }
        Ok(addrs)
    }
}

pub(crate) fn agent(config: Config, updater: bool) -> Agent {
    Agent::with_parts(
        config,
        DefaultConnector::default(),
        PublicResolver { updater },
    )
}

pub(crate) const VIDEO_ACCEPT: &str = "video/mp4,video/*;q=0.9,application/octet-stream;q=0.8,*/*;q=0.5";
pub(crate) const IMAGE_ACCEPT: &str = "image/webp,image/jpeg,image/png,image/*;q=0.8,*/*;q=0.5";
pub(crate) const HTML_ACCEPT: &str = "text/html,application/xhtml+xml,*/*;q=0.8";
type Request = ureq::RequestBuilder<ureq::typestate::WithoutBody>;

fn media_request(mut req: Request, accept: &str) -> Request {
    let secure = req.uri_ref().is_some_and(|u| u.scheme_str() == Some("https"));
    if req.headers_ref().is_some_and(|h| !h.contains_key("accept")) {
        req = req.header("Accept", accept);
    }
    // Keep the agent's TLS, redirect limit, auth stripping and public resolver
    // on every hop. Inspect the final response before converting status to Err.
    req.config().https_only(secure).http_status_as_error(false).build()
}

fn failure_context(id: &str, status: u16, uri: &Uri) -> String {
    let id = if !id.is_empty() && id.len() <= 128
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
        id
    } else { "unknown" };
    format!("wallpaper={id} HTTP {status} host={}", uri.host().unwrap_or("unknown"))
}

pub(crate) trait MediaRequest {
    fn media_call(self, id: &str, accept: &str) -> Result<ureq::http::Response<ureq::Body>, Error>;
}

impl MediaRequest for Request {
    fn media_call(self, id: &str, accept: &str) -> Result<ureq::http::Response<ureq::Body>, Error> {
        use ureq::ResponseExt;
        let response = media_request(self, accept).call()?;
        let status = response.status();
        if !status.is_success() {
            log::warn!("Media request failed: {}", failure_context(id, status.as_u16(), response.get_uri()));
            return Err(Error::StatusCode(status.as_u16()));
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_web_destinations_only() {
        for url in [
            "file:///movie.mp4",
            "javascript:",
            "http://localhost/movie",
            "http://127.0.0.1/",
            "https://192.168.1.2/",
            "http://10.1.2.3/",
            "http://172.16.0.1/",
            "http://169.254.1.2/",
            "http://[::1]/",
            "http://[fd00::1]/",
            "https://[::ffff:127.0.0.1]/",
            "http://100.64.0.1/",
            "https://user@example.com/",
            "http://127.1",
            "http://intranet",
        ] {
            assert!(!valid_link(url), "{url}");
        }
        assert!(valid_link("https://www.youtube.com/watch?v=abc"));
        assert!(valid_link("https://[2606:4700:4700::1111]/"));
        assert!(valid_link("https://8.8.8.8/"));
    }
    #[test]
    fn media_headers_and_redirect_policy_preserve_cdn_access_and_privacy() {
        let request = media_request(ureq::get("https://motionbgs.com/dl/hd/53/")
            .header("User-Agent", "Mozilla/5.0")
            .header("Referer", "https://motionbgs.com/")
            .header("Range", "bytes=0-0"), VIDEO_ACCEPT);
        let headers = request.headers_ref().unwrap();
        assert_eq!(headers["accept"], VIDEO_ACCEPT);
        assert_eq!(headers["range"], "bytes=0-0");
        assert_eq!(headers["referer"], "https://motionbgs.com/");
        assert_eq!(headers["user-agent"], "Mozilla/5.0");
        let cdn: Uri = "https://cdn.example.org/secret?signature=hidden".parse().unwrap();
        assert!(allowed(&cdn, false));
        assert!(!allowed(&"https://127.0.0.1/private".parse().unwrap(), false));
        assert_eq!(failure_context("mbgs_53", 403, &cdn), "wallpaper=mbgs_53 HTTP 403 host=cdn.example.org");
        assert_eq!(failure_context("bad?token", 404, &cdn), "wallpaper=unknown HTTP 404 host=cdn.example.org");
        let custom = media_request(ureq::head("https://example.org").header("Accept", "video/mp4"), VIDEO_ACCEPT);
        assert_eq!(custom.headers_ref().unwrap()["accept"], "video/mp4");
    }

    #[test]
    fn redirected_get_preserves_media_headers_and_surfaces_final_status() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::time::Duration;

        // A test-only loopback transport. Production PublicResolver intentionally
        // rejects these addresses. No public network access or system proxy.
        let agent = Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .proxy(None)
            .build()
            .new_agent();
        for code in [403, 404] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                for redirect in [true, false] {
                    let (mut conn, _) = listener.accept().unwrap();
                    conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    let request = BufReader::new(&conn)
                        .lines()
                        .map_while(Result::ok)
                        .take_while(|line| !line.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n")
                        .to_ascii_lowercase();
                    let status = if redirect {
                        "302 Found\r\nLocation: /media".to_owned()
                    } else {
                        format!("{code} Unavailable")
                    };
                    write!(conn, "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                    if !redirect {
                        assert!(request.starts_with("get /media "));
                        for header in ["range: bytes=0-0", "accept: video/mp4", "user-agent: mozilla/5.0",
                            "referer: https://motionbgs.com/"] {
                            assert!(request.contains(header), "Missing {header}");
                        }
                    }
                }
            });
            let result = agent.get(format!("http://{address}/start"))
                .header("User-Agent", "Mozilla/5.0")
                .header("Referer", "https://motionbgs.com/")
                .header("Range", "bytes=0-0")
                .media_call("mbgs_53", VIDEO_ACCEPT);
            assert!(matches!(result, Err(Error::StatusCode(n)) if n == code));
            server.join().unwrap();
        }
    }

    #[test]
    fn updater_redirects_require_exact_tls_hosts() {
        for url in [
            "http://github.com/",
            "https://github.com.example.org/",
            "https://example.com/",
            "https://api.github.com:8080/",
        ] {
            assert!(!allowed(&url.parse().unwrap(), true));
        }
        assert!(allowed(
            &"https://release-assets.githubusercontent.com/asset"
                .parse()
                .unwrap(),
            true
        ));
    }
    #[test]
    fn body_budget_is_enforced_without_length() {
        let mut body = ureq::Body::builder().reader(std::io::Cursor::new(vec![b'x'; 1025]));
        assert!(body.with_config().limit(1024).read_to_string().is_err());
    }
}
