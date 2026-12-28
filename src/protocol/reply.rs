//! Resposta a uma requisição, inteira ou em partes.
//!
//! Um conteúdo grande nunca é copiado inteiro: cada parte sai do cache ou do
//! disco, recebe os escapes e vai para o cliente antes da seguinte.

use std::sync::Arc;

use super::{
    error::{Failure, Rejection, Status},
    id::RequestId,
    json::{push_base64, push_escaped},
};
use crate::content::{
    model::{Prompt, Segment},
    source::{Encoding, LoadFailed, PART_MAX, Part, PartReader},
};

/// Como uma requisição terminou, para o log e as métricas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Success,
    /// A tool foi chamada e devolveu erro (`isError`).
    ToolError,
    /// Erro JSON-RPC, com o código.
    Error(i32),
}

/// O que há em volta do texto na resposta de uma tool: quase tudo é o `id`, que tem
/// até 1 KiB e pode crescer seis vezes com os escapes.
const ENVELOPE: usize = 8 * 1024;

/// O maior [`Reply::size`] da resposta de uma tool cujo texto tem até `text`
/// bytes, depois de [`Reply::trim`].
pub fn max_tool_reply(text: usize) -> usize {
    // Um texto pequeno já espera com os escapes, e cada byte pode virar seis.
    // Um grande só os recebe em partes, durante o envio.
    let small = 6 * text.min(PART_MAX);
    small.max(text).saturating_add(ENVELOPE)
}

/// Resposta JSON-RPC. `P` lê os arquivos maiores que o cache.
///
/// Os bytes são JSON sem quebras de linha, prontos para um corpo
/// `application/json` ou para um evento SSE.
#[derive(Debug)]
pub struct Reply<P> {
    status: Status,
    outcome: Outcome,
    /// Primeira parte; vazia depois de entregue.
    head: Vec<u8>,
    rest: Option<Box<Rest<P>>>,
}

#[derive(Debug)]
struct Rest<P> {
    source: Source<P>,
    tail: Vec<u8>,
}

/// De onde vem o conteúdo grande de uma resposta.
#[derive(Debug)]
pub(super) enum Source<P> {
    Memory(Memory),
    Parts {
        reader: P,
        encoding: Encoding,
        /// Bytes que ainda podem sair; o restante do arquivo é ignorado.
        left: u64,
    },
}

/// Conteúdo que já está na RAM, lido a partir de `position`.
#[derive(Debug)]
pub(super) enum Memory {
    Text { text: Text, position: usize },
    Blob { bytes: Arc<[u8]>, position: usize },
    Prompt(Rendered),
}

#[derive(Debug)]
pub(super) enum Text {
    /// Compartilhado com o cache.
    Shared(Arc<str>),
    Owned(String),
}

impl Text {
    fn as_str(&self) -> &str {
        match self {
            Self::Shared(text) => text,
            Self::Owned(text) => text,
        }
    }
}

impl Memory {
    pub fn text(text: Text) -> Self {
        Self::Text { text, position: 0 }
    }

    pub fn blob(bytes: Arc<[u8]>) -> Self {
        Self::Blob { bytes, position: 0 }
    }

    /// Bytes que ficam na RAM até o fim do envio. Um prompt só cita o que a
    /// requisição trouxe.
    fn size(&self) -> usize {
        match self {
            Self::Text { text, .. } => text.as_str().len(),
            Self::Blob { bytes, .. } => bytes.len(),
            Self::Prompt(_) => 0,
        }
    }

    /// O conteúdo só recebe os escapes durante o envio? Antes, a primeira parte
    /// ocuparia RAM duas vezes.
    fn is_large(&self) -> bool {
        self.size() > PART_MAX
    }

    /// Escreve até [`PART_MAX`] bytes do conteúdo. `false` quando acabou.
    fn fill(&mut self, out: &mut Vec<u8>) -> bool {
        match self {
            Self::Text { text, position } => {
                let part = prefix(&text.as_str()[*position..], PART_MAX);
                push_escaped(out, part);
                *position += part.len();
                *position < text.as_str().len()
            }
            Self::Blob { bytes, position } => {
                let rest = &bytes[*position..];
                let part = &rest[..rest.len().min(PART_MAX / 3 * 3)];
                push_base64(out, part);
                *position += part.len();
                *position < bytes.len()
            }
            Self::Prompt(rendered) => rendered.fill(out),
        }
    }
}

