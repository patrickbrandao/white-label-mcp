//! Conteúdo em memória, para testar `protocol`, `transport` e fuzzing sem disco.
//!
//! O binário não usa este módulo, e o linker o descarta.
//!
//! ```
//! use white_label_mcp::content::{
//!     memory::{MemoryServer, MemorySource},
//!     source::{ActiveServer, ContentSource, ServerHandle},
//! };
//!
//! # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
//! let server = MemoryServer::new("demo");
//! server.set_instructions(Some("Use com calma."));
//! let source = MemorySource::single(server.clone());
//!
//! let active = source.open(None).await.unwrap().enter();
//! assert_eq!(active.instructions().await.unwrap().as_deref(), Some("Use com calma."));
//! assert_eq!(server.uses(), 1);
//! # });
//! ```

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use sha2::{Digest as _, Sha256};

use super::{
    changes::{Change, ChangeHub, Interest, Subscription},
    grant::{Grant, Requirement},
    model::{
        Digest, Identity, Limits, List, Prompt, PromptInfo, ResourceInfo, SKILL_FILE, Skill,
        SkillFile, SkillInfo, Tool,
    },
    source::{
        ActiveServer, Body, ContentSource, Encoding, ItemError, LoadFailed, OpenError, PART_MAX,
        Part, PartReader, Resource, ServerHandle, SkillError,
    },
    uri::ResourceUri,
};
use crate::config::Token;

/// Servidores MCP em memória, no modo único ou vários.
#[derive(Clone)]
pub struct MemorySource(Arc<Servers>);

enum Servers {
    Single(MemoryServer),
    Multi(BTreeMap<String, MemoryServer>),
}

impl MemorySource {
    pub fn single(server: MemoryServer) -> Self {
        Self(Arc::new(Servers::Single(server)))
    }

    /// Cada servidor com o nome da pasta.
    pub fn multi<'a>(servers: impl IntoIterator<Item = (&'a str, MemoryServer)>) -> Self {
        let servers = servers.into_iter();
        let named = servers.map(|(name, server)| (name.to_owned(), server));
        Self(Arc::new(Servers::Multi(named.collect())))
    }
}

impl ContentSource for MemorySource {
    type Server = MemoryHandle;

    async fn open(&self, name: Option<&str>) -> Result<MemoryHandle, OpenError> {
        let server = match (&*self.0, name) {
            (Servers::Single(server), None) => server,
            (Servers::Multi(servers), Some(name)) => {
                servers.get(name).ok_or(OpenError::NotFound)?
            }
            _ => return Err(OpenError::NotFound),
        };
        let state = server.state();
        match state.availability {
            Availability::Ready => Ok(MemoryHandle {
                label: name.unwrap_or(&state.identity.name).into(),
                identity: Arc::clone(&state.identity),
                limits: state.limits,
                token: state.token.clone(),
                server: server.clone(),
            }),
            Availability::Unavailable => Err(OpenError::Unavailable),
            Availability::Removed => Err(OpenError::NotFound),
        }
    }
}

/// Situação de um [`MemoryServer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Availability {
    Ready,
    /// Como um `server.json` inválido: 503.
    Unavailable,
    /// Como uma pasta apagada: 404, e os canais de avisos se encerram.
    Removed,
}

/// Um servidor MCP em memória. Clonar aponta para o mesmo servidor.
///
/// Os métodos que mudam o conteúdo podem ser chamados a qualquer momento e
/// avisam os canais abertos, como faria a mudança de um arquivo.
#[derive(Clone)]
pub struct MemoryServer(Arc<Inner>);

struct Inner {
    state: Mutex<State>,
    hub: ChangeHub,
    uses: AtomicUsize,
    entered: AtomicUsize,
}

struct State {
    identity: Arc<Identity>,
    limits: Limits,
    token: Option<Token>,
    availability: Availability,
    failing: bool,
    max_file: usize,
    skill_tools: bool,
    instructions: Option<Arc<str>>,
    prompts: BTreeMap<Box<str>, Arc<Prompt>>,
    tools: BTreeMap<Box<str>, Arc<Tool>>,
    resources: BTreeMap<ResourceUri, (Arc<ResourceInfo>, Arc<[u8]>)>,
    skills: BTreeMap<Box<str>, MemorySkill>,
}

