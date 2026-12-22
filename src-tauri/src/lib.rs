pub mod discovery;

use std::net::Ipv6Addr;
use url::Url;

/// Only a user-entered URL may carry the host's one-time sign-in path or query.
/// Callers must use origin() for history, window titles and discovery.
pub fn connection_url(input: &str) -> Result<Url, &'static str> {
    let raw = input.trim();
    let invalid = "请输入有效的主机地址或 TailRemote 连接链接";
    if raw.is_empty()
        || raw.len() > 4096
        || raw.contains(['\\', '@'])
        || raw.contains(char::is_whitespace)
    {
        return Err(invalid);
    }
    let url = if raw.contains("://") {
        Url::parse(raw).map_err(|_| invalid)?
    } else {
        let host = match raw.parse::<Ipv6Addr>() {
            Ok(ip) => format!("[{ip}]"),
            Err(_) => raw.to_owned(),
        };
        let authority = host.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty() || authority.ends_with(':') {
            return Err(invalid);
        }
        let mut url = Url::parse(&format!("http://{host}")).map_err(|_| invalid)?;
        let tls = url
            .host_str()
            .is_some_and(|s| s.trim_end_matches('.').ends_with(".ts.net"))
            || url.port() == Some(7443);
        let has_port = authority
            .rsplit(']')
            .next()
            .unwrap_or_default()
            .contains(':');
        if !has_port {
            url.set_port(Some(if tls { 7443 } else { 7444 }))
                .map_err(|_| invalid)?;
        }
        if tls {
            url.set_scheme("https").map_err(|_| invalid)?;
        }
        url
    };
    let host = url.host_str().ok_or(invalid)?.trim_end_matches('.');
    if !matches!(url.scheme(), "https" | "http")
        || host.is_empty()
        || host.ends_with(".localhost")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port() == Some(0)
    {
        return Err(invalid);
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_and_default_ports() {
        for (input, expected) in [
            (" 192.168.1.100 ", "http://192.168.1.100:7444/"),
            ("mac.lan:8100", "http://mac.lan:8100/"),
            ("mini.EXAMPLE.ts.net", "https://mini.example.ts.net:7443/"),
            ("fd12::1", "http://[fd12::1]:7444/"),
            ("[fd12::1]", "http://[fd12::1]:7444/"),
            ("[fd12::1]:7443", "https://[fd12::1]:7443/"),
            ("http://mac.local", "http://mac.local/"),
            ("https://mini.example:5443/", "https://mini.example:5443/"),
        ] {
            assert_eq!(connection_url(input).unwrap().as_str(), expected);
        }
    }

    #[test]
    fn share_credentials_do_not_belong_to_the_origin() {
        let url = connection_url("HTTP://mac.local:7444/t/ABCDEF?token=secret#data").unwrap();
        assert_eq!(url.path(), "/t/ABCDEF");
        assert_eq!(url.origin().ascii_serialization(), "http://mac.local:7444");
    }

    #[test]
    fn reject_non_web_and_reserved_targets() {
        for input in [
            "",
            "bad domain",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "tauri://localhost",
            "http://a:b@host",
            "https://ipc.localhost",
            "tauri.localhost.",
            "host:65536",
            "box:0",
        ] {
            assert!(connection_url(input).is_err(), "{input}");
        }
    }
}
