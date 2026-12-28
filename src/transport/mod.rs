//! Rotas HTTP, Streamable HTTP, HTTP+SSE e sessões antigas. Dono das sessões e
//! das conexões.
//!
//! # Uso
//! `main` monta tudo com [`service`] e entrega o resultado a [`server::serve`]:
//!
//! ```no_run
//! # use white_label_mcp::{config::Config, content::memory::*, protocol::NoProcesses};
//! use white_label_mcp::transport::{self, observer::Unobserved, server};
//!
//! # async fn run(config: Config, listener: tokio::net::TcpListener) {
//! # let source = MemorySource::single(MemoryServer::new("demo"));
//! let (trigger, shutdown) = server::shutdown_channel();
//! let tools = |_client| NoProcesses;
//! let app = transport::service(&config, source, tools, shutdown.clone(), Unobserved);
//! server::serve(listener, app, shutdown, server::Limits::default()).await;
//! # drop(trigger);
//! # }
//! ```
//!
//! # Caminho de uma requisição
//! IP do cliente, `Origin`, servidor MCP e token; só então o corpo é lido e
//! entregue ao protocolo. Ver [`Access`].

mod backlog;
mod body;
mod http_sse;
pub mod observer;
mod ranking;
pub mod server;
mod session;
mod stream;
mod streamable;
#[cfg(test)]
mod tests;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, Request},
    http::{HeaderMap, HeaderValue, StatusCode, header, request},
    response::{IntoResponse, Response},
    routing::get,
};

use self::{
    body::{Bodies, ReadBody},
    http_sse::Connections,
    observer::{Ending, RequestObserver, Tracker},
    server::Shutdown,
    session::Sessions,
};
use crate::{
    access::{Access, Budget, ClientIp},
    config::Config,
    content::source::{ActiveServer, ContentSource, OpenError, ServerHandle},
    observability::health,
    protocol::{Calls, Incoming, Protocol, Rejection, ToolRunner},
};

/// Intervalo entre comentários em um canal aberto (004 RF-11 e RF-16).
const KEEP_ALIVE: Duration = Duration::from_secs(15);
/// Prazo para o corpo chegar inteiro (001 RF-06).
const BODY_TIMEOUT: Duration = Duration::from_secs(30);

/// Teto da RAM das URIs assinadas em todos os canais abertos (004 RF-11).
const SUBSCRIPTIONS_MAX: usize = 4 * 1024 * 1024;
/// Parte que um cliente sozinho pode ocupar.
const SUBSCRIPTIONS_PER_CLIENT: usize = SUBSCRIPTIONS_MAX / 2;

/// Rotas que não dependem do conteúdo.
pub fn router() -> Router {
    Router::new().route("/healthz", get(health::healthz))
}

/// Todas as rotas da porta principal.
///
/// - `tools` cria o executor de cada requisição, com o IP do cliente (006
///   RF-17).
/// - `shutdown` é o mesmo entregue a [`server::serve`]: fecha na hora os canais
///   abertos.
/// - `observer` recebe cada requisição terminada.
pub fn service<S, F, R>(
    config: &Config,
    source: S,
    tools: F,
    shutdown: Shutdown,
    observer: impl RequestObserver,
) -> Router
where
    S: ContentSource,
    F: Fn(ClientIp) -> R + Send + Sync + 'static,
    R: ToolRunner<Active<S>>,
{
    counted_service(config, source, tools, shutdown, observer).0
}

/// Sessões abertas, para as métricas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenSessions {
    /// Do Streamable HTTP, nas versões com `initialize`.
    pub streamable: usize,
    /// Do HTTP+SSE, em que a sessão é a própria conexão.
    pub sse: usize,
}

/// Conta as sessões abertas no momento da chamada.
pub type CountSessions = Arc<dyn Fn() -> OpenSessions + Send + Sync>;

/// O mesmo que [`service`], com a contagem das sessões.
pub fn counted_service<S, F, R>(
    config: &Config,
    source: S,
    tools: F,
    shutdown: Shutdown,
    observer: impl RequestObserver,
) -> (Router, CountSessions)
where
    S: ContentSource,
    F: Fn(ClientIp) -> R + Send + Sync + 'static,
    R: ToolRunner<Active<S>>,
{
    let service = Service::new(config, source, tools, shutdown, Arc::new(observer));
    let sessions = Arc::clone(&service.sessions);
    let connections = Arc::clone(&service.connections);
    let count = move || OpenSessions {
        streamable: sessions.len(),
        sse: connections.len(),
    };
    let service = Arc::new(service);
    let router = router().fallback(move |request: Request| {
        let service = Arc::clone(&service);
        async move { service.handle(request).await }
    });
    (router, Arc::new(count))
}

