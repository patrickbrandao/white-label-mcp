//! Arquivos publicados: `resources/`, `resources.json/yaml` e a leitura de
//! qualquer arquivo por URI.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind,
    os::unix::fs::FileExt,
    sync::Arc,
    time::{Duration, Instant},
};

use super::{
    disk::{Content, DENIED, Dir, DiskError, FoundFile, Names, Stamp, existing},
    model::{List, ResourceInfo, Revision, SKILL_FILE},
    node::{Fields, Node},
    site::{Folder, items_signature, signature as summary},
    skills::{Skills, skill_dir},
    source::{Encoding, PART_MAX},
    tree,
    uri::ResourceUri,
};

/// Nome da pasta e do arquivo com as descrições.
const NAME: &str = "resources";
const SKILLS: &str = "skills";
const MARKDOWN: &str = "text/markdown";
/// Tempo de disco de cada etapa ao percorrer um arquivo grande.
const STEP_TIME: Duration = Duration::from_millis(10);
/// Tentativas quando o arquivo muda durante a leitura.
const TRIES: usize = 3;

// --- Descrições --------------------------------------------------------------

/// Conteúdo de `resources.json/yaml`.
#[derive(Debug, Default)]
pub struct Meta {
    pub(super) entries: BTreeMap<Box<str>, Description>,
    pub(super) file: Option<Box<str>>,
    stamp: Option<Stamp>,
    signature: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Description {
    pub title: Option<Box<str>>,
    pub description: Option<Box<str>>,
    pub mime_type: Option<Box<str>>,
}

pub fn load_meta(folder: &Folder, previous: Option<&Meta>) -> Result<Meta, DiskError> {
    folder.rescan(|| load_meta_once(folder, previous))
}

fn load_meta_once(folder: &Folder, previous: Option<&Meta>) -> Result<Meta, DiskError> {
    let found = match folder.definition(NAME)? {
        Some(item) => existing(folder.read_node(&item))?.map(|read| (item, read)),
        None => None,
    };
    let (item, read) = found.unzip();
    let mut entries = BTreeMap::new();
    let mut stamp = None;
    if let (Some(item), Some(read)) = (&item, read) {
        let journal = folder.journal();
        let parsed = read.and_then(|(node, stamp)| match parse_meta(node) {
            Ok(parsed) => Ok((parsed, stamp)),
            Err(reason) => Err((Some(stamp), reason)),
        });
        let old = previous.filter(|it| it.file.as_deref() == Some(&*item.file));
        match parsed {
            Ok((parsed, read)) => {
                stamp = Some(read);
                if parsed.iter().all(|(_, result)| result.is_ok()) {
                    journal.valid(&item.file);
                }
                for (path, result) in parsed {
                    let kept = || old.and_then(|it| it.entries.get(&path)).cloned();
                    let description = result
                        .map_err(|reason| journal.invalid(&item.file, stamp, &reason))
                        .ok()
                        .or_else(kept);
                    if let Some(description) = description {
                        entries.insert(path, description);
                    }
                }
            }
            Err((read, reason)) => {
                stamp = read;
                journal.invalid(&item.file, stamp, &reason);
                entries = old.map(|it| it.entries.clone()).unwrap_or_default();
            }
        }
    }
    Ok(Meta {
        entries,
        stamp,
        signature: items_signature(&item),
        file: item.map(|it| it.file.into()),
    })
}

type ParsedMeta = Vec<(Box<str>, Result<Description, String>)>;

fn parse_meta(node: Node) -> Result<ParsedMeta, String> {
    let mut fields = Fields::new(node, "")?;
    let Some(Node::Map(entries)) = fields.take(NAME) else {
        return Err("the file must have fields in resources".to_owned());
    };
    fields.finish()?;
    let entries = entries.into_iter().map(|(path, node)| {
        let description = parse_description(&path, node);
        (path.into(), description)
    });
    Ok(entries.collect())
}

fn parse_description(path: &str, node: Node) -> Result<Description, String> {
    let mut fields = Fields::new(node, format!("resources.{path}"))?;
    let mime_type = |text: &str| {
        let is_valid = text.split_once('/').is_some_and(|(kind, subtype)| {
            !kind.is_empty() && !subtype.is_empty() && !text.contains(char::is_control)
        });
        (is_valid && text.is_ascii())
            .then(|| text.into())
            .ok_or_else(|| "must be a type such as text/plain".to_owned())
    };
    let description = Description {
        title: fields.text("title")?.map(Into::into),
        description: fields.text("description")?.map(Into::into),
        mime_type: fields.parsed("mimeType", mime_type)?,
    };
    fields.finish()?;
    Ok(description)
}

impl Meta {
    pub fn is_current(&self, folder: &Folder) -> Result<bool, DiskError> {
        Ok(meta_signature(folder)? == self.signature)
    }
}

/// Resumo de `resources.json/yaml` como está no disco.
pub fn meta_signature(folder: &Folder) -> Result<u64, DiskError> {
    Ok(items_signature(&folder.definition(NAME)?))
}

/// Tipo de um arquivo (007 RF-07). `None` quando só o conteúdo o diria. As
/// descrições são só de `resources/`; para um arquivo de skill, `meta` é `None`.
pub fn mime_type<'a>(path: &str, meta: Option<&'a Meta>) -> Option<&'a str> {
    let entry = meta.and_then(|it| it.entries.get(path));
    let declared = entry.and_then(|it| it.mime_type.as_deref());
    declared.or_else(|| known_type(path))
}

