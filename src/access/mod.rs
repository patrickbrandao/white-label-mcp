//! Token, IP do cliente, `Origin` e limites por IP. Dono dos contadores por IP.
//!
//! # Ordem em cada requisição
//! Tudo acontece antes de ler o corpo:
//!
//! 1. [`Access::client_ip`], uma única vez; o resultado vale para limites,
//!    sessões e logs.
//! 2. [`Access::check_origin`]. O [`Cors`] devolvido é aplicado a toda resposta
//!    seguinte, inclusive 401, 404 e 503, para o navegador deixar lê-las.
//! 3. [`Cors::preflight`]: a consulta prévia do navegador termina aqui. Ela
//!    nunca traz o token.
//! 4. [`Access::admit`], com o que `ContentSource::open` devolveu. É o que dá o
//!    servidor MCP para uso.
//!
//! Quem abre um canal também leva o resultado de [`Access::grant`]: a requisição
//! termina ali, mas o canal só dura enquanto o token valer.
//!
//! O limite de tools por cliente é de [`ToolSlots`], que o executor de tools
//! consulta em cada chamada. O do espaço das assinaturas é de [`Budget`], que o
//! transporte consulta ao abrir cada uma.
//!
//! `/healthz` e as métricas não passam por aqui (008 RF-09).

mod budget;
mod client_ip;
mod origin;
mod slots;
mod token;

