//! A interface de [`content::source`](crate::content::source) sobre o cache.

use std::{path::Path, sync::Arc};

use tokio::time::Instant;

use super::{
    CacheSource,
    monitor::Use,
    store::{RETRY_INTERVAL, Store},
    value::{Key, ListKind, Name, Opened, Value},
};
use crate::{
    config::{RefreshMode, Token},
    content::{
        changes::{Interest, Subscription},
        disk::{DiskError, Stamp},
        grant::Grant,
        model::{
            Identity, Limits, List, Prompt, PromptInfo, ResourceInfo, SKILL_FILE, Skill, SkillInfo,
            Tool,
        },
        prompts::{self, Body as PromptBody, Prompts},
        resources::{self, Cursor, File, FileBody, FileLoad, Meta, Progress, Resources},
        server::{self, Secrets, Server},
        site::is_server_name,
        skills::{self, Digests, DigestsResult, Skills},
        source::{
            ActiveServer, Body, ContentSource, Encoding, ItemError, LoadFailed, OpenError, Part,
            PartReader, Resource, ServerHandle, SkillError, ToolHost,
        },
        tools::{self, Tools},
        uri::ResourceUri,
    },
};

/// Tentativas quando dois arquivos ligados estão em versões diferentes.
const TRIES: usize = 3;

impl ContentSource for CacheSource {
    type Server = Handle;

    async fn open(&self, name: Option<&str>) -> Result<Handle, OpenError> {
        let store = &self.0;
        let name: Name = match (store.site.multi, name) {
            (false, None) => "".into(),
            (true, Some(name)) if is_server_name(name) => name.into(),
            _ => return Err(OpenError::NotFound),
        };
        let opened = match store.open(&name).await {
            Ok(Some(opened)) => opened,
            Ok(None) => return Err(OpenError::NotFound),
            Err(LoadFailed) => return Err(OpenError::Unavailable),
        };
        let server = opened.loaded.server.clone();
        Ok(Handle {
            store: Arc::clone(store),
            name,
            server: server.ok_or(OpenError::Unavailable)?,
            opened,
        })
    }
}

/// Servidor MCP encontrado, ainda sem acesso conferido.
pub struct Handle {
    store: Arc<Store>,
    name: Name,
    server: Arc<Server>,
    opened: Arc<Opened>,
}

impl ServerHandle for Handle {
    type Active = Active;

    fn label(&self) -> &str {
        &self.opened.label
    }

    fn token(&self) -> Option<&Token> {
        self.server.token.as_ref()
    }

    fn enter(&self) -> Active {
        Active {
            usage: Arc::new(Use::new(&self.store, &self.name)),
            server: Arc::clone(&self.server),
            opened: Arc::clone(&self.opened),
        }
    }

    async fn subscribe_with(&self, interest: Interest, grant: Grant) -> Subscription {
        self.store.subscribe(&self.name, interest, grant).await
    }
}

/// Servidor MCP em uso.
pub struct Active {
    usage: Arc<Use>,
    server: Arc<Server>,
    opened: Arc<Opened>,
}

impl Active {
    fn store(&self) -> &Arc<Store> {
        &self.usage.store
    }

    fn name(&self) -> &Name {
        &self.usage.name
    }
}

impl ActiveServer for Active {
    type Parts = Parts;

    fn identity(&self) -> &Identity {
        &self.server.identity
    }

    fn limits(&self) -> Limits {
        self.server.limits
    }

    async fn instructions(&self) -> Result<Option<Arc<str>>, LoadFailed> {
        let load = self.store().fetch(
            self.name(),
            Key::Instructions,
            |_| true,
            |folder, previous| prompts::load_instructions(folder, previous).map(Some),
        );
        Ok(load.await?.and_then(|it| it.text.clone()))
    }

    async fn tools(&self) -> Result<Arc<List<Tool>>, LoadFailed> {
        self.store().tools(self.name(), &self.server).await
    }

    async fn prompts(&self) -> Result<Arc<List<PromptInfo>>, LoadFailed> {
        self.store().prompts(self.name()).await
    }