type Active<S> = <<S as ContentSource>::Server as ServerHandle>::Active;
type Parts<S> = <Active<S> as ActiveServer>::Parts;

/// Rota do MCP, sem a pasta do servidor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Endpoint {
    /// `/mcp`: Streamable HTTP.
    Mcp,
    /// `/sse`: conexão do HTTP+SSE.
    Sse,
    /// `/messages`: mensagens do HTTP+SSE.
    Messages,
}

impl Endpoint {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mcp => "/mcp",
            Self::Sse => "/sse",
            Self::Messages => "/messages",
        }
    }

    /// Separa `/<pasta>/mcp` e as demais. A pasta não é decodificada: um nome válido nunca
    /// precisa de `%`.
    fn locate(path: &str) -> Option<(Option<&str>, Self)> {
        let (folder, last) = path.rsplit_once('/')?;
        let endpoint = match last {
            "mcp" => Self::Mcp,
            "sse" => Self::Sse,
            "messages" => Self::Messages,
            _ => return None,
        };
        match folder.strip_prefix('/') {
            None => folder.is_empty().then_some((None, endpoint)),
            Some(name) => (!name.contains('/')).then_some((Some(name), endpoint)),
        }
    }
}

struct Service<S: ContentSource, F> {
    source: S,
    tools: F,
    access: Access,
    protocol: Protocol,
    bodies: Bodies,
    calls: Calls,
    sessions: Arc<Sessions>,
    /// Uso de [`SUBSCRIPTIONS_MAX`].
    subscriptions: Budget,
    connections: Arc<Connections<Parts<S>>>,
    observer: Arc<dyn RequestObserver>,
    shutdown: Shutdown,
}

/// Requisição com o acesso já conferido e o corpo ainda não lido.
struct Visit<'a, H> {
    parts: &'a request::Parts,
    /// Nome que veio na URL.
    name: Option<&'a str>,
    client: ClientIp,
    server: H,
    tracker: Tracker,
}

impl<S, F, R> Service<S, F>
where
    S: ContentSource,
    F: Fn(ClientIp) -> R + Send + Sync + 'static,
    R: ToolRunner<Active<S>>,
{
    fn new(
        config: &Config,
        source: S,
        tools: F,
        shutdown: Shutdown,
        observer: Arc<dyn RequestObserver>,
    ) -> Self {
        let calls = Calls::default();
        let sessions = Sessions::new(config.session_timeout, config.session_max, calls.clone());
        Self {
            source,
            tools,
            access: Access::new(config),
            protocol: Protocol::new(config.refresh_mode, config.refresh_interval),
            bodies: Bodies::new(BODY_TIMEOUT),
            connections: Arc::new(Connections::new(calls.clone())),
            calls,
            sessions: Arc::new(sessions),
            subscriptions: Budget::new(SUBSCRIPTIONS_PER_CLIENT, SUBSCRIPTIONS_MAX),
            observer,
            shutdown,
        }
    }

    async fn handle(self: Arc<Self>, request: Request) -> Response {
        let (parts, body) = request.into_parts();
        // Sempre presente, posto por `server::serve`. Sem ele, não há como saber
        // se os cabeçalhos do proxy são confiáveis.
        let Some(ConnectInfo(peer)) = parts.extensions.get::<ConnectInfo<SocketAddr>>() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        let client = self.access.client_ip(&parts.headers, peer.ip());
        let located = Endpoint::locate(parts.uri.path());
        let endpoint = located.map(|(_, endpoint)| endpoint);
        let mut tracker = Tracker::new(&self.observer, endpoint, &parts.method, client);
        let Some((name, endpoint)) = located else {
            return tracker.refuse(StatusCode::NOT_FOUND);
        };
        let cors = match self.access.check_origin(&parts.headers) {
            Ok(cors) => cors,
            Err(denied) => {
                tracker.finish(Ending::Refused(denied.status()));
                return denied.into_response();
            }
        };
        if let Some(response) = cors.preflight(&parts.method, &parts.headers) {
            tracker.forget();
            return response;
        }
        let opened = self.source.open(name).await;
        match (&opened, name) {
            (Ok(server), _) => tracker.set_server(server.label()),
            // A pasta existe, portanto o nome já foi conferido.
            (Err(OpenError::Unavailable), Some(name)) => tracker.set_server(name),
            (Err(_), _) => {}
        }
        let mut response = match self.access.admit(&parts.headers, opened) {
            Err(denied) => {
                tracker.finish(Ending::Refused(denied.status()));
                denied.into_response()
            }
            Ok(server) => {
                let visit = Visit {
                    parts: &parts,
                    name,
                    client,
                    server,
                    tracker,
                };
                match endpoint {
                    Endpoint::Mcp => self.streamable(visit, body).await,
                    Endpoint::Sse => self.connect(visit).await,
                    Endpoint::Messages => self.receive(visit, body).await,
                }
            }
        };
        cors.apply(response.headers_mut());
        response
    }
}

