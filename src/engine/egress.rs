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
