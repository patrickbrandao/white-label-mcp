//! Mensagens JSON-RPC, versões do MCP e métodos. Não conhece HTTP nem arquivos.
//!
//! # Como o transporte usa este módulo
//! 1. Confere `Origin` e token, e só então lê o corpo, com o limite de tamanho.
//! 2. [`Incoming::parse`] lê o corpo, e [`Incoming::route`] decide a versão e se
//!    é preciso sessão.
//! 3. [`Incoming::stateless`] ou [`Incoming::with_version`] devolve um
//!    [`Accepted`]. A partir daqui, o corpo pode ser descartado.
//! 4. [`Protocol::answer`] atende uma [`Request`] e devolve um [`Answer`]: uma
//!    [`Reply`], inteira ou em partes, ou um pedido de assinatura, que vira um
//!    [`Feed`]. Um lote é atendido por [`BatchReply`].
//!
//! Toda recusa é uma [`Rejection`], que já traz a resposta e o [`Status`].
//!
//! # Cancelamento
//! Na versão 2026-07-28 e no fim de uma conexão HTTP+SSE, descarte a future. Nas
//! versões com `initialize`, a chamada roda em uma tarefa própria, dentro de
//! [`Call::run`], e [`Calls::cancel`] recebe os identificadores que vierem em
//! [`Accepted`].

mod batch;
mod call;
mod cancel;
mod error;
mod id;
mod json;
mod listen;
mod message;
mod methods;
mod reply;
mod request;
#[cfg(test)]
mod tests;
mod version;

use std::time::Duration;

use crate::config::RefreshMode;

pub use batch::{BatchReply, Finished};
pub use call::{NoProcesses, ToolCall, ToolFailed, ToolOutput, ToolRunner};
pub use cancel::{Call, Calls};
pub use error::{
    HEADER_MISMATCH, INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND,
    PARSE_ERROR, RESOURCE_NOT_FOUND, Rejection, Status, UNSUPPORTED_VERSION,
};
pub use id::RequestId;
pub use listen::{Feed, Listen};
pub use message::{Accepted, BATCH_MAX, Batch, Incoming, Mirror, Route, declared_version};
pub use reply::{Outcome, Reply, max_tool_reply};
pub use request::Request;
pub use version::Version;

/// Atende as requisições. Não guarda estado: copie à vontade.
#[derive(Clone, Copy, Debug)]
pub struct Protocol {
    ttl_ms: u64,
}

/// O que uma requisição produz.
#[derive(Debug)]
pub enum Answer<P> {
    Reply(Reply<P>),
    /// `subscriptions/listen`: a resposta é um canal que fica aberto.
    Listen(Listen),
}

impl Protocol {
    /// O tempo que o cliente pode guardar um resultado é o intervalo de
    /// atualização, ou 30 s se ela estiver desligada (004 RF-10).
    pub fn new(mode: RefreshMode, interval: Duration) -> Self {
        let ttl = match mode {
            RefreshMode::Poll | RefreshMode::Watch => interval,
            RefreshMode::Off => Duration::from_secs(30),
        };
        Self {
            ttl_ms: u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX),
        }
    }
}
