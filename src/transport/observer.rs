//! O que cada requisição HTTP informa ao log e às métricas (010 RF-14 e RF-19).

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    http::{HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};

use super::{Endpoint, stream};
use crate::{
    access::ClientIp,
    protocol::{Finished, Outcome, Rejection, Request, Version},
};

/// Maior parte de um texto do cliente guardada para o log: 256 caracteres de até
/// 4 bytes.
const TEXT_MAX: usize = 1024;
/// Segundos até tentar de novo, em um 503 por falta de espaço. Quase todo espaço
/// é liberado antes; o de um cliente parado, em até 30 s.
const RETRY_AFTER: HeaderValue = HeaderValue::from_static("5");

/// Recebe cada requisição que termina.
///
/// É chamado na tarefa que atende o cliente: não pode bloquear. Um lote gera um
/// registro por requisição, e a consulta prévia do navegador, nenhum.
pub trait RequestObserver: Send + Sync + 'static {
    fn request(&self, record: &Record<'_>);
}

/// Uma requisição terminada. Não traz token, sessão, parâmetros nem conteúdo.
#[derive(Clone, Copy, Debug)]
pub struct Record<'a> {
    /// `None` em uma rota que não existe. O caminho fica de fora: alguém pode ter
    /// posto um token nele.
    pub endpoint: Option<Endpoint>,
    pub http_method: &'a Method,
    /// Campo `server` dos logs. `None` se o servidor MCP não foi aberto.
    pub server: Option<&'a str>,
    pub client: ClientIp,
    pub version: Option<Version>,
    /// Método MCP, de um conjunto fixo: serve de rótulo de métrica. `None` em
    /// notificações, em mensagens recusadas e fora do POST.
    pub method: Option<&'static str>,
    /// Método como o cliente o escreveu, quando a mensagem foi recusada. Só para
    /// o log, com `client_text`.
    pub raw_method: Option<&'a str>,
    /// Tool, prompt ou URI. Também é texto do cliente.
    pub item: Option<&'a str>,
    pub result: Ending,
    /// Dos cabeçalhos até a resposta ficar pronta. O envio dela e o tempo em que
    /// um canal de avisos fica aberto não contam.
    pub elapsed: Duration,
}

/// Como uma requisição terminou.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// Respondida, com resultado ou erro do MCP.
    Answered(Outcome),
    /// Sem resposta a dar: notificação, canal aberto ou sessão encerrada.
    Accepted,
    /// Recusada antes do protocolo, com o código HTTP.
    Refused(StatusCode),
    /// Cancelada pelo cliente, ou interrompida por falha ou pelo encerramento.
    Cancelled,
}

/// Observador que ignora tudo.
#[derive(Clone, Copy, Debug, Default)]
pub struct Unobserved;

impl RequestObserver for Unobserved {
    fn request(&self, _: &Record<'_>) {}
}

/// Requisição em andamento. Informa o observador uma única vez, ao sair de
/// escopo: se ninguém disser como ela terminou, foi cancelada.
pub(super) struct Tracker {
    observer: Arc<dyn RequestObserver>,
    started: Instant,
    endpoint: Option<Endpoint>,
    http_method: Method,
    client: ClientIp,
    server: Option<Box<str>>,
    pub version: Option<Version>,
    method: Option<&'static str>,
    raw_method: Option<Box<str>>,
    item: Option<Box<str>>,
    /// `None`: não informar.
    result: Option<Ending>,
}

impl Tracker {
    pub fn new(
        observer: &Arc<dyn RequestObserver>,
        endpoint: Option<Endpoint>,
        http_method: &Method,
        client: ClientIp,
    ) -> Self {
        Self {
            observer: Arc::clone(observer),
            started: Instant::now(),
            endpoint,
            http_method: http_method.clone(),
            client,
            server: None,
            version: None,
            method: None,
            raw_method: None,
            item: None,
            result: Some(Ending::Cancelled),
        }
    }

    pub fn set_server(&mut self, label: &str) {
        self.server = Some(label.into());
    }

    pub fn set_raw_method(&mut self, method: &str) {
        self.raw_method = Some(brief(method));
    }

    pub fn set_request(&mut self, request: &Request) {
        self.version = Some(request.version());
        self.method = Some(request.method());
        self.item = request.item().map(brief);
    }

    pub fn finish(mut self, result: Ending) {
        self.result = Some(result);
    }

    /// Não informa esta requisição.
    pub fn forget(mut self) {
        self.result = None;
    }

    /// Recusa sem corpo.
    pub fn refuse(self, status: StatusCode) -> Response {
        self.finish(Ending::Refused(status));
        let mut response = status.into_response();
        // Daqui, 503 é sempre falta de espaço.
        if status == StatusCode::SERVICE_UNAVAILABLE {
            let headers = response.headers_mut();
            headers.insert(header::RETRY_AFTER, RETRY_AFTER);
        }
        response
    }

    /// Recusa do transporte com o motivo em JSON-RPC, sem `id`.
    pub fn refuse_with(self, status: StatusCode, message: &'static str) -> Response {
        self.finish(Ending::Refused(status));
        stream::json(status, Rejection::invalid_request(message).to_message())
    }

    /// Recusa do protocolo.
    pub fn reject(self, rejection: Rejection) -> Response {
        self.finish(Ending::Answered(Outcome::Error(rejection.code())));
        let status = stream::http_status(rejection.status());
        stream::json(status, rejection.to_message())
    }

    /// Passa a informar cada requisição de um lote.
    pub fn into_batch(mut self) -> impl FnMut(&Finished<'_>) + Send + 'static {
        self.result = None;
        move |finished| {
            let result = match finished.outcome {
                Some(outcome) => Ending::Answered(outcome),
                None => Ending::Cancelled,
            };
            self.observer.request(&Record {
                method: finished.method,
                item: finished.item,
                elapsed: finished.elapsed,
                ..self.record(result)
            });
        }
    }

    fn record(&self, result: Ending) -> Record<'_> {
        Record {
            endpoint: self.endpoint,
            http_method: &self.http_method,
            server: self.server.as_deref(),
            client: self.client,
            version: self.version,
            method: self.method,
            raw_method: self.raw_method.as_deref(),
            item: self.item.as_deref(),
            result,
            elapsed: self.started.elapsed(),
        }
    }
}

impl Drop for Tracker {
    fn drop(&mut self) {
        if let Some(result) = self.result {
            self.observer.request(&self.record(result));
        }
    }
}

/// O começo de um texto do cliente, que pode ter o tamanho do corpo.
fn brief(text: &str) -> Box<str> {
    text[..text.floor_char_boundary(TEXT_MAX)].into()
}
