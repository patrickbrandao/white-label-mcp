//! Leitura do corpo enviado pelo cliente: JSON-RPC, lotes e escolha da versão.
//!
//! Só a camada de fora é interpretada. O que há dentro de `params` é apenas
//! percorrido, sem recursão, até que um método o peça: um corpo malformado ou
//! muito aninhado não gasta pilha nem RAM além da dele.

use std::{borrow::Cow, fmt, marker::PhantomData};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{
    Deserialize, Deserializer,
    de::{self, SeqAccess, Visitor},
};
use serde_json::{error::Category, value::RawValue};

use super::{
    error::{Failure, INVALID_PARAMS, PARSE_ERROR, Rejection, Status},
    id::RequestId,
    request::Request,
    version::Version,
};

/// Maior lote aceito (004 RF-20).
pub const BATCH_MAX: usize = 50;

/// Corpo lido, ainda sem versão definida.
///
/// # Caminho no Streamable HTTP
/// 1. [`Incoming::parse`];
/// 2. [`Incoming::route`], com o cabeçalho de versão, diz se é preciso sessão;
/// 3. [`Incoming::stateless`] ou [`Incoming::with_version`] devolve o que fazer.
///
/// No HTTP+SSE não há cabeçalhos: basta `with_version`, com a versão da sessão
/// ou, antes do `initialize`, [`Version::V2024_11_05`].
#[derive(Debug)]
pub struct Incoming<'a>(Body<'a>);

#[derive(Debug)]
enum Body<'a> {
    One(Message<'a>),
    Batch(Vec<&'a RawValue>),
}

/// Como a versão de um corpo é decidida.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// Versão 2026-07-28. Use [`Incoming::stateless`] e ignore qualquer sessão.
    Stateless,
    /// `initialize`. Use [`Incoming::with_version`], com qualquer versão: vale a
    /// que for negociada, em [`Request::version`]. Se o resultado não for erro,
    /// crie a sessão.
    Initialize,
    /// Exige sessão. Use [`Incoming::with_version`] com a versão daqui; se não
    /// houver, com a da sessão; e, por fim, com [`Version::ASSUMED`].
    Session(Option<Version>),
}

/// Cópia de campos do corpo que a versão 2026-07-28 exige fora dele, em bytes
/// ainda não conferidos (004 RF-07).
#[derive(Clone, Copy, Debug, Default)]
pub struct Mirror<'a> {
    /// `Mcp-Method`.
    pub method: Option<&'a [u8]>,
    /// `Mcp-Name`, em Base64 ou não.
    pub name: Option<&'a [u8]>,
}

/// O que fazer com um corpo aceito.
#[derive(Debug)]
pub enum Accepted {
    Request(Request),
    Batch(Batch),
    /// Só notificações ou respostas: nada a devolver. HTTP 202.
    Nothing {
        /// Chamadas a cancelar, em [`Calls::cancel`](super::cancel::Calls::cancel).
        cancelled: Vec<RequestId>,
    },
}

/// Lote com ao menos uma requisição. Atenda com
/// [`BatchReply`](super::batch::BatchReply).
#[derive(Debug)]
pub struct Batch {
    pub(super) items: Vec<Result<Request, Rejection>>,
    /// Chamadas anteriores a cancelar antes de começar.
    pub cancelled: Vec<RequestId>,
}

impl<'a> Incoming<'a> {
    pub fn parse(body: &'a [u8]) -> Result<Self, Rejection> {
        let parse_error =
            || Failure::new(Status::Malformed, PARSE_ERROR, "Parse error").into_rejection(None);
        let text = str::from_utf8(body).map_err(|_| parse_error())?;
        if !text.trim_start().starts_with('[') {
            return Message::parse(text).map(|message| Self(Body::One(message)));
        }
        let failure = match serde_json::from_str::<Bounded<&RawValue, BATCH_MAX>>(text) {
            Ok(Bounded(items)) if !items.is_empty() => return Ok(Self(Body::Batch(items))),
            Ok(_) => Failure::invalid_request("Empty batch"),
            Err(error) if error.classify() == Category::Data => {
                Failure::invalid_request("Too many messages in the batch")
            }
            Err(_) => return Err(parse_error()),
        };
        Err(failure.into_rejection(None))
    }

