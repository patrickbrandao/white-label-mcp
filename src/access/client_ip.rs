//! IP real do cliente, mesmo atrás de proxy reverso (008 RF-13 a RF-20).

use std::{
    fmt::{self, Display},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

use axum::http::{HeaderMap, HeaderName};
use ipnet::IpNet;

use crate::observability::log::Event;

static X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");
static X_REAL_IP: HeaderName = HeaderName::from_static("x-real-ip");

/// Parte final de `X-Forwarded-For` que é lida, com as ocorrências unidas por
/// vírgula.
const FORWARDED_MAX_BYTES: usize = 2048;
const FORWARDED_MAX_ENTRIES: usize = 30;

/// De onde veio o IP do cliente.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpSource {
    XForwardedFor,
    XRealIp,
    Tcp,
}

/// Valor de `client_ip_source` nos logs.
impl Display for IpSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::XForwardedFor => "x-forwarded-for",
            Self::XRealIp => "x-real-ip",
            Self::Tcp => "tcp",
        })
    }
}

/// Resultado do cálculo, feito uma vez por requisição. IPv4 mapeado em IPv6 já
/// foi convertido, então os endereços podem ser comparados diretamente.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientIp {
    /// IP do cliente, para limites, sessões e logs.
    pub ip: IpAddr,
    pub source: IpSource,
    /// IP da conexão: o do proxy, quando há um.
    pub peer: IpAddr,
}

impl ClientIp {
    /// Acrescenta os três campos que todo log de requisição traz (RF-20).
    pub fn log(&self, event: Event) -> Event {
        self.fields()
            .into_iter()
            .fold(event, |event, (name, value)| {
                event.field(name, format_args!("{value}"))
            })
    }