// --- Lista -------------------------------------------------------------------

/// Lista de resources, com o que ela usou de outros arquivos.
#[derive(Debug)]
pub struct Resources {
    pub list: Arc<List<ResourceInfo>>,
    /// Os que estão na lista só porque a versão anterior está em cache.
    pub(super) held: Box<[Arc<ResourceUri>]>,
    skills: Revision,
    meta: u64,
    signature: u64,
}

impl Resources {
    /// A lista foi montada com estas skills e descrições?
    pub fn used(&self, skills: &Skills, meta: &Meta) -> bool {
        self.skills == skills.list.revision() && self.meta == meta.signature
    }

    pub fn signature(&self) -> u64 {
        self.signature
    }

    /// Resources no ar com uma versão que só existe em cache.
    pub fn held(&self) -> &[Arc<ResourceUri>] {
        &self.held
    }
}

/// Resumo dos nomes em `resources/` como estão no disco. O conteúdo não conta:
/// ele não muda a lista.
pub fn signature(folder: &Folder) -> Result<u64, DiskError> {
    Ok(summary(paths(folder)?))
}

/// Caminhos em `resources/`.
#[derive(Default, Hash)]
struct Paths {
    found: Vec<String>,
    /// O que existe, mas não pode ser publicado.
    broken: BTreeSet<String>,
}

fn paths(folder: &Folder) -> Result<Paths, DiskError> {
    let mut paths = Paths::default();
    let mut denied = Vec::new();
    let journal = folder.journal();
    let walked = folder.content(NAME).and_then(|dir| {
        let room = tree::Room {
            files: folder.site.max_items,
            folders: None,
        };
        let is_whole = tree::walk(
            &dir,
            room,
            &mut |path, file| {
                if file.is_denied() {
                    journal.invalid(&format!("{NAME}/{path}"), None, DENIED);
                    denied.push(path.to_owned());
                    return;
                }
                folder.seen(NAME, &dir, path);
                paths.found.push(path.to_owned());
            },
            &mut |path, reason| {
                journal.invalid(&format!("{NAME}/{path}"), None, reason);
                paths.broken.insert(path.to_owned());
            },
        );
        // A própria pasta também pode ter sumido, depois de aberta.
        if matches!(is_whole, Ok(false) | Err(DiskError::Missing)) {
            folder.lose();
        }
        is_whole?;
        folder.listed(NAME, &dir);
        Ok(())
    });
    paths.broken.extend(denied);
    match walked {
        Ok(()) | Err(DiskError::Missing) => Ok(paths),
        // Uma lista parcial faria o cliente descartar o que já conhece.
        Err(error) => Err(folder.failed(NAME, error)),
    }
}

