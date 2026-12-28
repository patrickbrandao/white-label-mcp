//! RAM ocupada pelo conteúdo, para o teto do cache.
//!
//! É uma estimativa por cima: soma cada bloco como o alocador o arredonda e
//! conta mais de uma vez o que dois itens compartilham.

use std::sync::Arc;

use serde_json::Value;

use super::{
    model::{
        Action, Environment, List, Param, PromptInfo, ResourceInfo, SkillFile, SkillInfo, Tool,
    },
    prompts::{self, Body, Instructions, Prompts},
    resources::{File, FileBody, Meta, Resources},
    server::{Loaded, Secrets, Server},
    skills::{self, Digests, Skills},
    tools::{self, Tools},
    uri::ResourceUri,
};

/// RAM que um valor ocupa fora dele mesmo, em bytes.
pub trait Footprint {
    fn heap(&self) -> usize;
}

/// Bloco do alocador para `size` bytes: o controle e o arredondamento, que
/// chega a um quarto do tamanho.
pub const fn block(size: usize) -> usize {
    if size == 0 {
        0
    } else {
        (size + size / 8 + 16).next_multiple_of(16)
    }
}

/// `Arc` de um valor: o bloco, com os dois contadores, e o que ele aponta.
pub fn shared<T: Footprint>(value: &T) -> usize {
    block(16 + size_of::<T>()) + value.heap()
}

fn text(text: &str) -> usize {
    block(text.len())
}

fn optional(value: Option<&str>) -> usize {
    value.map_or(0, text)
}

/// Lista de valores em um bloco só, com o que cada um aponta.
fn items<T>(items: &[T], heap: impl Fn(&T) -> usize) -> usize {
    block(size_of_val(items)) + items.iter().map(heap).sum::<usize>()
}

/// Só os ponteiros de uma lista cujos itens são contados à parte.
fn pointers<T>(list: &List<T>) -> usize
where
    T: super::model::Listed,
{
    block(16 + size_of::<List<T>>()) + block(size_of_val(list.items()))
}

fn list<T: Footprint + super::model::Listed>(list: &List<T>) -> usize {
    pointers(list) + list.items().iter().map(|it| shared(&**it)).sum::<usize>()
}

impl Footprint for ResourceUri {
    fn heap(&self) -> usize {
        let text = |text: &str| block(16 + text.len());
        match self {
            Self::Resource { path } => text(path),
            Self::Skill { name, path } => text(name) + text(path),
        }
    }
}

impl Footprint for Loaded {
    fn heap(&self) -> usize {
        let path = self.token_file.as_deref();
        block(path.map_or(0, |it| it.as_os_str().len()))
            + self.server.as_ref().map_or(0, |it| shared(&**it))
    }
}

impl Footprint for Server {
    fn heap(&self) -> usize {
        text(&self.identity.name)
            + text(&self.identity.title)
            + text(&self.identity.version)
            + self.token.as_ref().map_or(0, |it| text(it.expose()))
    }
}

impl Footprint for Secrets {
    fn heap(&self) -> usize {
        block(16) + items(&self.variables, |it| text(it))
    }
}

impl Footprint for Instructions {
    fn heap(&self) -> usize {
        self.text.as_ref().map_or(0, |it| block(16 + it.len()))
    }
}

impl Footprint for Prompts {
    fn heap(&self) -> usize {
        list(&self.list) + items(&self.pieces, prompts::Piece::heap)
    }
}

impl Footprint for PromptInfo {
    fn heap(&self) -> usize {
        text(&self.name)
            + optional(self.description.as_deref())
            + items(&self.arguments, |it| {
                text(&it.name) + optional(it.description.as_deref())
            })
    }
}

impl Footprint for Body {
    fn heap(&self) -> usize {
        block(16 + size_of_val(&*self.prompt))
            + shared(&**self.prompt.info())
            + text(self.prompt.body().as_str())
            + items(self.prompt.citations(), |_| 0)
    }
}

impl Footprint for Tools {
    fn heap(&self) -> usize {
        // As duas automáticas não são compartilhadas com outra lista.
        let automatic = |tool: &&Arc<Tool>| !matches!(tool.action(), Action::Command(_));
        let automatic = self.with_skills.items().iter().filter(automatic);
        pointers(&self.list)
            + pointers(&self.with_skills)
            + automatic.map(|it| shared(&**it)).sum::<usize>()
            + items(&self.pieces, tools::Piece::heap)
    }
}

impl Footprint for Tool {
    fn heap(&self) -> usize {
        text(self.name())
            + optional(self.description())
            + text(self.input_schema().get())
            + match self.action() {
                Action::Command(command) => {
                    text(&command.program)
                        + items(&command.arguments, |it| text(it.as_str()))
                        + items(&command.params, Footprint::heap)
                        + match &command.environment {
                            Environment::Only(names) => items(names, |it| text(it)),
                            Environment::None | Environment::All => 0,
                        }
                }
                Action::ListSkills | Action::ReadSkill => 0,
            }
    }
}