/// Maior começo de `text` com até `limit` bytes, sem dividir um caractere.
fn prefix(text: &str, limit: usize) -> &str {
    &text[..text.floor_char_boundary(limit)]
}

/// Prompt com os valores no lugar, montado enquanto é enviado: um argumento
/// grande citado muitas vezes não ocupa RAM por citação.
#[derive(Debug)]
pub(super) struct Rendered {
    prompt: Arc<Prompt>,
    /// Um por argumento declarado, na mesma ordem. Ausente equivale a vazio.
    values: Vec<Option<String>>,
    /// Trecho atual, de [`Prompt::segment`], e quanto dele já saiu.
    current: usize,
    position: usize,
}

impl Rendered {
    pub fn new(prompt: Arc<Prompt>, values: Vec<Option<String>>) -> Self {
        Self {
            prompt,
            values,
            current: 0,
            position: 0,
        }
    }

    fn fill(&mut self, out: &mut Vec<u8>) -> bool {
        let mut left = PART_MAX;
        while let Some(segment) = self.prompt.segment(self.current) {
            let text = match segment {
                Segment::Text(text) => text,
                Segment::Argument(index) => self.values[index].as_deref().unwrap_or_default(),
            };
            let part = prefix(&text[self.position..], left);
            push_escaped(out, part);
            left -= part.len();
            self.position += part.len();
            if self.position < text.len() {
                return true;
            }
            self.current += 1;
            self.position = 0;
        }
        false
    }
}

impl<P> Reply<P> {
    pub(super) fn success(message: Vec<u8>) -> Self {
        Self {
            status: Status::Answered,
            outcome: Outcome::Success,
            head: message,
            rest: None,
        }
    }

    /// Resposta com um conteúdo entre `head` e `tail`. Se ele for pequeno e já
    /// estiver na RAM, sai tudo junto.
    pub(super) fn with_content(mut head: Vec<u8>, source: Source<P>, tail: &str) -> Self {
        let source = match source {
            Source::Memory(mut memory) if !memory.is_large() => {
                if !memory.fill(&mut head) {
                    head.extend_from_slice(tail.as_bytes());
                    return Self::success(head);
                }
                Source::Memory(memory)
            }
            large => large,
        };
        Self {
            rest: Some(Box::new(Rest {
                source,
                tail: tail.into(),
            })),
            ..Self::success(head)
        }
    }

    pub(super) fn with_outcome(self, outcome: Outcome) -> Self {
        Self { outcome, ..self }
    }

    pub(super) fn failure(failure: &Failure, id: &RequestId) -> Self {
        Self {
            status: failure.status,
            outcome: Outcome::Error(failure.code),
            head: failure.to_message(Some(id)),
            rest: None,
        }
    }

    pub fn status(&self) -> Status {
        self.status
    }

    pub fn outcome(&self) -> Outcome {
        self.outcome
    }

    /// Bytes que a resposta ocupa enquanto espera o envio. O conteúdo
    /// compartilhado com o cache também conta: ele pode já ter saído de lá.
    pub fn size(&self) -> usize {
        let rest = self.rest.as_ref().map_or(0, |rest| {
            let content = match &rest.source {
                Source::Memory(memory) => memory.size(),
                Source::Parts { .. } => 0,
            };
            content + rest.tail.capacity()
        });
        self.head.capacity() + rest
    }

    /// Devolve a folga dos textos, para uma resposta que pode esperar o cliente.
    pub fn trim(&mut self) {
        self.head.shrink_to_fit();
        if let Some(rest) = &mut self.rest
            && let Source::Memory(Memory::Text {
                text: Text::Owned(text),
                ..
            }) = &mut rest.source
        {
            text.shrink_to_fit();
        }
    }

    /// A resposta inteira, se ela não vier em partes. Permite informar o
    /// tamanho ao cliente.
    pub fn whole(self) -> Result<Vec<u8>, Self> {
        match self.rest {
            None => Ok(self.head),
            Some(_) => Err(self),
        }
    }
}

