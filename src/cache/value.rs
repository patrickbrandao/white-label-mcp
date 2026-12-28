//! O que fica em cache: chaves, valores e a RAM de cada um.

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    path::Path,
    sync::{
        Arc,
        atomic::{Ordering, fence},
    },
};

use crate::content::{
    disk::{DiskError, Names, Stamp},
    footprint::{Footprint, block, shared},
    model::Prompt,
    prompts::{self, Body, BodyVersion, Instructions, InstructionsVersion, Prompts},
    resources::{self, File, FileBody, Meta, Resources},
    server::{self, Loaded, Secrets},
    site::Folder,
    skills::{self, Digests, Skills},
    tools::{self, Tools},
    uri::ResourceUri,
};

/// Nome da pasta de um servidor MCP. Vazio no modo único.
pub type Name = Arc<str>;

/// Item de um servidor MCP. Clonar não copia textos.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Key {
    Server,
    Instructions,
    Tools,
    Prompts,
    Prompt(Arc<str>),
    Meta,
    Resources,
    Skills,
    Skill(Arc<str>),
    File(Arc<ResourceUri>),
    Secrets,
}

impl Key {
    /// Nome no log do que só pode ser entregue inteiro.
    pub fn file(&self) -> String {
        match self {
            Self::Prompt(name) => format!("prompts/{name}.md"),
            _ => format!("{self:?}"),
        }
    }

    fn heap(&self) -> usize {
        match self {
            Self::Prompt(name) | Self::Skill(name) => block(16 + name.len()),
            Self::File(uri) => shared(&**uri),
            _ => 0,
        }
    }
}

/// Arquivo do servidor, com a pasta real em que foi lido.
#[derive(Debug)]
pub struct Opened {
    pub loaded: Loaded,
    pub path: Box<Path>,
    /// Campo `server` do log.
    pub label: Arc<str>,
}

impl Footprint for Opened {
    fn heap(&self) -> usize {
        self.loaded.heap() + block(self.path.as_os_str().len()) + block(16 + self.label.len())
    }
}

/// RAM das estruturas do cache por item: os nós das duas árvores, com a folga
/// deles.
const ENTRY: usize = 384;
/// RAM do estado de um servidor MCP, cobrada junto com o arquivo dele.
const SERVER: usize = 1024;

/// Tipo de conteúdo que o cache guarda.
pub trait Unit: Footprint + Send + Sync + Sized + 'static {
    fn wrap(value: Arc<Self>) -> Value;
    fn unwrap(value: &Value) -> Option<&Arc<Self>>;
}

macro_rules! values {
    ($($name:ident),* $(,)?) => {
        /// Conteúdo em cache. Clonar não copia o conteúdo.
        #[derive(Clone, Debug)]
        pub enum Value {
            $($name(Arc<$name>),)*
        }

        impl Value {
            /// RAM do item no cache, em bytes, com a das estruturas auxiliares.
            pub fn cost(&self, key: &Key) -> u64 {
                let value = match self {
                    $(Self::$name(value) => shared(&**value),)*
                };
                let server = if *key == Key::Server { SERVER } else { 0 };
                (value + key.heap() + ENTRY + server) as u64
            }

            /// Só quem chama tem este valor?
            fn is_only_owner(&self) -> bool {
                match self {
                    $(Self::$name(value) => Arc::strong_count(value) == 1,)*
                }
            }
        }

        $(impl Unit for $name {
            fn wrap(value: Arc<Self>) -> Value {
                Value::$name(value)
            }

            fn unwrap(value: &Value) -> Option<&Arc<Self>> {
                match value {
                    Value::$name(value) => Some(value),
                    _ => None,
                }
            }
        })*
    };
}

values!(
    Opened,
    Instructions,
    Tools,
    Prompts,
    Body,
    Meta,
    Resources,
    Skills,
    Digests,
    File,
    Secrets,
);

