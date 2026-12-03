//! `http://` and `https://` URLs: what a request needs of one (the host,
//! the port, the path and query), and a redirect's `Location` against it.

use alloc::format;
use alloc::string::{String, ToString};

/// A URL a request can go to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    pub https: bool,
    /// a name or an IPv4 address, lowercase
    pub host: String,
    pub port: u16,
    /// from the `/`, the query included, no fragment
    pub target: String,
}

impl Url {
    /// `s` read, or why not.
    pub fn parse(s: &str) -> Result<Url, String> {
        let s = s.trim();
        let (https, rest) = if let Some(r) = strip_prefix_ci(s, "https://") {
            (true, r)
        } else if let Some(r) = strip_prefix_ci(s, "http://") {
            (false, r)
        } else {
            return Err(format!("Not an http:// or https:// URL: {s}"));
        };
        let rest = rest.split('#').next().unwrap_or("");
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, target) = rest.split_at(end);
        // user:password@ (not sent: no basic auth from URLs)
        let authority = authority.rsplit('@').next().unwrap_or("");
        if authority.starts_with('[') {
            return Err(String::from("IPv6 addresses aren't supported"));
        }
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() => {
                let port = (p.parse::<u16>().ok())
                    .filter(|&p| p != 0)
                    .ok_or_else(|| format!("Bad port in URL: {p}"))?;
                (h, port)
            }
            Some((h, _)) => (h, default_port(https)),
            None => (authority, default_port(https)),
        };
        let host_ok = |h: &str| {
            !h.is_empty() && (h.bytes()).all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
        };
        if !host_ok(host) {
            return Err(format!("Bad host in URL: {s}"));
        }
        let target = if target.is_empty() {
            String::from("/")
        } else if target.starts_with('?') {
            format!("/{target}")
        } else {
            target.to_string()
        };
        if target.bytes().any(|b| b <= b' ' || b == 0x7f) {
            return Err(String::from("Spaces or control characters in URL"));
        }
        Ok(Url {
            https,
            host: host.to_ascii_lowercase(),
            port,
            target,
        })
    }

    /// `Host`'s value: the port only when it isn't the scheme's.
    pub fn authority(&self) -> String {
        if self.port == default_port(self.https) {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// `location` (a redirect's) against this URL.
    pub fn join(&self, location: &str) -> Result<Url, String> {
        let l = location.trim();
        if strip_prefix_ci(l, "http://").is_some() || strip_prefix_ci(l, "https://").is_some() {
            return Url::parse(l);
        }
        let scheme = if self.https { "https:" } else { "http:" };
        if l.starts_with("//") {
            return Url::parse(&format!("{scheme}{l}"));
        }
        let base = format!("{scheme}//{}", self.authority());
        if l.starts_with('/') {
            return Url::parse(&format!("{base}{l}"));
        }
        if l.starts_with('?') {
            let path = self.target.split('?').next().unwrap_or("/");
            return Url::parse(&format!("{base}{path}{l}"));
        }
        // relative to the path's directory
        let path = self.target.split('?').next().unwrap_or("/");
        let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
        Url::parse(&format!("{base}{dir}{l}"))
    }
}

impl core::fmt::Display for Url {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let scheme = if self.https { "https" } else { "http" };
        write!(f, "{scheme}://{}{}", self.authority(), self.target)
    }
}

fn default_port(https: bool) -> u16 {
    if https { 443 } else { 80 }
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &s[prefix.len()..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn parses() {
        let a = u("HTTPS://Example.org");
        assert_eq!((a.https, a.host.as_str(), a.port, a.target.as_str()), (true, "example.org", 443, "/"));
        let b = u("http://user:pw@10.0.0.2:8080/a/b?x=1#frag");
        assert_eq!((b.host.as_str(), b.port, b.target.as_str()), ("10.0.0.2", 8080, "/a/b?x=1"));
        assert_eq!(u("http://h?q").target, "/?q");
        assert_eq!(u("http://h:80/").to_string(), "http://h/");
        assert_eq!(u("https://h:8443/x").to_string(), "https://h:8443/x");
        assert!(Url::parse("ftp://h/").is_err());
        assert!(Url::parse("http://h:99999/").is_err());
        assert!(Url::parse("http:///x").is_err());
        assert!(Url::parse("http://[::1]/").is_err());
        assert!(Url::parse("http://h/a b").is_err());
    }

    #[test]
    fn joins() {
        let base = u("https://h.org/a/b/c?q=1");
        assert_eq!(base.join("http://x.org/y").unwrap().to_string(), "http://x.org/y");
        assert_eq!(base.join("//x.org/y").unwrap().to_string(), "https://x.org/y");
        assert_eq!(base.join("/z").unwrap().to_string(), "https://h.org/z");
        assert_eq!(base.join("d?e").unwrap().to_string(), "https://h.org/a/b/d?e");
        assert_eq!(base.join("?r").unwrap().to_string(), "https://h.org/a/b/c?r");
    }
}