    /// Método, como o cliente o escreveu, para o log. `None` em lotes e
    /// respostas.
    pub fn method(&self) -> Option<&str> {
        match &self.0 {
            Body::One(Message {
                kind: Kind::Request { method, .. } | Kind::Notification { method },
                ..
            }) => Some(method),
            _ => None,
        }
    }

    /// Decide a versão a partir do cabeçalho `MCP-Protocol-Version` e do corpo.
    pub fn route(&self, declared: Option<&[u8]>) -> Result<Route, Rejection> {
        let (id, body, initialize) = match &self.0 {
            Body::One(message) => (
                message.id(),
                message.meta.version.as_deref(),
                message.method() == Some("initialize"),
            ),
            Body::Batch(_) => (None, None, false),
        };
        // Quem se descreve em `_meta` usa a versão nova, e lá `initialize` não
        // existe. Sem isso, é o início de uma sessão, seja qual for o cabeçalho.
        if initialize && body.is_none() {
            return Ok(Route::Initialize);
        }
        let fail = |failure: Failure| failure.into_rejection(id.cloned());
        let version = match (declared, body) {
            (Some(declared), Some(body)) if declared != body.as_bytes() => {
                return Err(fail(Failure::header_mismatch(
                    "Header mismatch: MCP-Protocol-Version does not match the body",
                )));
            }
            (Some(declared), _) => String::from_utf8_lossy(declared),
            (None, Some(body)) => match Version::parse(body) {
                Some(version) if !version.is_stateless() => Cow::Borrowed(body),
                _ => {
                    return Err(fail(Failure::header_mismatch(
                        "Header mismatch: MCP-Protocol-Version is missing",
                    )));
                }
            },
            (None, None) => return Ok(Route::Session(None)),
        };
        match Version::parse(&version) {
            Some(version) if version.is_stateless() => Ok(Route::Stateless),
            Some(version) => Ok(Route::Session(Some(version))),
            None => Err(fail(Failure::unsupported_version(&version))),
        }
    }

    /// Aceita um corpo da versão 2026-07-28, depois de [`Route::Stateless`].
    pub fn stateless(self, mirror: &Mirror<'_>) -> Result<Accepted, Rejection> {
        let Body::One(message) = self.0 else {
            let failure = Failure::invalid_request("Batches are not supported in this version");
            return Err(failure.into_rejection(None));
        };
        match message.kind {
            Kind::Request { id, method } => {
                accept_stateless(&id, &method, message.params, &message.meta, mirror)
                    .map(Accepted::Request)
                    .map_err(|failure| failure.into_rejection(Some(id)))
            }
            // O cancelamento, nesta versão, é o fim da conexão (004 RF-12).
            Kind::Notification { .. } => Ok(Accepted::Nothing {
                cancelled: Vec::new(),
            }),
            Kind::Response => {
                Err(Failure::invalid_request("Responses are not accepted").into_rejection(None))
            }
        }
    }

    /// Aceita um corpo das versões com `initialize`.
    pub fn with_version(self, version: Version) -> Result<Accepted, Rejection> {
        let mut cancelled = Vec::new();
        let messages = match self.0 {
            Body::One(message) => {
                return Ok(match message.accept(version, &mut cancelled)? {
                    Some(request) => Accepted::Request(request),
                    None => Accepted::Nothing { cancelled },
                });
            }
            Body::Batch(messages) => messages,
        };
        if !version.has_batches() {
            let failure = Failure::invalid_request("Batches are not supported in this version");
            return Err(failure.into_rejection(None));
        }
        let mut items = Vec::new();
        for message in messages {
            let accepted = Message::parse(message.get()).and_then(|message| {
                if message.method() == Some("initialize") {
                    let failure = Failure::invalid_request("initialize cannot be in a batch");
                    return Err(failure.into_rejection(message.id().cloned()));
                }
                message.accept(version, &mut cancelled)
            });
            items.extend(accepted.transpose());
        }
        Ok(if items.is_empty() {
            Accepted::Nothing { cancelled }
        } else {
            Accepted::Batch(Batch { items, cancelled })
        })
    }
}

/// Versão do cabeçalho `MCP-Protocol-Version` em uma requisição sem corpo, como
/// o `GET` do canal de avisos. A recusa é a mesma de [`Incoming::route`].
pub fn declared_version(header: Option<&[u8]>) -> Result<Option<Version>, Rejection> {
    let Some(header) = header else {
        return Ok(None);
    };
    let text = String::from_utf8_lossy(header);
    match Version::parse(&text) {
        Some(version) => Ok(Some(version)),
        None => Err(Failure::unsupported_version(&text).into_rejection(None)),
    }
}