/// Textos e arquivos que são enviados sem cópia. Um cliente lento os mantém na
/// RAM mesmo depois de saírem do cache.
#[derive(Clone, Debug)]
pub enum Content {
    Text(Arc<str>),
    Blob(Arc<[u8]>),
    Prompt(Arc<Prompt>),
}

impl Value {
    pub fn content(&self) -> Option<Content> {
        match self {
            Self::File(it) => match &it.body {
                FileBody::Text(text) => Some(Content::Text(Arc::clone(text))),
                FileBody::Blob(bytes) => Some(Content::Blob(Arc::clone(bytes))),
                FileBody::Large(_) => None,
            },
            Self::Body(it) => Some(Content::Prompt(Arc::clone(&it.prompt))),
            Self::Instructions(it) => it.text.clone().map(Content::Text),
            _ => None,
        }
    }

    /// O conteúdo está sendo enviado, ou alguém pode vir a enviá-lo? Se sim,
    /// descartar este valor não devolveria a RAM dele.
    ///
    /// Quem tem o valor copia a referência ao conteúdo sem a trava do cache; por
    /// isso ter o valor já é uso. Assim, para um valor que está no cache, a
    /// resposta `false` não muda enquanto a trava estiver com quem perguntou.
    pub fn is_in_use(&self) -> bool {
        let Some(content) = self.content() else {
            return false;
        };
        if !self.is_only_owner() {
            return true;
        }
        // Quem largou o valor pode ter ficado com o conteúdo: a contagem abaixo
        // precisa ser posterior à de cima.
        fence(Ordering::Acquire);
        // Este valor e `content`.
        content.owners() > 2
    }

    /// O que basta para conferir o item no disco. Não mantém o conteúdo na RAM
    /// nem impede que ele saia do cache.
    pub fn version(&self) -> Version {
        match self {
            Self::File(it) => Version::File(it.stamp),
            Self::Body(it) => Version::Body(it.version()),
            Self::Instructions(it) => Version::Instructions(it.version()),
            _ => Version::Whole(self.clone()),
        }
    }

    pub fn shares_content(&self, other: &Self) -> bool {
        match (self.content(), other.content()) {
            (Some(Content::Text(a)), Some(Content::Text(b))) => Arc::ptr_eq(&a, &b),
            (Some(Content::Blob(a)), Some(Content::Blob(b))) => Arc::ptr_eq(&a, &b),
            (Some(Content::Prompt(a)), Some(Content::Prompt(b))) => Arc::ptr_eq(&a, &b),
            _ => false,
        }
    }
}

/// Versão de um item em cache.
#[derive(Debug)]
pub enum Version {
    File(Stamp),
    Body(BodyVersion),
    Instructions(InstructionsVersion),
    /// O que não tem conteúdo a enviar.
    Whole(Value),
}

impl Content {
    /// Donos do conteúdo, contando `self`.
    fn owners(&self) -> usize {
        match self {
            Self::Text(it) => Arc::strong_count(it),
            Self::Blob(it) => Arc::strong_count(it),
            Self::Prompt(it) => Arc::strong_count(it),
        }
    }

    /// Bytes do arquivo que ficam na RAM.
    pub fn size(&self) -> usize {
        match self {
            Self::Text(it) => it.len(),
            Self::Blob(it) => it.len(),
            Self::Prompt(it) => it.body().as_str().len(),
        }
    }
}

/// Lista que gera avisos de mudança.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListKind {
    Tools,
    Prompts,
    Resources,
}

impl ListKind {
    pub const ALL: [Self; 3] = [Self::Tools, Self::Prompts, Self::Resources];
}

/// Confere o disco sem ler os arquivos. Cada pasta é percorrida uma só vez.
pub struct Checker<'a> {
    folder: &'a Folder,
    /// Nomes lidos nesta checagem. Fora do teto do cache, como os outros buffers de
    /// leitura (005 RF-18), e com limite próprio.
    names: Names,
    tools: Option<u64>,
    prompts: Option<u64>,
    resources: Option<u64>,
    skills: Option<u64>,
}

