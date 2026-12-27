//! `Origin` e os cabeçalhos CORS das origens aceitas.
//!
//! `Access-Control-Allow-Credentials` não é enviado: o token vai em
//! `Authorization`, posto pelo próprio cliente, e não há cookies.

use axum::{
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};

use super::Denied;

/// Métodos de todas as rotas do MCP. A rota recusa os que não atende.
const ALLOW_METHODS: &str = "GET, POST, DELETE";
/// Cabeçalhos que os clientes enviam, em qualquer versão atendida.
const ALLOW_HEADERS: &str = "Authorization, Content-Type, Accept, MCP-Protocol-Version, \
     Mcp-Method, Mcp-Name, Mcp-Session-Id, Last-Event-ID";
/// Cabeçalhos da resposta que o cliente precisa ler: a sessão e o motivo do 401.
const EXPOSE_HEADERS: &str = "Mcp-Session-Id, WWW-Authenticate";
/// Validade da consulta prévia, em segundos. É o máximo que o Chrome respeita.
/// Mudar as origens não espera por ela: a requisição real também é conferida.
const MAX_AGE: &str = "7200";

/// Origem aceita, à qual a resposta deve ser liberada. Sem `Origin` na
/// requisição, não faz nada.
#[derive(Clone, Debug)]
pub struct Cors(Option<HeaderValue>);

impl Cors {
    /// Acrescenta os cabeçalhos CORS a uma resposta, inclusive de erro.
    pub fn apply(&self, headers: &mut HeaderMap) {
        let Some(origin) = &self.0 else {
            return;
        };
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static(EXPOSE_HEADERS),
        );
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
    }

    /// Resposta pronta à consulta prévia do navegador, já com os cabeçalhos de
    /// [`Self::apply`]. `None` se a requisição não for uma.
    pub fn preflight(&self, method: &Method, headers: &HeaderMap) -> Option<Response> {
        if self.0.is_none()
            || method != Method::OPTIONS
            || !headers.contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
        {
            return None;
        }
        let mut response = StatusCode::NO_CONTENT.into_response();
        let headers = response.headers_mut();
        self.apply(headers);
        for (name, value) in [
            (header::ACCESS_CONTROL_ALLOW_METHODS, ALLOW_METHODS),
            (header::ACCESS_CONTROL_ALLOW_HEADERS, ALLOW_HEADERS),
            (header::ACCESS_CONTROL_MAX_AGE, MAX_AGE),
        ] {
            headers.insert(name, HeaderValue::from_static(value));
        }
        Some(response)
    }
}

/// `allowed` vem normalizada da configuração. Vazia, só valem origens locais.
pub(super) fn check(allowed: &[String], headers: &HeaderMap) -> Result<Cors, Denied> {
    let mut values = headers.get_all(header::ORIGIN).iter();
    let Some(value) = values.next() else {
        return Ok(Cors(None));
    };
    // Um navegador envia um só.
    if values.next().is_some() {
        return Err(Denied::Forbidden);
    }
    let origin = value.to_str().map_err(|_| Denied::Forbidden)?;
    let accepted = if allowed.is_empty() {
        is_local(origin)
    } else {
        allowed.iter().any(|item| item.eq_ignore_ascii_case(origin))
    };
    if accepted {
        Ok(Cors(Some(value.clone())))
    } else {
        Err(Denied::Forbidden)
    }
}