/// 004 RF-07 e RF-09.
fn accept_stateless(
    id: &RequestId,
    method: &str,
    params: Option<&str>,
    meta: &Meta<'_>,
    mirror: &Mirror<'_>,
) -> Result<Request, Failure> {
    let missing = |message| Err(Failure::new(Status::Malformed, INVALID_PARAMS, message));
    if meta.version.is_none() {
        return missing("Invalid params: _meta must have io.modelcontextprotocol/protocolVersion");
    }
    if !meta.capabilities {
        return missing(
            "Invalid params: _meta must have io.modelcontextprotocol/clientCapabilities",
        );
    }
    if mirror.method != Some(method.as_bytes()) {
        return Err(Failure::header_mismatch(
            "Header mismatch: Mcp-Method is missing or does not match the body",
        ));
    }
    let request = Request::parse(id.clone(), Version::V2026_07_28, method, params)?;
    if let Some(name) = request.mirrored_name()
        && !mirror.name.is_some_and(|value| names(value, name))
    {
        return Err(Failure::header_mismatch(
            "Header mismatch: Mcp-Name is missing or does not match the body",
        ));
    }
    Ok(request)
}

/// O valor de `Mcp-Name` representa `name`? Texto fora do ASCII visível só é
/// aceito codificado.
fn names(value: &[u8], name: &str) -> bool {
    let encoded = value
        .strip_prefix(b"=?base64?")
        .and_then(|rest| rest.strip_suffix(b"?="));
    match encoded {
        Some(encoded) => STANDARD
            .decode(encoded)
            .is_ok_and(|decoded| decoded == name.as_bytes()),
        None => {
            value == name.as_bytes() && value.iter().all(|byte| matches!(byte, b'\t' | b' '..=b'~'))
        }
    }
}

// --- Mensagem ----------------------------------------------------------------

#[derive(Debug)]
struct Message<'a> {
    kind: Kind<'a>,
    /// Objeto JSON, sem interpretar.
    params: Option<&'a str>,
    meta: Meta<'a>,
}

#[derive(Debug)]
enum Kind<'a> {
    Request { id: RequestId, method: Cow<'a, str> },
    Notification { method: Cow<'a, str> },
    Response,
}

/// O que interessa de `params._meta`. Valores do tipo errado contam como
/// ausentes.
#[derive(Debug, Default)]
struct Meta<'a> {
    version: Option<Cow<'a, str>>,
    capabilities: bool,
}

impl<'a> Message<'a> {
    fn parse(text: &'a str) -> Result<Self, Rejection> {
        let envelope: Envelope<'a> = object(text).map_err(|error| {
            let failure = match error {
                Some(error) if error.classify() != Category::Data => {
                    Failure::new(Status::Malformed, PARSE_ERROR, "Parse error")
                }
                _ => Failure::invalid_request("Invalid request"),
            };
            failure.into_rejection(None)
        })?;
        let id = match envelope.id {
            Some(raw) => Some(RequestId::parse(raw).ok_or_else(|| {
                Failure::invalid_request("Invalid request: id must be a string or an integer")
                    .into_rejection(None)
            })?),
            None => None,
        };
        let invalid = |id, message| Err(Failure::invalid_request(message).into_rejection(id));
        if envelope.jsonrpc.map(RawValue::get) != Some(r#""2.0""#) {
            return invalid(id, "Invalid request: jsonrpc must be \"2.0\"");
        }
        let params = match envelope.params.map(RawValue::get) {
            None | Some("null") => None,
            Some(params) if params.starts_with('{') => Some(params),
            Some(_) => return invalid(id, "Invalid request: params must be an object"),
        };
        let method = match envelope.method.map(|raw| text_of(raw.get())) {
            Some(Some(method)) => Some(method),
            Some(None) => return invalid(id, "Invalid request: method must be a string"),
            None => None,
        };
        let kind = match (method, id) {
            (Some(method), Some(id)) => Kind::Request { id, method },
            (Some(method), None) => Kind::Notification { method },
            (None, _) if envelope.result.is_some() || envelope.error.is_some() => Kind::Response,
            (None, id) => return invalid(id, "Invalid request: method is missing"),
        };
        Ok(Self {
            kind,
            params,
            meta: params.map(Meta::parse).unwrap_or_default(),
        })
    }

    fn id(&self) -> Option<&RequestId> {
        match &self.kind {
            Kind::Request { id, .. } => Some(id),
            _ => None,
        }
    }

    fn method(&self) -> Option<&str> {
        match &self.kind {
            Kind::Request { method, .. } | Kind::Notification { method } => Some(method),
            Kind::Response => None,
        }
    }

    /// `None` se não há o que responder.
    fn accept(
        self,
        version: Version,
        cancelled: &mut Vec<RequestId>,
    ) -> Result<Option<Request>, Rejection> {
        match self.kind {
            Kind::Request { id, method } => {
                match Request::parse(id.clone(), version, &method, self.params) {
                    Ok(request) => Ok(Some(request)),
                    Err(failure) => Err(failure.into_rejection(Some(id))),
                }
            }
            Kind::Notification { method } => {
                if method == "notifications/cancelled" {
                    // Um aviso malformado é ignorado, como pede a especificação.
                    let params = object::<Cancelled<'_>>(self.params.unwrap_or("{}"));
                    let id = params.ok().and_then(|it| RequestId::parse(it.request_id?));
                    cancelled.extend(id);
                }
                Ok(None)
            }
            // O servidor não faz pedidos; não há resposta a esperar.
            Kind::Response => Ok(None),
        }
    }
}