impl Paths {
    /// O que estava na lista anterior e agora está quebrado, ou em uma subpasta
    /// que não pode ser lida, continua nela se ainda puder ser entregue (005 RF-15
    /// e RF-16). Devolve o que foi mantido.
    fn keep(
        &mut self,
        previous: &Resources,
        is_served: impl Fn(&Arc<ResourceUri>) -> bool,
    ) -> Box<[Arc<ResourceUri>]> {
        if self.broken.is_empty() {
            return Box::default();
        }
        let uris = previous.list.items().iter();
        let (paths, held): (Vec<_>, Vec<_>) = uris
            .filter_map(|it| {
                let uri = ResourceUri::parse(&it.uri)?;
                let path = match &uri {
                    ResourceUri::Resource { path } if self.is_broken(path) => path.to_string(),
                    _ => return None,
                };
                Some((path, Arc::new(uri)))
            })
            .filter(|(_, uri)| is_served(uri))
            .unzip();
        self.found.extend(paths);
        held.into()
    }

    /// O arquivo, ou uma pasta acima dele, não pode ser publicado?
    fn is_broken(&self, path: &str) -> bool {
        let ends = path.match_indices('/').map(|(end, _)| end);
        let mut ancestors = ends.chain([path.len()]).map(|end| &path[..end]);
        ancestors.any(|it| self.broken.contains(it))
    }
}

/// Monta a lista.
///
/// `is_served` diz se a versão em cache de um arquivo pode ser entregue. Se ele
/// quebrou, é a que um pedido recebe, e ele continua na lista (005 RF-16). Sem
/// ela, sai, porque não poderia ser lido (005 RF-15).
pub fn load(
    folder: &Folder,
    previous: Option<&Resources>,
    skills: &Skills,
    meta: &Meta,
    is_served: impl Fn(&Arc<ResourceUri>) -> bool,
) -> Result<Resources, DiskError> {
    let mut paths = folder.rescan(|| paths(folder))?;
    let signature = summary(&paths);
    let held = previous.map_or_else(Box::default, |it| paths.keep(it, is_served));
    let mut infos = Vec::with_capacity(paths.found.len() + skills.list.items().len());
    let mut unused: BTreeSet<&str> = meta.entries.keys().map(|path| &**path).collect();
    for path in std::mem::take(&mut paths.found) {
        let Some(uri) = ResourceUri::resource(&path) else {
            let reason = "the path is too long";
            folder.journal().invalid(&path, None, reason);
            continue;
        };
        unused.remove(&*path);
        let entry = meta.entries.get(&*path).cloned().unwrap_or_default();
        infos.push(Arc::new(ResourceInfo {
            uri: uri.to_string().into(),
            title: entry.title,
            description: entry.description,
            mime_type: mime_type(&path, Some(meta)).map(Into::into),
            name: path.into(),
        }));
    }
    // O arquivo quebrado existe, e o erro dele já foi registrado.
    for path in unused.into_iter().filter(|it| !paths.is_broken(it)) {
        let file = meta.file.as_deref().unwrap_or(NAME);
        let reason = format!("there is no resource {path:?}");
        let journal = folder.journal();
        journal.warn("resource_missing", file, meta.stamp, &reason);
    }
    for skill in skills.list.items() {
        let Some(uri) = ResourceUri::skill(&skill.name, SKILL_FILE) else {
            continue;
        };
        infos.push(Arc::new(ResourceInfo {
            uri: uri.to_string().into(),
            name: skill.name.clone(),
            title: None,
            description: Some(skill.description.clone()),
            mime_type: Some(MARKDOWN.into()),
        }));
    }
    Ok(Resources {
        list: Arc::new(List::new(infos)),
        held,
        skills: skills.list.revision(),
        meta: meta.signature,
        signature,
    })
}

// --- Conteúdo ----------------------------------------------------------------

/// Arquivo publicado.
#[derive(Clone, Debug)]
pub struct File {
    pub stamp: Stamp,
    pub body: FileBody,
    /// O arquivo cabe no cache, mas faltou espaço: é enviado do disco, e a partir
    /// deste momento vale tentar guardá-lo de novo.
    pub retry_at: Option<tokio::time::Instant>,
}

impl File {
    fn new(stamp: Stamp, body: FileBody) -> Self {
        Self {
            stamp,
            body,
            retry_at: None,
        }
    }

    /// O mesmo arquivo sem o conteúdo, para ser enviado em partes.
    pub fn without_content(&self, retry_at: tokio::time::Instant) -> Self {
        let encoding = match &self.body {
            FileBody::Text(_) => Encoding::Text,
            FileBody::Blob(_) => Encoding::Blob,
            FileBody::Large(encoding) => *encoding,
        };
        Self {
            stamp: self.stamp,
            body: FileBody::Large(encoding),
            retry_at: Some(retry_at),
        }
    }
}

