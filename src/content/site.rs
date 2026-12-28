//! Pasta montada: escolha do modo, descoberta dos servidores MCP e abertura da
//! pasta de cada um.

use std::{
    cell::Cell,
    ffi::{OsStr, OsString},
    hash::{DefaultHasher, Hash, Hasher},
    io,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::Duration,
};

use super::{
    disk::{Content, DENIED, Dir, DiskError, Found, FoundFile, NO_TARGET, Names, Stamp, Trace},
    guard::Guards,
    model::Limits,
    node::{self, Format, Node},
    report::{Journal, Reports},
};
use crate::{
    config::{Config, Mode},
    observability::log,
};

/// Nome do servidor único, sem `name` em `server.json/yaml`.
const DEFAULT_NAME: &str = "white-label-mcp";
/// Nomes que são rotas do modo único ou do processo (003 RF-10).
const RESERVED_NAMES: [&str; 5] = ["mcp", "sse", "messages", "healthz", "metrics"];
/// Itens de um servidor MCP que decidem o modo (003 RF-07).
const MODE_FILES: [&str; 3] = ["INSTRUCTIONS.md", "tools.json", "tools.yaml"];
const MODE_DIRS: [&str; 4] = ["tools", "skills", "prompts", "resources"];
/// Arquivos centrais de um servidor MCP, em JSON ou YAML.
const CENTRAL: [&str; 3] = ["server", "tools", "resources"];
/// Arquivos que definem o acesso de um servidor MCP.
const SERVER_FILES: [&str; 2] = ["server.json", "server.yaml"];
/// Motivo para ignorar uma pasta (003 RF-10).
const INVALID_NAME: &str = "the folder name is invalid or reserved";
/// Extensões que só valem em minúsculas (003 RF-02).
const EXTENSIONS: [&str; 3] = ["json", "yaml", "yml"];
/// Menor teto de itens por pasta, para caches muito pequenos.
const ITEMS_MIN: usize = 1024;

/// O que vale para todos os servidores MCP do container.
pub struct Site {
    /// Pasta montada, com os links simbólicos resolvidos.
    pub root: PathBuf,
    /// A mesma pelo caminho de `WLM_ROOT`: é o que o autor dos links conhece.
    alias: PathBuf,
    pub multi: bool,
    pub max_file: u64,
    /// Itens de uma lista. Acima disso ela não caberia no cache.
    pub max_items: usize,
    pub limits: Limits,
    pub skill_tools: bool,
    /// Há token global? Só para o aviso de acesso aberto.
    pub global_token: bool,
    pub reports: Reports,
    pub guards: Guards,
    /// Variável de ambiente do processo.
    pub variable: fn(&str) -> Option<OsString>,
}

impl Site {
    /// Escolhe o modo pelos nomes que existem na pasta montada, sem ler nenhum
    /// arquivo, e o registra no log.
    pub fn new(config: &Config) -> io::Result<Self> {
        let context = |error: io::Error| {
            let path = config.root.display();
            io::Error::new(
                error.kind(),
                format!("WLM_ROOT: cannot read {path}: {error}"),
            )
        };
        let root = config.root.canonicalize().map_err(context)?;
        let alias = std::path::absolute(&config.root).map_err(context)?;
        let dir = Dir::open_as(&root, &alias, None).map_err(context)?;
        let (multi, reason, ignored) = match config.mode {
            Mode::Single => (false, "WLM_MODE", Vec::new()),
            Mode::Multi => (true, "WLM_MODE", Vec::new()),
            Mode::Auto => detect_mode(&dir)?,
        };
        log::info("mode")
            .field("mode", if multi { "multi" } else { "single" })
            .field("reason", reason)
            .emit();
        let site = Self {
            root,
            alias,
            multi,
            max_file: config.cache_max_file,
            max_items: usize::try_from(config.cache_max_bytes / 512)
                .unwrap_or(usize::MAX)
                .max(ITEMS_MIN),
            limits: Limits {
                tool_timeout: config.tool_timeout,
                tool_max_output: config.tool_max_output,
            },
            skill_tools: config.skill_tools,
            global_token: config.token.is_some(),
            reports: Reports::default(),
            guards: Guards::default(),
            variable: |name| std::env::var_os(name),
        };
        if multi {
            // Só para os avisos: as pastas são procuradas quando pedidas.
            let _ = site.server_names(&dir);
        }
        for name in ignored {
            site.warn_ignored_folder(&name);
        }
        Ok(site)
    }

    /// Abre a pasta de um servidor MCP. O nome é vazio no modo único e, no modo
    /// vários, precisa ser idêntico ao da pasta (003 RF-06). `label` é o campo
    /// `server` do log.
    pub fn open(
        self: &Arc<Self>,
        name: &str,
        label: &Arc<str>,
        trace: Option<Trace>,
    ) -> Result<Folder, DiskError> {
        self.open_by(name, label, trace, |root| root.find_exact(name))
    }