struct MemorySkill {
    info: Arc<SkillInfo>,
    files: BTreeMap<Box<str>, Arc<[u8]>>,
}

impl MemoryServer {
    /// Servidor vazio e sem token, com os limites padrão de 003.
    pub fn new(name: &str) -> Self {
        let state = State {
            identity: Arc::new(Identity {
                name: name.into(),
                title: name.into(),
                version: "0.0.0".into(),
            }),
            limits: Limits {
                tool_timeout: Duration::from_secs(30),
                tool_max_output: 128 * 1024,
            },
            token: None,
            availability: Availability::Ready,
            failing: false,
            max_file: 512 * 1024,
            skill_tools: true,
            instructions: None,
            prompts: BTreeMap::new(),
            tools: BTreeMap::new(),
            resources: BTreeMap::new(),
            skills: BTreeMap::new(),
        };
        Self(Arc::new(Inner {
            state: Mutex::new(state),
            hub: ChangeHub::new(),
            uses: AtomicUsize::new(0),
            entered: AtomicUsize::new(0),
        }))
    }

    pub fn set_identity(&self, identity: Identity) {
        self.state().identity = Arc::new(identity);
    }

    pub fn set_limits(&self, limits: Limits) {
        self.state().limits = limits;
    }

    pub fn set_token(&self, token: Option<Token>) {
        self.state().token = token;
        self.0.hub.review(&self.requirement());
    }

    fn requirement(&self) -> Requirement {
        let state = self.state();
        match state.availability {
            Availability::Ready => Requirement::from_token(state.token.as_ref()),
            _ => Requirement::unknown(),
        }
    }

    pub fn set_availability(&self, availability: Availability) {
        self.state().availability = availability;
        if availability == Availability::Removed {
            self.0.hub.close();
        } else {
            self.0.hub.review(&self.requirement());
        }
    }

    /// Liga ou desliga a falha de toda leitura de conteúdo.
    pub fn set_failing(&self, failing: bool) {
        self.state().failing = failing;
    }

    /// Arquivos maiores que isto são entregues em partes, como os que passam de
    /// `WLM_CACHE_MAX_FILE`.
    pub fn set_max_file(&self, bytes: usize) {
        self.state().max_file = bytes;
    }

    /// Publica ou não as tools automáticas. Ligado no início.
    pub fn set_skill_tools(&self, enabled: bool) {
        self.change(|state| state.skill_tools = enabled);
    }

    pub fn set_instructions(&self, text: Option<&str>) {
        self.state().instructions = text.map(Into::into);
    }

    pub fn put_prompt(&self, prompt: Prompt) {
        let name = prompt.info().name.clone();
        self.change(|state| state.prompts.insert(name, Arc::new(prompt)));
    }

    pub fn remove_prompt(&self, name: &str) {
        self.change(|state| state.prompts.remove(name));
    }

    pub fn put_tool(&self, tool: Tool) {
        self.change(|state| state.tools.insert(tool.name().into(), Arc::new(tool)));
    }

    pub fn remove_tool(&self, name: &str) {
        self.change(|state| state.tools.remove(name));
    }

    /// Cria ou troca o arquivo `path` de `resources/`. Sem `mime_type`, o tipo
    /// depende do conteúdo e não aparece na lista. Título e descrição
    /// anteriores continuam.
    ///
    /// # Panics
    /// Se o caminho não puder ser publicado.
    pub fn put_resource(&self, path: &str, mime_type: Option<&str>, bytes: impl AsRef<[u8]>) {
        let uri = ResourceUri::resource(path).expect("the path must be publishable");
        let mut info = ResourceInfo {
            uri: uri.to_string().into(),
            name: path.into(),
            title: None,
            description: None,
            mime_type: mime_type.map(Into::into),
        };
        self.change(|state| {
            if let Some((old, _)) = state.resources.get(&uri) {
                info.title = old.title.clone();
                info.description = old.description.clone();
            }
            let item = (Arc::new(info), bytes.as_ref().into());
            state.resources.insert(uri.clone(), item)
        });
        self.0.hub.publish(&Change::Resource(uri));
    }

