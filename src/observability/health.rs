//! `GET /healthz` e a checagem feita pelo subcomando `healthcheck`.

use std::{
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream},
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(2);
const EXPECTED: &[u8] = b"HTTP/1.1 200";

/// Responde 200 enquanto o processo atende. Não revela conteúdo nem nomes.
pub async fn healthz() -> &'static str {
    "ok\n"
}

/// Consulta o `/healthz` do servidor que escuta em `listen`.
///
/// Usa só a biblioteca padrão: roda a cada poucos segundos no container e não
/// precisa iniciar o runtime assíncrono.
pub fn check(listen: SocketAddr) -> io::Result<()> {
    let mut stream = TcpStream::connect_timeout(&reachable(listen), TIMEOUT)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    stream.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;

    let mut status = [0; EXPECTED.len()];
    stream.read_exact(&mut status)?;
    if status == EXPECTED {
        Ok(())
    } else {
        Err(io::Error::other("/healthz did not answer 200"))
    }
}

/// Troca o endereço "todas as interfaces" pelo de loopback da mesma família.
fn reachable(mut address: SocketAddr) -> SocketAddr {
    if address.ip().is_unspecified() {
        address.set_ip(match address.ip() {
            IpAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
            IpAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
        });
    }
    address
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn check_against(answer: &'static [u8]) -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            assert!(stream.read(&mut request).unwrap() > 0);
            assert!(request.starts_with(b"GET /healthz HTTP/1.1\r\n"));
            stream.write_all(answer).unwrap();
        });
        let result = check(SocketAddr::from(([0, 0, 0, 0], port)));
        server.join().unwrap();
        result
    }

    #[test]
    fn check_accepts_only_status_200() {
        assert!(check_against(b"HTTP/1.1 200 OK\r\n\r\n").is_ok());
        assert!(check_against(b"HTTP/1.1 503 Service Unavailable\r\n\r\n").is_err());
        assert!(check_against(b"").is_err());
    }

    #[test]
    fn check_fails_when_nothing_listens() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        // As duas pontas abertas mantêm a porta ocupada. Sem elas, o servidor de
        // outro teste poderia recebê-la e responder.
        let _client = TcpStream::connect(address).unwrap();
        let _accepted = listener.accept().unwrap();
        drop(listener);
        let error = check(address).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
    }

    #[test]
    fn unspecified_address_becomes_loopback() {
        let cases = [
            ("0.0.0.0:8080", "127.0.0.1:8080"),
            ("[::]:8080", "[::1]:8080"),
            ("10.0.0.5:80", "10.0.0.5:80"),
        ];
        for (listen, expected) in cases {
            assert_eq!(
                reachable(listen.parse().unwrap()),
                expected.parse().unwrap()
            );
        }
    }
}
