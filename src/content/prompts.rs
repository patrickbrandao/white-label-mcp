//! Instruções e prompts, em Markdown.

use std::{collections::HashMap, sync::Arc};

use super::{
    disk::{DiskError, Names, Stamp, existing},
    footprint::block,
    markdown,
    model::{List, Prompt, PromptArgument, PromptInfo, Template, is_item_name},
    node::{Fields, Format, Node},
    site::{Folder, Item, items_signature},
};

const INSTRUCTIONS: &str = "INSTRUCTIONS.md";
const FOLDER: &str = "prompts";
const SUFFIX: &str = ".md";

/// Texto de `INSTRUCTIONS.md`.
#[derive(Debug)]
pub struct Instructions {
    pub text: Option<Arc<str>>,
    signature: u64,
}

pub fn load_instructions(
    folder: &Folder,
    previous: Option<&Instructions>,
) -> Result<Instructions, DiskError> {
    folder.rescan(|| read_instructions(folder, previous))
}

fn read_instructions(
    folder: &Folder,
    previous: Option<&Instructions>,
) -> Result<Instructions, DiskError> {
    let none = || Instructions {
        text: None,
        signature: items_signature(&None),
    };
    let Some(item) = instructions_item(folder)? else {
        return Ok(none());
    };
    let Some(read) = existing(folder.read_text(&item))? else {
        return Ok(none());
    };
    let text = match read {
        Ok((text, _)) => {
            folder.journal().valid(&item.file);
            Some(text.into())
        }
        Err((stamp, reason)) => {
            folder.journal().invalid(&item.file, stamp, &reason);
            previous.and_then(|it| it.text.clone())
        }
    };
    let signature = items_signature([&item]);
    Ok(Instructions { text, signature })
}

impl Instructions {
    pub fn version(&self) -> InstructionsVersion {
        InstructionsVersion(self.signature)
    }
}

/// O que basta para conferir o arquivo, sem manter o texto na RAM.
#[derive(Debug)]
pub struct InstructionsVersion(u64);

impl InstructionsVersion {
    pub fn is_current(&self, folder: &Folder) -> Result<bool, DiskError> {
        Ok(items_signature(&instructions_item(folder)?) == self.0)
    }
}

fn instructions_item(folder: &Folder) -> Result<Option<Item>, DiskError> {
    folder.item(INSTRUCTIONS, Format::Yaml)
}

/// Lista de prompts, sem os corpos, com o que evita reler o que não mudou.
#[derive(Debug)]
pub struct Prompts {
    pub list: Arc<List<PromptInfo>>,
    pub(super) pieces: Box<[Piece]>,
    signature: u64,
}

#[derive(Debug)]
pub(super) struct Piece {
    name: Box<str>,
    stamp: Option<Stamp>,
    info: Option<Arc<PromptInfo>>,
    /// `info` é de uma versão anterior, porque o arquivo do disco está quebrado.
    is_held: bool,
}

impl Piece {
    /// RAM fora da peça, sem a do prompt, que está na lista.
    pub fn heap(&self) -> usize {
        block(self.name.len())
    }
}

fn scan(folder: &Folder) -> Result<Vec<(String, Item)>, DiskError> {
    let mut items = Vec::new();
    for file in folder.file_names(FOLDER)? {
        let Some(name) = file.strip_suffix(SUFFIX) else {
            continue;
        };
        if let Some(item) = folder.item(&format!("{FOLDER}/{file}"), Format::Yaml)? {
            items.push((name.to_owned(), item));
        } else {
            folder.lose();
        }
    }
    Ok(items)
}

/// Resumo dos arquivos de prompts como estão no disco.
pub fn signature(folder: &Folder) -> Result<u64, DiskError> {
    let items = scan(folder)?;
    Ok(items_signature(items.iter().map(|(_, item)| item)))
}