    /// Dá título e descrição a um resource que já existe, como faz
    /// `resources.json`.
    pub fn describe_resource(&self, path: &str, title: Option<&str>, description: Option<&str>) {
        self.change(|state| {
            let uri = ResourceUri::resource(path)?;
            let (info, _) = state.resources.get_mut(&uri)?;
            let info = Arc::make_mut(info);
            info.title = title.map(Into::into);
            info.description = description.map(Into::into);
            Some(())
        });
    }

    pub fn remove_resource(&self, path: &str) {
        if let Some(uri) = ResourceUri::resource(path) {
            self.change(|state| state.resources.remove(&uri));
            self.0.hub.publish(&Change::Resource(uri));
        }
    }

    /// Cria ou troca uma skill com todos os arquivos, inclusive o `SKILL.md`.
    pub fn put_skill(&self, info: SkillInfo, files: &[(&str, &[u8])]) {
        let name = info.name.clone();
        let files = files.iter().map(|(path, bytes)| {
            let path: Box<str> = (*path).into();
            (path, Arc::from(*bytes))
        });
        let skill = MemorySkill {
            info: Arc::new(info),
            files: files.collect(),
        };
        self.change_skill(&name, Some(skill));
    }

    pub fn remove_skill(&self, name: &str) {
        self.change_skill(name, None);
    }

    /// Usos em andamento, inclusive leituras em partes.
    pub fn uses(&self) -> usize {
        self.0.uses.load(Ordering::SeqCst)
    }

    /// Usos iniciados desde a criação, sem contar as leituras em partes.
    pub fn entered(&self) -> usize {
        self.0.entered.load(Ordering::SeqCst)
    }

    /// Há canal de avisos aberto?
    pub fn has_subscribers(&self) -> bool {
        self.0.hub.has_subscribers()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        let state = &self.0.state;
        state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Estado para uma leitura de conteúdo.
    fn load(&self) -> Result<MutexGuard<'_, State>, LoadFailed> {
        let state = self.state();
        if state.failing {
            Err(LoadFailed)
        } else {
            Ok(state)
        }
    }

    /// Aplica a mudança e avisa das listas que ficaram diferentes.
    fn change<T>(&self, apply: impl FnOnce(&mut State) -> T) {
        let mut state = self.state();
        let before = state.revisions();
        apply(&mut state);
        let after = state.revisions();
        drop(state);
        let lists = [Change::Tools, Change::Prompts, Change::Resources];
        for (index, change) in lists.iter().enumerate() {
            if before[index] != after[index] {
                self.0.hub.publish(change);
            }
        }
    }

    fn change_skill(&self, name: &str, skill: Option<MemorySkill>) {
        let paths = |skill: &MemorySkill| Vec::from_iter(skill.files.keys().cloned());
        let mut changed = skill.as_ref().map(paths).unwrap_or_default();
        self.change(|state| {
            let old = match skill {
                Some(skill) => state.skills.insert(name.into(), skill),
                None => state.skills.remove(name),
            };
            changed.extend(old.as_ref().map(paths).unwrap_or_default());
        });
        for path in changed {
            if let Some(uri) = ResourceUri::skill(name, &path) {
                self.0.hub.publish(&Change::Resource(uri));
            }
        }
    }
}

impl State {
    fn revisions(&self) -> [super::model::Revision; 3] {
        [
            self.tool_list().revision(),
            self.prompt_list().revision(),
            self.resource_list().revision(),
        ]
    }

    fn tool_list(&self) -> List<Tool> {
        let mut tools: Vec<_> = self.tools.values().cloned().collect();
        if self.skill_tools && !self.skills.is_empty() {
            // Depois das do usuário, que valem em caso de nome repetido.
            tools.extend([Tool::list_skills(), Tool::read_skill()].map(Arc::new));
        }
        List::new(tools)
    }

    fn prompt_list(&self) -> List<PromptInfo> {
        List::new(
            self.prompts
                .values()
                .map(|it| Arc::clone(it.info()))
                .collect(),
        )
    }

    fn resource_list(&self) -> List<ResourceInfo> {
        let files = self.resources.values().map(|(info, _)| Arc::clone(info));
        let skills = self.skills.values().filter_map(|skill| {
            Some(Arc::new(ResourceInfo {
                uri: skill.info.uri()?.to_string().into(),
                name: skill.info.name.clone(),
                title: None,
                description: Some(skill.info.description.clone()),
                mime_type: Some("text/markdown".into()),
            }))
        });
        List::new(files.chain(skills).collect())
    }
}