    /// [`Self::open`] com um nome vindo de [`Self::server_names`]: conferi-lo de
    /// novo poderia custar uma leitura da pasta montada por servidor.
    pub fn open_listed(self: &Arc<Self>, name: &str) -> Result<Folder, DiskError> {
        self.open_by(name, &name.into(), None, |root| root.find(name))
    }

    fn open_by(
        self: &Arc<Self>,
        name: &str,
        label: &Arc<str>,
        trace: Option<Trace>,
        find: impl FnOnce(&Dir) -> Result<Found, DiskError>,
    ) -> Result<Folder, DiskError> {
        // Sem a pasta montada, nada se sabe dos servidores: não é uma remoção.
        let root = Dir::open_as(&self.root, &self.alias, trace).map_err(DiskError::Failed)?;
        let dir = if self.multi {
            let found = find(&root).and_then(Found::dir);
            if matches!(
                found,
                Err(DiskError::Missing | DiskError::Refused(NO_TARGET))
            ) {
                self.guards.folder_missing(name);
            }
            let dir = found?;
            if !name.is_empty() {
                self.journal(label).valid("");
            }
            dir
        } else {
            root.clone()
        };
        Ok(Folder {
            site: Arc::clone(self),
            root,
            dir,
            name: name.into(),
            label: Arc::clone(label),
            has_lost: Cell::new(false),
        })
    }

    pub fn journal<'a>(&'a self, label: &'a str) -> Journal<'a> {
        // No modo único, o nome no log muda quando o arquivo do servidor é lido.
        let server = if self.multi { label } else { "" };
        Journal::new(&self.reports, server, label)
    }

    fn warn_ignored_folder(&self, name: &OsStr) {
        let name = name.to_string_lossy();
        self.journal("")
            .warn("server_ignored", &name, None, INVALID_NAME);
    }

    /// Campo `server` do log antes de o arquivo do servidor ser lido.
    pub fn default_label<'a>(&self, name: &'a str) -> &'a str {
        if self.multi { name } else { DEFAULT_NAME }
    }

    /// Nomes das pastas que são servidores MCP, no modo vários. Avisa das que
    /// têm nome inválido e dos arquivos de servidor na raiz, que não valem para
    /// ninguém (003 RF-10 e RF-19). Uma pasta que não pôde ser aberta também
    /// vem: quem a usar decide o que fazer com a falha.
    pub fn server_names(&self, root: &Dir) -> Result<Vec<String>, DiskError> {
        let journal = self.journal("");
        let mut servers = Vec::new();
        for name in root.names(self.max_items)? {
            let found = root.find(&name);
            if !matches!(found, Ok(Found::Dir(_)))
                && let Some(file) = name.to_str().filter(|it| is_server_file(it))
            {
                let stamp = found.and_then(Found::file).ok().map(|it| it.stamp);
                let reason = "in the multi mode, only the files of each server folder are used";
                journal.warn("root_file_ignored", file, stamp, reason);
                continue;
            }
            match found {
                Ok(Found::Dir(_)) => journal.valid(&name.to_string_lossy()),
                Err(DiskError::Failed(_) | DiskError::Refused(DENIED)) => {}
                // Não se sabe se seria a pasta de um servidor.
                Err(DiskError::Refused(NO_TARGET)) => {
                    journal.invalid(&name.to_string_lossy(), None, NO_TARGET);
                    continue;
                }
                _ => continue,
            }
            match name.to_str() {
                Some(name) if is_server_name(name) => servers.push(name.to_owned()),
                _ => self.warn_ignored_folder(&name),
            }
        }
        Ok(servers)
    }
}

/// Nome de pasta aceito no modo vários (003 RF-10).
pub fn is_server_name(text: &str) -> bool {
    (1..=63).contains(&text.len())
        && text.as_bytes()[0].is_ascii_alphanumeric()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        && !RESERVED_NAMES.contains(&text)
}

/// Arquivo que, em um servidor MCP, teria efeito ou aviso.
fn is_server_file(name: &str) -> bool {
    let is_central = |(stem, extension): (&str, &str)| {
        CENTRAL.contains(&stem)
            && EXTENSIONS
                .iter()
                .any(|it| extension.eq_ignore_ascii_case(it))
    };
    name == "INSTRUCTIONS.md" || name.rsplit_once('.').is_some_and(is_central)
}

/// O modo, o motivo e as pastas com conteúdo que ficam de fora só por causa do
/// nome. Falha se não dá para saber qual é o servidor MCP (003 RF-19).
fn detect_mode(root: &Dir) -> io::Result<(bool, &'static str, Vec<OsString>)> {
    if has_server_items(root) {
        return Ok((false, "the root folder has server files", Vec::new()));
    }
    let names = root.names(usize::MAX).unwrap_or_default();
    let (valid, invalid): (Vec<_>, Vec<_>) = names
        .into_iter()
        .partition(|name| name.to_str().is_some_and(is_server_name));
    let is_server = |name: &OsString| root.find_dir(name).is_ok_and(|dir| has_server_items(&dir));
    let Some(server) = valid.into_iter().find(is_server) else {
        let ignored = invalid.into_iter().filter(is_server).collect();
        return Ok((false, "no folder has server files", ignored));
    };
    // Mesmo quebrado, ele pode ter sido escrito para proteger o acesso.
    let exists = |file: &&str| {
        let found = root.find(file).and_then(Found::file);
        !matches!(found, Err(DiskError::Missing))
    };
    if let Some(file) = SERVER_FILES.into_iter().find(exists) {
        let server = server.to_string_lossy();
        let error = format!(
            "WLM_MODE: the root folder has {file} and the subfolder {server} has server files; \
             set WLM_MODE to single, to use only the root, or to multi, to use only the subfolders"
        );
        return Err(io::Error::new(io::ErrorKind::InvalidInput, error));
    }
    Ok((true, "a subfolder has server files", Vec::new()))
}

