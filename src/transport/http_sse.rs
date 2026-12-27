//! HTTP+SSE, o transporte da versão 2024-11-05: `GET /sse` abre a conexão, e as
//! mensagens chegam por `POST /messages` (004 RF-21 a RF-24).
//!
//! O corpo da resposta de `/sse` atende as requisições, uma de cada vez, e só
//! começa a seguinte depois de entregar a anterior. Assim, um cliente que não lê
//! acumula no máximo [`PENDING_MAX`] requisições, nunca respostas. As tools são a
//! exceção: demoram, por isso cada uma tem a própria tarefa.

use std::{
    collections::HashMap,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
};

use axum::{
    body::Body,
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
    time::{Instant, sleep_until},
};

use super::{
    Active, Service, Visit, accepts,
    body::Room,
    observer::Ending,
    session::SessionId,
    stream::{self, Outlet},
    streamable::Job,
};
use crate::{
    access::ClientIp,
    content::{
        changes::Interest,
        source::{ActiveServer, ContentSource, LoadFailed, PartReader, ServerHandle},
    },
    protocol::{
        Accepted, Answer, Calls, Feed, Incoming, Outcome, Reply, Status, ToolRunner, Version,
    },
};

/// Requisições de uma conexão ainda sem resposta. Além disso, 503.
const PENDING_MAX: usize = 32;
const PARAMETER: &str = "sessionId=";

const MISSING_SESSION: &str = "Bad request: sessionId is required";
const UNKNOWN_SESSION: &str = "Session not found";

/// Conexões abertas de todos os servidores MCP. A sessão é a própria conexão.
pub(super) struct Connections<P> {
    open: Mutex<HashMap<SessionId, Arc<Connection<P>>>>,
    calls: Calls,
}

struct Connection<P> {
    /// Nome que veio na URL.
    server: Option<Box<str>>,
    /// Versão negociada; vazia até o `initialize`.
    version: OnceLock<Version>,
    /// Nunca passa de [`PENDING_MAX`], por causa de `pending`.
    queue: mpsc::UnboundedSender<Item<P>>,
    pending: Arc<Semaphore>,
}

/// O que o corpo de `/sse` tem a fazer.
struct Item<P> {
    work: Work<P>,
    _pending: OwnedSemaphorePermit,
}

enum Work<P> {
    /// Requisição por atender.
    Request(Pin<Box<dyn Future<Output = Option<Done<P>>> + Send>>),
    /// Requisição já atendida. `None` se foi cancelada.
    Done(Option<Box<Done<P>>>),
    /// A tarefa da tool falhou.
    Broken,
}

struct Done<P> {
    reply: Reply<P>,
    /// Versão negociada, em um `initialize`.
    version: Option<Version>,
    room: Room,
}

impl<P> Connections<P> {
    pub fn new(calls: Calls) -> Self {
        Self {
            open: Mutex::default(),
            calls,
        }
    }

    fn table(&self) -> MutexGuard<'_, HashMap<SessionId, Arc<Connection<P>>>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn find(&self, id: SessionId, server: Option<&str>) -> Option<Arc<Connection<P>>> {
        let connection = self.table().get(&id).cloned()?;
        (connection.server.as_deref() == server).then_some(connection)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.table().len()
    }
}

/// Conexão registrada. Sair de escopo encerra a sessão e as tools dela.
struct Registration<P> {
    connections: Arc<Connections<P>>,
    connection: Arc<Connection<P>>,
    id: SessionId,
}

impl<P> Drop for Registration<P> {
    fn drop(&mut self) {
        // Nesta ordem: quem registra uma chamada confere depois se a conexão
        // ainda existe.
        self.connections.table().remove(&self.id);
        self.connections.calls.cancel_all(self.id.key());
    }
}

/// Entrega o resultado da tarefa de uma tool. Sem resultado, por causa de um
/// panic, a conexão é fechada: o cliente não pode esperar para sempre.
struct Delivery<P> {
    connection: Arc<Connection<P>>,
    pending: Option<OwnedSemaphorePermit>,
}

impl<P> Delivery<P> {
    fn send(&mut self, work: Work<P>) {
        if let Some(pending) = self.pending.take() {
            // Se a conexão já fechou, não há a quem entregar.
            let _ = self.connection.push(work, pending);
        }
    }
}

impl<P> Drop for Delivery<P> {
    fn drop(&mut self) {
        self.send(Work::Broken);
    }
}