/// Uso em andamento de um [`MemoryServer`].
struct Use(Arc<Inner>);

impl Use {
    fn new(server: &MemoryServer) -> Self {
        server.0.uses.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(&server.0))
    }
}

impl Drop for Use {
    fn drop(&mut self) {
        self.0.uses.fetch_sub(1, Ordering::SeqCst);
    }
}

/// [`ServerHandle`] de um [`MemoryServer`].
pub struct MemoryHandle {
    server: MemoryServer,
    label: Box<str>,
    identity: Arc<Identity>,
    limits: Limits,
    token: Option<Token>,
}

impl ServerHandle for MemoryHandle {
    type Active = MemoryActive;

    fn label(&self) -> &str {
        &self.label
    }

    fn token(&self) -> Option<&Token> {
        self.token.as_ref()
    }

    fn enter(&self) -> MemoryActive {
        self.server.0.entered.fetch_add(1, Ordering::SeqCst);
        MemoryActive {
            _use: Use::new(&self.server),
            server: self.server.clone(),
            identity: Arc::clone(&self.identity),
            limits: self.limits,
        }
    }

    async fn subscribe_with(&self, interest: Interest, grant: Grant) -> Subscription {
        let subscription = self.server.0.hub.subscribe_with(interest, grant);
        subscription.review(&self.server.requirement());
        subscription
    }
}

/// [`ActiveServer`] de um [`MemoryServer`].
pub struct MemoryActive {
    server: MemoryServer,
    identity: Arc<Identity>,
    limits: Limits,
    _use: Use,
}

impl ActiveServer for MemoryActive {
    type Parts = MemoryParts;

    fn identity(&self) -> &Identity {
        &self.identity
    }

    fn limits(&self) -> Limits {
        self.limits
    }

    async fn instructions(&self) -> Result<Option<Arc<str>>, LoadFailed> {
        Ok(self.server.load()?.instructions.clone())
    }

    async fn tools(&self) -> Result<Arc<List<Tool>>, LoadFailed> {
        Ok(Arc::new(self.server.load()?.tool_list()))
    }

    async fn prompts(&self) -> Result<Arc<List<PromptInfo>>, LoadFailed> {
        Ok(Arc::new(self.server.load()?.prompt_list()))
    }

    async fn prompt(&self, name: &str) -> Result<Arc<Prompt>, ItemError> {
        let state = self.server.load()?;
        state.prompts.get(name).cloned().ok_or(ItemError::NotFound)
    }

    async fn resources(&self) -> Result<Arc<List<ResourceInfo>>, LoadFailed> {
        Ok(Arc::new(self.server.load()?.resource_list()))
    }

    async fn read(&self, uri: &ResourceUri) -> Result<Resource<MemoryParts>, ItemError> {
        let state = self.server.load()?;
        let found = match uri {
            ResourceUri::Resource { .. } => state
                .resources
                .get(uri)
                .map(|(info, bytes)| (info.mime_type.as_deref(), bytes)),
            ResourceUri::Skill { name, path } => state.skills.get(&**name).and_then(|skill| {
                let mime_type = (**path == *SKILL_FILE).then_some("text/markdown");
                Some((mime_type, skill.files.get(&**path)?))
            }),
        };
        let (mime_type, bytes) = found.ok_or(ItemError::NotFound)?;
        let text = str::from_utf8(bytes);
        let (default_type, encoding) = match text {
            Ok(_) => ("text/plain", Encoding::Text),
            Err(_) => ("application/octet-stream", Encoding::Blob),
        };
        let body = if bytes.len() > state.max_file {
            Body::Parts {
                encoding,
                reader: MemoryParts {
                    server: self.server.clone(),
                    bytes: Arc::clone(bytes),
                    position: 0,
                    encoding,
                    _use: Use::new(&self.server),
                },
            }
        } else {
            match text {
                Ok(text) => Body::Text(text.into()),
                Err(_) => Body::Blob(Arc::clone(bytes)),
            }
        };
        Ok(Resource {
            mime_type: mime_type.unwrap_or(default_type).into(),
            size: bytes.len() as u64,
            body,
        })
    }

