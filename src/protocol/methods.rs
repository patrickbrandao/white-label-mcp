//! Resultado de cada método.

use std::{collections::HashMap, fmt, sync::Arc};

use serde::de::{self, Deserializer, IgnoredAny, MapAccess, Visitor};

use super::{
    Answer, Protocol,
    call::{self, Output, ToolCall, ToolRunner},
    error::Failure,
    id::RequestId,
    json::Json,
    listen::Listen,
    reply::{Memory, Outcome, Rendered, Reply, Source, Text},
    request::{Arguments, Call, Request},
    version::Version,
};
use crate::content::{
    model::{
        Action, Identity, List, Listed, Prompt, PromptArgument, PromptInfo, ResourceInfo,
        SKILL_FILE, Skill, Tool,
    },
    source::{ActiveServer, Body, Encoding, ItemError, LoadFailed, SkillError},
    uri::ResourceUri,
};

/// Itens por página de uma lista.
const PAGE_ITEMS: usize = 100;
/// Uma página termina no item que a faz passar deste tamanho, em bytes. Contém a
/// RAM quando os itens são grandes, como skills com centenas de arquivos.
const PAGE_BYTES: usize = 64 * 1024;

impl From<LoadFailed> for Failure {
    fn from(_: LoadFailed) -> Self {
        Self::internal()
    }
}

/// Resposta aberta até dentro de `result`.
pub(super) fn open_message(id: &RequestId) -> Json {
    let mut out = Json::with_capacity(512);
    out.raw(r#"{"jsonrpc":"2.0""#).field("id", id);
    out.key("result").raw("{");
    out
}

/// Identidade do servidor em `_meta` (004 RF-10).
pub(super) fn server_info(out: &mut Json, identity: &Identity) {
    out.key("io.modelcontextprotocol/serverInfo");
    implementation(out, identity, true);
}

fn implementation(out: &mut Json, identity: &Identity, titles: bool) {
    out.raw("{").field("name", &identity.name);
    if titles {
        out.field("title", &identity.title);
    }
    out.field("version", &identity.version).raw("}");
}

/// Uma requisição sendo atendida.
struct Context<'a, A, T> {
    protocol: &'a Protocol,
    id: &'a RequestId,
    version: Version,
    server: &'a A,
    tools: &'a T,
}

impl Protocol {
    /// Atende uma requisição. Descartar a future cancela a chamada.
    ///
    /// Crie `tools` por requisição, com o que o executor precise saber do
    /// cliente; ver [`ToolRunner`].
    pub async fn answer<A: ActiveServer, T: ToolRunner<A>>(
        &self,
        request: Request,
        server: &A,
        tools: &T,
    ) -> Answer<A::Parts> {
        let Request { id, version, call } = request;
        let context = Context {
            protocol: self,
            id: &id,
            version,
            server,
            tools,
        };
        let reply = match call {
            Call::Listen(interest) => {
                return Answer::Listen(Listen::new(&id, interest, server.identity()));
            }
            Call::Initialize => context.introduction(true).await,
            Call::Discover => context.introduction(false).await,
            Call::Ping => Ok(context.finish(context.open(false))),
            Call::ListTools(cursor) => context.list_tools(cursor.as_deref()).await,
            Call::ListPrompts(cursor) => context.list_prompts(cursor.as_deref()).await,
            Call::ListResources(cursor) => context.list_resources(cursor.as_deref()).await,
            Call::ListTemplates => {
                let mut out = context.open(true);
                out.key("resourceTemplates").raw("[]");
                Ok(context.finish(out))
            }
            Call::ListSkills(cursor) => context.list_skills(cursor.as_deref()).await,
            Call::GetSkill { uri } => context.get_skill(&uri).await,
            Call::ReadResource { uri } => context.read_resource(&uri).await,
            Call::GetPrompt { name, arguments } => context.get_prompt(&name, &arguments).await,
            Call::RunTool { name, arguments } => context.call_tool(&name, &arguments).await,
        };
        Answer::Reply(reply.unwrap_or_else(|failure| Reply::failure(&failure, &id)))
    }
}

