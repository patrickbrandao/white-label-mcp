//! Listas de proxies confiáveis e de origens de navegador.

use std::net::{IpAddr, Ipv6Addr};

use ipnet::{IpNet, Ipv4Net};

/// Faixas confiáveis quando `TRUSTED_PROXIES` está vazia. A lista é a de
/// `specs/008-acesso-ip-e-limites.md`, sem acréscimos.
const PRIVATE_RANGES: [&str; 20] = [
    "0.0.0.0/8",
    "10.0.0.0/8",
    "100.64.0.0/10",
    "127.0.0.0/8",
    "169.254.0.0/16",
    "172.16.0.0/12",
    "192.0.0.0/24",
    "192.0.2.0/24",
    "192.88.99.0/24",
    "192.168.0.0/16",
    "198.18.0.0/15",
    "198.51.100.0/24",
    "203.0.113.0/24",
    "224.0.0.0/4",
    "240.0.0.0/4",
    "255.255.255.255/32",
    "::1/128",
    "2001:db8::/32",
    "4000::/2",
    "8000::/1",
];

/// Lê prefixos ou IPs separados por vírgula. Texto em branco resulta nas faixas
/// privadas; com valor, elas são desconsideradas.
pub(super) fn trusted_proxies(text: &str) -> Result<Vec<IpNet>, String> {
    if text.trim().is_empty() {
        return PRIVATE_RANGES.into_iter().map(prefix).collect();
    }
    text.split(',').map(|entry| prefix(entry.trim())).collect()
}

fn prefix(text: &str) -> Result<IpNet, String> {
    let network = text
        .parse::<IpNet>()
        .or_else(|_| text.parse::<IpAddr>().map(IpNet::from))
        .map_err(|_| format!("{text:?} is not an IP address or a prefix such as 10.0.0.0/8"))?;
    // Os endereços são comparados já convertidos de IPv4 mapeado em IPv6. Com
    // prefixo menor que 96, `::ffff:10.0.0.0/8` viraria `::/8`: não confiaria no
    // proxy, e sim em endereços que ninguém informou.
    if let IpNet::V6(mapped) = network
        && let Some(address) = mapped.addr().to_ipv4_mapped()
    {
        return mapped
            .prefix_len()
            .checked_sub(96)
            .and_then(|length| Ipv4Net::new(address, length).ok())
            .map(|converted| IpNet::V4(converted.trunc()))
            .ok_or_else(|| {
                format!(
                    "{text:?} is an IPv4 range written as IPv6, which needs a prefix from 96 to \
                     128: 10.0.0.0/8 is ::ffff:10.0.0.0/104"
                )
            });
    }
    Ok(network.trunc())
}

/// Lê origens separadas por vírgula, na forma em que o navegador as envia no
/// cabeçalho `Origin`. Texto em branco resulta em lista vazia.
pub(super) fn allowed_origins(text: &str) -> Result<Vec<String>, String> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    text.split(',')
        .map(|entry| {
            let entry = entry.trim();
            origin(entry).ok_or_else(|| {
                format!("{entry:?} is not an origin such as https://app.example.com, without path")
            })
        })
        .collect()
}