    fn fields(&self) -> [(&'static str, &dyn Display); 3] {
        [
            ("client_ip", &self.ip),
            ("client_ip_source", &self.source),
            ("peer_ip", &self.peer),
        ]
    }
}

/// Calcula o IP do cliente. O segundo valor indica que um proxy confiável não o
/// informou, o que merece aviso.
pub(super) fn resolve(trusted: &[IpNet], headers: &HeaderMap, peer: IpAddr) -> (ClientIp, bool) {
    let peer = peer.to_canonical();
    let informed = if is_trusted(trusted, peer) {
        forwarded_for(trusted, headers)
            .map(|ip| (ip, IpSource::XForwardedFor))
            .or_else(|| real_ip(headers).map(|ip| (ip, IpSource::XRealIp)))
            .ok_or(true)
    } else {
        Err(false)
    };
    let (ip, source) = informed.unwrap_or((peer, IpSource::Tcp));
    (ClientIp { ip, source, peer }, informed == Err(true))
}

fn is_trusted(trusted: &[IpNet], ip: IpAddr) -> bool {
    trusted.iter().any(|network| network.contains(&ip))
}

/// Percorre `X-Forwarded-For` da direita para a esquerda, porque o cliente
/// controla o início da lista. `None` se ele faltar ou se houver uma entrada
/// inválida antes de achar o cliente.
fn forwarded_for(trusted: &[IpNet], headers: &HeaderMap) -> Option<IpAddr> {
    let entries = headers
        .get_all(&X_FORWARDED_FOR)
        .iter()
        .rev()
        .flat_map(|value| value.as_bytes().rsplit(|byte| *byte == b','));
    let mut leftmost = None;
    let mut size = 0;
    for entry in entries.take(FORWARDED_MAX_ENTRIES) {
        // Uma entrada que não cabe inteira fica de fora: cortada, ela poderia
        // virar outro IP válido.
        size += entry.len();
        if size > FORWARDED_MAX_BYTES {
            break;
        }
        size += 1; // a vírgula à esquerda
        let ip = parse(entry)?;
        leftmost = Some(ip);
        if !is_trusted(trusted, ip) {
            break;
        }
    }
    leftmost
}

/// `X-Real-IP`, se tiver exatamente um IP. Repetido, não vale: um proxy que
/// acrescenta em vez de substituir deixaria passar o valor do cliente.
fn real_ip(headers: &HeaderMap) -> Option<IpAddr> {
    let mut values = headers.get_all(&X_REAL_IP).iter();
    let value = values.next()?;
    match values.next() {
        None => parse(value.as_bytes()),
        Some(_) => None,
    }
}

/// Lê um IP, sem os espaços das pontas, a porta e a zona. Aceita `1.2.3.4`,
/// `1.2.3.4:80`, `2804::1`, `fe80::1%eth0`, `[2804::1]` e `[2804::1]:80`.
fn parse(entry: &[u8]) -> Option<IpAddr> {
    let text = str::from_utf8(entry.trim_ascii()).ok()?;
    let ip = if let Some(rest) = text.strip_prefix('[') {
        let (address, rest) = rest.split_once(']')?;
        if !rest.is_empty() {
            check_port(rest.strip_prefix(':')?)?;
        }
        parse_v6(address)?.into()
    } else if let Some((address, port)) = text.split_once(':')
        && !port.contains(':')
    {
        check_port(port)?;
        address.parse::<Ipv4Addr>().ok()?.into()
    } else if text.contains(':') {
        parse_v6(text)?.into()
    } else {
        text.parse::<Ipv4Addr>().ok()?.into()
    };
    Some(IpAddr::to_canonical(&ip))
}

fn parse_v6(text: &str) -> Option<Ipv6Addr> {
    let address = match text.split_once('%') {
        Some((_, "")) => return None,
        Some((address, _)) => address,
        None => text,
    };
    address.parse().ok()
}

fn check_port(text: &str) -> Option<u16> {
    // O `parse` aceitaria um sinal de mais.
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;
    use crate::config::Config;

    fn proxies(text: &str) -> Vec<IpNet> {
        let lookup = |name: &str| (name == "TRUSTED_PROXIES").then(|| text.into());
        Config::from_lookup(lookup).unwrap().trusted_proxies
    }

    /// Cada item de `forwarded` e de `real` é uma ocorrência do cabeçalho.
    fn resolve_text(
        trusted: &str,
        peer: &str,
        forwarded: &[&str],
        real: &[&str],
    ) -> (String, String, bool) {
        let mut headers = HeaderMap::new();
        for (name, values) in [(&X_FORWARDED_FOR, forwarded), (&X_REAL_IP, real)] {
            for value in values {
                headers.append(name, HeaderValue::from_bytes(value.as_bytes()).unwrap());
            }
        }
        let peer: IpAddr = peer.parse().unwrap();
        let (client, missing) = resolve(&proxies(trusted), &headers, peer);
        assert_eq!(client.peer, peer.to_canonical());
        (client.ip.to_string(), client.source.to_string(), missing)
    }

    #[track_caller]
    fn check(trusted: &str, peer: &str, forwarded: &[&str], real: &[&str], ip: &str, source: &str) {
        let (found, found_source, missing) = resolve_text(trusted, peer, forwarded, real);
        assert_eq!(
            (found.as_str(), found_source.as_str()),
            (ip, source),
            "{peer} {forwarded:?} {real:?}"
        );
        if source != "tcp" {
            assert!(!missing);
        }
    }

    #[test]
    fn private_ranges_are_trusted_by_default() {
        const XFF: &str = "x-forwarded-for";
        let client = "45.80.10.20";
        for (peer, forwarded, real, ip, source) in [
            // Conexão direta: os cabeçalhos são ignorados.
            (client, "6.6.6.6", "6.6.6.6", client, "tcp"),
            ("2804:14c::9", "6.6.6.6", "", "2804:14c::9", "tcp"),
            ("::ffff:45.80.10.20", "6.6.6.6", "", client, "tcp"),
            // Atrás de proxy.
            ("172.18.0.5", client, "", client, XFF),
            ("172.18.0.5", "6.6.6.6, 45.80.10.20", "", client, XFF),
            ("172.18.0.5", "45.80.10.20, 10.0.0.9", "", client, XFF),
            ("172.18.0.5", "45.80.10.20,10.0.0.9,::1", "", client, XFF),
            ("172.18.0.5", "10.0.0.9", "", "10.0.0.9", XFF),
            ("172.18.0.5", "10.0.0.8, 10.0.0.9", "", "10.0.0.8", XFF),
            ("172.18.0.5", "2804:14c::5", "", "2804:14c::5", XFF),
            ("::ffff:172.18.0.5", "45.80.10.20:4711", "", client, XFF),
            ("100.64.0.7", client, "", client, XFF),
            ("127.0.0.1", client, "", client, XFF),
            ("::1", client, "", client, XFF),
            ("fd00::2", client, "", client, XFF),
            // O `X-Forwarded-For` prevalece.
            ("10.0.0.3", client, "6.6.6.6", client, XFF),
            // A entrada inválida fica além do cliente e não é lida.
            ("10.0.0.3", "unknown, 45.80.10.20", "6.6.6.6", client, XFF),
        ] {
            let real: &[&str] = if real.is_empty() { &[] } else { &[real] };
            check("", peer, &[forwarded], real, ip, source);
        }
    }

    #[test]
    fn informed_proxies_replace_the_private_ranges() {
        let trusted = "172.30.0.2/32";
        let client = "45.80.10.20";
        for (peer, forwarded, ip, source) in [
            ("172.30.0.2", client, client, "x-forwarded-for"),
            ("172.18.0.5", client, "172.18.0.5", "tcp"),
            (
                "172.30.0.2",
                "45.80.10.20, 10.0.0.9",
                "10.0.0.9",
                "x-forwarded-for",
            ),
            ("100.64.0.7", "6.6.6.6", "100.64.0.7", "tcp"),
            ("172.30.0.7", client, "172.30.0.7", "tcp"),
            ("127.0.0.1", client, "127.0.0.1", "tcp"),
        ] {
            check(trusted, peer, &[forwarded], &[forwarded], ip, source);
        }
    }

    #[test]
    fn repeated_forwarded_for_is_one_list() {
        let peer = "172.18.0.5";
        let source = "x-forwarded-for";
        let last = ["6.6.6.6", "45.80.10.20"];
        check("", peer, &last, &[], "45.80.10.20", source);
        let middle = ["6.6.6.6, 45.80.10.20", "10.0.0.8, 10.0.0.9"];
        check("", peer, &middle, &[], "45.80.10.20", source);
        let trusted = ["10.0.0.7", "10.0.0.8", "10.0.0.9"];
        check("", peer, &trusted, &[], "10.0.0.7", source);
    }

    #[test]
    fn invalid_forwarded_for_falls_back_to_real_ip() {
        for forwarded in [
            &[][..],
            &[""],
            &[" "],
            &["unknown"],
            &["45.80.10.20,"],
            &["45.80.10.20, , 10.0.0.9"],
            &["45.80.10.20, unknown, 10.0.0.9"],
            &["45.80.10.20", ""],
            &["45.80.10.20 10.0.0.9"],
            &["proxy.example.com"],
            &["45.80.10.é"],
        ] {
            let real = ["45.80.10.99"];
            check("", "10.0.0.3", forwarded, &real, real[0], "x-real-ip");
        }
    }

    #[test]
    fn real_ip_must_be_exactly_one() {
        let peer = "10.0.0.3";
        for (real, ip) in [
            ("45.80.10.20", "45.80.10.20"),
            (" 45.80.10.20:80 ", "45.80.10.20"),
            ("[2804:14c::5]:443", "2804:14c::5"),
            // Confiável ou não, é o que o proxy informou.
            ("192.168.0.9", "192.168.0.9"),
        ] {
            check("", peer, &[], &[real], ip, "x-real-ip");
        }
        for real in [
            &[][..],
            &[""],
            &["unknown"],
            &["45.80.10.20, 45.80.10.21"],
            &["45.80.10.20,"],
            &["45.80.10.20", "45.80.10.20"],
        ] {
            let result = resolve_text("", peer, &[], real);
            assert_eq!(
                result,
                (peer.to_owned(), "tcp".to_owned(), true),
                "{real:?}"
            );
        }
    }

    #[test]
    fn direct_client_does_not_deserve_a_warning() {
        let result = resolve_text("", "45.80.10.20", &["unknown"], &[]);
        assert_eq!(result, ("45.80.10.20".to_owned(), "tcp".to_owned(), false));
    }

    #[test]
    fn other_headers_are_ignored() {
        let mut headers = HeaderMap::new();
        for name in ["forwarded", "cf-connecting-ip", "true-client-ip"] {
            headers.insert(name, HeaderValue::from_static("6.6.6.6"));
        }
        headers.insert("forwarded", HeaderValue::from_static("for=6.6.6.6"));
        let peer = "172.18.0.5".parse().unwrap();
        let (client, missing) = resolve(&proxies(""), &headers, peer);
        assert_eq!((client.ip, client.source), (peer, IpSource::Tcp));
        assert!(missing);
    }

    #[test]
    fn only_the_30_rightmost_entries_count() {
        let peer = "172.18.0.5";
        let source = "x-forwarded-for";
        let trusted = |count: usize| vec!["10.0.0.9"; count].join(",");
        let inside = format!("6.6.6.6,45.80.10.20,{}", trusted(29));
        check("", peer, &[&inside], &[], "45.80.10.20", source);
        let outside = format!("45.80.10.20,10.0.0.1,{}", trusted(29));
        check("", peer, &[&outside], &[], "10.0.0.1", source);
        // O limite é do conjunto, não de cada ocorrência.
        let split = ["45.80.10.20,10.0.0.1", &trusted(15), &trusted(14)];
        check("", peer, &split, &[], "10.0.0.1", source);
        // O que passa do limite nem é validado.
        let garbage = format!("unknown,{}", trusted(30));
        check("", peer, &[&garbage], &[], "10.0.0.9", source);
    }

    #[test]
    fn only_the_2048_rightmost_characters_count() {
        let peer = "172.18.0.5";
        let source = "x-forwarded-for";
        // `45.80.10.20` tem 11 caracteres e, com a vírgula, ocupa 12.
        let padded = |size: usize| format!("{:>size$}", "10.0.0.9");
        let exact = format!("6.6.6.6,45.80.10.20,{}", padded(2048 - 12));
        check("", peer, &[&exact], &[], "45.80.10.20", source);
        // Cortada, a entrada seria lida como 5.80.10.20.
        let cut = format!("6.6.6.6,45.80.10.20,{}", padded(2048 - 11));
        check("", peer, &[&cut], &[], "10.0.0.9", source);
        // A vírgula que une duas ocorrências também conta.
        check(
            "",
            peer,
            &["45.80.10.20", &padded(2036)],
            &[],
            "45.80.10.20",
            source,
        );
        check(
            "",
            peer,
            &["45.80.10.20", &padded(2037)],
            &[],
            "10.0.0.9",
            source,
        );
        // Nada cabe: vale a reserva.
        check(
            "",
            peer,
            &[&padded(2049)],
            &["45.80.10.20"],
            "45.80.10.20",
            "x-real-ip",
        );
    }

    #[test]
    fn address_loses_port_and_zone() {
        for (text, ip) in [
            ("45.80.10.20", "45.80.10.20"),
            ("\t45.80.10.20 ", "45.80.10.20"),
            ("45.80.10.20:65535", "45.80.10.20"),
            ("2804:14c::5", "2804:14c::5"),
            ("[2804:14C::5]", "2804:14c::5"),
            ("[2804:14c::5]:443", "2804:14c::5"),
            ("fe80::1%eth0", "fe80::1"),
            ("[fe80::1%25eth0]:443", "fe80::1"),
            ("::ffff:45.80.10.20", "45.80.10.20"),
            ("::ffff:2d50:a14", "45.80.10.20"),
            ("[::ffff:45.80.10.20]:80", "45.80.10.20"),
            ("::ffff:45.80.10.20%eth0", "45.80.10.20"),
        ] {
            let found = parse(text.as_bytes()).map(|ip| ip.to_string());
            assert_eq!(found.as_deref(), Some(ip), "{text}");
        }
    }

    #[test]
    fn invalid_address_is_refused() {
        for text in [
            "",
            "unknown",
            "_hidden",
            "45.80.10",
            "45.80.10.256",
            "045.80.10.20",
            "45.80.10.20/32",
            "45.80.10.20:",
            "45.80.10.20:+80",
            "45.80.10.20:65536",
            "45.80.10.20:80:80",
            "45.80.10.20%eth0",
            "[45.80.10.20]",
            "[45.80.10.20]:80",
            "2804::5::1",
            "2804:14c::5]",
            "[2804:14c::5",
            "[2804:14c::5]443",
            "[2804:14c::5]:",
            "[2804:14c::5]:http",
            "fe80::1%",
            "\"[2804:14c::5]\"",
            ":80",
        ] {
            assert_eq!(parse(text.as_bytes()), None, "{text}");
        }
        assert_eq!(parse(b"45.80.10.20\xff"), None);
    }

    #[test]
    fn log_has_the_client_the_source_and_the_connection() {
        let mut headers = HeaderMap::new();
        let peer = "::ffff:172.18.0.5".parse().unwrap();
        let mut logged = Vec::new();
        for name in ["other", "x-real-ip", "x-forwarded-for"] {
            headers.insert(name, HeaderValue::from_static("[2804:14c::5]:80"));
            let (client, _) = resolve(&proxies(""), &headers, peer);
            logged.push(
                client
                    .fields()
                    .map(|(name, value)| format!("{name}={value}")),
            );
        }
        let expected = |ip: &str, source: &str| {
            [
                format!("client_ip={ip}"),
                format!("client_ip_source={source}"),
                "peer_ip=172.18.0.5".to_owned(),
            ]
        };
        assert_eq!(
            logged,
            [
                expected("172.18.0.5", "tcp"),
                expected("2804:14c::5", "x-real-ip"),
                expected("2804:14c::5", "x-forwarded-for"),
            ]
        );
    }

    /// Fica em cada requisição e, o IP, em cada sessão.
    #[test]
    fn result_is_small() {
        assert!(size_of::<ClientIp>() <= 36);
    }
}