impl<P> Connection<P> {
    /// `false` se a conexão já fechou.
    fn push(&self, work: Work<P>, pending: OwnedSemaphorePermit) -> bool {
        let item = Item {
            work,
            _pending: pending,
        };
        self.queue.send(item).is_ok()
    }

    fn is_idle(&self) -> bool {
        self.pending.available_permits() == PENDING_MAX
    }
}

impl<A: ActiveServer, R: ToolRunner<A>> Job<A, R> {
    async fn done(self, call: crate::protocol::Call) -> Option<Done<A::Parts>> {
        let version = self.request.is_initialize().then(|| self.request.version());
        match self.run(Some(call)).await? {
            (Answer::Reply(reply), room) => Some(Done {
                version: version.filter(|_| reply.outcome() == Outcome::Success),
                reply,
                room,
            }),
            // Só existe em 2026-07-28, que este transporte não atende.
            (Answer::Listen(_), _) => None,
        }
    }
}

impl<S, F, R> Service<S, F>
where
    S: ContentSource,
    F: Fn(ClientIp) -> R + Send + Sync + 'static,
    R: ToolRunner<Active<S>>,
{
    /// `/sse`.
    pub(super) fn connect(&self, visit: Visit<'_, S::Server>) -> Response {
        if visit.parts.method != Method::GET {
            return visit.refuse_method("GET");
        }
        if !accepts(&visit.parts.headers, "text", "event-stream") {
            return visit.tracker.refuse(StatusCode::NOT_ACCEPTABLE);
        }
        let Some(id) = SessionId::random() else {
            return visit.tracker.refuse(StatusCode::INTERNAL_SERVER_ERROR);
        };
        let (queue, mut items) = mpsc::unbounded_channel::<Item<_>>();
        let connection = Arc::new(Connection {
            server: visit.name.map(Into::into),
            version: OnceLock::new(),
            queue,
            pending: Arc::new(Semaphore::new(PENDING_MAX)),
        });
        self.connections.table().insert(id, Arc::clone(&connection));
        let registration = Registration {
            connections: Arc::clone(&self.connections),
            connection,
            id,
        };
        let folder = visit.name.map(|name| format!("/{name}"));
        // Relativo à origem: atrás de um proxy, ela é desconhecida (RF-23).
        let endpoint = format!(
            "{}/messages?{PARAMETER}{}",
            folder.unwrap_or_default(),
            id.to_text()
        );
        let mut feed = Feed::lists(visit.server.subscribe(Interest::lists()));
        let mut shutdown = self.shutdown.clone();
        visit.tracker.finish(Ending::Accepted);

        stream::event_stream(stream::generate(async move |outlet| {
            let connection = &registration.connection;
            outlet
                .send(stream::event("endpoint", endpoint.as_bytes()))
                .await;
            drop(endpoint);
            let mut stopping = std::pin::pin!(shutdown.started());
            let mut is_stopping = false;
            let mut comment = std::pin::pin!(sleep_until(Instant::now() + super::KEEP_ALIVE));
            // No encerramento, o que já foi aceito ainda é respondido.
            while !(is_stopping && connection.is_idle()) {
                tokio::select! {
                    biased;
                    () = &mut stopping, if !is_stopping => is_stopping = true,
                    // Nunca é `None`: `connection` tem um dos lados.
                    Some(item) = items.recv() => {
                        // Em uma caixa: a conexão passa quase todo o tempo sem
                        // nada a fazer, e não deve reservar esse espaço.
                        Box::pin(answer(item, connection, &outlet)).await?;
                    }
                    message = feed.next() => match message {
                        // Antes do `initialize`, o cliente não espera avisos.
                        Some(message) if connection.version.get().is_some() => {
                            outlet.event(message).await;
                        }
                        Some(_) => {}
                        None => break,
                    },
                    () = &mut comment => {
                        outlet.send(stream::COMMENT).await;
                        comment.as_mut().reset(Instant::now() + super::KEEP_ALIVE);
                    }
                }
            }
            Ok(())
        }))
    }

    /// `/messages`.
    pub(super) async fn receive(&self, mut visit: Visit<'_, S::Server>, body: Body) -> Response {
        if visit.parts.method != Method::POST {
            return visit.refuse_method("POST");
        }
        let query = visit.parts.uri.query().unwrap_or_default();
        let mut fields = query.split('&');
        let Some(text) = fields.find_map(|field| field.strip_prefix(PARAMETER)) else {
            let status = StatusCode::BAD_REQUEST;
            return visit.tracker.refuse_with(status, MISSING_SESSION);
        };
        let found = SessionId::parse(text.as_bytes())
            .and_then(|id| Some((id, self.connections.find(id, visit.name)?)));
        let Some((id, connection)) = found else {
            let status = StatusCode::NOT_FOUND;
            return visit.tracker.refuse_with(status, UNKNOWN_SESSION);
        };
        let (body, room) = match visit.read(&self.bodies, body).await {
            Ok(read) => read,
            Err(status) => return visit.refuse_body(status),
        };
        let version = connection.version.get().copied();
        let version = version.unwrap_or(Version::V2024_11_05);
        visit.tracker.version = Some(version);
        let accepted = Incoming::parse(&body).and_then(|incoming| incoming.with_version(version));
        let request = match accepted {
            Ok(Accepted::Request(request)) => Ok(request),
            Ok(Accepted::Nothing { cancelled }) => {
                for request in &cancelled {
                    self.calls.cancel(id.key(), request);
                }
                visit.tracker.finish(Ending::Accepted);
                return StatusCode::ACCEPTED.into_response();
            }
            // Este transporte nunca teve lotes.
            Ok(Accepted::Batch(_)) => {
                let reason = "Bad request: batches are not supported";
                return visit.tracker.refuse_with(StatusCode::BAD_REQUEST, reason);
            }
            // Sem um `id` confiável, o erro só pode ir no próprio POST.
            Err(rejection) if rejection.status() == Status::Malformed => {
                return visit.reject(&body, rejection);
            }
            Err(rejection) => Err(rejection),
        };
        let Ok(pending) = Arc::clone(&connection.pending).try_acquire_owned() else {
            return visit.tracker.refuse(StatusCode::SERVICE_UNAVAILABLE);
        };
        let request = match request {
            Ok(request) => request,
            Err(rejection) => {
                visit.set_refused(&body);
                let outcome = Outcome::Error(rejection.code());
                visit.tracker.finish(Ending::Answered(outcome));
                let done = Done {
                    reply: Reply::from(rejection),
                    version: None,
                    room,
                };
                connection.push(Work::Done(Some(Box::new(done))), pending);
                return StatusCode::ACCEPTED.into_response();
            }
        };
        drop(body);
        let is_tool = request.method() == "tools/call";
        let call = self.calls.start(id.key(), request.id().clone());
        // A conexão pode ter fechado durante a leitura do corpo. Conferido depois
        // do registro, nenhuma tool sobrevive a ela.
        if self.connections.find(id, visit.name).is_none() {
            let status = StatusCode::NOT_FOUND;
            return visit.tracker.refuse_with(status, UNKNOWN_SESSION);
        }
        let job = Job {
            protocol: self.protocol,
            request,
            server: visit.server.enter(),
            tools: (self.tools)(visit.client),
            tracker: visit.tracker,
            room,
        };
        if is_tool {
            let mut delivery = Delivery {
                connection,
                pending: Some(pending),
            };
            tokio::spawn(async move {
                let done = job.done(call).await;
                delivery.send(Work::Done(done.map(Box::new)));
            });
        } else {
            connection.push(Work::Request(Box::pin(job.done(call))), pending);
        }
        StatusCode::ACCEPTED.into_response()
    }
}

/// Atende um item e envia a resposta, se houver, como um evento `message`.
async fn answer<P: PartReader>(
    item: Item<P>,
    connection: &Connection<P>,
    outlet: &Outlet,
) -> Result<(), LoadFailed> {
    let done = match item.work {
        Work::Request(request) => request.await,
        Work::Done(done) => done.map(|done| *done),
        Work::Broken => return Err(LoadFailed),
    };
    let Some(done) = done else {
        return Ok(());
    };
    if let Some(version) = done.version {
        // Vale a primeira negociação.
        let _ = connection.version.set(version);
    }
    let _room = done.room;
    let mut reply = match done.reply.whole() {
        Ok(message) => {
            outlet.event(message).await;
            return Ok(());
        }
        Err(reply) => reply,
    };
    outlet.send(stream::EVENT_START).await;
    while let Some(part) = reply.next().await? {
        outlet.send(part).await;
    }
    outlet.send(stream::EVENT_END).await;
    Ok(())
}
