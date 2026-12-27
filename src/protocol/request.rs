//! Métodos do MCP e seus parâmetros, em cada versão.

use std::borrow::Cow;

use serde::Deserialize;
use serde_json::value::RawValue;

use super::{
    error::Failure,
    id::RequestId,
    message::{Bounded, object, present},
    version::Version,
};
use crate::content::{
    changes::Interest,
    model::{is_item_name, is_skill_name},
    uri::ResourceUri,
};

/// Requisição aceita. Não depende mais do corpo, que já pode ser descartado
/// enquanto ela é atendida.
#[derive(Debug)]
pub struct Request {
    pub(super) id: RequestId,
    pub(super) version: Version,
    pub(super) call: Call,
}

/// Método com os parâmetros já conferidos.
#[derive(Debug)]
pub(super) enum Call {
    Initialize,
    Ping,
    Discover,
    ListTools(Cursor),
    ListPrompts(Cursor),
    ListResources(Cursor),
    ListTemplates,
    ListSkills(Cursor),
    RunTool {
        name: Box<str>,
        arguments: Arguments,
    },
    GetPrompt {
        name: Box<str>,
        arguments: Arguments,
    },
    ReadResource {
        uri: Box<str>,
    },
    GetSkill {
        uri: Box<str>,
    },
    Listen(Interest),
}

/// Maior soma dos tamanhos das URIs de uma assinatura (004 RF-11). Elas ficam na
/// RAM enquanto o canal estiver aberto.
const URIS_MAX_BYTES: usize = 64 * 1024;

/// Chave do último item da página anterior.
type Cursor = Option<Box<str>>;

/// Objeto JSON com os argumentos, sem interpretar: montado em árvore, um corpo
/// de 1 MiB ocuparia dezenas de vezes mais.
#[derive(Debug, Default)]
pub(super) struct Arguments(Option<Box<RawValue>>);

impl Arguments {
    pub fn as_str(&self) -> &str {
        self.0.as_deref().map_or("{}", RawValue::get)
    }
}

impl Request {
    pub fn id(&self) -> &RequestId {
        &self.id
    }

    /// Versão em que a requisição é atendida. Em `initialize`, a negociada.
    pub fn version(&self) -> Version {
        self.version
    }

    pub fn is_initialize(&self) -> bool {
        matches!(self.call, Call::Initialize)
    }

    /// Nome do método, de um conjunto fixo: serve de rótulo de métrica.
    pub fn method(&self) -> &'static str {
        match self.call {
            Call::Initialize => "initialize",
            Call::Ping => "ping",
            Call::Discover => "server/discover",
            Call::ListTools(_) => "tools/list",
            Call::ListPrompts(_) => "prompts/list",
            Call::ListResources(_) => "resources/list",
            Call::ListTemplates => "resources/templates/list",
            Call::ListSkills(_) => "skills/list",
            Call::RunTool { .. } => "tools/call",
            Call::GetPrompt { .. } => "prompts/get",
            Call::ReadResource { .. } => "resources/read",
            Call::GetSkill { .. } => "skills/get",
            Call::Listen(_) => "subscriptions/listen",
        }
    }

    /// Tool, prompt ou URI pedida, para o log. É texto do cliente.
    pub fn item(&self) -> Option<&str> {
        match &self.call {
            Call::RunTool { name, .. } | Call::GetPrompt { name, .. } => Some(name),
            Call::ReadResource { uri } | Call::GetSkill { uri } => Some(uri),
            _ => None,
        }
    }

    /// RAM que o canal pedido ocupa enquanto estiver aberto, para um teto do
    /// processo (004 RF-11). Zero se não acompanha resources.
    pub fn channel_cost(&self) -> usize {
        match &self.call {
            Call::Listen(interest) => interest.cost(),
            _ => 0,
        }
    }

    /// O que `Mcp-Name` deve repetir (004 RF-07). A extensão de skills não o
    /// pede.
    pub(super) fn mirrored_name(&self) -> Option<&str> {
        match self.call {
            Call::GetSkill { .. } => None,
            _ => self.item(),
        }
    }

    pub(super) fn parse(
        id: RequestId,
        version: Version,
        method: &str,
        params: Option<&str>,
    ) -> Result<Self, Failure> {
        let params = params.unwrap_or("{}");
        let stateless = version.is_stateless();
        let mut version = version;
        let call = match method {
            "initialize" if !stateless => {
                let requested = read::<Initialize<'_>>(params)?.protocol_version;
                version = Version::negotiate(&requested);
                Call::Initialize
            }
            "ping" if !stateless => Call::Ping,
            "server/discover" if stateless => Call::Discover,
            "tools/list" => Call::ListTools(cursor(params, is_item_name)?),
            "prompts/list" => Call::ListPrompts(cursor(params, is_item_name)?),
            "resources/list" => {
                Call::ListResources(cursor(params, |key| ResourceUri::parse(key).is_some())?)
            }
            "resources/templates/list" => {
                // A lista é sempre vazia; nenhum cursor foi entregue.
                cursor(params, |_| false)?;
                Call::ListTemplates
            }
            "skills/list" if stateless => Call::ListSkills(cursor(params, is_skill_name)?),
            "tools/call" => {
                let Named { name, arguments } = read(params)?;
                Call::RunTool {
                    name: name.into(),
                    arguments: owned(arguments)?,
                }
            }
            "prompts/get" => {
                let Named { name, arguments } = read(params)?;
                // Tolerado só aqui; em `tools/call` é um erro (006 RF-07).
                let arguments = arguments.filter(|it| it.get() != "null");
                Call::GetPrompt {
                    name: name.into(),
                    arguments: owned(arguments)?,
                }
            }
            "resources/read" => Call::ReadResource {
                uri: read::<Located<'_>>(params)?.uri.into(),
            },
            "skills/get" if stateless => Call::GetSkill {
                uri: read::<Located<'_>>(params)?.uri.into(),
            },
            "subscriptions/listen" if stateless => {
                Call::Listen(read::<Listen<'_>>(params)?.notifications.into_interest()?)
            }
            _ => return Err(Failure::method_not_found(version)),
        };
        Ok(Self { id, version, call })
    }
}

