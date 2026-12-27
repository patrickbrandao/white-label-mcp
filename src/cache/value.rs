//! O que fica em cache: chaves, valores e a RAM de cada um.

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    path::Path,
    sync::Arc,
};

use crate::content::{
    disk::DiskError,
    footprint::{Footprint, block, shared},
    prompts::{self, Body, Instructions, Prompts},
    resources::{self, File, Meta, Resources},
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
    fn heap(&self) -> usize {
        match self {
            Self::Prompt(name) | Self::Skill(name) => block(16 + name.len()),
            Self::File(uri) => {
                let texts = match &**uri {
                    ResourceUri::Resource { path } => block(path.len()),
                    ResourceUri::Skill { name, path } => block(name.len()) + block(path.len()),
                };
                block(16 + size_of::<ResourceUri>()) + texts
            }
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

            pub fn is_same(&self, other: &Self) -> bool {
                match (self, other) {
                    $((Self::$name(a), Self::$name(b)) => Arc::ptr_eq(a, b),)*
                    _ => false,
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
    tools: Option<u64>,
    prompts: Option<u64>,
    resources: Option<u64>,
    skills: Option<u64>,
}

impl<'a> Checker<'a> {
    pub fn new(folder: &'a Folder) -> Self {
        Self {
            folder,
            tools: None,
            prompts: None,
            resources: None,
            skills: None,
        }
    }

    /// O que está em cache ainda é o que está no disco?
    pub fn is_current(&mut self, key: &Key, value: &Value) -> Result<bool, DiskError> {
        let folder = self.folder;
        Ok(match value {
            Value::Opened(it) => *it.path == *folder.path() && it.loaded.is_current(folder)?,
            Value::Instructions(it) => it.is_current(folder)?,
            Value::Tools(it) => it.signature() == self.tools()?,
            Value::Prompts(it) => it.signature() == self.prompts()?,
            Value::Body(it) => it.is_current(folder)?,
            Value::Meta(it) => it.is_current(folder)?,
            Value::Resources(it) => it.signature() == self.resources()?,
            Value::Skills(it) => it.signature() == self.skills()?,
            Value::Digests(it) => it.is_current(folder)?,
            Value::File(it) => match key {
                Key::File(uri) => resources::stamp(folder, uri)? == Some(it.stamp),
                _ => false,
            },
            // Conferido a cada uso.
            Value::Secrets(_) => true,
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