/// Só os nomes decidem: um link quebrado é um item inválido, e não um ausente
/// (003 RF-04).
fn has_server_items(dir: &Dir) -> bool {
    MODE_FILES.iter().any(|name| {
        matches!(
            dir.find(name),
            Ok(Found::File(_)) | Err(DiskError::Refused(NO_TARGET))
        )
    }) || MODE_DIRS.iter().any(|name| {
        matches!(
            dir.find_dir(name),
            Ok(_) | Err(DiskError::Refused(NO_TARGET))
        )
    })
}

/// O nome tem uma das extensões aceitas, mas com maiúsculas?
fn has_uppercase_extension(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, extension)| {
        EXTENSIONS
            .iter()
            .any(|it| extension.eq_ignore_ascii_case(it) && extension != *it)
    })
}

/// Varreduras de uma pasta em que algo some a cada uma, contando a primeira.
const SCANS: usize = 3;
/// Espera pela volta do que sumiu: editores e o Git apagam e recriam um arquivo em
/// vez de trocá-lo.
pub const RESCAN_DELAY: Duration = Duration::from_millis(20);

/// Pasta aberta de um servidor MCP, durante uma operação.
pub struct Folder {
    pub site: Arc<Site>,
    root: Dir,
    dir: Dir,
    name: Box<str>,
    label: Arc<str>,
    /// Ver [`Self::rescan`].
    has_lost: Cell<bool>,
}

/// Arquivo achado em uma varredura, ainda não lido.
#[derive(Clone, Debug)]
pub struct Item {
    /// Caminho relativo à pasta do servidor MCP.
    pub file: String,
    pub format: Format,
    /// Versão do arquivo, ou por que ele não pode ser lido.
    pub stamp: Result<Stamp, &'static str>,
}

impl Item {
    pub fn version(&self) -> Option<Stamp> {
        self.stamp.ok()
    }
}

impl Folder {
    /// Nome do servidor MCP quando o arquivo dele não o define.
    pub fn default_name(&self) -> &str {
        self.site.default_label(&self.name)
    }

    /// Nome da pasta do servidor MCP. Vazio no modo único.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Versão da pasta: muda quando um item é criado, renomeado ou apagado nela.
    pub fn stamp(&self) -> Result<Stamp, DiskError> {
        self.dir.stamp()
    }