impl<'a> Meta<'a> {
    fn parse(params: &'a str) -> Self {
        let meta = object::<Params<'a>>(params)
            .ok()
            .and_then(|params| object::<RawMeta<'a>>(params.meta?.get()).ok());
        meta.map(|meta| Self {
            version: meta.version.and_then(|raw| text_of(raw.get())),
            capabilities: meta
                .capabilities
                .is_some_and(|raw| raw.get().starts_with('{')),
        })
        .unwrap_or_default()
    }
}

#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(borrow, default, deserialize_with = "present")]
    jsonrpc: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "present")]
    id: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "present")]
    method: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "present")]
    params: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "present")]
    result: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "present")]
    error: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Params<'a> {
    #[serde(borrow, default, rename = "_meta")]
    meta: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct RawMeta<'a> {
    #[serde(borrow, default, rename = "io.modelcontextprotocol/protocolVersion")]
    version: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "io.modelcontextprotocol/clientCapabilities")]
    capabilities: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Cancelled<'a> {
    #[serde(borrow, default, rename = "requestId")]
    request_id: Option<&'a RawValue>,
}

/// Campo presente, mesmo que seja `null`.
pub(super) fn present<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(deserializer).map(Some)
}

/// Lê um objeto. O `serde` aceitaria também uma lista com os campos em ordem;
/// aqui, o que não é objeto dá `Err(None)`.
pub(super) fn object<'a, T: Deserialize<'a>>(
    text: &'a str,
) -> Result<T, Option<serde_json::Error>> {
    if text.trim_start().starts_with('{') {
        serde_json::from_str(text).map_err(Some)
    } else {
        // Ainda assim, um JSON inválido deve ser distinguido.
        match serde_json::from_str::<de::IgnoredAny>(text) {
            Ok(_) => Err(None),
            Err(error) => Err(Some(error)),
        }
    }
}

/// Texto de uma string JSON, sem copiar se não houver escapes.
fn text_of(raw: &str) -> Option<Cow<'_, str>> {
    #[derive(Deserialize)]
    struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

    serde_json::from_str::<Text<'_>>(raw)
        .ok()
        .map(|text| text.0)
}

/// Lista que recusa o item `MAX + 1` assim que o encontra, sem guardar os
/// demais.
#[derive(Debug, Default)]
pub(super) struct Bounded<T, const MAX: usize>(pub Vec<T>);

impl<'de, T: Deserialize<'de>, const MAX: usize> Deserialize<'de> for Bounded<T, MAX> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Items<T, const MAX: usize>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>, const MAX: usize> Visitor<'de> for Items<T, MAX> {
            type Value = Bounded<T, MAX>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "a list with up to {MAX} items")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element()? {
                    if items.len() == MAX {
                        return Err(de::Error::invalid_length(MAX + 1, &self));
                    }
                    items.push(item);
                }
                Ok(Bounded(items))
            }
        }

        deserializer.deserialize_seq(Items(PhantomData))
    }
}
