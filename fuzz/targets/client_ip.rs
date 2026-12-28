//! Cabeçalhos de IP (008 RF-13 a RF-19).
//!
//! Entrada: a primeira linha é `TRUSTED_PROXIES`; a segunda, o IP da conexão; e
//! cada uma das seguintes, um cabeçalho: `F` para `X-Forwarded-For`, `R` para
//! `X-Real-IP` e `O` para um que deve ser ignorado.

// Propriedade: o IP é o da conexão ou um dos recebidos, o mesmo que daria a leitura
// literal da spec; e o que o cliente escreve antes do proxy nunca muda o resultado.
#![no_main]

use std::net::{IpAddr, SocketAddr};

use axum::http::{HeaderMap, HeaderValue};
use libfuzzer_sys::{fuzz_mutator, fuzz_target};
use white_label_mcp::access::{Access, ClientIp, IpSource};
use white_label_mcp_fuzz::{config, mutate::mutate};

const FORWARDED: &str = "x-forwarded-for";
const REAL: &str = "x-real-ip";
/// Clientes da internet, para simular o que um proxy confiável acrescenta.
const CLIENTS: [&str; 3] = ["45.80.10.20", "2804:14c::5", "8.8.8.8"];
/// Pedaços com que a mutação monta entradas.
const ADDRESSES: [&str; 14] = [
    "45.80.10.20",
    "6.6.6.6",
    "10.0.0.9",
    "172.18.0.5",
    "::1",
    "2804:14c::5",
    "[2804:14c::5]",
    "[::1]",
    "::ffff:45.80.10.20",
    "::ffff:10.0.0.9",
    "[45.80.10.20]",
    "010.0.0.9",
    "unknown",
    "",
];
const SUFFIXES: [&str; 14] = [
    "", "", "", ":80", ":+80", ":080", ":0", ":", ":65536", "%eth0", "%", " ", "/32", "/0",
];

fuzz_target!(|data: &[u8]| {
    let mut lines = data.split(|byte| *byte == b'\n');
    let Some(Ok(trusted)) = lines.next().map(str::from_utf8) else {
        return;
    };
    let config = match config(&[("TRUSTED_PROXIES", trusted)]) {
        Ok(config) => config,
        Err(error) => {
            assert_eq!(error.variable, "TRUSTED_PROXIES");
            assert!(!error.reason.is_empty());
            return;
        }
    };
    let peer = lines.next().and_then(|it| str::from_utf8(it).ok());
    let peer: IpAddr = peer
        .and_then(|it| it.parse().ok())
        .unwrap_or([10, 0, 0, 3].into());
    let mut headers = HeaderMap::new();
    for line in lines {
        let Some((kind, value)) = line.split_first() else {
            continue;
        };
        let name = match kind {
            b'F' => FORWARDED,
            b'R' => REAL,
            b'O' => "forwarded",
            _ => "cf-connecting-ip",
        };
        if let Ok(value) = HeaderValue::from_bytes(value) {
            headers.append(name, value);
        }
    }

    let access = Access::new(&config);
    let trusts = |ip: IpAddr| config.trusted_proxies.iter().any(|it| it.contains(&ip));
    let found = access.client_ip(&headers, peer);
    let peer = peer.to_canonical();
    assert_eq!(found, expected(&headers, peer, trusts));
    if !trusts(peer) {
        assert_eq!((found.ip, found.source), (peer, IpSource::Tcp));
        return;
    }

    // O proxy acrescenta o IP de quem se conectou a ele. Nada do que esse cliente
    // enviou antes pode valer, em uma linha só ou em outra ocorrência.
    let clients = CLIENTS.map(|it| it.parse::<IpAddr>().unwrap());
    let Some(client) = clients.into_iter().find(|it| !trusts(*it)) else {
        return;
    };
    let forged: Vec<_> = headers
        .get_all(FORWARDED)
        .iter()
        .map(|it| it.as_bytes().to_owned())
        .collect();
    let mut appended = headers.clone();
    appended.append(FORWARDED, client.to_string().parse().unwrap());
    let mut joined = headers;
    joined.remove(FORWARDED);
    let mut line = forged.join(&b", "[..]);
    line.extend(format!(", {client}").bytes());
    joined.append(FORWARDED, HeaderValue::from_bytes(&line).unwrap());
    for headers in [appended, joined] {
        let found = access.client_ip(&headers, peer);
        assert_eq!((found.ip, found.source), (client, IpSource::XForwardedFor));
    }
});