    /// Pasta real do servidor MCP.
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn journal(&self) -> Journal<'_> {
        self.site.journal(&self.label)
    }

    pub fn root(&self) -> &Dir {
        &self.root
    }

    /// Roda `scan`, que acha arquivos e os lê. Se algum sumiu no meio, espera um
    /// pouco e a roda de novo, como se ela tivesse começado depois: o que foi
    /// apagado não é mais achado, e o que estava em troca é lido.
    ///
    /// `scan` deixa de fora o que sumiu. O resultado da última vez vale assim mesmo:
    /// a ausência não é uma falha, e quem apaga arquivos sem parar não impede a
    /// resposta. O arquivo do servidor não passa por aqui, porque a falta dele
    /// poderia abrir o acesso (005 RF-17).
    pub fn rescan<T>(&self, mut scan: impl FnMut() -> T) -> T {
        for _ in 1..SCANS {
            self.has_lost.set(false);
            let result = scan();
            if !self.has_lost.get() {
                return result;
            }
            self.await_return();
        }
        scan()
    }

    /// Dá tempo para que o que sumiu volte.
    pub fn await_return(&self) {
        #[cfg(test)]
        super::disk::testing::reach(super::disk::testing::Step::Rescan, self.path());
        thread::sleep(RESCAN_DELAY);
    }

    /// Algo que a varredura já tinha achado não existe mais.
    pub fn lose(&self) {
        self.has_lost.set(true);
    }

    /// Subpasta de conteúdo cujos caminhos vêm do cliente (`resources` e
    /// `skills`). Nada fora dela é alcançado por meio dela, nem por links.
    pub fn content(&self, name: &str) -> Result<Dir, DiskError> {
        let found = self.dir.confined().find_dir(name);
        found
            .map(|dir| dir.confined())
            .map_err(|error| self.closed(name, error))
    }

    /// A falha ao abrir ou listar uma pasta de itens. Se ela existe, vale o que
    /// está em cache, e não uma lista vazia ou incompleta: o cliente descartaria
    /// o que já conhece (005 RF-16 e RF-18).
    fn closed(&self, folder: &str, error: DiskError) -> DiskError {
        match error {
            DiskError::Refused(reason) => {
                self.journal().invalid(folder, None, reason);
                DiskError::Closed
            }
            error => self.failed(folder, error),
        }
    }

    /// A pasta `folder` foi listada. Se um erro dela foi corrigido, volta a ser
    /// registrado quando se repetir.
    pub fn listed(&self, folder: &str, dir: &Dir) {
        let journal = self.journal();
        if journal.is_faulty(folder) && dir.check().is_ok() {
            journal.valid(folder);
        }
    }

    /// O mesmo para um arquivo visto em uma varredura de `dir`, a pasta `folder`,
    /// que não o abre.
    pub fn seen(&self, folder: &str, dir: &Dir, path: &str) {
        let journal = self.journal();
        if !journal.has_faults() {
            return;
        }
        let file = format!("{folder}/{path}");
        if journal.is_faulty(&file) && dir.find_file(path).and_then(|it| it.open()).is_ok() {
            journal.valid(&file);
        }
    }

    /// A falha ao procurar um item em `dir`, a pasta `folder` já aberta. Se é a
    /// própria pasta que não dá acesso a eles, o item não tem culpa.
    pub fn explain(&self, folder: &str, dir: &Dir, error: DiskError) -> DiskError {
        match error {
            DiskError::Refused(DENIED) => match dir.check() {
                Err(error) => self.closed(folder, error),
                Ok(()) => DiskError::Refused(DENIED),
            },
            error => error,
        }
    }

    /// Acha um arquivo de definição. `None` se não existir.
    pub fn item(&self, file: &str, format: Format) -> Result<Option<Item>, DiskError> {
        self.item_by(file, format, self.dir.find(file))
    }

    /// [`Self::item`] de um arquivo da pasta `folder` cujo nome vem do cliente e
    /// precisa ser idêntico ao do disco. `known` é o de [`Dir::find_exact_in`].
    pub fn item_exact(
        &self,
        folder: &str,
        name: &str,
        format: Format,
        known: Option<&mut Names>,
    ) -> Result<Option<Item>, DiskError> {
        let base = self.dir.find_dir(folder);
        let found = base.and_then(|base| base.find_exact_in(name, known));
        self.item_by(&format!("{folder}/{name}"), format, found)
    }

    fn item_by(
        &self,
        file: &str,
        format: Format,
        found: Result<Found, DiskError>,
    ) -> Result<Option<Item>, DiskError> {
        let stamp = match found.and_then(Found::file) {
            Ok(found) => Ok(found.stamp),
            Err(DiskError::Missing) => {
                self.journal().valid(file);
                return Ok(None);
            }
            Err(DiskError::Refused(reason)) => {
                if let Some((folder, _)) = file.rsplit_once('/') {
                    // Só depois de uma recusa, para não custar nada no caso comum.
                    match self.dir.find_dir(folder).and_then(|dir| dir.check()) {
                        Ok(()) | Err(DiskError::Missing) => {}
                        Err(error) => return Err(self.closed(folder, error)),
                    }
                }
                Err(reason)
            }
            Err(error) => return Err(self.failed(file, error)),
        };
        let file = file.to_owned();
        Ok(Some(Item {
            file,
            format,
            stamp,
        }))
    }

    /// Acha `<stem>.json` ou `<stem>.yaml`. O JSON vale mesmo que seja inválido
    /// (003 RF-01).
    pub fn definition(&self, stem: &str) -> Result<Option<Item>, DiskError> {
        self.warn_yml(&format!("{stem}.yml"))?;
        let json = self.item(&format!("{stem}.json"), Format::Json)?;
        let yaml = self.item(&format!("{stem}.yaml"), Format::Yaml)?;
        if let (Some(_), Some(yaml)) = (&json, &yaml) {
            let reason = "there is a JSON file with the same name";
            self.journal()
                .warn("yaml_ignored", &yaml.file, yaml.version(), reason);
        }
        Ok(json.or(yaml))
    }

    fn warn_yml(&self, file: &str) -> Result<(), DiskError> {
        if let Some(item) = self.item(file, Format::Yaml)? {
            let reason = "the extension must be .yaml";
            self.journal()
                .warn("yml_ignored", file, item.version(), reason);
        }
        Ok(())
    }

    /// Avisa dos arquivos centrais ignorados por terem a extensão em maiúsculas.
    /// Lista a pasta só quando ela muda: no caso comum, é uma chamada ao sistema.
    pub fn warn_ignored(&self) {
        let journal = self.journal();
        let Ok(stamp) = self.dir.stamp() else { return };
        if !journal.is_new_folder(&self.name, stamp) {
            return;
        }
        let Ok(names) = self.dir.names(self.site.max_items) else {
            return;
        };
        for name in names.iter().filter_map(|name| name.to_str()) {
            let is_central = |(stem, _)| CENTRAL.contains(&stem);
            if !has_uppercase_extension(name) || !name.rsplit_once('.').is_some_and(is_central) {
                continue;
            }
            // Em um volume que não diferencia maiúsculas, como os do macOS e do
            // Windows, o arquivo é achado pelo nome certo, e está em uso.
            let expected = name.to_ascii_lowercase();
            let is_used =
                !names.iter().any(|it| *it == *expected) && self.dir.find(&expected).is_ok();
            if !is_used {
                self.warn_uppercase(name);
            }
        }
    }

    fn warn_uppercase(&self, file: &str) {
        let reason = "the extension must be in lowercase";
        self.journal().warn("extension_ignored", file, None, reason);
    }

    /// Acha as definições de uma pasta, um item por nome, em ordem.
    pub fn definitions(&self, folder: &str) -> Result<Vec<(String, Item)>, DiskError> {
        let mut stems: Vec<String> = Vec::new();
        let names = self.file_names(folder)?;
        for name in &names {
            let stem = [".json", ".yaml", ".yml"]
                .iter()
                .find_map(|suffix| name.strip_suffix(suffix));
            if let Some(stem) = stem {
                stems.push(stem.to_owned());
            } else if has_uppercase_extension(name) {
                self.warn_uppercase(&format!("{folder}/{name}"));
            }
        }
        stems.sort_unstable();
        stems.dedup();
        let mut items = Vec::new();
        for stem in stems {
            let item = self.definition(&format!("{folder}/{stem}"))?;
            // Os nomes estão em ordem.
            let is_listed = |it: &str| names.binary_search(&format!("{stem}.{it}")).is_ok();
            let has_lost = match &item {
                // O JSON que o escondia pode estar em troca.
                Some(item) => item.format != Format::Json && is_listed("json"),
                // Só com o `.yml`, que não vale, nada sumiu.
                None => is_listed("json") || is_listed("yaml"),
            };
            if has_lost {
                self.lose();
            }
            items.extend(item.map(|item| (stem, item)));
        }
        Ok(items)
    }

    /// Nomes em uma pasta de definições. Vazio se ela não existir; falha se não
    /// puder ser lida ou se passar de [`Site::max_items`].
    pub fn file_names(&self, folder: &str) -> Result<Vec<String>, DiskError> {
        match self.dir.find_dir(folder) {
            Ok(dir) => self.names_in(folder, &dir),
            Err(DiskError::Missing) => Ok(Vec::new()),
            Err(error) => Err(self.closed(folder, error)),
        }
    }

    /// [`Self::file_names`] de `dir`, a pasta `folder` já aberta.
    pub fn names_in(&self, folder: &str, dir: &Dir) -> Result<Vec<String>, DiskError> {
        let names = match dir.names(self.site.max_items) {
            Ok(names) => names,
            // Removida depois de aberta: pode estar em troca.
            Err(DiskError::Missing) => {
                self.lose();
                return Ok(Vec::new());
            }
            Err(error) => return Err(self.closed(folder, error)),
        };
        self.listed(folder, dir);
        let texts = names.into_iter().filter_map(|name| {
            let text = name.to_str().map(str::to_owned);
            if text.is_none() {
                let file = format!("{folder}/{}", name.to_string_lossy());
                self.journal().invalid(&file, None, "the name is not UTF-8");
            }
            text
        });
        Ok(texts.collect())
    }

    /// Lê um arquivo de definição como texto. O erro interno é o motivo para o
    /// item ficar fora do ar, com a versão lida. [`DiskError::Missing`] se ele sumiu
    /// depois de achado; ver [`Self::rescan`].
    pub fn read_text(&self, item: &Item) -> Result<TextResult, DiskError> {
        self.read_found(item, self.dir.find_file(&item.file))
    }

    /// [`Self::read_text`] só da versão de `item`. Se há outra no lugar, ou se ela
    /// muda durante a leitura, é como se o arquivo tivesse sumido.
    pub fn read_version(&self, item: &Item) -> Result<TextResult, DiskError> {
        let found = self.dir.find_file(&item.file);
        self.read_found(item, found.map(|file| file.only(item.version())))
    }

    /// [`Self::read_text`] de um arquivo achado a partir de outro limite.
    pub fn read_found(
        &self,
        item: &Item,
        found: Result<FoundFile, DiskError>,
    ) -> Result<TextResult, DiskError> {
        let invalid = |stamp, reason: String| Ok(Err((stamp, reason)));
        if let Err(reason) = item.stamp {
            return invalid(None, reason.to_owned());
        }
        match found.and_then(|file| file.read(self.site.max_file)) {
            Ok(Content::Whole(bytes, stamp)) => match String::from_utf8(bytes) {
                Ok(mut text) => {
                    if text.starts_with('\u{feff}') {
                        text.remove(0);
                    }
                    Ok(Ok((text, stamp)))
                }
                Err(_) => invalid(Some(stamp), "the file is not UTF-8 text".to_owned()),
            },
            Ok(Content::TooLarge(stamp)) => invalid(
                Some(stamp),
                "the file is larger than WLM_CACHE_MAX_FILE".to_owned(),
            ),
            Err(DiskError::Refused(reason)) => invalid(None, reason.to_owned()),
            Err(DiskError::Missing) => {
                self.lose();
                Err(DiskError::Missing)
            }
            Err(error) => Err(self.failed(&item.file, error)),
        }
    }

    /// Lê e interpreta um arquivo JSON ou YAML.
    pub fn read_node(&self, item: &Item) -> Result<NodeResult, DiskError> {
        Ok(self.read_text(item)?.and_then(|(text, stamp)| {
            let node = node::parse(item.format, &text);
            node.map(|node| (node, stamp))
                .map_err(|reason| (Some(stamp), reason))
        }))
    }

    /// Registra a falha e a devolve.
    pub fn failed(&self, file: &str, error: DiskError) -> DiskError {
        self.journal().disk(file, None, &error);
        error
    }
}

