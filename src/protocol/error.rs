//! Erros JSON-RPC e o que cada um significa para o transporte.

use std::borrow::Cow;

use super::{id::RequestId, json::Json, version::Version};

pub const PARSE_ERROR: i32 = -32700;
pub const INVALID_REQUEST: i32 = -32600;
pub const METHOD_NOT_FOUND: i32 = -32601;
pub const INVALID_PARAMS: i32 = -32602;
pub const INTERNAL_ERROR: i32 = -32603;
/// Só até 2025-11-25; depois, vale [`INVALID_PARAMS`].
pub const RESOURCE_NOT_FOUND: i32 = -32002;
pub const HEADER_MISMATCH: i32 = -32020;
pub const UNSUPPORTED_VERSION: i32 = -32022;

/// Situação da resposta, para o transporte escolher como a anuncia.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Requisição atendida, com resultado ou com um erro do MCP. HTTP 200.
    Answered,
    /// Mensagem malformada, ou versão recusada. HTTP 400.
    Malformed,
    /// Método inexistente na versão 2026-07-28. HTTP 404. Nas anteriores, em
    /// que 404 significa sessão expirada, vale [`Self::Answered`].
    UnknownMethod,
}

/// Motivo de uma falha de leitura. Pode citar o que o cliente enviou, por isso é
/// cortado.
pub(super) fn brief(error: &serde_json::Error) -> String {
    let mut reason = error.to_string();
    reason.truncate(reason.floor_char_boundary(200));
    reason
}

/// Erro sem o identificador da requisição.
#[derive(Debug)]
pub(super) struct Failure {
    pub status: Status,
    pub code: i32,
    message: Cow<'static, str>,
    data: Option<Vec<u8>>,
}

impl Failure {
    pub fn new(status: Status, code: i32, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn invalid_request(message: &'static str) -> Self {
        Self::new(Status::Malformed, INVALID_REQUEST, message)
    }

    pub fn invalid_params(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(Status::Answered, INVALID_PARAMS, message)
    }

    /// Parâmetros que não seguem o formato do método.
    pub fn unreadable_params(error: &serde_json::Error) -> Self {
        Self::invalid_params(format!("Invalid params: {}", brief(error)))
    }

    /// O motivo já foi para o log na origem.
    pub fn internal() -> Self {
        Self::new(Status::Answered, INTERNAL_ERROR, "Internal error")
    }

    pub fn method_not_found(version: Version) -> Self {
        let status = if version.is_stateless() {
            Status::UnknownMethod
        } else {
            Status::Answered
        };
        Self::new(status, METHOD_NOT_FOUND, "Method not found")
    }

    pub fn header_mismatch(message: &'static str) -> Self {
        Self::new(Status::Malformed, HEADER_MISMATCH, message)
    }

    /// 004 RF-08.
    pub fn unsupported_version(requested: &str) -> Self {
        let mut data = Json::default();
        data.raw("{").key("supported").raw("[");
        for version in Version::STREAMABLE {
            data.item().value(version.as_str());
        }
        data.raw("]").field("requested", requested).raw("}");
        Self {
            data: Some(data.into_bytes()),
            ..Self::new(
                Status::Malformed,
                UNSUPPORTED_VERSION,
                "Unsupported protocol version",
            )
        }
    }

    /// 007 RF-10.
    pub fn resource_not_found(version: Version, uri: &str) -> Self {
        let code = if version.is_stateless() {
            INVALID_PARAMS
        } else {
            RESOURCE_NOT_FOUND
        };
        let mut data = Json::default();
        data.raw("{").field("uri", uri).raw("}");
        Self {
            data: Some(data.into_bytes()),
            ..Self::new(Status::Answered, code, "Resource not found")
        }
    }

    pub fn into_rejection(self, id: Option<RequestId>) -> Rejection {
        Rejection { id, failure: self }
    }

    /// Mensagem completa. Sem `id` quando ele não pôde ser lido.
    pub fn to_message(&self, id: Option<&RequestId>) -> Vec<u8> {
        let mut out = Json::with_capacity(128);
        out.raw(r#"{"jsonrpc":"2.0""#);
        if let Some(id) = id {
            out.field("id", id);
        }
        out.key("error").raw("{").field("code", &self.code);
        out.field("message", &self.message);
        let mut out = out.into_bytes();
        if let Some(data) = &self.data {
            out.extend_from_slice(br#","data":"#);
            out.extend_from_slice(data);
        }
        out.extend_from_slice(b"}}");
        out
    }
}

/// Mensagem recusada antes de ser atendida. O corpo é a resposta ao cliente.
#[derive(Debug)]
pub struct Rejection {
    id: Option<RequestId>,
    failure: Failure,
}

impl Rejection {
    /// Recusa decidida pelo transporte, como a de uma sessão desconhecida.
    pub fn invalid_request(message: &'static str) -> Self {
        Failure::invalid_request(message).into_rejection(None)
    }

    /// Requisição que esperou demais por espaço na RAM.
    pub fn busy(id: RequestId) -> Self {
        let message = "Server busy, try again later";
        Failure::new(Status::Answered, INTERNAL_ERROR, message).into_rejection(Some(id))
    }

    pub fn status(&self) -> Status {
        self.failure.status
    }

    /// Código JSON-RPC, para o log e as métricas.
    pub fn code(&self) -> i32 {
        self.failure.code
    }

    pub fn to_message(&self) -> Vec<u8> {
        self.failure.to_message(self.id.as_ref())
    }
}