/// Lê o que mudou desde `previous`. O corpo é validado e descartado.
///
/// `served` devolve o prompt em cache, com o corpo. Se o arquivo quebrou, é a
/// versão que um pedido recebe, e ele continua na lista (005 RF-16). Sem ela, o
/// prompt sai, porque não poderia ser entregue (005 RF-15).
pub fn load(
    folder: &Folder,
    previous: Option<&Prompts>,
    served: impl Fn(&str) -> Option<Arc<PromptInfo>>,
) -> Result<Prompts, DiskError> {
    folder.rescan(|| load_once(folder, previous, &served))
}

fn load_once(
    folder: &Folder,
    previous: Option<&Prompts>,
    served: impl Fn(&str) -> Option<Arc<PromptInfo>>,
) -> Result<Prompts, DiskError> {
    let items = scan(folder)?;
    let known: HashMap<&str, &Piece> = previous
        .iter()
        .flat_map(|it| &it.pieces)
        .map(|piece| (&*piece.name, piece))
        .collect();
    let mut pieces = Vec::with_capacity(items.len());
    let mut seen = Vec::with_capacity(items.len());
    for (name, item) in &items {
        let old = known.get(name.as_str()).copied();
        let old = old.filter(|it| it.stamp.is_some() && it.stamp == item.version());
        let (stamp, valid) = match old {
            Some(old) => (old.stamp, old.info.clone().filter(|_| !old.is_held)),
            None => match existing(read(folder, name, item))? {
                Some(Ok((prompt, stamp))) => (Some(stamp), Some(Arc::clone(prompt.info()))),
                Some(Err(stamp)) => (stamp, None),
                None => continue,
            },
        };
        seen.push(item);
        let is_held = valid.is_none();
        pieces.push(Piece {
            name: name.as_str().into(),
            stamp,
            info: valid.or_else(|| served(name)),
            is_held,
        });
    }
    let infos = pieces.iter().filter_map(|piece| piece.info.clone());
    Ok(Prompts {
        list: Arc::new(List::new(infos.collect())),
        signature: items_signature(seen),
        pieces: pieces.into(),
    })
}

impl Prompts {
    pub fn signature(&self) -> u64 {
        self.signature
    }

    /// Prompts no ar com uma versão que só existe em cache.
    pub fn held(&self) -> impl Iterator<Item = &str> {
        let pieces = self.pieces.iter();
        let held = pieces.filter(|piece| piece.is_held && piece.info.is_some());
        held.map(|piece| &*piece.name)
    }
}

/// Prompt com o corpo.
#[derive(Clone, Debug)]
pub struct Body {
    pub prompt: Arc<Prompt>,
    signature: u64,
}

/// Lê um prompt. `None` se ele não existir ou for inválido, sem versão anterior.
pub fn load_body(
    folder: &Folder,
    name: &str,
    previous: Option<&Body>,
) -> Result<Option<Body>, DiskError> {
    folder.rescan(|| {
        let Some(item) = body_item(folder, name, None)? else {
            return Ok(None);
        };
        let prompt = match existing(read(folder, name, &item))? {
            Some(Ok((prompt, _))) => Some(Arc::new(prompt)),
            Some(Err(_)) => previous.map(|it| Arc::clone(&it.prompt)),
            None => None,
        };
        Ok(prompt.map(|prompt| Body {
            prompt,
            signature: items_signature([&item]),
        }))
    })
}

impl Body {
    pub fn version(&self) -> BodyVersion {
        BodyVersion {
            info: Arc::clone(self.prompt.info()),
            signature: self.signature,
        }
    }
}

/// O que basta para conferir o arquivo, sem manter o corpo na RAM.
#[derive(Debug)]
pub struct BodyVersion {
    info: Arc<PromptInfo>,
    signature: u64,
}

impl BodyVersion {
    pub fn is_current(&self, folder: &Folder) -> Result<bool, DiskError> {
        self.is_current_in(folder, None)
    }

    /// [`Self::is_current`] em uma checagem de muitos itens.
    pub fn is_current_in(
        &self,
        folder: &Folder,
        known: Option<&mut Names>,
    ) -> Result<bool, DiskError> {
        let item = body_item(folder, &self.info.name, known)?;
        Ok(items_signature(&item) == self.signature)
    }
}