/// Motivo de um item estar fora do ar e a versão do arquivo.
pub type Invalid = (Option<Stamp>, String);
type TextResult = Result<(String, Stamp), Invalid>;
type NodeResult = Result<(Node, Stamp), Invalid>;

/// Resumo de tudo o que uma varredura viu. Muda se algum arquivo mudar.
pub fn signature(seen: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    seen.hash(&mut hasher);
    hasher.finish()
}

/// [`signature`] de itens achados.
pub fn items_signature<'a>(items: impl IntoIterator<Item = &'a Item>) -> u64 {
    let seen: Vec<_> = items.into_iter().map(|it| (&it.file, it.stamp)).collect();
    signature(seen)
}

#[cfg(test)]
pub(crate) mod testing {
    //! Pasta de conteúdo temporária, para os testes de `content` e `cache`.

    use std::{fs, os::unix::fs::symlink, time::Duration};

    use tempfile::TempDir;

    use super::*;

    pub struct TestFolder {
        root: TempDir,
        pub site: Arc<Site>,
        name: &'static str,
    }

    pub fn config(root: &Path, variables: &[(&str, &str)]) -> Config {
        Config::from_lookup(|name| {
            if name == "WLM_ROOT" {
                return Some(root.into());
            }
            let found = variables.iter().find(|(variable, _)| *variable == name);
            found.map(|(_, value)| value.into())
        })
        .unwrap()
    }