/// Origem em `localhost`, `127.0.0.1` ou `[::1]`, em qualquer porta. Qualquer
/// esquema serve: aplicativos locais usam o próprio, como `tauri://localhost`.
fn is_local(origin: &str) -> bool {
    let Some((scheme, authority)) = origin.split_once("://") else {
        return false;
    };
    let is_scheme = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b));
    let port = ["localhost", "127.0.0.1", "[::1]"].iter().find_map(|host| {
        let (start, rest) = authority.split_at_checked(host.len())?;
        start.eq_ignore_ascii_case(host).then_some(rest)
    });
    let is_port = |text: &str| {
        text.bytes().all(|b| b.is_ascii_digit()) && text.parse().is_ok_and(|port: u16| port != 0)
    };
    is_scheme
        && port.is_some_and(|rest| rest.is_empty() || rest.strip_prefix(':').is_some_and(is_port))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_origins(origins: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for origin in origins {
            headers.append(
                header::ORIGIN,
                HeaderValue::from_bytes(origin.as_bytes()).unwrap(),
            );
        }
        headers
    }

    fn accepted(allowed: &[&str], origin: &str) -> bool {
        let allowed: Vec<_> = allowed.iter().map(ToString::to_string).collect();
        check(&allowed, &with_origins(&[origin])).is_ok()
    }

    #[test]
    fn missing_origin_is_accepted_without_cors() {
        for allowed in [vec![], vec!["https://a".to_owned()]] {
            let cors = check(&allowed, &HeaderMap::new()).unwrap();
            let mut response = HeaderMap::new();
            cors.apply(&mut response);
            assert!(response.is_empty());
        }
    }

    #[test]
    fn empty_list_accepts_only_local_origins() {
        for origin in [
            "http://localhost",
            "http://localhost:3000",
            "https://LocalHost:8443",
            "http://127.0.0.1",
            "http://127.0.0.1:65535",
            "http://[::1]",
            "http://[::1]:5173",
            "tauri://localhost",
        ] {
            assert!(accepted(&[], origin), "{origin}");
        }
        for origin in [
            "",
            "null",
            "*",
            "localhost",
            "://localhost",
            "1http://localhost",
            "ht tp://localhost",
            "http://",
            "http://localhost.example.com",
            "http://localhost.",
            "http://localhost:",
            "http://localhost:0",
            "http://localhost:+80",
            "http://localhost:65536",
            "http://localhost:80@example.com",
            "http://localhost/",
            "http://example.com",
            "http://example.com#://localhost",
            "http://127.0.0.10",
            "http://127.0.0.2",
            "http://192.168.0.1",
            "http://[::1",
            "http://[::2]",
            "http://localhosté",
            "http://localhos\u{e9}",
        ] {
            assert!(!accepted(&[], origin), "{origin}");
        }
    }

    #[test]
    fn informed_list_replaces_the_local_origins() {
        let allowed = ["https://app.example.com", "http://a:8080"];
        for origin in [
            "https://app.example.com",
            "https://APP.example.com",
            "http://a:8080",
        ] {
            assert!(accepted(&allowed, origin), "{origin}");
        }
        for origin in [
            "http://localhost",
            "http://app.example.com",
            "https://app.example.com:8443",
            "https://app.example.com.evil.com",
            "https://example.com",
            "http://a",
            "null",
        ] {
            assert!(!accepted(&allowed, origin), "{origin}");
        }
    }

    #[test]
    fn repeated_origin_is_refused() {
        let headers = with_origins(&["http://localhost", "http://localhost"]);
        assert_eq!(check(&[], &headers).err(), Some(Denied::Forbidden));
    }

    #[test]
    fn accepted_origin_can_read_the_response() {
        let cors = check(&[], &with_origins(&["http://localhost:3000"])).unwrap();
        let mut response = HeaderMap::new();
        response.insert(header::VARY, HeaderValue::from_static("Accept"));
        cors.apply(&mut response);
        assert_eq!(
            response[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "http://localhost:3000"
        );
        assert_eq!(
            response[header::ACCESS_CONTROL_EXPOSE_HEADERS],
            "Mcp-Session-Id, WWW-Authenticate"
        );
        let vary: Vec<_> = response.get_all(header::VARY).iter().collect();
        assert_eq!(vary, ["Accept", "Origin"]);
        assert!(!response.contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS));
    }

    #[test]
    fn preflight_allows_what_mcp_uses() {
        let mut headers = with_origins(&["http://localhost:3000"]);
        let cors = check(&[], &headers).unwrap();
        assert!(cors.preflight(&Method::OPTIONS, &headers).is_none());

        headers.insert(
            header::ACCESS_CONTROL_REQUEST_METHOD,
            HeaderValue::from_static("POST"),
        );
        assert!(cors.preflight(&Method::POST, &headers).is_none());
        assert!(Cors(None).preflight(&Method::OPTIONS, &headers).is_none());

        let response = cors.preflight(&Method::OPTIONS, &headers).unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let headers = response.headers();
        assert_eq!(
            headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "http://localhost:3000"
        );
        assert_eq!(headers[header::ACCESS_CONTROL_MAX_AGE], "7200");
        assert_eq!(headers[header::VARY], "Origin");
        assert_eq!(
            headers[header::ACCESS_CONTROL_ALLOW_METHODS],
            "GET, POST, DELETE"
        );
        let allowed = headers[header::ACCESS_CONTROL_ALLOW_HEADERS]
            .to_str()
            .unwrap();
        assert_eq!(
            allowed.split(", ").collect::<Vec<_>>(),
            [
                "Authorization",
                "Content-Type",
                "Accept",
                "MCP-Protocol-Version",
                "Mcp-Method",
                "Mcp-Name",
                "Mcp-Session-Id",
                "Last-Event-ID",
            ]
        );
    }
}