use std::{
    net::IpAddr,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use axum::{
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use ipnet::IpNet;

use crate::{
    config::{Config, Token},
    content::{
        grant::Grant,
        source::{OpenError, ServerHandle},
    },
    observability::log::{self, Throttle},
};

pub use budget::{Budget, Share};
pub use client_ip::{ClientIp, IpSource};
pub use origin::Cors;
pub(crate) use slots::client_of;
pub use slots::{Busy, Permit, SlotStats, ToolSlots};

/// Intervalo mínimo entre avisos de proxy que não informa o cliente.
const WARNING_INTERVAL: Duration = Duration::from_secs(60);

/// Regras de acesso do container. Uma instância atende todas as requisições.
pub struct Access {
    token: Option<Token>,
    allowed_origins: Box<[String]>,
    trusted_proxies: Box<[IpNet]>,
    missing_header: Mutex<Throttle>,
}

impl Access {
    pub fn new(config: &Config) -> Self {
        Self {
            token: config.token.clone(),
            allowed_origins: config.allowed_origins.clone().into(),
            trusted_proxies: config.trusted_proxies.clone().into(),
            missing_header: Mutex::new(Throttle::new(WARNING_INTERVAL)),
        }
    }

    /// Calcula o IP do cliente. `peer` é o IP da conexão. Chame uma vez por
    /// requisição e guarde o resultado.
    pub fn client_ip(&self, headers: &HeaderMap, peer: IpAddr) -> ClientIp {
        let (client, header_missing) = client_ip::resolve(&self.trusted_proxies, headers, peer);
        if header_missing && let Some(skipped) = self.warning_due(Instant::now()) {
            log::warn("client_ip_header_missing")
                .field("peer_ip", client.peer)
                .field("skipped", skipped)
                .emit();
        }
        client
    }

    fn warning_due(&self, now: Instant) -> Option<u64> {
        self.missing_header
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pass(now)
    }

    /// Confere o `Origin`. A recusa é sempre [`Denied::Forbidden`].
    pub fn check_origin(&self, headers: &HeaderMap) -> Result<Cors, Denied> {
        origin::check(&self.allowed_origins, headers)
    }

    /// Confere o token e entrega o servidor MCP. Recebe o resultado de
    /// `ContentSource::open` por inteiro, para que um servidor com segredo em
    /// falta nunca seja confundido com um sem token (008 RF-05).
    pub fn admit<S: ServerHandle>(
        &self,
        headers: &HeaderMap,
        opened: Result<S, OpenError>,
    ) -> Result<S, Denied> {
        let server = opened?;
        if token::accepts(self.token.as_ref(), server.token(), headers) {
            Ok(server)
        } else {
            Err(Denied::Unauthorized)
        }
    }

    /// Até quando vale o acesso de uma requisição já aceita por [`Self::admit`],
    /// para o canal que ela abre (008 RF-21).
    pub fn grant(&self, headers: &HeaderMap) -> Grant {
        token::grant(self.token.as_ref(), headers)
    }
}

/// Por que uma requisição foi recusada. Vira resposta sem corpo, que o
/// transporte pode completar; aplique também o [`Cors`], se houver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Denied {
    /// `Origin` não aceito: 403.
    Forbidden,
    /// Token ausente ou errado: 401, sem dizer qual foi conferido.
    Unauthorized,
    /// O servidor MCP não existe: 404.
    NotFound,
    /// Configuração ou segredo do servidor MCP com erro: 503.
    Unavailable,
}

impl Denied {
    pub fn status(self) -> StatusCode {
        match self {
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

impl From<OpenError> for Denied {
    fn from(error: OpenError) -> Self {
        match error {
            OpenError::NotFound => Self::NotFound,
            OpenError::Unavailable => Self::Unavailable,
        }
    }
}

impl IntoResponse for Denied {
    fn into_response(self) -> Response {
        let mut response = self.status().into_response();
        if self == Self::Unauthorized {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::{
        grant::Requirement,
        memory::{MemoryServer, MemorySource},
        source::ContentSource,
    };

    fn access(variables: &[(&str, &str)]) -> Access {
        let config = Config::from_lookup(|name| {
            let found = variables.iter().find(|(variable, _)| *variable == name);
            found.map(|(_, value)| value.into())
        });
        Access::new(&config.unwrap())
    }

    fn bearer(token: &str) -> HeaderMap {
        let value = HeaderValue::try_from(format!("Bearer {token}")).unwrap();
        HeaderMap::from_iter([(header::AUTHORIZATION, value)])
    }

    async fn status(access: &Access, server_token: Option<&str>, headers: &HeaderMap) -> u16 {
        let server = MemoryServer::new("demo");
        server.set_token(server_token.map(|text| Token::new(text).unwrap()));
        let opened = MemorySource::single(server).open(None).await;
        match access.admit(headers, opened) {
            Ok(_) => 200,
            Err(denied) => denied.status().as_u16(),
        }
    }

    #[tokio::test]
    async fn token_table() {
        let without = HeaderMap::new();
        // Global, do servidor, e o resultado sem token, com um errado, com o
        // global e com o do servidor.
        for (global, server, expected) in [
            (None, None, [200, 200, 200, 200]),
            (Some("global"), None, [401, 401, 200, 401]),
            (None, Some("server"), [401, 401, 401, 200]),
            (Some("global"), Some("server"), [401, 401, 200, 200]),
        ] {
            let access = match global {
                Some(token) => access(&[("WLM_TOKEN", token)]),
                None => access(&[]),
            };
            let headers = [
                &without,
                &bearer("wrong"),
                &bearer("global"),
                &bearer("server"),
            ];
            for (headers, expected) in headers.into_iter().zip(expected) {
                let status = status(&access, server, headers).await;
                assert_eq!(status, expected, "{global:?} {server:?} {headers:?}");
            }
        }
    }

    /// 008 RF-21: um canal continua exatamente enquanto a requisição que o abriu
    /// seria aceita.
    #[tokio::test]
    async fn grant_follows_what_would_be_admitted() {
        let headers = [None, Some("wrong"), Some("global"), Some("a"), Some("b")];
        let headers = headers.map(|it| it.map_or_else(HeaderMap::new, bearer));
        for variables in [&[][..], &[("WLM_TOKEN", "global")]] {
            let access = access(variables);
            for headers in &headers {
                let grant = access.grant(headers);
                for server in [None, Some("a"), Some("b"), Some("global")] {
                    let token = server.map(|text| Token::new(text).unwrap());
                    let requirement = Requirement::from_token(token.as_ref());
                    let is_admitted = status(&access, server, headers).await == 200;
                    let context = format!("{variables:?} {headers:?} {server:?}");
                    assert_eq!(grant.allows(&requirement), is_admitted, "{context}");
                }
            }
        }
    }

    #[test]
    fn server_that_did_not_open_is_never_admitted() {
        type Handle = <MemorySource as ContentSource>::Server;
        for access in [access(&[]), access(&[("WLM_TOKEN", "global")])] {
            for headers in [HeaderMap::new(), bearer("global")] {
                for (error, denied) in [
                    (OpenError::Unavailable, Denied::Unavailable),
                    (OpenError::NotFound, Denied::NotFound),
                ] {
                    let result = access.admit::<Handle>(&headers, Err(error));
                    assert_eq!(result.err(), Some(denied));
                }
            }
        }
    }

    #[test]
    fn denied_becomes_a_response() {
        for (denied, status, challenge) in [
            (Denied::Forbidden, 403, None),
            (Denied::Unauthorized, 401, Some("Bearer")),
            (Denied::NotFound, 404, None),
            (Denied::Unavailable, 503, None),
        ] {
            let response = denied.into_response();
            assert_eq!(response.status(), status);
            let header = response.headers().get(header::WWW_AUTHENTICATE);
            assert_eq!(header.map(|value| value.to_str().unwrap()), challenge);
        }
    }

    #[test]
    fn missing_header_warning_is_throttled() {
        let access = access(&[]);
        let peer = "172.18.0.5".parse().unwrap();
        let forwarded = HeaderMap::from_iter([(
            header::HeaderName::from_static("x-forwarded-for"),
            HeaderValue::from_static("45.80.10.20"),
        )]);

        // Não gastam o aviso: há cabeçalho, ou a conexão é do próprio cliente.
        access.client_ip(&forwarded, peer);
        access.client_ip(&HeaderMap::new(), "45.80.10.20".parse().unwrap());
        assert!(access.missing_header.lock().unwrap().pass(Instant::now()) == Some(0));

        for _ in 0..3 {
            let client = access.client_ip(&HeaderMap::new(), peer);
            assert_eq!((client.ip, client.source), (peer, IpSource::Tcp));
        }
        let now = Instant::now();
        assert_eq!(access.warning_due(now), None);
        assert_eq!(access.warning_due(now + WARNING_INTERVAL), Some(4));
    }

    #[test]
    fn configuration_reaches_the_checks() {
        let access = access(&[
            ("TRUSTED_PROXIES", "172.30.0.2/32"),
            ("WLM_ALLOWED_ORIGINS", "https://app.example.com"),
        ]);
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("45.80.10.20"));
        let source = |peer: &str| access.client_ip(&headers, peer.parse().unwrap()).source;
        assert_eq!(source("172.30.0.2"), IpSource::XForwardedFor);
        assert_eq!(source("172.18.0.5"), IpSource::Tcp);

        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://app.example.com"),
        );
        assert!(access.check_origin(&headers).is_ok());
        headers.insert(header::ORIGIN, HeaderValue::from_static("http://localhost"));
        assert_eq!(access.check_origin(&headers).err(), Some(Denied::Forbidden));
    }
}
