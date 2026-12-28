//! Streamable HTTP, em `/mcp`: todas as versões a partir de 2025-03-26.

use std::sync::Arc;

use axum::{
    body::Body,
    http::{HeaderName, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};
use tokio::{sync::mpsc, task::JoinHandle};

use super::{
    Active, Service, Visit, accepts,
    body::Room,
    observer::{Ending, Tracker},
    session::SessionId,
    stream,
};
use crate::{
    access::ClientIp,
    content::{
        changes::Interest,
        source::{ActiveServer, ContentSource, LoadFailed, ServerHandle},
    },
    protocol::{
        Accepted, Answer, Batch, BatchReply, Call, Feed, Incoming, Mirror, Outcome, Protocol,
        Rejection, Request, Route, ToolRunner, Version, declared_version,
    },
};

const VERSION: &str = "mcp-protocol-version";
const SESSION: HeaderName = HeaderName::from_static("mcp-session-id");

const MISSING_SESSION: &str = "Bad request: Mcp-Session-Id is required";
const UNKNOWN_SESSION: &str = "Session not found";

/// Requisição pronta para ser atendida, sem depender da conexão.
pub(super) struct Job<A, R> {
    pub protocol: Protocol,
    pub request: Request,
    pub server: A,
    pub tools: R,
    pub tracker: Tracker,
    pub room: Room,
}

impl<A: ActiveServer, R: ToolRunner<A>> Job<A, R> {
    /// Atende e informa o observador. `None` se a chamada foi cancelada.
    pub async fn run(self, call: Option<Call>) -> Option<(Answer<A::Parts>, Room)> {
        let Self {
            protocol,
            request,
            server,
            tools,
            mut tracker,
            room,
        } = self;
        tracker.set_request(&request);
        let answer = protocol.answer(request, &server, &tools);
        let answer = match &call {
            Some(call) => call.run(answer).await?,
            None => answer.await,
        };
        tracker.finish(Ending::Answered(match &answer {
            Answer::Reply(reply) => reply.outcome(),
            Answer::Listen(_) => Outcome::Success,
        }));
        Some((answer, room))
    }
}

/// Espera uma tarefa. Um panic nela segue por aqui, para fechar a conexão.
async fn join<T>(task: JoinHandle<Option<T>>) -> Option<T> {
    match task.await {
        Ok(output) => output,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        // O runtime está encerrando.
        Err(_) => None,
    }
}

impl<S, F, R> Service<S, F>
where
    S: ContentSource,
    F: Fn(ClientIp) -> R + Send + Sync + 'static,
    R: ToolRunner<Active<S>>,
{
    pub(super) async fn streamable(
        self: &Arc<Self>,
        visit: Visit<'_, S::Server>,
        body: Body,
    ) -> Response {
        match visit.parts.method {
            Method::POST => self.post(visit, body).await,
            Method::GET => self.open_channel(visit).await,
            Method::DELETE => self.end_session(visit),
            _ => visit.refuse_method("GET, POST, DELETE"),
        }
    }

    async fn post(self: &Arc<Self>, mut visit: Visit<'_, S::Server>, body: Body) -> Response {
        if !accepts(&visit.parts.headers, "application", "json") {
            return visit.tracker.refuse(StatusCode::NOT_ACCEPTABLE);
        }
        let (body, room) = match visit.read(&self.bodies, body).await {
            Ok(read) => read,
            Err(status) => return visit.refuse_body(status),
        };
        let incoming = match Incoming::parse(&body) {
            Ok(incoming) => incoming,
            Err(rejection) => return visit.tracker.reject(rejection),
        };
        let route = match incoming.route(visit.header(VERSION)) {
            Ok(route) => route,
            Err(rejection) => return visit.reject(&body, rejection),
        };
        let (accepted, session) = match route {
            Route::Stateless => {
                visit.tracker.version = Some(Version::V2026_07_28);
                let mirror = Mirror {
                    method: visit.header("mcp-method"),
                    name: visit.header("mcp-name"),
                };
                (incoming.stateless(&mirror), None)
            }
            Route::Initialize => (incoming.with_version(Version::ASSUMED), None),
            Route::Session(_) => {
                let (id, negotiated) = match self.enter_session(&visit) {
                    Ok(entered) => entered,
                    Err((status, reason)) => return visit.tracker.refuse_with(status, reason),
                };
                // O cabeçalho pode divergir, mas não muda a sessão (RF-13).
                visit.tracker.version = Some(negotiated);
                (incoming.with_version(negotiated), Some(id))
            }
        };
        let accepted = match accepted {
            Ok(accepted) => accepted,
            Err(rejection) => return visit.reject(&body, rejection),
        };
        // O que restou dele foi copiado; `room` ainda conta essas cópias.
        drop(body);
        match (accepted, session) {
            (Accepted::Request(request), session) => {
                self.answer(visit, request, session, room).await
            }
            (Accepted::Batch(batch), Some(session)) => {
                self.answer_batch(visit, batch, session, room).await
            }
            // Só a versão 2025-03-26 tem lotes, e ela exige sessão.
            (Accepted::Batch(_), None) => visit.tracker.refuse(StatusCode::BAD_REQUEST),
            (Accepted::Nothing { cancelled }, session) => {
                if let Some(session) = session {
                    for id in &cancelled {
                        self.calls.cancel(session.key(), id);
                    }
                }
                visit.tracker.finish(Ending::Accepted);
                StatusCode::ACCEPTED.into_response()
            }
        }
    }

    async fn answer(
        self: &Arc<Self>,
        visit: Visit<'_, S::Server>,
        request: Request,
        session: Option<SessionId>,
        room: Room,
    ) -> Response {
        let mut held = None;
        if request.method() == "subscriptions/listen" {
            if !accepts(&visit.parts.headers, "text", "event-stream") {
                return visit.tracker.refuse(StatusCode::NOT_ACCEPTABLE);
            }
            // O canal guarda as URIs enquanto estiver aberto.
            let cost = request.channel_cost();
            held = self.subscriptions.take(visit.client.ip, cost);
            if held.is_none() {
                return visit.tracker.refuse(StatusCode::SERVICE_UNAVAILABLE);
            }
        }
        let initialized = request.is_initialize().then(|| request.version());
        let is_tool = request.method() == "tools/call";
        let call = session.map(|id| self.calls.start(id.key(), request.id().clone()));
        // A sessão pode ter acabado depois de conferida. As leituras terminam
        // sozinhas; uma tool não pode sobreviver ao `DELETE` (004 RF-16).
        if is_tool && session.is_some_and(|id| !self.sessions.contains(id)) {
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
        let answered = match session {
            // A queda da conexão não cancela a tool (004 RF-25): ela segue em
            // uma tarefa própria, até o tempo limite dela. O resto é só leitura,
            // e pode parar sem que ninguém perceba.
            Some(id) if is_tool => {
                let sessions = Arc::clone(&self.sessions);
                join(tokio::spawn(async move {
                    let answered = job.run(call).await;
                    sessions.touch(id);
                    answered
                }))
                .await
            }
            // Na versão 2026-07-28, a queda descarta esta future (004 RF-12).
            _ => job.run(call).await,
        };
        let (reply, room) = match answered {
            Some((Answer::Reply(reply), room)) => (reply, room),
            Some((Answer::Listen(listen), _)) => {
                let grant = self.access.grant(&visit.parts.headers);
                let subscribe = async |interest| visit.server.subscribe_with(interest, grant).await;
                let feed = listen.open(subscribe).await;
                let closed = std::future::pending();
                let shutdown = self.shutdown.clone();
                return stream::notices(feed, held, shutdown, super::KEEP_ALIVE, closed);
            }
            None => return StatusCode::ACCEPTED.into_response(),
        };
        let version = initialized.filter(|_| reply.outcome() == Outcome::Success);
        let mut response = stream::reply(reply, room);
        if let Some(version) = version {
            let created = self.sessions.create(visit.name, version, visit.client.ip);
            let id = created.and_then(|id| HeaderValue::try_from(id.to_text()).ok());
            let Some(mut id) = id else {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            };
            id.set_sensitive(true);
            response.headers_mut().insert(SESSION, id);
        }
        response
    }

    /// Como em uma tool, a queda da conexão não interrompe o lote. O `DELETE`
    /// da sessão, sim.
    async fn answer_batch(
        self: &Arc<Self>,
        visit: Visit<'_, S::Server>,
        batch: Batch,
        session: SessionId,
        room: Room,
    ) -> Response {
        for id in &batch.cancelled {
            self.calls.cancel(session.key(), id);
        }
        let mut reply = BatchReply::new(
            self.protocol,
            batch,
            visit.server.enter(),
            (self.tools)(visit.client),
            (self.calls.clone(), session.key()),
            visit.tracker.into_batch(),
        );
        // Como em `answer`, só depois do registro.
        let is_ended = !self.sessions.contains(session);
        if is_ended {
            reply.cancel();
        }
        let sessions = Arc::clone(&self.sessions);
        // Cada parte vai com a informação de que é a última.
        let (sender, mut parts) = mpsc::channel(1);
        tokio::spawn(async move {
            let _room = room;
            while !reply.is_done() {
                let part = reply.next().await.map(Option::unwrap_or_default);
                let failed = part.is_err();
                // Sem o cliente, a resposta se perde, mas as chamadas continuam.
                let _ = sender.send(part.map(|part| (part, reply.is_done()))).await;
                if failed {
                    break;
                }
            }
            sessions.touch(session);
        });
        match parts.recv().await {
            Some(Ok((part, true))) if part == b"[]" && is_ended => {
                let rejection = Rejection::invalid_request(UNKNOWN_SESSION);
                stream::json(StatusCode::NOT_FOUND, rejection.to_message())
            }
            // Todas foram canceladas: não há o que responder.
            Some(Ok((part, true))) if part == b"[]" => StatusCode::ACCEPTED.into_response(),
            Some(Ok((part, true))) => stream::json(StatusCode::OK, part),
            Some(Ok((first, false))) => stream::json_parts(stream::generate(async move |outlet| {
                outlet.send(first).await;
                loop {
                    // Sem a última parte, a tarefa morreu.
                    let (part, is_last) = parts.recv().await.unwrap_or(Err(LoadFailed))?;
                    outlet.send(part).await;
                    if is_last {
                        return Ok(());
                    }
                }
            })),
            Some(Err(LoadFailed)) | None => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }

    /// `GET`: canal de avisos das versões com `initialize` (004 RF-16).
    async fn open_channel(self: &Arc<Self>, visit: Visit<'_, S::Server>) -> Response {
        let (visit, id) = match self.enter_without_body(visit) {
            Ok(entered) => entered,
            Err(response) => return response,
        };
        if !accepts(&visit.parts.headers, "text", "event-stream") {
            return visit.tracker.refuse(StatusCode::NOT_ACCEPTABLE);
        }
        let Some(channel) = self.sessions.connect(id, visit.name) else {
            let status = StatusCode::NOT_FOUND;
            return visit.tracker.refuse_with(status, UNKNOWN_SESSION);
        };
        let grant = self.access.grant(&visit.parts.headers);
        let feed = Feed::lists(visit.server.subscribe_with(Interest::lists(), grant).await);
        visit.tracker.finish(Ending::Accepted);
        let shutdown = self.shutdown.clone();
        stream::notices(feed, (), shutdown, super::KEEP_ALIVE, channel.closed())
    }

    fn end_session(self: &Arc<Self>, visit: Visit<'_, S::Server>) -> Response {
        let (visit, id) = match self.enter_without_body(visit) {
            Ok(entered) => entered,
            Err(response) => return response,
        };
        self.sessions.end(id, visit.name);
        visit.tracker.finish(Ending::Accepted);
        StatusCode::NO_CONTENT.into_response()
    }

    /// Confere a versão e a sessão de um `GET` ou `DELETE`.
    fn enter_without_body<'a>(
        &self,
        mut visit: Visit<'a, S::Server>,
    ) -> Result<(Visit<'a, S::Server>, SessionId), Response> {
        let declared = match declared_version(visit.header(VERSION)) {
            Ok(declared) => declared,
            Err(rejection) => return Err(visit.tracker.reject(rejection)),
        };
        // A versão 2026-07-28 só tem POST.
        if declared.is_some_and(Version::is_stateless) {
            visit.tracker.version = declared;
            return Err(visit.refuse_method("POST"));
        }
        match self.enter_session(&visit) {
            Ok((id, negotiated)) => {
                visit.tracker.version = Some(negotiated);
                Ok((visit, id))
            }
            Err((status, reason)) => Err(visit.tracker.refuse_with(status, reason)),
        }
    }

    /// Confere a sessão e registra o uso (004 RF-15). O erro é o código HTTP e o
    /// motivo.
    fn enter_session(
        &self,
        visit: &Visit<'_, S::Server>,
    ) -> Result<(SessionId, Version), (StatusCode, &'static str)> {
        let text = visit.header(SESSION.as_str());
        let text = text.ok_or((StatusCode::BAD_REQUEST, MISSING_SESSION))?;
        SessionId::parse(text)
            .and_then(|id| Some((id, self.sessions.enter(id, visit.name)?)))
            .ok_or((StatusCode::NOT_FOUND, UNKNOWN_SESSION))
    }
}