    async fn prompt(&self, name: &str) -> Result<Arc<Prompt>, ItemError> {
        let name: Arc<str> = name.into();
        let key = Key::Prompt(Arc::clone(&name));
        let load = self.store().fetch(
            self.name(),
            key,
            |_| true,
            move |folder, previous: Option<&PromptBody>| match previous {
                // Só a lista mudou.
                Some(it) if matches!(it.version().is_current(folder), Ok(true)) => {
                    Ok(Some(it.clone()))
                }
                _ => prompts::load_body(folder, &name, previous),
            },
        );
        let body = load.await?.ok_or(ItemError::NotFound)?;
        Ok(Arc::clone(&body.prompt))
    }

    async fn resources(&self) -> Result<Arc<List<ResourceInfo>>, LoadFailed> {
        self.store().resources(self.name()).await
    }

    async fn read(&self, uri: &ResourceUri) -> Result<Resource<Parts>, ItemError> {
        let (store, name) = (self.store(), self.name());
        let shared = Arc::new(uri.clone());
        let meta;
        let mime_type = match uri {
            ResourceUri::Resource { path } => {
                meta = store.meta(name).await?;
                resources::mime_type(path, Some(&meta))
            }
            ResourceUri::Skill { path, .. } => resources::mime_type(path, None),
        };
        let mime_type = |encoding| {
            mime_type.unwrap_or(match encoding {
                Encoding::Text => "text/plain",
                Encoding::Blob => "application/octet-stream",
            })
        };
        let file = store.file(name, &shared).await?;
        let (encoding, size, body) = match &file.body {
            FileBody::Text(text) => {
                let body = Body::Text(Arc::clone(text));
                (Encoding::Text, text.len() as u64, body)
            }
            FileBody::Blob(bytes) => {
                let body = Body::Blob(Arc::clone(bytes));
                (Encoding::Blob, bytes.len() as u64, body)
            }
            FileBody::Large(encoding) => {
                let reader = Parts {
                    usage: Arc::clone(&self.usage),
                    cursor: Some(Cursor::new(uri.clone(), file.stamp, *encoding)),
                };
                let encoding = *encoding;
                (encoding, file.stamp.size, Body::Parts { encoding, reader })
            }
        };
        Ok(Resource {
            mime_type: mime_type(encoding).into(),
            size,
            body,
        })
    }

    async fn skills(&self) -> Result<Arc<List<SkillInfo>>, LoadFailed> {
        let skills = self.store().skills(self.name()).await?;
        Ok(Arc::clone(&skills.list))
    }

    async fn skill(&self, name: &str) -> Result<Arc<Skill>, SkillError> {
        let digests = self.store().digests(self.name(), name).await?;
        Ok(Arc::clone(&digests.skill))
    }
}

impl ToolHost for Active {
    fn label(&self) -> &str {
        &self.opened.label
    }

    fn working_dir(&self) -> &Path {
        &self.opened.path
    }

    fn mounted_dir(&self) -> &Path {
        &self.store().site.root
    }

    async fn secret_variables(&self) -> Result<Arc<[Box<str>]>, LoadFailed> {
        self.store().secret_variables(self.name()).await
    }
}

/// Listas e itens que dependem de mais de um arquivo.
///
/// As leituras de listas só resultam em `None` quando a pasta do servidor foi
/// removida depois de o acesso ser conferido: ele não publica mais nada.
impl Store {
    pub async fn rebuild(self: &Arc<Self>, name: &Name, kind: ListKind) -> Result<(), LoadFailed> {
        match kind {
            ListKind::Tools => {
                let opened = self.open(name).await?.ok_or(LoadFailed)?;
                // Um servidor indisponível não publica nada.
                if let Some(server) = &opened.loaded.server {
                    self.tools(name, server).await?;
                }
            }
            ListKind::Prompts => drop(self.prompts(name).await?),
            ListKind::Resources => drop(self.resources(name).await?),
        }
        Ok(())
    }