fn read<'a, T: Deserialize<'a>>(params: &'a str) -> Result<T, Failure> {
    object(params).map_err(|error| match error {
        Some(error) => Failure::unreadable_params(&error),
        None => Failure::invalid_params("Invalid params"),
    })
}

/// Um cursor é a chave de um item. O que não pode ser chave não saiu daqui.
fn cursor(params: &str, is_key: impl Fn(&str) -> bool) -> Result<Cursor, Failure> {
    match read::<Paginated<'_>>(params)?.cursor {
        Some(cursor) if is_key(&cursor) => Ok(Some(cursor.into())),
        Some(_) => Err(Failure::invalid_params("Invalid cursor")),
        None => Ok(None),
    }
}

fn owned(arguments: Option<&RawValue>) -> Result<Arguments, Failure> {
    match arguments {
        Some(raw) if !raw.get().starts_with('{') => Err(Failure::invalid_params(
            "Invalid params: arguments must be an object",
        )),
        raw => Ok(Arguments(raw.map(ToOwned::to_owned))),
    }
}

#[derive(Deserialize)]
struct Initialize<'a> {
    #[serde(borrow, rename = "protocolVersion")]
    protocol_version: Cow<'a, str>,
}

#[derive(Deserialize)]
struct Paginated<'a> {
    #[serde(borrow, default)]
    cursor: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct Named<'a> {
    #[serde(borrow)]
    name: Cow<'a, str>,
    /// `None` só quando o campo falta.
    #[serde(borrow, default, deserialize_with = "present")]
    arguments: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Located<'a> {
    #[serde(borrow)]
    uri: Cow<'a, str>,
}

#[derive(Deserialize)]
struct Listen<'a> {
    #[serde(borrow)]
    notifications: Filter<'a>,
}

/// `SubscriptionFilter` da especificação. Tipos desconhecidos são ignorados, e
/// a confirmação não os traz.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[derive(Default)]
struct Filter<'a> {
    tools_list_changed: Option<bool>,
    prompts_list_changed: Option<bool>,
    resources_list_changed: Option<bool>,
    #[serde(borrow)]
    resource_subscriptions: Option<Bounded<Cow<'a, str>, { Interest::MAX_URIS }>>,
}

impl Filter<'_> {
    /// URIs que nunca poderiam ser publicadas ficam de fora, sem erro, mas contam
    /// no limite.
    fn into_interest(self) -> Result<Interest, Failure> {
        let uris = self.resource_subscriptions.unwrap_or_default().0;
        if uris.iter().map(|uri| uri.len()).sum::<usize>() > URIS_MAX_BYTES {
            return Err(Failure::invalid_params(
                "Invalid params: resourceSubscriptions has more than 64 KiB of URIs",
            ));
        }
        let mut uris = Vec::from_iter(uris.iter().filter_map(|uri| ResourceUri::parse(uri)));
        uris.sort_unstable();
        uris.dedup();
        uris.shrink_to_fit();
        Ok(Interest {
            tools: self.tools_list_changed == Some(true),
            prompts: self.prompts_list_changed == Some(true),
            resources: self.resources_list_changed == Some(true),
            uris,
        })
    }
}