#[derive(Clone, Debug)]
pub enum FileBody {
    Text(Arc<str>),
    Blob(Arc<[u8]>),
    /// Sem lugar no cache: só o formato fica guardado.
    Large(Encoding),
}

/// Acha o arquivo de uma URI, sem sair de `resources/` nem de `skills/`. O
/// caminho precisa ser idêntico ao do disco, que é o das listas.
fn find(
    folder: &Folder,
    uri: &ResourceUri,
    known: Option<&mut Names>,
) -> Result<FoundFile, DiskError> {
    find_by(folder, uri, |dir, path| {
        dir.find_exact_in(path, known)?.file()
    })
}

/// [`find`] para continuar a leitura de um arquivo achado por ela: conferir o
/// nome a cada parte poderia custar uma leitura de pasta.
fn find_again(folder: &Folder, uri: &ResourceUri) -> Result<FoundFile, DiskError> {
    find_by(folder, uri, |dir, path| dir.find_file(path))
}

fn find_by(
    folder: &Folder,
    uri: &ResourceUri,
    file: impl FnOnce(&Dir, &str) -> Result<FoundFile, DiskError>,
) -> Result<FoundFile, DiskError> {
    match uri {
        ResourceUri::Resource { path } => {
            let base = folder.content(NAME)?;
            file(&base, path).map_err(|error| folder.explain(NAME, &base, error))
        }
        ResourceUri::Skill { name, path } => file(&skill_dir(folder, name)?, path),
    }
}

/// Versão atual do arquivo. `None` se não puder ser lido.
pub fn stamp(folder: &Folder, uri: &ResourceUri) -> Result<Option<Stamp>, DiskError> {
    stamp_in(folder, uri, None)
}

