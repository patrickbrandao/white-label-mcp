//! `tools/call`: o ponto de extensão que o módulo `tools` implementa e as tools
//! automáticas de skills, que não criam processos (007 RF-16 a RF-19).

use std::{borrow::Cow, sync::Arc};

use serde::Deserialize;

use super::{
    error::brief,
    message::object,
    reply::{Memory, Source, Text},
};
use crate::content::{
    model::{Command, SKILL_FILE, Tool},
    source::{ActiveServer, Body, Encoding, ItemError, LoadFailed},
    uri::ResourceUri,
};

/// Quem executa os processos das tools.
///
/// `transport` cria um valor por requisição, com o que o protocolo não conhece,
/// como o IP do cliente (006 RF-17). A implementação escolhe o servidor que
/// aceita: `impl<A: ToolHost> ToolRunner<A> for ...` dá acesso à pasta, que não
/// aparece aqui.
///
/// # Cancelamento
/// Uma chamada é cancelada pelo descarte da future, a qualquer momento. Quem
/// implementa precisa, nesse caso, encerrar o grupo de processos e liberar a
/// vaga ou o lugar na fila.
pub trait ToolRunner<A: ActiveServer>: Send + Sync + 'static {
    /// Confere os argumentos, espera a vez e executa o comando.
    ///
    /// Tudo o que o agente pode corrigir ou precisa saber volta como
    /// [`ToolOutput::error`]: argumento inválido, código de saída diferente de
    /// 0, tempo esgotado e fila cheia. [`ToolFailed`] é só para falhas do
    /// servidor, já registradas no log, e vira erro interno (`-32603`).
    fn run(
        &self,
        server: &A,
        call: ToolCall<'_>,
    ) -> impl Future<Output = Result<ToolOutput, ToolFailed>> + Send;
}

/// Chamada de uma tool do usuário.
#[derive(Clone, Copy, Debug)]
pub struct ToolCall<'a> {
    /// Contado, para que a conferência de um corpo grande possa ir para outra
    /// thread.
    pub tool: &'a Arc<Tool>,
    pub command: &'a Command,
    /// Objeto JSON enviado pelo cliente; `{}` se ele não enviou nada. A sintaxe
    /// já foi conferida; nomes, tipos e aninhamento, não. Interprete campo a
    /// campo, conforme `command.params`: em árvore, um corpo de 1 MiB ocuparia
    /// dezenas de vezes mais.
    pub arguments: &'a str,
}

/// Resultado de uma tool. O texto já vem dentro do limite de saída.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutput {
    pub text: String,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn success(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
        }
    }
}

/// Falha do servidor ao executar uma tool, já registrada no log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolFailed;

/// Recusa toda tool que exija um processo. Para testes e enquanto o módulo
/// `tools` não existe.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoProcesses;

impl<A: ActiveServer> ToolRunner<A> for NoProcesses {
    async fn run(&self, _: &A, _: ToolCall<'_>) -> Result<ToolOutput, ToolFailed> {
        Ok(ToolOutput::error("This server cannot run commands."))
    }
}

// --- Tools automáticas -------------------------------------------------------

/// Texto que uma tool devolve, talvez em partes.
pub(super) struct Output<P> {
    pub source: Source<P>,
    /// Aviso de corte, depois do texto.
    pub notice: Option<String>,
    pub is_error: bool,
}

impl<P> From<ToolOutput> for Output<P> {
    fn from(output: ToolOutput) -> Self {
        Self {
            source: Source::Memory(Memory::text(Text::Owned(output.text))),
            notice: None,
            is_error: output.is_error,
        }
    }
}

fn error<P>(text: impl Into<String>) -> Output<P> {
    ToolOutput::error(text).into()
}

fn invalid_arguments<P>(reason: Option<&serde_json::Error>) -> Output<P> {
    error(match reason {
        Some(reason) => format!("Invalid arguments: {}", brief(reason)),
        None => "Invalid arguments".to_owned(),
    })
}

fn truncated(limit: u64) -> String {
    format!("\n[output truncated at {limit} bytes]")
}

/// Nome e descrição de cada skill, uma por linha.
pub(super) async fn list_skills<A: ActiveServer>(
    server: &A,
    arguments: &str,
) -> Result<Output<A::Parts>, LoadFailed> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Empty {}

    if let Err(reason) = object::<Empty>(arguments) {
        return Ok(invalid_arguments(reason.as_ref()));
    }
    let skills = server.skills().await?;
    let limit = server.limits().tool_max_output;
    let mut text = String::new();
    let mut notice = None;
    for skill in skills.items() {
        let size = text.len() + skill.name.len() + skill.description.len() + "- : \n".len();
        if size as u64 > limit {
            notice = Some(truncated(limit));
            break;
        }
        for piece in ["- ", &skill.name, ": ", &skill.description, "\n"] {
            text.push_str(piece);
        }
    }
    Ok(Output {
        notice,
        ..ToolOutput::success(text).into()
    })
}

/// Um arquivo de texto de uma skill.
pub(super) async fn read_skill<A: ActiveServer>(
    server: &A,
    arguments: &str,
) -> Result<Output<A::Parts>, LoadFailed> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Arguments<'a> {
        #[serde(borrow)]
        name: Cow<'a, str>,
        #[serde(borrow, default)]
        file: Option<Cow<'a, str>>,
    }

    let arguments = match object::<Arguments<'_>>(arguments) {
        Ok(arguments) => arguments,
        Err(reason) => return Ok(invalid_arguments(reason.as_ref())),
    };
    let file = arguments.file.as_deref().unwrap_or(SKILL_FILE);
    let found = match ResourceUri::skill(&arguments.name, file) {
        Some(uri) => server.read(&uri).await,
        None => Err(ItemError::NotFound),
    };
    let resource = match found {
        Ok(resource) => resource,
        Err(ItemError::NotFound) => return Ok(error("Skill or file not found.")),
        Err(ItemError::Failed) => return Err(LoadFailed),
    };
    let limit = server.limits().tool_max_output;
    let source = match resource.body {
        Body::Text(text) if text.len() as u64 <= limit => {
            Source::Memory(Memory::text(Text::Shared(text)))
        }
        Body::Text(text) => {
            let end = usize::try_from(limit).unwrap_or(usize::MAX);
            let end = text.floor_char_boundary(end);
            Source::Memory(Memory::text(Text::Owned(text[..end].to_owned())))
        }
        Body::Parts {
            encoding: Encoding::Text,
            reader,
        } => Source::Parts {
            reader,
            encoding: Encoding::Text,
            left: limit,
        },
        Body::Blob(_)
        | Body::Parts {
            encoding: Encoding::Blob,
            ..
        } => {
            return Ok(error(format!(
                "This is a binary file ({}, {} bytes) and cannot be shown as text.",
                resource.mime_type, resource.size
            )));
        }
    };
    Ok(Output {
        source,
        notice: (resource.size > limit).then(|| truncated(limit)),
        is_error: false,
    })
}