    /// Entrega a lista e avisa os canais se ela mudou.
    fn publish<T: crate::content::model::Listed>(
        &self,
        name: &Name,
        kind: ListKind,
        list: &Arc<List<T>>,
    ) -> Arc<List<T>> {
        if let Some(state) = self.shelf().servers.get_mut(name)
            && state.note(kind, list.revision())
            && self.refresh() != RefreshMode::Off
        {
            state.distrust_items(kind);
        }
        Arc::clone(list)
    }

    async fn tools(
        self: &Arc<Self>,
        name: &Name,
        server: &Server,
    ) -> Result<Arc<List<Tool>>, LoadFailed> {
        let automatic = server.skill_tools && !self.skills(name).await?.list.items().is_empty();
        let load = self.fetch(
            name,
            Key::Tools,
            |_| true,
            |folder, previous: Option<&Tools>| tools::load(folder, previous).map(Some),
        );
        let Some(tools) = load.await? else {
            return Ok(Arc::default());
        };
        let list = if automatic {
            let label = self.label(name);
            tools.with_skills(self.site.journal(&label))
        } else {
            &tools.list
        };
        Ok(self.publish(name, ListKind::Tools, list))
    }

    async fn prompts(self: &Arc<Self>, name: &Name) -> Result<Arc<List<PromptInfo>>, LoadFailed> {
        let (store, server) = (Arc::clone(self), Arc::clone(name));
        let load = self.fetch(
            name,
            Key::Prompts,
            |_| true,
            move |folder, previous: Option<&Prompts>| {
                let served = |prompt: &str| store.served_prompt(&server, prompt);
                prompts::load(folder, previous, served).map(Some)
            },
        );
        let Some(prompts) = load.await? else {
            return Ok(Arc::default());
        };
        Ok(self.publish(name, ListKind::Prompts, &prompts.list))
    }

    /// Prompt em cache, mesmo desatualizado: é o que um pedido por ele recebe
    /// enquanto o arquivo estiver quebrado.
    fn served_prompt(&self, name: &Name, prompt: &str) -> Option<Arc<PromptInfo>> {
        let shelf = self.shelf();
        match shelf.servers.get(name)?.peek(&Key::Prompt(prompt.into()))? {
            Value::Body(body) => Some(Arc::clone(body.prompt.info())),
            _ => None,
        }
    }

    async fn resources(
        self: &Arc<Self>,
        name: &Name,
    ) -> Result<Arc<List<ResourceInfo>>, LoadFailed> {
        let skills = self.skills(name).await?;
        let meta = self.meta(name).await?;
        let used = (Arc::clone(&skills), Arc::clone(&meta));
        let (store, server) = (Arc::clone(self), Arc::clone(name));
        let load = self.fetch(
            name,
            Key::Resources,
            |it: &Resources| it.used(&skills, &meta),
            move |folder, previous| {
                let is_served = |uri: &Arc<ResourceUri>| {
                    let shelf = store.shelf();
                    let state = shelf.servers.get(&server);
                    state.is_some_and(|it| it.has_resource(uri))
                };
                resources::load(folder, previous, &used.0, &used.1, is_served).map(Some)
            },
        );
        let Some(resources) = load.await? else {
            return Ok(Arc::default());
        };
        Ok(self.publish(name, ListKind::Resources, &resources.list))
    }

    async fn meta(self: &Arc<Self>, name: &Name) -> Result<Arc<Meta>, LoadFailed> {
        let load = self.fetch(
            name,
            Key::Meta,
            |_| true,
            |folder, previous| resources::load_meta(folder, previous).map(Some),
        );
        Ok(load.await?.unwrap_or_default())
    }

    async fn skills(self: &Arc<Self>, name: &Name) -> Result<Arc<Skills>, LoadFailed> {
        let (store, server) = (Arc::clone(self), Arc::clone(name));
        let load = self.fetch(
            name,
            Key::Skills,
            |_| true,
            move |folder, previous| {
                let kept = |skill: &str, stamp| store.kept_text(&server, skill, stamp);
                skills::load(folder, previous, kept).map(Some)
            },
        );
        Ok(load.await?.unwrap_or_default())
    }

