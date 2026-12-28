//! Corpos de resposta: JSON, inteiro ou em partes, e canais de eventos (SSE).

use std::{
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    body::{Body, Bytes, HttpBody},
    http::{HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use hyper::body::Frame;
use tokio::time::{Instant, sleep_until};

use super::server::Shutdown;
use crate::{
    content::source::{LoadFailed, PartReader},
    protocol::{Feed, Reply, Status},
};

const JSON: HeaderValue = HeaderValue::from_static("application/json");
/// Linha de comentário que mantém a conexão aberta em proxies e clientes.
pub(super) const COMMENT: Bytes = Bytes::from_static(b":\n\n");

/// Começo e fim de um evento `message` enviado em partes.
pub(super) const EVENT_START: Bytes = Bytes::from_static(b"event: message\ndata: ");
pub(super) const EVENT_END: Bytes = Bytes::from_static(b"\n\n");

/// Saída de um corpo produzido aos poucos, para uso em [`generate`].
pub(super) struct Outlet(Slot);

/// Lugar para uma única parte: a seguinte só é produzida depois que o hyper leva
/// a anterior. É o que impede um cliente lento de acumular RAM.
type Slot = Arc<Mutex<Option<Bytes>>>;

fn lock(slot: &Slot) -> MutexGuard<'_, Option<Bytes>> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Outlet {
    /// Entrega uma parte e espera que ela seja levada.
    pub async fn send(&self, part: impl Into<Bytes>) {
        *lock(&self.0) = Some(part.into());
        // Sem acordar ninguém: quem leva a parte é quem consulta esta future.
        std::future::poll_fn(|_| {
            if lock(&self.0).is_none() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    /// Envia um evento SSE inteiro.
    pub async fn event(&self, message: Vec<u8>) {
        self.send(event("message", &message)).await;
    }
}

/// Corpo produzido por uma future, que usa o [`Outlet`]. Um erro interrompe a
/// conexão sem completar a resposta. Descartar o corpo descarta a future.
pub(super) fn generate<F>(produce: impl FnOnce(Outlet) -> F) -> Body
where
    F: Future<Output = Result<(), LoadFailed>> + Send + 'static,
{
    let slot = Slot::default();
    Body::new(Generated {
        future: Some(Box::pin(produce(Outlet(Arc::clone(&slot))))),
        slot,
    })
}

struct Generated<F> {
    /// `None` depois do fim.
    future: Option<Pin<Box<F>>>,
    slot: Slot,
}

impl<F: Future<Output = Result<(), LoadFailed>>> HttpBody for Generated<F> {
    type Data = Bytes;
    type Error = LoadFailed;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, LoadFailed>>> {
        let Some(future) = &mut self.future else {
            return Poll::Ready(None);
        };
        let ended = future.as_mut().poll(cx);
        if ended.is_ready() {
            self.future = None;
        }
        if let Some(part) = lock(&self.slot).take() {
            return Poll::Ready(Some(Ok(Frame::data(part))));
        }
        ended.map(|result| result.err().map(Err))
    }
}

/// Um evento SSE. `data` não pode ter quebras de linha.
pub(super) fn event(name: &str, data: &[u8]) -> Vec<u8> {
    [b"event: ", name.as_bytes(), b"\ndata: ", data, b"\n\n"].concat()
}

pub(super) fn json(status: StatusCode, message: Vec<u8>) -> Response {
    (status, [(header::CONTENT_TYPE, JSON)], message).into_response()
}

pub(super) fn http_status(status: Status) -> StatusCode {
    match status {
        Status::Answered => StatusCode::OK,
        Status::Malformed => StatusCode::BAD_REQUEST,
        Status::UnknownMethod => StatusCode::NOT_FOUND,
    }
}

/// Resposta JSON-RPC em JSON. `held` é descartado quando o envio termina.
pub(super) fn reply<P: PartReader>(reply: Reply<P>, held: impl Send + 'static) -> Response {
    let status = http_status(reply.status());
    let mut reply = match reply.whole() {
        Ok(message) => return json(status, message),
        Err(reply) => reply,
    };
    let body = generate(async move |outlet| {
        let _held = held;
        while let Some(part) = reply.next().await? {
            outlet.send(part).await;
        }
        Ok(())
    });
    (status, json_parts(body)).into_response()
}

/// JSON enviado em partes.
pub(super) fn json_parts(body: Body) -> Response {
    ([(header::CONTENT_TYPE, JSON)], body).into_response()
}

/// Resposta que é um canal de eventos (004 RF-05).
pub(super) fn event_stream(body: Body) -> Response {
    let headers = [
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        ),
        (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
        (
            HeaderName::from_static("x-accel-buffering"),
            HeaderValue::from_static("no"),
        ),
    ];
    (headers, body).into_response()
}

/// Canal de avisos: envia o que vier de `feed` e um comentário a cada
/// `keep_alive`, até o servidor encerrar, `closed` terminar ou `feed` acabar,
/// porque o servidor MCP deixou de existir ou não aceita mais o token (004 RF-11
/// e RF-16, 008 RF-21). `held` é descartado depois de o canal se fechar.
pub(super) fn notices(
    feed: Feed,
    held: impl Send + 'static,
    mut shutdown: Shutdown,
    keep_alive: Duration,
    closed: impl Future<Output = ()> + Send + 'static,
) -> Response {
    event_stream(generate(async move |outlet| {
        // Nesta ordem: `feed` sai de escopo antes.
        let _held = held;
        let mut feed = feed;
        match feed.confirmation() {
            Some((whole, true)) => outlet.event(whole).await,
            Some((first, false)) => {
                outlet.send(EVENT_START).await;
                outlet.send(first).await;
                while let Some((part, _)) = feed.confirmation() {
                    outlet.send(part).await;
                }
                outlet.send(EVENT_END).await;
            }
            None => {}
        }
        let mut stopping = std::pin::pin!(shutdown.started());
        let mut closed = std::pin::pin!(closed);
        // Um temporizador por canal ocupa cerca de 100 bytes e, ao contrário de
        // um compartilhado, não acorda todos os canais ao mesmo tempo.
        let mut comment = std::pin::pin!(sleep_until(Instant::now() + keep_alive));
        loop {
            tokio::select! {
                biased;
                () = &mut stopping => {
                    if let Some(last) = feed.finish() {
                        outlet.event(last).await;
                    }
                    return Ok(());
                }
                () = &mut closed => return Ok(()),
                message = feed.next() => match message {
                    Some(message) => outlet.event(message).await,
                    None => return Ok(()),
                },
                () = &mut comment => {
                    outlet.send(COMMENT).await;
                    comment.as_mut().reset(Instant::now() + keep_alive);
                }
            }
        }
    }))
}