impl<P: PartReader> Reply<P> {
    /// Próxima parte; `None` no fim. Cada uma traz até [`PART_MAX`] bytes do
    /// conteúdo, antes dos escapes ou do Base64.
    ///
    /// O erro é uma falha de leitura no meio do conteúdo. Interrompa a conexão,
    /// sem completar a resposta, e não chame de novo.
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>, LoadFailed> {
        let mut out = std::mem::take(&mut self.head);
        let Some(rest) = &mut self.rest else {
            return Ok((!out.is_empty()).then_some(out));
        };
        // Na RAM, a primeira parte vai junto; do disco, ela ainda pode falhar.
        let is_ready = matches!(&rest.source, Source::Memory(memory) if memory.is_large());
        if !out.is_empty() && !is_ready {
            return Ok(Some(out));
        }
        if !rest.source.fill(&mut out).await? {
            out.append(&mut rest.tail);
            self.rest = None;
        }
        Ok(Some(out))
    }
}

impl<P: PartReader> Source<P> {
    /// Escreve a parte seguinte. `false` quando acabou.
    async fn fill(&mut self, out: &mut Vec<u8>) -> Result<bool, LoadFailed> {
        let (reader, encoding, left) = match self {
            Self::Memory(memory) => return Ok(memory.fill(out)),
            Self::Parts {
                reader,
                encoding,
                left,
            } => (reader, *encoding, left),
        };
        let limit = usize::try_from(*left).unwrap_or(usize::MAX);
        let (size, sent) = match (reader.next().await?, encoding) {
            (None, _) => return Ok(false),
            (Some(Part::Text(text)), Encoding::Text) => {
                let part = prefix(text, limit);
                push_escaped(out, part);
                (text.len(), part.len())
            }
            (Some(Part::Blob(bytes)), Encoding::Blob) => {
                let part = &bytes[..bytes.len().min(limit)];
                push_base64(out, part);
                (bytes.len(), part.len())
            }
            // O campo já aberto não serve para o outro formato.
            _ => return Err(LoadFailed),
        };
        *left -= sent as u64;
        Ok(sent == size)
    }
}

impl<P> From<Rejection> for Reply<P> {
    fn from(rejection: Rejection) -> Self {
        Self {
            status: rejection.status(),
            outcome: Outcome::Error(rejection.code()),
            head: rejection.to_message(),
            rest: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::model::{PromptArgument, PromptInfo, Template};

    fn drain(mut memory: Memory) -> (String, usize) {
        let mut text = Vec::new();
        let mut parts = 1;
        while memory.fill(&mut text) {
            parts += 1;
        }
        (String::from_utf8(text).unwrap(), parts)
    }

    fn prompt(names: &[&str], body: &str) -> Arc<Prompt> {
        let arguments = names.iter().map(|name| PromptArgument {
            name: (*name).into(),
            description: None,
            required: false,
        });
        let info = PromptInfo {
            name: "p".into(),
            description: None,
            arguments: arguments.collect(),
        };
        Arc::new(Prompt::new(Arc::new(info), Template::new(body)).unwrap())
    }

    #[test]
    fn a_rendered_prompt_equals_the_model() {
        let body = "{{a}}é {{b}}{{a}} {{ a }} {{c}}!";
        let prompt = prompt(&["a", "b", "c"], body);
        let values = vec![Some("{{b}}\"".to_owned()), None, Some("ç\n".to_owned())];
        let expected = prompt.render(|name| match name {
            "a" => Some("{{b}}\""),
            "c" => Some("ç\n"),
            _ => None,
        });
        let (text, parts) = drain(Memory::Prompt(Rendered::new(Arc::clone(&prompt), values)));
        let text: String = serde_json::from_str(&format!("\"{text}\"")).unwrap();
        assert_eq!(Ok(text), expected);
        assert_eq!(parts, 1);
    }

    #[test]
    fn a_repeated_argument_is_sent_in_parts() {
        let value = "é".repeat(PART_MAX);
        let prompt = prompt(&["a"], &"{{a}}-".repeat(20));
        let rendered = Rendered::new(prompt, vec![Some(value.clone())]);
        let (text, parts) = drain(Memory::Prompt(rendered));
        assert_eq!(text, format!("{value}-").repeat(20));
        assert!(parts >= 40, "{parts}");
    }

    #[test]
    fn empty_content_needs_no_second_part() {
        for memory in [
            Memory::text(Text::Shared("".into())),
            Memory::blob(Arc::from([].as_slice())),
            Memory::Prompt(Rendered::new(prompt(&[], ""), Vec::new())),
        ] {
            assert_eq!(drain(memory), (String::new(), 1));
        }
    }
}