    /// Texto do `SKILL.md` de uma skill nesta versão, se estiver em cache.
    fn kept_text(&self, name: &Name, skill: &str, stamp: Stamp) -> Option<Arc<str>> {
        self.shelf().servers.get(name)?.skill_text(skill, stamp)
    }

    /// Skill com digests da mesma versão do cabeçalho publicado. Se o `SKILL.md`
    /// mudar mais rápido do que é lido, valem os últimos digests.
    async fn digests(
        self: &Arc<Self>,
        name: &Name,
        skill: &str,
    ) -> Result<Arc<Digests>, SkillError> {
        let skill: Arc<str> = skill.into();
        let mut last = None;
        for _ in 0..TRIES {
            let skills = self.skills(name).await?;
            let info = skills.list.get(&skill).ok_or(SkillError::NotFound)?;
            let (wanted, used) = (Arc::clone(&skill), Arc::clone(&skills));
            let (store, server) = (Arc::clone(self), Arc::clone(name));
            let load = self.fetch(
                name,
                Key::Skill(Arc::clone(&skill)),
                |it: &Digests| {
                    Arc::ptr_eq(&it.skill.info, info)
                        && it.retry_at.is_none_or(|at| Instant::now() < at)
                },
                move |folder, previous| {
                    let previous = previous.filter(|it| it.retry_at.is_none());
                    let kept = |skill: &str, stamp| store.kept_text(&server, skill, stamp);
                    let result = skills::load_digests(folder, &wanted, &used, previous, kept)?;
                    Ok(match result {
                        DigestsResult::Ready(digests) => Some(digests),
                        DigestsResult::Changing => previous.cloned().or_else(|| {
                            let info = used.list.get(&wanted)?;
                            Some(Digests::changing(info, Instant::now() + RETRY_INTERVAL))
                        }),
                        DigestsResult::Outdated => previous.cloned(),
                        DigestsResult::Gone => None,
                    })
                },
            );
            match load.await? {
                Some(digests) if digests.retry_at.is_some() => return Err(SkillError::Changing),
                Some(digests) if Arc::ptr_eq(&digests.skill.info, info) => return Ok(digests),
                digests => last = digests.or(last),
            }
            // Os cabeçalhos em cache não são mais os do disco.
            self.mark_stale(name, &Key::Skills);
        }
        if last.is_none() && self.skills(name).await?.list.get(&skill).is_none() {
            return Err(SkillError::NotFound);
        }
        last.ok_or_else(|| {
            let label = self.label(name);
            let journal = self.site.journal(&label);
            journal.changing(&format!("skills/{skill}/{SKILL_FILE}"));
            SkillError::Changing
        })
    }