/// Nome do arquivo de um prompt.
pub fn file_name(name: &str) -> String {
    format!("{name}{SUFFIX}")
}

fn body_item(
    folder: &Folder,
    name: &str,
    known: Option<&mut Names>,
) -> Result<Option<Item>, DiskError> {
    if !is_item_name(name) {
        return Ok(None);
    }
    folder.item_exact(FOLDER, &file_name(name), Format::Yaml, known)
}

/// Lê e valida um arquivo. O erro interno, já no log, traz a versão dele.
fn read(
    folder: &Folder,
    name: &str,
    item: &Item,
) -> Result<Result<(Prompt, Stamp), Option<Stamp>>, DiskError> {
    let read = folder.read_text(item)?;
    let prompt = read.and_then(|(text, stamp)| match parse(name, &text) {
        Ok(prompt) => Ok((prompt, stamp)),
        Err(reason) => Err((Some(stamp), reason)),
    });
    if prompt.is_ok() {
        folder.journal().valid(&item.file);
    }
    Ok(prompt.map_err(|(stamp, reason)| {
        folder.journal().invalid(&item.file, stamp, &reason);
        stamp
    }))
}

fn parse(name: &str, text: &str) -> Result<Prompt, String> {
    let (header, body) = markdown::split(text)?;
    let mut info = PromptInfo {
        name: name.into(),
        description: None,
        arguments: Box::default(),
    };
    if let Some(header) = header.filter(|it| *it != Node::Null) {
        let mut fields = Fields::new(header, "header")?;
        info.description = fields.text("description")?.map(Into::into);
        info.arguments = match fields.take("arguments") {
            None => Box::default(),
            Some(Node::List(items)) => items
                .into_iter()
                .enumerate()
                .map(|(index, node)| argument(node, index))
                .collect::<Result<_, _>>()?,
            Some(_) => return Err(fields.error("arguments must be a list")),
        };
        fields.finish()?;
    }
    // As quebras de linha das pontas são do formato do arquivo, não do texto.
    let body = body.trim_matches(['\r', '\n']);
    Prompt::new(Arc::new(info), Template::new(body))
}