    pub fn write(root: &Path, path: &str, bytes: impl AsRef<[u8]>) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let partial = path.with_file_name(".partial");
        fs::write(&partial, bytes).unwrap();
        fs::rename(partial, path).unwrap();
    }

    impl TestFolder {
        pub fn new(files: &[(&str, &str)]) -> Self {
            Self::with(files, &[("WLM_MODE", "single")])
        }

        pub fn with(files: &[(&str, &str)], variables: &[(&str, &str)]) -> Self {
            let root = TempDir::new().unwrap();
            for (path, text) in files {
                write(root.path(), path, text);
            }
            let mut site = Site::new(&config(root.path(), variables)).unwrap();
            // O ambiente dos testes não pode ser alterado: `TOKEN_*` existem.
            site.variable = |name| match name.starts_with("TOKEN_") {
                true => Some("t0ken".into()),
                false => std::env::var_os(name),
            };
            Self {
                root,
                site: Arc::new(site),
                name: "",
            }
        }

        pub fn named(mut self, name: &'static str) -> Self {
            self.name = name;
            self
        }

        pub fn path(&self) -> &Path {
            self.root.path()
        }

        pub fn open(&self) -> Folder {
            self.site
                .open(self.name, &"test".into(), None)
                .ok()
                .unwrap()
        }

        pub fn write(&self, path: &str, bytes: impl AsRef<[u8]>) {
            // Mesmo em sistemas com relógio de baixa resolução, outra versão.
            std::thread::sleep(Duration::from_millis(5));
            write(self.path(), path, bytes);
        }

        pub fn link(&self, target: impl AsRef<Path>, path: &str) {
            let path = self.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            symlink(target, path).unwrap();
        }

        /// Avisos registrados desde a última chamada.
        pub fn log(&self) -> Vec<String> {
            std::mem::take(&mut self.site.reports.emitted.lock().unwrap())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::*, *};

    fn mode(files: &[(&str, &str)]) -> bool {
        TestFolder::with(files, &[]).site.multi
    }

    #[test]
    fn mode_is_chosen_by_the_names_in_the_folder() {
        // Ramo 1: cada item na raiz, mesmo com servidores em subpastas.
        for item in [
            "INSTRUCTIONS.md",
            "tools.json",
            "tools.yaml",
            "tools/x",
            "skills/x",
            "prompts/x",
            "resources/x",
        ] {
            assert!(!mode(&[(item, ""), ("acme/INSTRUCTIONS.md", "")]), "{item}");
        }
        // Ramo 2.
        for item in ["acme/INSTRUCTIONS.md", "acme/tools.json", "acme/prompts/x"] {
            assert!(mode(&[(item, "")]), "{item}");
        }
        // Ramo 3.
        assert!(!mode(&[]));
        assert!(!mode(&[("acme/readme.txt", ""), ("notes", "")]));
        // Nem ocultos, nem nomes inválidos, nem arquivo no lugar de pasta.
        assert!(!mode(&[(".acme/tools.json", ""), ("mcp/tools.json", "")]));
        assert!(!mode(&[("acme/tools", "")]));
    }

    /// 003 RF-19: adivinhar poderia abrir as subpastas, que o token da raiz não
    /// protege. Um link quebrado é um arquivo inválido, e não um ausente.
    #[test]
    fn ambiguous_root_prevents_the_startup() {
        let site = |folder: &TestFolder, variables| {
            Site::new(&config(folder.path(), variables)).map(|it| it.multi)
        };
        let acme = ("acme/tools/x", "");
        for (file, is_link) in [
            ("server.yaml", false),
            ("server.json", false),
            ("server.yaml", true),
        ] {
            let folder = TestFolder::new(&[acme]);
            if is_link {
                folder.link("none", file);
            } else {
                folder.write(file, "");
            }
            let error = site(&folder, &[]).unwrap_err().to_string();
            for expected in ["WLM_MODE", file, "acme"] {
                assert!(error.contains(expected), "{expected}: {error}");
            }
            assert!(site(&folder, &[("WLM_MODE", "multi")]).unwrap());
            assert!(!site(&folder, &[("WLM_MODE", "single")]).unwrap());
            // Com conteúdo na raiz, ela é um servidor, e as subpastas não abrem.
            folder.write("tools.yaml", "");
            assert!(!site(&folder, &[]).unwrap());
        }
        // Sem uma pasta de servidor, não há dúvida.
        assert!(!mode(&[
            ("server.yaml", ""),
            ("acme/x", ""),
            ("mcp/tools/x", "")
        ]));
    }

    #[test]
    fn files_ignored_in_the_root_are_cited_once() {
        let files = [
            ("server.yaml", ""),
            ("server.yml", ""),
            ("tools.json", ""),
            ("resources.YAML", ""),
            ("INSTRUCTIONS.md", ""),
            ("README.md", ""),
            ("server.txt", ""),
            ("acme/server.yaml", ""),
        ];
        let folder = TestFolder::with(&files, &[("WLM_MODE", "multi")]);
        let mut log = folder.log();
        log.sort_unstable();
        let expected = [
            "INSTRUCTIONS.md",
            "resources.YAML",
            "server.yaml",
            "server.yml",
            "tools.json",
        ];
        assert_eq!(log.len(), expected.len(), "{log:?}");
        for (line, file) in log.iter().zip(expected) {
            assert!(
                line.starts_with(&format!("root_file_ignored {file}: ")),
                "{line}"
            );
        }
        let root = Dir::open(folder.path(), None).unwrap();
        folder.site.server_names(&root).unwrap();
        assert!(folder.log().is_empty());
    }

    #[test]
    fn folders_with_only_invalid_names_are_cited() {
        let bad = [("a b/tools/x", ""), ("mcp/prompts/x", ""), ("notes/x", "")];
        let folder = TestFolder::with(&bad, &[]);
        assert!(!folder.site.multi);
        let log = folder.log();
        assert_eq!(log.len(), 2, "{log:?}");
        assert!(log[0].starts_with("server_ignored a b: "));
        assert!(log[1].starts_with("server_ignored mcp: "));
        // Um servidor na raiz ou o modo escolhido explicam as subpastas.
        for (files, variables) in [
            (vec![bad[0], ("tools/x", "")], vec![]),
            (vec![bad[0]], vec![("WLM_MODE", "single")]),
        ] {
            assert!(TestFolder::with(&files, &variables).log().is_empty());
        }
    }

    /// 003 RF-04: o autor escreve o caminho que conhece, e não o real.
    #[test]
    fn links_may_use_the_path_of_the_configuration() {
        let outside = TestFolder::new(&[("secret", "s")]);
        let real = TestFolder::new(&[
            ("tools/a", "x"),
            ("acme/resources/a", "x"),
            ("acme/resources/deep/b", "x"),
            ("acme/prompts/p", "x"),
        ]);
        let place = tempfile::TempDir::new().unwrap();
        let root = place.path().join("content");
        std::os::unix::fs::symlink(real.path(), &root).unwrap();
        real.link(root.join("tools/a"), "acme/file");
        real.link(root.join("acme/resources/a"), "acme/resources/inside");
        real.link(root.join("acme/resources/deep/b"), "acme/resources/deep/c");
        real.link(root.join("acme/prompts/p"), "acme/resources/sibling");
        real.link(root.join("../secret"), "acme/up");
        real.link(outside.path().join("secret"), "acme/out");
        let site = Arc::new(Site::new(&config(&root, &[("WLM_MODE", "multi")])).unwrap());
        let folder = site.open("acme", &"acme".into(), None).ok().unwrap();
        assert!(folder.dir.find_file("file").is_ok());
        for name in ["up", "out"] {
            assert!(folder.dir.find_file(name).is_err(), "{name}");
        }
        let resources = folder.content("resources").unwrap();
        assert!(resources.find_file("inside").is_ok());
        assert!(resources.find_file("deep/c").is_ok());
        let deep = resources.find_dir("deep").unwrap().confined();
        assert!(deep.find_file("c").is_ok());
        // `resources/` continua sendo o limite.
        assert!(matches!(
            resources.find_file("sibling"),
            Err(DiskError::Refused(_))
        ));
    }

    /// No modo único, o campo `server` do log muda na primeira leitura.
    #[test]
    fn warnings_do_not_repeat_when_the_label_changes() {
        let folder = TestFolder::new(&[
            ("server.json", "{}"),
            ("server.yaml", ""),
            ("server.yml", ""),
        ]);
        for label in ["white-label-mcp", "acme"] {
            let open = folder.site.open("", &label.into(), None).ok().unwrap();
            open.definition("server").unwrap();
        }
        let log = folder.log();
        assert_eq!(log.len(), 2, "{log:?}");
    }

    /// 003 RF-04 e RF-07: um link quebrado conta pelo nome, como o arquivo que ele
    /// seria.
    #[test]
    fn broken_links_count_for_the_mode() {
        let detect = |links: &[&str], files: &[(&str, &str)]| {
            let folder = TestFolder::new(files);
            for link in links {
                folder.link("none", link);
            }
            let site = Site::new(&config(folder.path(), &[])).unwrap();
            site.multi
        };
        let acme = [("acme/tools/x", "")];
        assert!(!detect(&["server.yaml"], &[]));
        for name in ["tools.json", "INSTRUCTIONS.md", "prompts"] {
            assert!(!detect(&[name], &acme), "{name}");
            assert!(detect(&[&format!("acme/{name}")], &[]), "{name}");
        }
        assert!(!detect(&["acme"], &[]));
    }

    #[test]
    fn variable_decides_the_mode() {
        let files = [("tools.json", ""), ("acme/tools.json", "")];
        assert!(
            TestFolder::with(&files, &[("WLM_MODE", "multi")])
                .site
                .multi
        );
        assert!(
            !TestFolder::with(&files[1..], &[("WLM_MODE", "single")])
                .site
                .multi
        );
        let missing = config(Path::new("/nonexistent/wlm"), &[]);
        let error = Site::new(&missing).err().unwrap().to_string();
        assert!(error.contains("/nonexistent/wlm"), "{error}");
    }

    #[test]
    fn server_names_follow_the_spec() {
        for name in ["a", "Acme_1.2-x", "0", &"a".repeat(63)] {
            assert!(is_server_name(name), "{name}");
        }
        let long = "a".repeat(64);
        for name in ["", ".a", "-a", "a b", "á", "a/b", &long]
            .iter()
            .chain(&RESERVED_NAMES)
        {
            assert!(!is_server_name(name), "{name}");
        }
        let files = [("ok/x", ""), ("bad name/x", ""), ("sse/x", ""), ("f", "")];
        let folder = TestFolder::with(&files, &[("WLM_MODE", "multi")]);
        let log = folder.log();
        assert_eq!(log.len(), 2, "{log:?}");
        assert!(log.iter().all(|line| line.starts_with("server_ignored")));
        let root = Dir::open(folder.path(), None).unwrap();
        assert_eq!(folder.site.server_names(&root).unwrap(), ["ok"]);
        assert!(folder.log().is_empty());
    }

    #[test]
    fn json_wins_and_yml_is_ignored_with_one_warning() {
        let folder = TestFolder::new(&[("a.json", "{"), ("a.yaml", "x: 1"), ("a.yml", "")]);
        for _ in 0..2 {
            let item = folder.open().definition("a").unwrap().unwrap();
            assert_eq!(item.file, "a.json");
            assert!(folder.open().read_node(&item).unwrap().is_err());
        }
        let log = folder.log();
        assert_eq!(log.len(), 2, "{log:?}");
        assert!(log[0].starts_with("yml_ignored a.yml"));
        assert!(log[1].starts_with("yaml_ignored a.yaml"));

        let folder = TestFolder::new(&[("a.yml", "")]);
        assert!(folder.open().definition("a").unwrap().is_none());
    }

    #[test]
    fn definition_files_are_checked_before_use() {
        let folder = TestFolder::with(
            &[("large", &"x".repeat(1025)), ("bom", "\u{feff}x")],
            &[("WLM_MODE", "single"), ("WLM_CACHE_MAX_FILE", "1KiB")],
        );
        folder.write("binary", [0xff, 0xfe]);
        folder.link("/etc/hosts", "outside");
        let read = |file: &str| {
            let open = folder.open();
            let item = open.item(file, Format::Yaml).unwrap().unwrap();
            open.read_text(&item).unwrap()
        };
        assert!(read("large").unwrap_err().1.contains("WLM_CACHE_MAX_FILE"));
        assert!(read("binary").unwrap_err().1.contains("UTF-8"));
        assert!(read("outside").unwrap_err().1.contains("link"));
        assert_eq!(read("bom").unwrap().0, "x");
        assert!(folder.open().item("none", Format::Yaml).unwrap().is_none());
    }
}