    /// Arquivo publicado. O `SKILL.md` é sempre da versão válida que está no ar,
    /// mesmo com uma quebrada no disco (005 RF-16).
    async fn file(
        self: &Arc<Self>,
        name: &Name,
        uri: &Arc<ResourceUri>,
    ) -> Result<Arc<File>, ItemError> {
        let key = Key::File(Arc::clone(uri));
        for _ in 0..TRIES {
            let mut main = None;
            if let ResourceUri::Skill { name: skill, path } = &**uri {
                let skills = self.skills(name).await?;
                let valid = skills.valid_stamp(skill).ok_or(ItemError::NotFound)?;
                main = (**path == *SKILL_FILE).then_some(valid);
            }
            let mut file = FileLoad::new(Arc::clone(uri));
            let (wanted, mut is_first) = (Arc::clone(uri), true);
            let load = self.fetch_in_steps(
                name,
                key.clone(),
                |it: &File| {
                    main.is_none_or(|main| it.stamp == main)
                        && it.retry_at.is_none_or(|at| Instant::now() < at)
                },
                move |folder, previous: Option<&File>| {
                    let is_current = |it: &&File| match main {
                        Some(main) => it.stamp == main,
                        // Só a lista mudou.
                        None => {
                            let stamp = resources::stamp(folder, &wanted);
                            matches!(stamp, Ok(Some(stamp)) if stamp == it.stamp)
                        }
                    };
                    if std::mem::take(&mut is_first)
                        && let Some(it) = previous.filter(|it| it.retry_at.is_none())
                        && is_current(&it)
                    {
                        return Ok(Progress::Done(Some(it.clone())));
                    }
                    file.step(folder, previous)
                },
            );
            let file = load.await?;
            match file {
                Some(file) if main.is_none_or(|main| file.stamp == main) => {
                    if !matches!(file.body, FileBody::Large(_)) {
                        return Ok(file);
                    }
                    // Lido do disco a cada pedido: a versão precisa ser a atual.
                    let wanted = Arc::clone(uri);
                    let stamp = self.on_disk(name, None, move |folder| {
                        folder.and_then(|folder| resources::stamp(&folder, &wanted))
                    });
                    match stamp.await? {
                        Ok(Some(stamp)) if stamp == file.stamp => return Ok(file),
                        Ok(_) => self.mark_stale(name, &key),
                        // A pasta do servidor foi removida.
                        Err(DiskError::Missing) => return Err(ItemError::NotFound),
                        Err(_) => return Err(ItemError::Failed),
                    }
                }
                None if main.is_none() => return Err(ItemError::NotFound),
                // Os cabeçalhos em cache não são mais os do disco.
                _ => self.mark_stale(name, &Key::Skills),
            }
        }
        Err(ItemError::NotFound)
    }

    async fn secret_variables(
        self: &Arc<Self>,
        name: &Name,
    ) -> Result<Arc<[Box<str>]>, LoadFailed> {
        // A leitura inicial pode saber de um arquivo que já não existe.
        let mut first_read = self.first_read.clone();
        let is_over = first_read.wait_for(|is_over| *is_over).await;
        is_over.map_err(|_| LoadFailed)?;
        // Conferido no disco a cada uso: um segredo novo não pode vazar até a
        // próxima checagem, nem por uma conferência que começou antes dele.
        let now = std::time::Instant::now();
        let load = self.fetch(
            name,
            Key::Secrets,
            |it: &Secrets| it.is_since(now),
            |folder, previous: Option<&Secrets>| {
                let renewed = previous.and_then(|it| it.renewed(folder));
                // Uma falha não pode resultar na versão anterior.
                Ok(renewed.or_else(|| server::load_secrets(folder)))
            },
        );
        let secrets = load.await?.ok_or(LoadFailed)?;
        let mut variables = self.site.guards.variables().to_vec();
        variables.extend(secrets.variables.iter().cloned());
        variables.sort_unstable();
        variables.dedup();
        Ok(variables.into())
    }
}

/// Leitura em partes de um arquivo maior que `WLM_CACHE_MAX_FILE`.
pub struct Parts {
    usage: Arc<Use>,
    /// `None` depois do fim, de uma falha ou de uma leitura cancelada.
    cursor: Option<Cursor>,
}

impl PartReader for Parts {
    async fn next(&mut self) -> Result<Option<Part<'_>>, LoadFailed> {
        let mut cursor = self.cursor.take().ok_or(LoadFailed)?;
        let work = self
            .usage
            .store
            .on_disk(&self.usage.name, None, move |folder| {
                let folder = folder.map_err(|_| LoadFailed)?;
                match cursor.advance(&folder) {
                    Ok(true) => Ok(Some(cursor)),
                    Ok(false) => Ok(None),
                    Err(error) => {
                        folder.failed(&cursor.label(), error);
                        Err(LoadFailed)
                    }
                }
            });
        self.cursor = work.await??;
        let Some(cursor) = &self.cursor else {
            return Ok(None);
        };
        let part = cursor.part();
        Ok(Some(match cursor.encoding() {
            Encoding::Text => Part::Text(str::from_utf8(part).map_err(|_| LoadFailed)?),
            Encoding::Blob => Part::Blob(part),
        }))
    }
}