type Answered<A> = Result<Reply<<A as ActiveServer>::Parts>, Failure>;

impl<A: ActiveServer, T: ToolRunner<A>> Context<'_, A, T> {
    /// Resultado com os campos comuns da versão. `cacheable` diz se a
    /// especificação permite que o cliente o guarde.
    fn open(&self, cacheable: bool) -> Json {
        let mut out = open_message(self.id);
        if self.version.is_stateless() {
            out.field("resultType", "complete").key("_meta").raw("{");
            server_info(&mut out, self.server.identity());
            out.raw("}");
            if cacheable {
                out.field("ttlMs", &self.protocol.ttl_ms);
                out.field("cacheScope", "private");
            }
        }
        out
    }

    fn finish(&self, mut out: Json) -> Reply<A::Parts> {
        out.raw("}}");
        Reply::success(out.into_bytes())
    }

    /// `initialize` e `server/discover` (004 RF-01, RF-06 e RF-14).
    async fn introduction(&self, initialize: bool) -> Answered<A> {
        let instructions = self.server.instructions().await?;
        let mut out = self.open(true);
        if initialize {
            out.field("protocolVersion", self.version.as_str());
            out.key("serverInfo");
            implementation(&mut out, self.server.identity(), self.version.has_titles());
        } else {
            out.key("supportedVersions").raw("[");
            for version in Version::STREAMABLE {
                out.item().value(version.as_str());
            }
            out.raw("]");
        }
        out.key("capabilities").raw(if initialize {
            // Sem `subscribe` nas versões antigas (004 RF-19).
            concat!(
                r#"{"tools":{"listChanged":true},"prompts":{"listChanged":true},"#,
                r#""resources":{"listChanged":true}}"#
            )
        } else {
            concat!(
                r#"{"tools":{"listChanged":true},"prompts":{"listChanged":true},"#,
                r#""resources":{"listChanged":true,"subscribe":true},"#,
                r#""extensions":{"io.modelcontextprotocol/skills":{}}}"#
            )
        });
        let Some(instructions) = instructions else {
            return Ok(self.finish(out));
        };
        out.key("instructions").raw("\"");
        let source = Source::Memory(Memory::text(Text::Shared(instructions)));
        Ok(Reply::with_content(out.into_bytes(), source, "\"}}"))
    }

    async fn list_tools(&self, after: Option<&str>) -> Answered<A> {
        let tools = self.server.tools().await?;
        Ok(self.page("tools", &tools, after, |out, tool: &Tool| {
            out.field("name", tool.name());
            out.optional("description", tool.description());
            out.key("inputSchema").embed(tool.input_schema());
        }))
    }

    async fn list_prompts(&self, after: Option<&str>) -> Answered<A> {
        let prompts = self.server.prompts().await?;
        Ok(
            self.page("prompts", &prompts, after, |out, prompt: &PromptInfo| {
                out.field("name", &prompt.name);
                out.optional("description", prompt.description.as_deref());
                if prompt.arguments.is_empty() {
                    return;
                }
                out.key("arguments").raw("[");
                for argument in &prompt.arguments {
                    out.item().raw("{").field("name", &argument.name);
                    out.optional("description", argument.description.as_deref());
                    out.field("required", &argument.required).raw("}");
                }
                out.raw("]");
            }),
        )
    }

    async fn list_resources(&self, after: Option<&str>) -> Answered<A> {
        let resources = self.server.resources().await?;
        let titles = self.version.has_titles();
        Ok(
            self.page("resources", &resources, after, |out, it: &ResourceInfo| {
                out.field("uri", &it.uri).field("name", &it.name);
                out.optional("title", it.title.as_deref().filter(|_| titles));
                out.optional("description", it.description.as_deref());
                out.optional("mimeType", it.mime_type.as_deref());
            }),
        )
    }

    /// Uma página de uma lista. `write` escreve os campos de um item.
    fn page<I: Listed>(
        &self,
        name: &str,
        list: &List<I>,
        after: Option<&str>,
        write: impl Fn(&mut Json, &I),
    ) -> Reply<A::Parts> {
        let page = list.page(after, PAGE_ITEMS);
        let mut next = page.next;
        let mut out = self.open(true);
        out.key(name).raw("[");
        let limit = out.len() + PAGE_BYTES;
        for (index, item) in page.items.iter().enumerate() {
            out.item().raw("{");
            write(&mut out, item);
            out.raw("}");
            if out.len() >= limit && index + 1 < page.items.len() {
                next = Some(item.key());
                break;
            }
        }
        out.raw("]").optional("nextCursor", next);
        self.finish(out)
    }

    /// 007 RF-11 e RF-13. Só calcula os digests das skills desta página.
    async fn list_skills(&self, after: Option<&str>) -> Answered<A> {
        let skills = self.server.skills().await?;
        let page = skills.page(after, PAGE_ITEMS);
        let mut next = page.next;
        let mut out = self.open(true);
        out.key("skills").raw("[");
        let limit = out.len() + PAGE_BYTES;
        for (index, info) in page.items.iter().enumerate() {
            match self.server.skill(&info.name).await {
                Ok(skill) => {
                    out.item();
                    write_skill(&mut out, &skill)?;
                }
                // Removida depois da listagem, ou mudando sem parar (RF-13).
                Err(SkillError::NotFound | SkillError::Changing) => {}
                Err(SkillError::Failed) => return Err(Failure::internal()),
            }
            if out.len() >= limit && index + 1 < page.items.len() {
                next = Some(info.key());
                break;
            }
        }
        out.raw("]").optional("nextCursor", next);
        Ok(self.finish(out))
    }

    async fn get_skill(&self, uri: &str) -> Answered<A> {
        let found = match ResourceUri::parse(uri) {
            Some(ResourceUri::Skill { name, path }) if *path == *SKILL_FILE => {
                self.server.skill(&name).await
            }
            _ => Err(SkillError::NotFound),
        };
        let skill = match found {
            Ok(skill) => skill,
            Err(SkillError::NotFound) => return Err(Failure::invalid_params("Skill not found")),
            Err(SkillError::Changing | SkillError::Failed) => return Err(Failure::internal()),
        };
        let mut out = self.open(true);
        out.key("skill");
        write_skill(&mut out, &skill)?;
        Ok(self.finish(out))
    }

    /// 007 RF-06 a RF-10. A URI volta como o cliente a escreveu.
    async fn read_resource(&self, uri: &str) -> Answered<A> {
        let found = match ResourceUri::parse(uri) {
            Some(uri) => self.server.read(&uri).await,
            None => Err(ItemError::NotFound),
        };
        let resource = match found {
            Ok(resource) => resource,
            Err(ItemError::NotFound) => {
                return Err(Failure::resource_not_found(self.version, uri));
            }
            Err(ItemError::Failed) => return Err(Failure::internal()),
        };
        let mut out = self.open(true);
        out.key("contents").raw("[{").field("uri", uri);
        out.field("mimeType", &*resource.mime_type);
        let (encoding, source) = match resource.body {
            Body::Text(text) => (
                Encoding::Text,
                Source::Memory(Memory::text(Text::Shared(text))),
            ),
            Body::Blob(bytes) => (Encoding::Blob, Source::Memory(Memory::blob(bytes))),
            Body::Parts { encoding, reader } => (
                encoding,
                Source::Parts {
                    reader,
                    encoding,
                    left: u64::MAX,
                },
            ),
        };
        out.key(match encoding {
            Encoding::Text => "text",
            Encoding::Blob => "blob",
        });
        out.raw("\"");
        Ok(Reply::with_content(out.into_bytes(), source, "\"}]}}"))
    }

    /// 007 RF-02 a RF-05.
    async fn get_prompt(&self, name: &str, arguments: &Arguments) -> Answered<A> {
        let prompt: Arc<Prompt> = match self.server.prompt(name).await {
            Ok(prompt) => prompt,
            Err(ItemError::NotFound) => return Err(Failure::invalid_params("Prompt not found")),
            Err(ItemError::Failed) => return Err(Failure::internal()),
        };
        let values = prompt_values(&prompt.info().arguments, arguments)?;
        let mut out = self.open(false);
        out.optional("description", prompt.info().description.as_deref());
        out.key("messages")
            .raw(r#"[{"role":"user","content":{"type":"text","text":""#);
        let source = Source::Memory(Memory::Prompt(Rendered::new(prompt, values)));
        Ok(Reply::with_content(out.into_bytes(), source, "\"}}]}}"))
    }

    async fn call_tool(&self, name: &str, arguments: &Arguments) -> Answered<A> {
        let tool = match self.server.tool(name).await {
            Ok(tool) => tool,
            Err(ItemError::NotFound) => return Err(Failure::invalid_params("Unknown tool")),
            Err(ItemError::Failed) => return Err(Failure::internal()),
        };
        let arguments = arguments.as_str();
        let output: Output<A::Parts> = match tool.action() {
            Action::ListSkills => call::list_skills(self.server, arguments).await?,
            Action::ReadSkill => call::read_skill(self.server, arguments).await?,
            Action::Command(command) => {
                let call = ToolCall {
                    tool: &tool,
                    command,
                    arguments,
                };
                match self.tools.run(self.server, call).await {
                    Ok(output) => output.into(),
                    Err(call::ToolFailed) => return Err(Failure::internal()),
                }
            }
        };
        let mut out = self.open(false);
        out.field("isError", &output.is_error);
        out.key("content").raw(r#"[{"type":"text","text":""#);
        let mut tail = Vec::new();
        super::json::push_escaped(&mut tail, output.notice.as_deref().unwrap_or_default());
        let tail = String::from_utf8(tail).unwrap_or_default() + "\"}]}}";
        let reply = Reply::with_content(out.into_bytes(), output.source, &tail);
        Ok(if output.is_error {
            reply.with_outcome(Outcome::ToolError)
        } else {
            reply
        })
    }
}

/// Entrada de `skills/list` e `skills/get`. Uma URI impossível deixaria a lista
/// de arquivos incompleta, o que a extensão proíbe.
fn write_skill(out: &mut Json, skill: &Skill) -> Result<(), Failure> {
    let uri = skill.info.uri().ok_or_else(Failure::internal)?;
    out.raw("{").field("uri", &format_args!("{uri}"));
    out.key("frontmatter").embed(&skill.info.frontmatter);
    out.key("resources").raw("[");
    for file in &skill.files {
        let uri = ResourceUri::skill(&skill.info.name, &file.path);
        let uri = uri.ok_or_else(Failure::internal)?;
        out.item().raw("{").field("uri", &format_args!("{uri}"));
        out.field("digest", &format_args!("{}", file.digest));
        out.field("size", &file.size).raw("}");
    }
    out.raw("]}");
    Ok(())
}

/// Valores dos argumentos declarados, na ordem deles. Os demais são ignorados,
/// sem ocupar RAM.
fn prompt_values(
    declared: &[PromptArgument],
    arguments: &Arguments,
) -> Result<Vec<Option<String>>, Failure> {
    struct Values<'d>(&'d [PromptArgument]);

    impl<'de> Visitor<'de> for Values<'_> {
        type Value = Vec<Option<String>>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object with text values")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let indexes: HashMap<&str, usize> = self
                .0
                .iter()
                .enumerate()
                .map(|(index, it)| (&*it.name, index))
                .collect();
            let mut values = vec![None; self.0.len()];
            while let Some(name) = map.next_key::<String>()? {
                let Some(index) = indexes.get(&*name) else {
                    map.next_value::<IgnoredAny>()?;
                    continue;
                };
                if values[*index].replace(map.next_value()?).is_some() {
                    return Err(de::Error::custom(format_args!("repeated argument {name}")));
                }
            }
            Ok(values)
        }
    }

    let values = serde_json::Deserializer::from_str(arguments.as_str())
        .deserialize_map(Values(declared))
        .map_err(|error| Failure::unreadable_params(&error))?;
    for (argument, value) in declared.iter().zip(&values) {
        if argument.required && value.is_none() {
            return Err(Failure::invalid_params(format!(
                "Missing required argument: {}",
                argument.name
            )));
        }
    }
    Ok(values)
}