impl Footprint for Param {
    fn heap(&self) -> usize {
        text(&self.name)
            + optional(self.description.as_deref())
            + self.default.as_ref().map_or(0, json)
            + self.pattern.as_ref().map_or(0, |it| block(it.size()))
    }
}

fn json(value: &Value) -> usize {
    match value {
        Value::String(it) => text(it),
        Value::Array(it) => items(it, json),
        Value::Object(it) => it
            .iter()
            .map(|(name, value)| block(size_of::<Value>() * 2) + text(name) + json(value))
            .sum(),
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
    }
}

impl Footprint for Meta {
    fn heap(&self) -> usize {
        let entries = self.entries.iter().map(|(path, it)| {
            block(size_of_val(it) + size_of_val(path))
                + text(path)
                + optional(it.title.as_deref())
                + optional(it.description.as_deref())
                + optional(it.mime_type.as_deref())
        });
        optional(self.file.as_deref()) + entries.sum::<usize>()
    }
}

impl Footprint for Resources {
    fn heap(&self) -> usize {
        list(&self.list) + items(&self.held, |it| shared(&**it))
    }
}

impl Footprint for ResourceInfo {
    fn heap(&self) -> usize {
        text(&self.uri)
            + text(&self.name)
            + optional(self.title.as_deref())
            + optional(self.description.as_deref())
            + optional(self.mime_type.as_deref())
    }
}

impl Footprint for Skills {
    fn heap(&self) -> usize {
        list(&self.list) + items(&self.pieces, |it: &skills::Piece| text(&it.name))
    }
}

impl Footprint for SkillInfo {
    fn heap(&self) -> usize {
        text(&self.name) + text(&self.description) + text(self.frontmatter.get())
    }
}

impl Footprint for Digests {
    fn heap(&self) -> usize {
        block(16 + size_of_val(&*self.skill))
            + shared(&*self.skill.info)
            + items(&self.skill.files, |it: &SkillFile| text(&it.path))
            + items(&self.stamps, |_| 0)
    }
}

impl Footprint for File {
    fn heap(&self) -> usize {
        match &self.body {
            FileBody::Text(it) => block(16 + it.len()),
            FileBody::Blob(it) => block(16 + it.len()),
            FileBody::Large(_) => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::{resources, server, site::testing::TestFolder, uri::ResourceUri};

    /// O tamanho nunca é menor que o texto guardado, e cada item conta.
    #[test]
    fn every_kind_of_content_is_counted() {
        let long = "x".repeat(10_000);
        let folder = TestFolder::new(&[
            ("server.yaml", &format!("name: {long}")),
            ("INSTRUCTIONS.md", &long),
            (
                "prompts/a.md",
                &format!("---\ndescription: {long}\n---\n{long}"),
            ),
            (
                "tools/a.yaml",
                &format!(
                    "description: {long}\ncommand: [x, {long}]\nparams: {{p: {{type: string, default: {long}, pattern: x}}}}"
                ),
            ),
            (
                "resources.yaml",
                &format!("resources: {{a: {{title: {long}}}}}"),
            ),
            ("resources/a", &long),
            (
                "skills/a/SKILL.md",
                &format!("---\nname: a\ndescription: x\nmore: {long}\n---\n"),
            ),
        ]);
        let open = folder.open();
        let skills = skills::load(&open, None, |_, _| None).unwrap();
        let meta = resources::load_meta(&open, None).unwrap();
        let uri = ResourceUri::resource("a").unwrap();
        let resources::Progress::Done(Some(file)) = resources::FileLoad::new(Arc::new(uri))
            .step(&open, None)
            .unwrap()
        else {
            panic!("the file must be ready");
        };
        let skills::DigestsResult::Ready(digests) =
            skills::load_digests(&open, "a", &skills, None, |_, _| None).unwrap()
        else {
            panic!("the skill must be ready");
        };
        for (size, texts) in [
            // Nome e título.
            (server::load(&open, None).unwrap().heap(), 2),
            (prompts::load_instructions(&open, None).unwrap().heap(), 1),
            (prompts::load(&open, None, |_| None).unwrap().heap(), 1),
            (
                prompts::load_body(&open, "a", None)
                    .unwrap()
                    .unwrap()
                    .heap(),
                2,
            ),
            // Descrição, argumento, valor padrão e o esquema, com o padrão.
            (tools::load(&open, None).unwrap().heap(), 4),
            (meta.heap(), 1),
            (
                resources::load(&open, None, &skills, &meta, |_| false)
                    .unwrap()
                    .heap(),
                1,
            ),
            (file.heap(), 1),
            (skills.heap(), 1),
            (digests.heap(), 1),
        ] {
            let minimum = texts * long.len();
            assert!(
                (minimum..minimum * 5 / 4 + 5000).contains(&size),
                "{size} {texts}"
            );
        }
        assert!(folder.log().iter().all(|it| it.starts_with("access_open")));
    }
}