    async fn skills(&self) -> Result<Arc<List<SkillInfo>>, LoadFailed> {
        let state = self.server.load()?;
        let skills = state.skills.values().map(|skill| Arc::clone(&skill.info));
        Ok(Arc::new(List::new(skills.collect())))
    }

    async fn skill(&self, name: &str) -> Result<Arc<Skill>, SkillError> {
        let state = self.server.load()?;
        let skill = state.skills.get(name).ok_or(SkillError::NotFound)?;
        let files = skill.files.iter().map(|(path, bytes)| SkillFile {
            path: path.clone(),
            digest: Digest(Sha256::digest(bytes).into()),
            size: bytes.len() as u64,
        });
        Ok(Arc::new(Skill {
            info: Arc::clone(&skill.info),
            files: files.collect(),
        }))
    }
}

/// [`PartReader`] de um [`MemoryServer`]. Falha no meio da leitura se
/// [`MemoryServer::set_failing`] for ligado.
pub struct MemoryParts {
    server: MemoryServer,
    bytes: Arc<[u8]>,
    position: usize,
    encoding: Encoding,
    _use: Use,
}

impl PartReader for MemoryParts {
    async fn next(&mut self) -> Result<Option<Part<'_>>, LoadFailed> {
        drop(self.server.load()?);
        let rest = &self.bytes[self.position..];
        if rest.is_empty() {
            return Ok(None);
        }
        let part = match self.encoding {
            Encoding::Text => {
                let text = str::from_utf8(rest).map_err(|_| LoadFailed)?;
                Part::Text(&text[..text.floor_char_boundary(PART_MAX)])
            }
            Encoding::Blob => Part::Blob(&rest[..rest.len().min(PART_MAX / 3 * 3)]),
        };
        self.position += match part {
            Part::Text(text) => text.len(),
            Part::Blob(bytes) => bytes.len(),
        };
        Ok(Some(part))
    }
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde_json::{json, value::to_raw_value};

    use super::*;
    use crate::content::model::{
        Command, Environment, LIST_SKILLS, Listed, PromptArgument, READ_SKILL, Template,
    };

    fn prompt(name: &str) -> Prompt {
        let info = PromptInfo {
            name: name.into(),
            description: None,
            arguments: [PromptArgument {
                name: "x".into(),
                description: None,
                required: true,
            }]
            .into(),
        };
        Prompt::new(Arc::new(info), Template::new("[{{x}}]")).unwrap()
    }

    fn tool(name: &str, program: &str) -> Tool {
        let command = Command {
            program: program.into(),
            arguments: Box::default(),
            params: Box::default(),
            environment: Environment::None,
            timeout: None,
        };
        Tool::command(name, None, command)
    }

    fn skill(name: &str, description: &str) -> SkillInfo {
        let frontmatter = json!({ "name": name, "description": description });
        SkillInfo {
            name: name.into(),
            description: description.into(),
            frontmatter: to_raw_value(&frontmatter).unwrap(),
        }
    }

    fn keys<T: Listed>(list: &List<T>) -> Vec<&str> {
        list.items().iter().map(|item| item.key()).collect()
    }

    /// Só com a interface, como fará `protocol`.
    async fn open<S: ContentSource>(source: &S) -> <S::Server as ServerHandle>::Active {
        source.open(None).await.ok().unwrap().enter()
    }

    /// Junta o conteúdo como fará a resposta: texto ou Base64.
    async fn collect<R: PartReader>(resource: Resource<R>) -> Result<String, LoadFailed> {
        let mut output = String::new();
        match resource.body {
            Body::Text(text) => output.push_str(&text),
            Body::Blob(bytes) => STANDARD.encode_string(bytes, &mut output),
            Body::Parts {
                encoding,
                mut reader,
            } => {
                while let Some(part) = reader.next().await? {
                    match part {
                        Part::Text(text) => {
                            assert_eq!(encoding, Encoding::Text);
                            assert!((1..=PART_MAX).contains(&text.len()));
                            output.push_str(text);
                        }
                        Part::Blob(bytes) => {
                            assert_eq!(encoding, Encoding::Blob);
                            assert!((1..=PART_MAX).contains(&bytes.len()));
                            STANDARD.encode_string(bytes, &mut output);
                        }
                    }
                }
            }
        }
        Ok(output)
    }

    #[tokio::test]
    async fn each_mode_answers_only_its_own_route() {
        let server = MemoryServer::new("demo");
        let single = MemorySource::single(server.clone());
        assert_eq!(single.open(None).await.ok().unwrap().label(), "demo");
        assert_eq!(
            single.open(Some("a")).await.err(),
            Some(OpenError::NotFound)
        );

        let multi = MemorySource::multi([("a", server.clone())]);
        assert_eq!(multi.open(Some("a")).await.ok().unwrap().label(), "a");
        for name in [None, Some("b")] {
            assert_eq!(multi.open(name).await.err(), Some(OpenError::NotFound));
        }
        server.set_availability(Availability::Unavailable);
        let error = multi.open(Some("a")).await.err();
        assert_eq!(error, Some(OpenError::Unavailable));
    }

    #[tokio::test]
    async fn only_requests_and_part_readers_count_as_use() {
        let server = MemoryServer::new("demo");
        server.set_max_file(1);
        server.put_resource("a.txt", None, "abc");
        let source = MemorySource::single(server.clone());

        let handle = source.open(None).await.ok().unwrap();
        let channel = handle.subscribe(Interest::lists()).await;
        assert_eq!((server.uses(), server.entered()), (0, 0));
        assert!(server.has_subscribers());

        let active = handle.enter();
        let uri = ResourceUri::resource("a.txt").unwrap();
        let resource = active.read(&uri).await.unwrap();
        drop((handle, active, channel));
        assert_eq!((server.uses(), server.entered()), (1, 1));
        assert!(!server.has_subscribers());
        assert_eq!(collect(resource).await.unwrap(), "abc");
        assert_eq!(server.uses(), 0);
    }

    #[tokio::test]
    async fn token_and_identity_come_from_the_server() {
        let server = MemoryServer::new("demo");
        server.set_token(Some(Token::new("s3cret").unwrap()));
        server.set_identity(Identity {
            name: "demo".into(),
            title: "Demo".into(),
            version: "1.2.0".into(),
        });
        let limits = Limits {
            tool_timeout: Duration::from_secs(1),
            tool_max_output: 1024,
        };
        server.set_limits(limits);
        let source = MemorySource::single(server);
        let handle = source.open(None).await.ok().unwrap();
        assert_eq!(handle.token().unwrap().expose(), "s3cret");
        let active = handle.enter();
        assert_eq!(&*active.identity().title, "Demo");
        assert_eq!(active.limits(), limits);
    }

    #[tokio::test]
    async fn items_are_found_by_name() {
        let server = MemoryServer::new("demo");
        server.put_prompt(prompt("b"));
        server.put_prompt(prompt("a"));
        server.put_tool(tool("ping", "ping"));
        let active = open(&MemorySource::single(server.clone())).await;

        assert_eq!(keys(&active.prompts().await.unwrap()), ["a", "b"]);
        let found = active.prompt("a").await.unwrap();
        assert_eq!(found.render(|_| Some("1")).unwrap(), "[1]");
        assert_eq!(active.tool("ping").await.unwrap().name(), "ping");
        assert_eq!(active.prompt("c").await.err(), Some(ItemError::NotFound));
        assert_eq!(active.tool("c").await.err(), Some(ItemError::NotFound));

        server.set_failing(true);
        assert_eq!(active.tools().await.err(), Some(LoadFailed));
        assert_eq!(active.tool("ping").await.err(), Some(ItemError::Failed));
        assert_eq!(active.instructions().await, Err(LoadFailed));
    }

    #[tokio::test]
    async fn large_files_arrive_in_parts_that_can_be_joined() {
        let text = "aé€😀".repeat(PART_MAX / 3);
        let blob: Vec<u8> = (0..=255).cycle().take(PART_MAX * 2 + 1).collect();
        let server = MemoryServer::new("demo");
        server.put_resource("text", None, &text);
        server.put_resource("blob", Some("image/png"), &blob);
        let active = open(&MemorySource::single(server.clone())).await;
        let text_uri = ResourceUri::resource("text").unwrap();
        let blob_uri = ResourceUri::resource("blob").unwrap();

        for max_file in [usize::MAX, PART_MAX] {
            server.set_max_file(max_file);
            let resource = active.read(&text_uri).await.unwrap();
            let in_parts = matches!(resource.body, Body::Parts { .. });
            assert_eq!(in_parts, max_file == PART_MAX);
            assert_eq!(&*resource.mime_type, "text/plain");
            assert_eq!(resource.size, text.len() as u64);
            assert_eq!(collect(resource).await.unwrap(), text);

            let resource = active.read(&blob_uri).await.unwrap();
            assert_eq!(&*resource.mime_type, "image/png");
            assert_eq!(collect(resource).await.unwrap(), STANDARD.encode(&blob));
        }

        let interrupted = active.read(&text_uri).await.unwrap();
        server.set_failing(true);
        assert_eq!(collect(interrupted).await, Err(LoadFailed));
    }

    #[tokio::test]
    async fn skills_appear_as_resources_and_tools() {
        let server = MemoryServer::new("demo");
        server.put_resource("a.md", Some("text/markdown"), "a");
        let files: [(&str, &[u8]); 2] = [("SKILL.md", b"abc"), ("ref/x.md", b"x")];
        server.put_skill(skill("review", "Revisa"), &files);
        let active = open(&MemorySource::single(server.clone())).await;

        assert_eq!(keys(&active.skills().await.unwrap()), ["review"]);
        assert_eq!(
            keys(&active.resources().await.unwrap()),
            ["skill://review/SKILL.md", "wlm://resources/a.md"]
        );
        assert_eq!(
            keys(&active.tools().await.unwrap()),
            [LIST_SKILLS, READ_SKILL]
        );
        let entry = active.skill("review").await.unwrap();
        assert_eq!(
            (&*entry.files[1].path, entry.files[1].size),
            ("ref/x.md", 1)
        );
        assert_eq!(
            entry.files[0].digest.to_string(),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let uri = ResourceUri::skill("review", "ref/x.md").unwrap();
        assert_eq!(
            collect(active.read(&uri).await.unwrap()).await.unwrap(),
            "x"
        );
        assert_eq!(active.skill("x").await.err(), Some(SkillError::NotFound));

        // A tool do usuário vale sobre a automática.
        server.put_tool(tool(LIST_SKILLS, "ls"));
        let found = active.tool(LIST_SKILLS).await.unwrap();
        assert!(matches!(
            found.action(),
            crate::content::model::Action::Command(_)
        ));
        server.remove_tool(LIST_SKILLS);
        server.set_skill_tools(false);
        assert!(active.tools().await.unwrap().items().is_empty());
    }

    #[tokio::test]
    async fn changes_notify_only_the_lists_that_changed() {
        let server = MemoryServer::new("demo");
        let source = MemorySource::single(server.clone());
        let uri = ResourceUri::resource("a.txt").unwrap();
        let interest = Interest {
            uris: vec![uri.clone()],
            ..Interest::lists()
        };
        let handle = source.open(None).await.ok().unwrap();
        let mut channel = handle.subscribe(interest).await;

        server.put_prompt(prompt("a"));
        assert_eq!(channel.next().await, Some(Change::Prompts));
        server.put_resource("a.txt", None, "1");
        assert_eq!(channel.next().await, Some(Change::Resources));
        assert_eq!(channel.next().await, Some(Change::Resource(uri.clone())));
        server.describe_resource("a.txt", Some("A"), None);
        assert_eq!(channel.next().await, Some(Change::Resources));
        // O conteúdo muda, a lista não.
        server.put_resource("a.txt", None, "2");
        assert_eq!(channel.next().await, Some(Change::Resource(uri.clone())));
        server.put_skill(skill("review", "Revisa"), &[("SKILL.md", b"")]);
        assert_eq!(channel.next().await, Some(Change::Tools));
        assert_eq!(channel.next().await, Some(Change::Resources));
        server.remove_skill("review");
        assert_eq!(channel.next().await, Some(Change::Tools));
        assert_eq!(channel.next().await, Some(Change::Resources));
        server.remove_resource("a.txt");
        server.remove_prompt("a");
        assert_eq!(channel.next().await, Some(Change::Resources));
        assert_eq!(channel.next().await, Some(Change::Resource(uri)));
        assert_eq!(channel.next().await, Some(Change::Prompts));

        server.set_availability(Availability::Removed);
        assert_eq!(channel.next().await, None);
        assert_eq!(source.open(None).await.err(), Some(OpenError::NotFound));
    }
}