impl<'a> Checker<'a> {
    pub fn new(folder: &'a Folder) -> Self {
        Self {
            folder,
            names: Names::default(),
            tools: None,
            prompts: None,
            resources: None,
            skills: None,
        }
    }

    /// Este resource será conferido.
    pub fn expect_resource(&mut self, uri: &ResourceUri) {
        let (ResourceUri::Resource { path } | ResourceUri::Skill { path, .. }) = uri;
        self.names.want(path);
    }

    /// Este item em cache será conferido.
    pub fn expect(&mut self, key: &Key) {
        match key {
            Key::File(uri) => self.expect_resource(uri),
            Key::Prompt(name) => self.names.want(&prompts::file_name(name)),
            _ => {}
        }
    }

    /// O que vier a seguir não pode ser dado como atual por nomes lidos antes.
    pub fn renew(&mut self) {
        self.names.renew();
    }

    /// Versão atual de um resource.
    pub fn stamp(&mut self, uri: &ResourceUri) -> Result<Option<Stamp>, DiskError> {
        resources::stamp_in(self.folder, uri, Some(&mut self.names))
    }

    /// O que está em cache ainda é o que está no disco?
    pub fn is_current(&mut self, key: &Key, version: &Version) -> Result<bool, DiskError> {
        let folder = self.folder;
        let value = match version {
            Version::File(stamp) => {
                return Ok(match key {
                    Key::File(uri) => self.stamp(uri)? == Some(*stamp),
                    _ => false,
                });
            }
            Version::Body(it) => return it.is_current_in(folder, Some(&mut self.names)),
            Version::Instructions(it) => return it.is_current(folder),
            Version::Whole(value) => value,
        };
        Ok(match value {
            Value::Opened(it) => *it.path == *folder.path() && it.loaded.is_current(folder)?,
            Value::Tools(it) => it.signature() == self.tools()?,
            Value::Prompts(it) => it.signature() == self.prompts()?,
            Value::Meta(it) => it.is_current(folder)?,
            Value::Resources(it) => it.signature() == self.resources()?,
            Value::Skills(it) => it.signature() == self.skills()?,
            Value::Digests(it) => it.is_current(folder)?,
            // Conferido a cada uso.
            Value::Secrets(_) => true,
            // Têm versão própria.
            Value::Instructions(_) | Value::Body(_) | Value::File(_) => false,
        })
    }

    /// Resumo de tudo o que forma uma lista publicada.
    pub fn list(&mut self, kind: ListKind) -> Result<u64, DiskError> {
        let parts = match kind {
            ListKind::Tools => [
                self.tools()?,
                self.skills()?,
                server::disk_signature(self.folder)?,
            ],
            ListKind::Prompts => [self.prompts()?, 0, 0],
            ListKind::Resources => [
                self.resources()?,
                self.skills()?,
                resources::meta_signature(self.folder)?,
            ],
        };
        let mut hasher = DefaultHasher::new();
        parts.hash(&mut hasher);
        Ok(hasher.finish())
    }

    fn tools(&mut self) -> Result<u64, DiskError> {
        once(&mut self.tools, || tools::signature(self.folder))
    }

    fn prompts(&mut self) -> Result<u64, DiskError> {
        once(&mut self.prompts, || prompts::signature(self.folder))
    }

    fn resources(&mut self) -> Result<u64, DiskError> {
        once(&mut self.resources, || resources::signature(self.folder))
    }

    fn skills(&mut self) -> Result<u64, DiskError> {
        once(&mut self.skills, || skills::signature(self.folder))
    }
}

fn once(
    known: &mut Option<u64>,
    find: impl FnOnce() -> Result<u64, DiskError>,
) -> Result<u64, DiskError> {
    match *known {
        Some(value) => Ok(value),
        None => Ok(*known.insert(find()?)),
    }
}