/// Valor de um cabeçalho. Repetido, conta como vazio, que nunca é aceito: um
/// intermediário poderia ter visto outra das ocorrências.
fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a [u8]> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?;
    Some(match values.next() {
        None => first.as_bytes(),
        Some(_) => b"",
    })
}

/// O cliente aceita `kind/subtype`? Sem `Accept`, qualquer formato serve. Como
/// na RFC 9110, seção 12.5.1, vale a faixa mais específica: `q=0` em um tipo o
/// exclui mesmo que um curinga o aceite (004 RF-28).
fn accepts(headers: &HeaderMap, kind: &str, subtype: &str) -> bool {
    let mut values = headers.get_all(header::ACCEPT).iter().peekable();
    if values.peek().is_none() {
        return true;
    }
    let ranges = values
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','));
    // Para cada faixa que inclui o tipo: a precisão dela e se ela o recusa. Entre
    // as de mesma precisão, a recusa vence.
    let matches = ranges.filter_map(|range| {
        let mut fields = range.split(';').map(str::trim);
        let (a, b) = fields.next()?.split_once('/')?;
        let precision = match (a, b) {
            ("*", _) => 0,
            (a, "*") if a.eq_ignore_ascii_case(kind) => 1,
            (a, b) if a.eq_ignore_ascii_case(kind) && b.eq_ignore_ascii_case(subtype) => 2,
            _ => return None,
        };
        let is_refused = fields.any(|field| {
            let weight = field.strip_prefix("q=").or(field.strip_prefix("Q="));
            weight.is_some_and(|text| text.parse() == Ok(0.0))
        });
        Some((precision, is_refused))
    });
    matches.max().is_some_and(|(_, is_refused)| !is_refused)
}

/// O corpo foi declarado como JSON? Os parâmetros, como `charset`, são
/// ignorados: JSON é sempre UTF-8.
fn has_json(headers: &HeaderMap) -> bool {
    let value = single(headers, header::CONTENT_TYPE.as_str());
    let media = value.and_then(|value| value.split(|byte| *byte == b';').next());
    media.is_some_and(|media| media.trim_ascii().eq_ignore_ascii_case(b"application/json"))
}

impl<H> Visit<'_, H> {
    fn header(&self, name: &str) -> Option<&[u8]> {
        single(&self.parts.headers, name)
    }

    /// Lê o corpo JSON-RPC, comum aos dois transportes. O erro é o código HTTP,
    /// para [`Self::refuse_body`].
    async fn read(&self, bodies: &Bodies, body: Body) -> Result<ReadBody, StatusCode> {
        if !has_json(&self.parts.headers) {
            return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
        bodies.read(body).await
    }

    /// Recusa sem ler o resto do corpo, o que impede reaproveitar a conexão.
    fn refuse_body(self, status: StatusCode) -> Response {
        let mut response = self.tracker.refuse(status);
        let close = HeaderValue::from_static("close");
        response.headers_mut().insert(header::CONNECTION, close);
        response
    }

    /// Recusa do protocolo a um corpo que pôde ser lido.
    fn reject(mut self, body: &[u8], rejection: Rejection) -> Response {
        self.set_refused(body);
        self.tracker.reject(rejection)
    }

    /// Guarda para o log o método de uma mensagem recusada.
    fn set_refused(&mut self, body: &[u8]) {
        // Lido de novo só aqui, para não copiar o método em toda requisição.
        if let Ok(incoming) = Incoming::parse(body)
            && let Some(method) = incoming.method()
        {
            self.tracker.set_raw_method(method);
        }
    }

    /// 405, com os métodos que a rota atende.
    fn refuse_method(self, allowed: &'static str) -> Response {
        let mut response = self.tracker.refuse(StatusCode::METHOD_NOT_ALLOWED);
        let allowed = HeaderValue::from_static(allowed);
        response.headers_mut().insert(header::ALLOW, allowed);
        response
    }
}
