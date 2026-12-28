//! Resposta a um lote JSON-RPC, que só existe em 2025-03-26 (004 RF-20).

use std::{
    time::{Duration, Instant},
    vec,
};

use super::{
    Answer, Protocol,
    call::ToolRunner,
    cancel::{Call, Calls},
    error::Rejection,
    message::Batch,
    reply::{Outcome, Reply},
    request::Request,
};
use crate::content::source::{ActiveServer, LoadFailed, PART_MAX};

/// Uma requisição do lote que terminou, para o log e as métricas.
#[derive(Debug)]
pub struct Finished<'a> {
    /// `None` se a mensagem foi recusada antes de ser entendida.
    pub method: Option<&'static str>,
    /// Texto do cliente.
    pub item: Option<&'a str>,
    /// `None` se foi cancelada.
    pub outcome: Option<Outcome>,
    pub elapsed: Duration,
}

/// Atende as requisições de um lote, uma de cada vez e na ordem, e monta a lista
/// de respostas em partes. Assim, um lote nunca ocupa mais RAM nem mais tools do
/// que uma requisição comum.
///
/// Segura o servidor em uso até o fim.
pub struct BatchReply<A: ActiveServer, T> {
    protocol: Protocol,
    server: A,
    tools: T,
    calls: Calls,
    session: u128,
    /// Mantém a sessão ocupada entre uma chamada e outra.
    whole: Call,
    /// O lote inteiro foi cancelado?
    cancelled: bool,
    items: vec::IntoIter<Result<Request, Rejection>>,
    current: Option<Reply<A::Parts>>,
    observe: Box<dyn FnMut(&Finished<'_>) + Send>,
    out: Vec<u8>,
    /// Alguma resposta já saiu?
    started: bool,
    done: bool,
}

impl<A: ActiveServer, T: ToolRunner<A>> BatchReply<A, T> {
    /// O lote já fica registrado em `calls`, na sessão indicada, e cada chamada,
    /// enquanto é atendida. [`Calls::cancel_all`] cancela também as que ainda não
    /// começaram. `observe` é chamada ao fim de cada requisição.
    pub fn new(
        protocol: Protocol,
        batch: Batch,
        server: A,
        tools: T,
        (calls, session): (Calls, u128),
        observe: impl FnMut(&Finished<'_>) + Send + 'static,
    ) -> Self {
        Self {
            whole: calls.start_batch(session),
            cancelled: false,
            protocol,
            server,
            tools,
            calls,
            session,
            items: batch.items.into_iter(),
            current: None,
            observe: Box::new(observe),
            out: b"[".into(),
            started: false,
            done: false,
        }
    }

    /// Próxima parte da lista; `None` no fim. O erro tem o mesmo sentido de
    /// [`Reply::next`].
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>, LoadFailed> {
        while !self.done && self.out.len() < PART_MAX {
            if let Some(reply) = &mut self.current {
                match reply.next().await? {
                    Some(part) => self.out.extend_from_slice(&part),
                    None => self.current = None,
                }
            } else if let Some(item) = self.items.next() {
                if let Some(reply) = self.answer(item).await {
                    if self.started {
                        self.out.push(b',');
                    }
                    self.started = true;
                    self.current = Some(reply);
                }
            } else {
                self.out.push(b']');
                self.done = true;
            }
        }
        let part = std::mem::take(&mut self.out);
        Ok((!part.is_empty()).then_some(part))
    }

    /// Cancela as chamadas que ainda não começaram.
    pub fn cancel(&mut self) {
        self.cancelled = true;
    }

    /// A última parte já foi entregue?
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// `None` se a requisição foi cancelada: ela fica sem resposta.
    async fn answer(&mut self, item: Result<Request, Rejection>) -> Option<Reply<A::Parts>> {
        let start = Instant::now();
        let (method, name, reply) = match item {
            Err(rejection) => (None, None, Some(Reply::from(rejection))),
            Ok(request) => {
                let method = request.method();
                let name = request.item().map(Box::<str>::from);
                (Some(method), name, self.run(request).await)
            }
        };
        (self.observe)(&Finished {
            method,
            item: name.as_deref(),
            outcome: reply.as_ref().map(Reply::outcome),
            elapsed: start.elapsed(),
        });
        reply
    }

    /// `None` como em [`Self::answer`].
    async fn run(&mut self, request: Request) -> Option<Reply<A::Parts>> {
        if self.cancelled {
            return None;
        }
        let call = self.calls.start(self.session, request.id().clone());
        let answer = self.protocol.answer(request, &self.server, &self.tools);
        match self.whole.run(call.run(answer)).await {
            Some(Some(Answer::Reply(reply))) => Some(reply),
            // Assinaturas não existem na versão que tem lotes.
            Some(Some(Answer::Listen(_)) | None) => None,
            None => {
                self.cancelled = true;
                None
            }
        }
    }
}