fuzz_mutator!(|data: &mut [u8], size: usize, max_size: usize, seed: u32| {
    mutate(data, size, max_size, seed, |text, random| {
        // Troca, acrescenta ou retira uma entrada de uma das linhas.
        let mut lines: Vec<_> = text.split('\n').map(str::to_owned).collect();
        let index = random.below(lines.len());
        let line = &mut lines[index];
        let kind = usize::from(line.starts_with(['F', 'R', 'O']));
        let kind = line[..kind].to_owned();
        let mut entries: Vec<_> = line[kind.len()..].split(',').map(str::to_owned).collect();
        let entry = format!(
            "{}{}",
            ADDRESSES[random.below(ADDRESSES.len())],
            SUFFIXES[random.below(SUFFIXES.len())]
        );
        let place = random.below(entries.len());
        match random.below(3) {
            0 => entries[place] = entry,
            1 => entries.insert(place, entry),
            _ => drop(entries.remove(place)),
        }
        *line = format!("{kind}{}", entries.join(","));
        Some(lines.join("\n"))
    })
});

/// O que a spec manda, sem se preocupar com desempenho.
fn expected(headers: &HeaderMap, peer: IpAddr, trusts: impl Fn(IpAddr) -> bool) -> ClientIp {
    let tcp = ClientIp {
        ip: peer,
        source: IpSource::Tcp,
        peer,
    };
    if !trusts(peer) {
        return tcp;
    }
    let values = |name| Vec::from_iter(headers.get_all(name).iter().map(HeaderValue::as_bytes));
    let list = values(FORWARDED).join(&b","[..]);
    let mut entries = Vec::new();
    let mut end = list.len();
    for entry in list.rsplit(|byte| *byte == b',').take(30) {
        let start = end - entry.len();
        if list.len() - start > 2048 {
            break;
        }
        entries.push(entry);
        end = start.saturating_sub(1);
    }
    let last = entries.len().saturating_sub(1);
    for (index, entry) in entries.into_iter().enumerate() {
        match address(entry) {
            None => break,
            Some(ip) if index == last || !trusts(ip) => {
                let source = IpSource::XForwardedFor;
                return ClientIp { ip, source, peer };
            }
            Some(_) => {}
        }
    }
    match values(REAL).as_slice() {
        [value] => address(value).map_or(tcp, |ip| ClientIp {
            ip,
            source: IpSource::XRealIp,
            peer,
        }),
        _ => tcp,
    }
}

/// IP com porta e zona opcionais, lido pela biblioteca padrão.
fn address(entry: &[u8]) -> Option<IpAddr> {
    let text = str::from_utf8(entry.trim_ascii()).ok()?;
    let end = match text.starts_with('[') {
        true => text.find(']')?,
        false => text.len(),
    };
    // A zona sai antes: a biblioteca só aceita as numéricas.
    let (text, has_zone) = match text[..end].split_once('%') {
        Some((_, "")) => return None,
        Some((address, _)) => (format!("{address}{}", &text[end..]), true),
        None => (text.to_owned(), false),
    };
    let ip = match text.strip_prefix('[').and_then(|it| it.strip_suffix(']')) {
        Some(inner) => IpAddr::V6(inner.parse().ok()?),
        None => {
            let ip = text.parse::<IpAddr>().ok();
            ip.or_else(|| Some(text.parse::<SocketAddr>().ok()?.ip()))?
        }
    };
    (ip.is_ipv6() || !has_zone).then(|| ip.to_canonical())
}
