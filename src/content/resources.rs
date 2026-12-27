//! Arquivos publicados: `resources/`, `resources.json/yaml` e a leitura de
//! qualquer arquivo por URI.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    sync::Arc,
};

use super::{
    disk::{Content, DiskError, FoundFile, Stamp},
    model::{List, ResourceInfo, Revision, SKILL_FILE},
    node::{Fields, Node},
    site::{Folder, items_signature, signature as summary},
    skills::Skills,
    source::{Encoding, PART_MAX},
    tree,
    uri::ResourceUri,
};

/// Nome da pasta e do arquivo com as descrições.
const NAME: &str = "resources";
const SKILLS: &str = "skills";
const MARKDOWN: &str = "text/markdown";

// --- Descrições --------------------------------------------------------------

/// Conteúdo de `resources.json/yaml`.
#[derive(Debug)]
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
    let item = folder.definition(NAME)?;
    let mut entries = BTreeMap::new();
    let mut stamp = None;
    if let Some(item) = &item {
        let journal = folder.journal();
        let read = folder.read_node(item)?;
        let parsed = read.and_then(|(node, stamp)| match parse_meta(node) {
            Ok(parsed) => Ok((parsed, stamp)),
            Err(reason) => Err((Some(stamp), reason)),
        });
        let old = previous.filter(|it| it.file.as_deref() == Some(&*item.file));
        match parsed {
            Ok((parsed, read)) => {
                stamp = Some(read);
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
}

/// Resumo dos nomes em `resources/` como estão no disco. O conteúdo não conta:
/// ele não muda a lista.
pub fn signature(folder: &Folder) -> Result<u64, DiskError> {
    Ok(summary(paths(folder)?))
}

fn paths(folder: &Folder) -> Result<Vec<String>, DiskError> {
    let mut paths = Vec::new();
    let journal = folder.journal();
    let walked = folder.content(NAME).and_then(|dir| {
        tree::walk(
            &dir,
            folder.site.max_items,
            &mut |path, _| paths.push(path.to_owned()),
            &mut |path, reason| journal.invalid(&format!("{NAME}/{path}"), None, reason),
        )
    });
    match walked {
        Ok(()) | Err(DiskError::Missing) => Ok(paths),
        // Uma lista parcial faria o cliente descartar o que já conhece.
        Err(error) => Err(folder.failed(NAME, error)),
    }
}

pub fn load(folder: &Folder, skills: &Skills, meta: &Meta) -> Result<Resources, DiskError> {
    let paths = paths(folder)?;
    let signature = summary(&paths);
    let mut infos = Vec::with_capacity(paths.len() + skills.list.items().len());
    let mut unused: BTreeSet<&str> = meta.entries.keys().map(|path| &**path).collect();
    for path in paths {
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
    for path in unused {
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
}

#[derive(Clone, Debug)]
pub enum FileBody {
    Text(Arc<str>),
    Blob(Arc<[u8]>),
    /// Acima do limite por arquivo: só o formato fica guardado.
    Large(Encoding),
}

/// Acha o arquivo de uma URI, sem sair de `resources/` nem de `skills/`.
fn find(folder: &Folder, uri: &ResourceUri) -> Result<FoundFile, DiskError> {
    match uri {
        ResourceUri::Resource { path } => folder.content(NAME)?.find_file(&**path),
        ResourceUri::Skill { name, path } => {
            let skill = folder.content(SKILLS)?.find_dir(&**name)?;
            skill.find_file(&**path)
        }
    }
}

/// Versão atual do arquivo. `None` se não puder ser lido.
pub fn stamp(folder: &Folder, uri: &ResourceUri) -> Result<Option<Stamp>, DiskError> {
    match find(folder, uri) {
        Ok(file) => Ok(Some(file.stamp)),
        Err(DiskError::Failed(error)) => Err(DiskError::Failed(error)),
        Err(_) => Ok(None),
    }
}

/// Lê um arquivo. `None` se ele não existir ou não puder ser lido.
pub fn load_file(folder: &Folder, uri: &ResourceUri) -> Result<Option<File>, DiskError> {
    let loaded = find(folder, uri).and_then(|file| match file.read(folder.site.max_file)? {
        Content::Whole(bytes, stamp) => {
            let body = match String::from_utf8(bytes) {
                Ok(text) => FileBody::Text(text.into()),
                Err(error) => FileBody::Blob(error.into_bytes().into()),
            };
            Ok(File { stamp, body })
        }
        Content::TooLarge(_) => {
            let (mut file, stamp) = file.open()?;
            let body = FileBody::Large(detect_encoding(&mut file)?);
            Ok(File { stamp, body })
        }
    });
    match loaded {
        Ok(file) => Ok(Some(file)),
        Err(error) => {
            if folder.journal().disk(&file_label(uri), None, &error) {
                Err(error)
            } else {
                Ok(None)
            }
        }
    }
}

/// Caminho do arquivo a partir da pasta do servidor, para o log.
fn file_label(uri: &ResourceUri) -> String {
    match uri {
        ResourceUri::Resource { path } => format!("{NAME}/{path}"),
        ResourceUri::Skill { name, path } => format!("{SKILLS}/{name}/{path}"),
    }
}

/// Percorre o arquivo em partes para saber se todo ele é UTF-8.
fn detect_encoding(file: &mut impl Read) -> Result<Encoding, DiskError> {
    let mut buffer = vec![0; PART_MAX];
    let mut filled = 0;
    loop {
        let read = file.read(&mut buffer[filled..])?;
        if read == 0 {
            // Restou um caractere pela metade?
            return Ok(if filled == 0 {
                Encoding::Text
            } else {
                Encoding::Blob
            });
        }
        filled += read;
        match complete_text(&buffer[..filled]) {
            Some(valid) => {
                buffer.copy_within(valid..filled, 0);
                filled -= valid;
            }
            None => return Ok(Encoding::Blob),
        }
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
        let (file, stamp) = find(folder, &self.uri)?.open()?;
        if stamp != self.stamp {
            return Err(CHANGED);
        }
        let wanted = usize::try_from(left).map_or(PART_MAX, |left| left.min(PART_MAX));
        self.buffer.resize(wanted, 0);
        std::os::unix::fs::FileExt::read_exact_at(&file, &mut self.buffer, self.position)?;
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

    fn load_all(folder: &TestFolder) -> Resources {
        let open = folder.open();
        let skills = skills::load(&open, None).unwrap();
        let meta = load_meta(&open, None).unwrap();
        let resources = load(&open, &skills, &meta).unwrap();
        assert!(resources.used(&skills, &meta));
        resources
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