/// [`stamp`] em uma checagem de muitos arquivos.
pub fn stamp_in(
    folder: &Folder,
    uri: &ResourceUri,
    known: Option<&mut Names>,
) -> Result<Option<Stamp>, DiskError> {
    match find(folder, uri, known) {
        Ok(file) => Ok(Some(file.stamp)),
        Err(DiskError::Missing | DiskError::Refused(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Resultado de uma etapa de leitura.
#[derive(Debug)]
pub enum Progress<T> {
    /// `None` se o item não existir ou não puder ser lido.
    Done(Option<T>),
    /// Falta ler mais: chame de novo.
    More,
}

/// Leitura de um arquivo publicado.
///
/// Saber se um arquivo grande é texto exige percorrê-lo inteiro (007 RF-08), o
/// que pode levar segundos. Por isso a leitura é feita em etapas curtas, para
/// que outras leituras usem o disco entre elas.
pub struct FileLoad {
    uri: Arc<ResourceUri>,
    scan: Option<Scan>,
    /// Vezes em que o arquivo mudou ou sumiu no meio.
    changes: usize,
}

/// Arquivo grande já percorrido até `position`, sem nada que não seja UTF-8.
#[derive(Clone, Copy)]
struct Scan {
    stamp: Stamp,
    position: u64,
}

impl FileLoad {
    pub fn new(uri: Arc<ResourceUri>) -> Self {
        Self {
            uri,
            scan: None,
            changes: 0,
        }
    }

    /// Trabalha por cerca de [`STEP_TIME`]. Depois de um erro, não chame de novo.
    ///
    /// Um arquivo de `resources/` que existe, mas não pode mais ser lido, mantém
    /// a versão `previous` (005 RF-16). O de uma skill, não: o digest dele já saiu
    /// da skill (007 RF-14).
    pub fn step(
        &mut self,
        folder: &Folder,
        previous: Option<&File>,
    ) -> Result<Progress<File>, DiskError> {
        self.advance(folder).or_else(|error| {
            if folder.journal().disk(&file_label(&self.uri), None, &error) {
                return Err(error);
            }
            let is_kept = |it: &&File| {
                matches!(error, DiskError::Refused(_))
                    && matches!(*self.uri, ResourceUri::Resource { .. })
                    && !matches!(it.body, FileBody::Large(_))
            };
            Ok(Progress::Done(previous.filter(is_kept).cloned()))
        })
    }

    fn advance(&mut self, folder: &Folder) -> Result<Progress<File>, DiskError> {
        let Some(mut scan) = self.scan.take() else {
            let read = folder.rescan(|| {
                let read = find(folder, &self.uri, None)?.read(folder.site.max_file);
                if matches!(read, Err(DiskError::Missing)) {
                    folder.lose();
                }
                read
            });
            return Ok(match read? {
                Content::Whole(bytes, stamp) => {
                    let body = match String::from_utf8(bytes) {
                        Ok(text) => FileBody::Text(text.into()),
                        Err(error) => FileBody::Blob(error.into_bytes().into()),
                    };
                    Progress::Done(Some(File::new(stamp, body)))
                }
                Content::TooLarge(stamp) => {
                    self.scan = Some(Scan { stamp, position: 0 });
                    Progress::More
                }
            });
        };
        // Se ele sumir, a leitura recomeça, e quem diz se ele ainda existe é ela.
        let found = find_again(folder, &self.uri);
        let opened = existing(found.and_then(|found| Ok((found.open()?, found))))?;
        let Some(((file, stamp), found)) = opened else {
            return self.restart(folder);
        };
        let encoding = if stamp == scan.stamp {
            scan.advance(&file)?
        } else {
            None
        };
        let Some((_, after)) = existing(found.open())? else {
            return self.restart(folder);
        };
        // As etapas só podem ser somadas se todas viram a mesma versão.
        if after != scan.stamp {
            self.changes += 1;
            if self.changes >= TRIES {
                let error = std::io::Error::other("the file keeps changing");
                return Err(DiskError::Failed(error));
            }
            return Ok(Progress::More);
        }
        Ok(match encoding {
            Some(encoding) => {
                Progress::Done(Some(File::new(scan.stamp, FileBody::Large(encoding))))
            }
            None => {
                self.scan = Some(scan);
                Progress::More
            }
        })
    }

    /// O arquivo sumiu no meio.
    fn restart(&mut self, folder: &Folder) -> Result<Progress<File>, DiskError> {
        self.changes += 1;
        if self.changes >= TRIES {
            return Err(DiskError::Missing);
        }
        folder.await_return();
        Ok(Progress::More)
    }
}

impl Scan {
    /// Percorre mais um trecho. Devolve o formato quando ele for conhecido.
    fn advance(&mut self, file: &std::fs::File) -> Result<Option<Encoding>, DiskError> {
        let started = Instant::now();
        let mut buffer = vec![0; PART_MAX];
        while started.elapsed() < STEP_TIME {
            let left = self.stamp.size - self.position;
            if left == 0 {
                return Ok(Some(Encoding::Text));
            }
            let wanted = usize::try_from(left).map_or(PART_MAX, |left| left.min(PART_MAX));
            let part = &mut buffer[..wanted];
            match file.read_exact_at(part, self.position) {
                Ok(()) => {}
                // Encurtado no meio: a versão conferida em seguida será outra.
                Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(None),
                Err(error) => return Err(error.into()),
            }
            match complete_text(part) {
                // Sem avanço, restou um caractere pela metade.
                None | Some(0) => return Ok(Some(Encoding::Blob)),
                Some(valid) => self.position += valid as u64,
            }
        }
        Ok(None)
    }
}

/// Caminho do arquivo a partir da pasta do servidor, para o log.
fn file_label(uri: &ResourceUri) -> String {
    match uri {
        ResourceUri::Resource { path } => format!("{NAME}/{path}"),
        ResourceUri::Skill { name, path } => format!("{SKILLS}/{name}/{path}"),
    }
}

/// Bytes do começo que formam caracteres completos. `None` se não for UTF-8.
fn complete_text(bytes: &[u8]) -> Option<usize> {
    match str::from_utf8(bytes) {
        Ok(_) => Some(bytes.len()),
        Err(error) if error.error_len().is_none() => Some(error.valid_up_to()),
        Err(_) => None,
    }
}

/// Leitura em partes de um arquivo grande.
///
/// O arquivo é aberto de novo a cada parte, e a versão é conferida: um cliente
/// lento não segura um descritor, e uma troca no meio nunca mistura conteúdos.
pub struct Cursor {
    uri: ResourceUri,
    stamp: Stamp,
    encoding: Encoding,
    position: u64,
    buffer: Vec<u8>,
}

impl Cursor {
    pub fn new(uri: ResourceUri, stamp: Stamp, encoding: Encoding) -> Self {
        Self {
            uri,
            stamp,
            encoding,
            position: 0,
            buffer: Vec::new(),
        }
    }

    /// Lê a parte seguinte, que fica em [`Self::part`]. `false` no fim.
    pub fn advance(&mut self, folder: &Folder) -> Result<bool, DiskError> {
        const CHANGED: DiskError = DiskError::Refused("the file changed while being sent");
        let left = self.stamp.size - self.position;
        if left == 0 {
            return Ok(false);
        }
        let (file, stamp) = find_again(folder, &self.uri)?.open()?;
        if stamp != self.stamp {
            return Err(CHANGED);
        }
        let wanted = usize::try_from(left).map_or(PART_MAX, |left| left.min(PART_MAX));
        self.buffer.resize(wanted, 0);
        file.read_exact_at(&mut self.buffer, self.position)?;
        if self.encoding == Encoding::Text {
            let valid = complete_text(&self.buffer).filter(|valid| *valid > 0);
            self.buffer.truncate(valid.ok_or(CHANGED)?);
        }
        self.position += self.buffer.len() as u64;
        Ok(true)
    }

    pub fn part(&self) -> &[u8] {
        &self.buffer
    }

    pub fn encoding(&self) -> Encoding {
        self.encoding
    }

    /// Caminho do arquivo a partir da pasta do servidor, para o log.
    pub fn label(&self) -> String {
        file_label(&self.uri)
    }
}

// Toda parte binária cheia precisa ter tamanho múltiplo de 3.
const _: () = assert!(PART_MAX.is_multiple_of(3));

/// Tipo pela extensão, sem diferenciar maiúsculas.
fn known_type(path: &str) -> Option<&'static str> {
    let name = path.rsplit('/').next()?;
    let (_, extension) = name.rsplit_once('.')?;
    Some(match extension.to_ascii_lowercase().as_str() {
        "md" | "markdown" => MARKDOWN,
        "txt" | "text" | "log" => "text/plain",
        "htm" | "html" => "text/html",
        "css" => "text/css",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "js" | "mjs" => "text/javascript",
        "xml" => "application/xml",
        "json" => "application/json",
        "jsonl" => "application/jsonl",
        "yaml" | "yml" => "application/yaml",
        "toml" => "application/toml",
        "sql" => "application/sql",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "wasm" => "application/wasm",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        "ico" => "image/vnd.microsoft.icon",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "ttf" => "font/ttf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::{site::testing::TestFolder, skills};

    fn uri(path: &str) -> ResourceUri {
        ResourceUri::resource(path).unwrap()
    }

    fn load_file(folder: &Folder, uri: &ResourceUri) -> Result<Option<File>, DiskError> {
        let mut load = FileLoad::new(Arc::new(uri.clone()));
        loop {
            if let Progress::Done(file) = load.step(folder, None)? {
                return Ok(file);
            }
        }
    }

    fn load_all(folder: &TestFolder) -> Resources {
        let open = folder.open();
        let skills = skills::load(&open, None, |_, _| None).unwrap();
        let meta = load_meta(&open, None).unwrap();
        let resources = load(&open, None, &skills, &meta, |_| false).unwrap();
        assert!(resources.used(&skills, &meta));
        resources
    }

    /// 007 RF-06.
    #[test]
    fn file_below_32_folders_is_read_but_not_listed() {
        let path = |folders: usize| format!("{}f", "d/".repeat(folders));
        let files = [32, 33, 60].map(|it| format!("resources/{}", path(it)));
        let folder = TestFolder::new(&files.each_ref().map(|it| (it.as_str(), "x")));
        let list = load_all(&folder).list;
        let names: Vec<_> = list.items().iter().map(|it| &*it.name).collect();
        assert_eq!(names, [path(32)]);
        for folders in [32, 33, 60] {
            let file = load_file(&folder.open(), &uri(&path(folders)));
            assert!(file.is_ok_and(|it| it.is_some()), "{folders}");
        }
    }

    #[test]
    fn list_has_files_descriptions_and_skills_in_uri_order() {
        let folder = TestFolder::new(&[
            ("resources/manual/instalação.md", "# x"),
            ("resources/dados", "x"),
            ("resources/Foto.PNG", "x"),
            ("resources/.hidden/x", "x"),
            (
                "resources.yaml",
                "resources:\n  manual/instalação.md: {title: Manual, description: Passo a passo}\n  \
                 dados: {mimeType: text/x-data}\n  sumiu.md: {title: x}\n  Foto.PNG: {other: 1}\n",
            ),
            (
                "skills/revisao/SKILL.md",
                "---\nname: revisao\ndescription: Revisa\n---\n",
            ),
            ("skills/revisao/extra.md", "x"),
        ]);
        let resources = load_all(&folder);
        let list: Vec<_> = resources
            .list
            .items()
            .iter()
            .map(|it| {
                (
                    &*it.uri,
                    &*it.name,
                    it.title.as_deref(),
                    it.mime_type.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            list,
            [
                ("skill://revisao/SKILL.md", "revisao", None, Some(MARKDOWN)),
                (
                    "wlm://resources/Foto.PNG",
                    "Foto.PNG",
                    None,
                    Some("image/png")
                ),
                ("wlm://resources/dados", "dados", None, Some("text/x-data")),
                (
                    "wlm://resources/manual/instala%C3%A7%C3%A3o.md",
                    "manual/instalação.md",
                    Some("Manual"),
                    Some(MARKDOWN)
                ),
            ]
        );
        let log = folder.log().join("\n");
        assert!(log.contains("resource_missing resources.yaml: there is no resource \"sumiu.md\""));
        assert!(
            log.contains("resources.Foto.PNG: unknown field \"other\""),
            "{log}"
        );

        // O conteúdo de um arquivo não muda a lista; um arquivo novo, sim.
        folder.write("resources/dados", "y");
        assert_eq!(signature(&folder.open()).unwrap(), resources.signature());
        folder.write("resources/novo", "y");
        assert_ne!(signature(&folder.open()).unwrap(), resources.signature());
    }

    #[test]
    fn broken_descriptions_keep_the_previous_ones() {
        let folder = TestFolder::new(&[("resources.yaml", "resources: {a: {title: A}}")]);
        let first = load_meta(&folder.open(), None).unwrap();
        assert!(first.is_current(&folder.open()).unwrap());
        for text in ["resources: [", "resources: {a: {title: 1}}", "other: 1"] {
            folder.write("resources.yaml", text);
            assert!(!first.is_current(&folder.open()).unwrap());
            let second = load_meta(&folder.open(), Some(&first)).unwrap();
            assert_eq!(second.entries, first.entries);
            assert!(load_meta(&folder.open(), None).unwrap().entries.is_empty());
            assert_eq!(folder.log().len(), 1);
        }
        for mime in ["text", "/x", "x/", "\"a/\\0\"", "á/b"] {
            let text = format!("resources: {{a: {{mimeType: {mime}}}}}");
            folder.write("resources.yaml", text);
            assert!(load_meta(&folder.open(), None).unwrap().entries.is_empty());
        }
    }

    #[test]
    fn files_are_text_or_binary() {
        let folder = TestFolder::new(&[("resources/a.png", "texto"), ("server.json", "s3cret")]);
        folder.write("resources/b.txt", [0xff, 0x00]);
        let load = |path: &str| load_file(&folder.open(), &uri(path)).unwrap();
        assert!(matches!(load("a.png").unwrap().body, FileBody::Text(text) if &*text == "texto"));
        assert!(matches!(load("b.txt").unwrap().body, FileBody::Blob(bytes) if *bytes == [255, 0]));
        assert!(load("none").is_none());

        // Links que saem de `resources/`, mesmo para dentro da pasta montada.
        folder.link("../server.json", "resources/server");
        folder.link("/etc/hosts", "resources/hosts");
        folder.link("a.png", "resources/ok");
        folder.link("..", "resources/up");
        for path in ["server", "hosts", "up/server.json", "up"] {
            assert!(load(path).is_none(), "{path}");
            assert_eq!(stamp(&folder.open(), &uri(path)).unwrap(), None);
        }
        assert!(load("ok").is_some());
        let names: Vec<_> = load_all(&folder)
            .list
            .items()
            .iter()
            .map(|it| it.name.to_string())
            .collect();
        assert_eq!(names, ["a.png", "b.txt", "ok"]);
    }

    fn read_parts(folder: &TestFolder, path: &str) -> (Encoding, Vec<Vec<u8>>) {
        let file = load_file(&folder.open(), &uri(path)).unwrap().unwrap();
        let FileBody::Large(encoding) = file.body else {
            panic!("the file is not large");
        };
        let mut cursor = Cursor::new(uri(path), file.stamp, encoding);
        let mut parts = Vec::new();
        while cursor.advance(&folder.open()).unwrap() {
            parts.push(cursor.part().to_vec());
        }
        assert_eq!(cursor.encoding(), encoding);
        (encoding, parts)
    }

    #[test]
    fn large_files_come_in_parts() {
        let variables = [("WLM_MODE", "single"), ("WLM_CACHE_MAX_FILE", "1KiB")];
        let folder = TestFolder::with(&[], &variables);
        let text = format!("x{}", "é".repeat(PART_MAX));
        folder.write("resources/text", &text);
        let (encoding, parts) = read_parts(&folder, "text");
        assert_eq!(encoding, Encoding::Text);
        assert!(
            parts
                .iter()
                .all(|it| str::from_utf8(it).is_ok() && it.len() <= PART_MAX)
        );
        assert_eq!(parts.concat(), text.as_bytes());

        for bytes in [
            vec![0xff; 2 * PART_MAX + 1],
            // Termina no meio de um caractere.
            text.as_bytes()[..text.len() - 1].to_vec(),
        ] {
            folder.write("resources/blob", &bytes);
            let (encoding, parts) = read_parts(&folder, "blob");
            assert_eq!(encoding, Encoding::Blob);
            let (_, full) = parts.split_last().unwrap();
            assert!(full.iter().all(|it| it.len() % 3 == 0));
            assert_eq!(parts.concat(), bytes);
        }
    }

    /// Texto só é texto se todas as etapas viram a mesma versão.
    #[test]
    fn change_between_two_steps_restarts_the_scan() {
        let variables = [("WLM_MODE", "single"), ("WLM_CACHE_MAX_FILE", "1KiB")];
        let folder = TestFolder::with(&[], &variables);
        folder.write("resources/a", vec![b'x'; 2000]);
        let mut load = FileLoad::new(Arc::new(uri("a")));
        assert!(matches!(
            load.step(&folder.open(), None),
            Ok(Progress::More)
        ));
        folder.write("resources/a", [vec![b'x'; 2000], vec![0xff]].concat());
        let file = loop {
            if let Progress::Done(file) = load.step(&folder.open(), None).unwrap() {
                break file.unwrap();
            }
        };
        assert!(matches!(file.body, FileBody::Large(Encoding::Blob)));
        assert_eq!(file.stamp.size, 2001);
    }

    #[test]
    fn change_in_the_middle_stops_the_reading() {
        let variables = [("WLM_MODE", "single"), ("WLM_CACHE_MAX_FILE", "1KiB")];
        let folder = TestFolder::with(&[], &variables);
        folder.write("resources/a", vec![b'x'; 2 * PART_MAX]);
        let file = load_file(&folder.open(), &uri("a")).unwrap().unwrap();
        let mut cursor = Cursor::new(uri("a"), file.stamp, Encoding::Text);
        assert!(cursor.advance(&folder.open()).unwrap());
        folder.write("resources/a", vec![b'y'; 2 * PART_MAX]);
        assert!(cursor.advance(&folder.open()).is_err());
    }

    #[test]
    fn too_many_files_fail_instead_of_a_partial_list() {
        let variables = [
            ("WLM_MODE", "single"),
            ("WLM_CACHE_MAX_BYTES", "1KiB"),
            ("WLM_CACHE_MAX_FILE", "1KiB"),
        ];
        let folder = TestFolder::with(&[], &variables);
        std::fs::create_dir(folder.path().join("resources")).unwrap();
        for index in 0..=folder.site.max_items {
            std::fs::write(folder.path().join(format!("resources/{index}")), "").unwrap();
        }
        assert!(signature(&folder.open()).is_err());
        assert!(folder.log()[0].contains("too many files"));
        assert!(load_file(&folder.open(), &uri("7")).unwrap().is_some());
    }
}