fn argument(node: Node, index: usize) -> Result<PromptArgument, String> {
    let mut fields = Fields::new(node, format!("arguments[{index}]"))?;
    let name = fields.text("name")?;
    let argument = PromptArgument {
        name: name.ok_or_else(|| fields.error("name is required"))?.into(),
        description: fields.text("description")?.map(Into::into),
        required: fields.boolean("required")?.unwrap_or_default(),
    };
    fields.finish()?;
    Ok(argument)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::site::testing::TestFolder;

    const REVIEW: &str = "---\ndescription: Revisa um texto\narguments:\n  - name: texto\n    \
                          description: Texto a revisar\n    required: true\n---\n\
                          Revise o texto a seguir: {{texto}}\n";

    fn names(prompts: &Prompts) -> Vec<&str> {
        prompts.list.items().iter().map(|it| &*it.name).collect()
    }

    fn body(folder: &TestFolder, name: &str, previous: Option<&Body>) -> Option<Body> {
        load_body(&folder.open(), name, previous).unwrap()
    }

    #[test]
    fn prompt_of_the_spec_is_read() {
        let folder = TestFolder::new(&[
            ("prompts/review.md", REVIEW),
            ("prompts/plain.md", "\nOnly {{ text }}\n\n"),
            ("prompts/notes.txt", "x"),
        ]);
        let prompts = load(&folder.open(), None, |_| None).unwrap();
        assert_eq!(names(&prompts), ["plain", "review"]);
        let info = prompts.list.get("review").unwrap();
        assert_eq!(info.description.as_deref(), Some("Revisa um texto"));
        assert!(info.arguments[0].required);

        let review = body(&folder, "review", None).unwrap();
        let text = review.prompt.render(|_| Some("abc")).unwrap();
        assert_eq!(text, "Revise o texto a seguir: abc");
        let plain = body(&folder, "plain", None).unwrap();
        assert_eq!(plain.prompt.body().as_str(), "Only {{ text }}");
        for name in ["none", "../INSTRUCTIONS", ".hidden", "notes.txt", ""] {
            assert!(body(&folder, name, None).is_none(), "{name}");
        }
        assert!(folder.log().is_empty());
    }

    #[test]
    fn invalid_prompt_leaves_only_itself_out() {
        for text in [
            "---\narguments: [{name: a}]\n---\n{{b}}",
            "---\narguments: [{name: 'a b'}]\n---\n",
            "---\narguments: [{description: a}]\n---\n",
            "---\narguments: {a: b}\n---\n",
            "---\narguments: [{name: a, other: b}]\n---\n",
            "---\nother: a\n---\n",
            "---\n- a\n---\n",
            "---\ndescription: a\n",
            "{{undeclared}}",
        ] {
            let files = [("prompts/bad.md", text), ("prompts/ok.md", "x")];
            let folder = TestFolder::new(&files);
            assert_eq!(
                names(&load(&folder.open(), None, |_| None).unwrap()),
                ["ok"]
            );
            assert!(body(&folder, "bad", None).is_none());
            assert_eq!(folder.log().len(), 1, "{text}");
        }
        let folder = TestFolder::new(&[("prompts/a b.md", "x")]);
        assert!(names(&load(&folder.open(), None, |_| None).unwrap()).is_empty());
        assert!(folder.log()[0].contains("invalid prompt name"));
    }

    #[test]
    fn previous_version_is_kept_until_the_file_is_fixed() {
        let folder = TestFolder::new(&[("prompts/a.md", "one"), ("prompts/b.md", "x")]);
        let first = load(&folder.open(), None, |_| None).unwrap();
        let first_body = body(&folder, "a", None).unwrap();
        assert!(first_body.version().is_current(&folder.open()).unwrap());
        folder.write("prompts/a.md", "{{broken}}");
        assert!(!first_body.version().is_current(&folder.open()).unwrap());
        assert_ne!(signature(&folder.open()).unwrap(), first.signature());

        let served = |name: &str| (name == "a").then(|| Arc::clone(first_body.prompt.info()));
        let second = load(&folder.open(), Some(&first), served).unwrap();
        assert_eq!(second.held().collect::<Vec<_>>(), ["a"]);
        let third = load(&folder.open(), Some(&second), served).unwrap();
        assert_eq!(names(&third), ["a", "b"]);
        // Sem a versão anterior, nada poderia ser entregue.
        let fourth = load(&folder.open(), Some(&third), |_| None).unwrap();
        assert_eq!(names(&fourth), ["b"]);
        assert_eq!(fourth.held().count(), 0);
        let second_body = body(&folder, "a", Some(&first_body)).unwrap();
        assert_eq!(second_body.prompt.body().as_str(), "one");
        assert_eq!(folder.log().len(), 1);

        folder.write("prompts/a.md", "two");
        let body = body(&folder, "a", Some(&second_body)).unwrap();
        assert_eq!(body.prompt.body().as_str(), "two");
    }

    #[test]
    fn instructions_are_optional_and_kept_if_broken() {
        let folder = TestFolder::new(&[]);
        let load = |previous| load_instructions(&folder.open(), previous).unwrap();
        let none = load(None);
        assert_eq!(none.text, None);
        folder.write("INSTRUCTIONS.md", "Use com calma.\n");
        assert!(!none.version().is_current(&folder.open()).unwrap());
        let some = load(Some(&none));
        assert_eq!(some.text.as_deref(), Some("Use com calma.\n"));
        folder.write("INSTRUCTIONS.md", [0xff]);
        assert_eq!(load(Some(&some)).text, some.text);
        assert_eq!(load(None).text, None);
        assert_eq!(folder.log().len(), 1);
    }
}