/// `esquema://host[:porta]` em minúsculas e sem a porta padrão do esquema.
fn origin(text: &str) -> Option<String> {
    let text = text.to_ascii_lowercase();
    let (scheme, authority) = text.split_once("://")?;
    if !scheme.starts_with(|c: char| c.is_ascii_lowercase())
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
    {
        return None;
    }

    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (address, rest) = rest.split_once(']')?;
        let address: Ipv6Addr = address.parse().ok()?;
        let port = match rest {
            "" => None,
            _ => Some(rest.strip_prefix(':')?),
        };
        (format!("[{address}]"), port)
    } else {
        let (host, port) = match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        };
        let valid = |b: u8| b.is_ascii_alphanumeric() || b"-._".contains(&b);
        if host.is_empty() || !host.bytes().all(valid) {
            return None;
        }
        (host.to_owned(), port)
    };

    let port = match port {
        None => None,
        Some(digits) if digits.bytes().all(|b| b.is_ascii_digit()) => {
            Some(digits.parse::<u16>().ok().filter(|port| *port != 0)?)
        }
        Some(_) => return None,
    };
    Some(match (scheme, port) {
        (_, None) | ("http", Some(80)) | ("https", Some(443)) => format!("{scheme}://{host}"),
        (_, Some(port)) => format!("{scheme}://{host}:{port}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxies(text: &str) -> Vec<String> {
        let list = trusted_proxies(text).unwrap();
        list.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn blank_list_trusts_exactly_the_private_ranges() {
        assert_eq!(proxies(""), PRIVATE_RANGES);
        assert_eq!(proxies("  "), PRIVATE_RANGES);
    }

    #[test]
    fn informed_prefixes_replace_the_private_ranges() {
        assert_eq!(
            proxies("172.30.0.2, 10.20.0.0/16,fd00:1::10"),
            ["172.30.0.2/32", "10.20.0.0/16", "fd00:1::10/128"]
        );
    }

    #[test]
    fn prefixes_are_normalized() {
        assert_eq!(
            proxies("10.1.2.3/8,::ffff:172.18.0.5,::ffff:10.0.0.0/104,::/0"),
            ["10.0.0.0/8", "172.18.0.5/32", "10.0.0.0/8", "::/0"]
        );
    }

    #[test]
    fn ipv4_range_written_as_ipv6_is_the_ipv4_range() {
        for (text, expected) in [
            ("::ffff:10.1.2.3/96", "0.0.0.0/0"),
            ("::ffff:10.1.2.3/104", "10.0.0.0/8"),
            ("::ffff:a01:203/127", "10.1.2.2/31"),
            ("::ffff:10.1.2.3/128", "10.1.2.3/32"),
            ("::ffff:10.1.2.3", "10.1.2.3/32"),
        ] {
            assert_eq!(proxies(text), [expected], "{text}");
        }
        for length in 0..96 {
            let entry = format!("::ffff:10.0.0.0/{length}");
            let error = trusted_proxies(&format!("10.0.0.1,{entry}")).unwrap_err();
            assert!(error.starts_with(&format!("{entry:?}")), "{error}");
            assert!(error.contains("from 96 to 128"), "{error}");
        }
    }

    #[test]
    fn invalid_proxy_is_cited() {
        for (text, entry) in [
            ("10.0.0.0/33", "\"10.0.0.0/33\""),
            ("172.30.0.2/32, abc", "\"abc\""),
            ("fd00::/129", "\"fd00::/129\""),
            ("10.0.0.1:80", "\"10.0.0.1:80\""),
            ("fe80::1%eth0", "\"fe80::1%eth0\""),
            ("10.0.0.1,", "\"\""),
            (",", "\"\""),
        ] {
            let error = trusted_proxies(text).unwrap_err();
            assert!(error.starts_with(entry), "{error}");
        }
    }

    #[test]
    fn origins_are_normalized() {
        assert_eq!(allowed_origins(" "), Ok(Vec::new()));
        assert_eq!(
            allowed_origins(
                "https://App.Example.com:443, http://a:80,http://a:8080,https://a:80,\
                 http://[0:0::1]:3000,chrome-extension://abc"
            )
            .unwrap(),
            [
                "https://app.example.com",
                "http://a",
                "http://a:8080",
                "https://a:80",
                "http://[::1]:3000",
                "chrome-extension://abc",
            ]
        );
    }

    #[test]
    fn invalid_origin_is_cited() {
        for text in [
            "*",
            "null",
            "example.com",
            "https://",
            "https://a/",
            "https://a/path",
            "https://*.example.com",
            "https://user@a",
            "https://a:",
            "https://a:0",
            "https://a:+1",
            "https://a:70000",
            "https://[::1",
            "https://[::1]3000",
            "https://[a]",
            "https://é.com",
            "1http://a",
            "ht tp://a",
            "://a",
        ] {
            let error = allowed_origins(&format!("https://ok, {text}")).unwrap_err();
            assert!(error.contains(&format!("{text:?}")), "{error}");
        }
        assert!(allowed_origins("https://a,").is_err());
    }
}
