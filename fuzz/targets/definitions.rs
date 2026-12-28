//! Definições em YAML e JSON e cabeçalhos em Markdown (003, 006 RF-02 e 007).
//!
//! Entrada: a primeira linha diz o arquivo (`tool.yaml`, `tools.json`,
//! `server.yaml`, `resources.json`, `prompt.md`, `skill.md`...); o resto é o
//! conteúdo dele.

// Propriedade: o mesmo conteúdo em YAML e em JSON dá o mesmo resultado; o que é
// publicado respeita os limites da spec; e um servidor que cita `token` nunca abre.
#![no_main]

use std::{
    fmt::Write as _,
    fs,
    path::PathBuf,
    sync::{Arc, LazyLock},
    time::{Duration, SystemTime},
};

use libfuzzer_sys::{Corpus, fuzz_mutator, fuzz_target};
use serde_json::Value;
use white_label_mcp::content::{
    disk::Stamp,
    markdown,
    model::{Action, Command, PARAMS_MAX, ParamType, Piece, Tool, is_item_name},
    node::{self, Format, Node},
    prompts, resources, server,
    site::{Folder, Site},
    skills, tools,
};
use white_label_mcp_fuzz::{
    config, folder,
    mutate::{change, mutate},
    write,
};

/// `WLM_CACHE_MAX_FILE`: nada maior do que isto pode ser publicado.
const FILE_MAX: usize = 4096;
/// Limites de `content::node`.
const DEPTH_MAX: usize = 64;
const NODES_MAX: usize = 100_000;
const EXTRA_TEXT: usize = 64 * 1024;
/// Todas as recusas de `node::parse`. Outro texto poderia citar o arquivo.
const REASONS: [&str; 9] = [
    "invalid JSON",
    "invalid YAML",
    "repeated key",
    "the YAML is too complex",
    "the anchors expand to too much text",
    "the file has more than one YAML document",
    "the file has too many items",
    "the file has too many nested levels",
    "the number is not finite",
];

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Server,
    Tools,
    Tool,
    Resources,
    Prompt,
    Skill,
}

impl Kind {
    /// Caminho do arquivo, sem a extensão nos que têm dois formatos.
    fn file(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::Tools => "tools",
            Self::Tool => "tools/t",
            Self::Resources => "resources",
            Self::Prompt => "prompts/p.md",
            Self::Skill => "skills/s/SKILL.md",
        }
    }
}

fuzz_target!(|data: &[u8]| -> Corpus {
    let Some(end) = data.iter().position(|byte| *byte == b'\n') else {
        return Corpus::Reject;
    };
    let (first, bytes) = (&data[..end], &data[end + 1..]);
    let (kind, format) = match first {
        b"server.yaml" => (Kind::Server, Format::Yaml),
        b"server.json" => (Kind::Server, Format::Json),
        b"tools.yaml" => (Kind::Tools, Format::Yaml),
        b"tools.json" => (Kind::Tools, Format::Json),
        b"tool.yaml" => (Kind::Tool, Format::Yaml),
        b"tool.json" => (Kind::Tool, Format::Json),
        b"resources.yaml" => (Kind::Resources, Format::Yaml),
        b"resources.json" => (Kind::Resources, Format::Json),
        b"prompt.md" => (Kind::Prompt, Format::Yaml),
        b"skill.md" => (Kind::Skill, Format::Yaml),
        _ => return Corpus::Reject,
    };
    let loaded = PLACES.0.load(kind, format, bytes);
    let Ok(text) = str::from_utf8(bytes) else {
        assert_eq!(loaded, None);
        return Corpus::Keep;
    };
    if text.len() > FILE_MAX {
        assert_eq!(loaded, None, "larger than the limit");
        return Corpus::Keep;
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);

    // O mesmo conteúdo no outro formato. O cabeçalho de um Markdown é sempre YAML,
    // mas pode ser escrito como JSON.
    let (node, twin, other) = if matches!(kind, Kind::Prompt | Kind::Skill) {
        match markdown::split(text) {
            Ok((Some(node), body)) => {
                check_node(&node, text);
                let twin = format!("---\n{}\n---\n{body}", as_json(&node));
                (node, twin, Format::Yaml)
            }
            Ok((None, body)) => {
                assert_eq!(body, text);
                return Corpus::Keep;
            }
            Err(_) => {
                assert_eq!(loaded, None);
                return Corpus::Keep;
            }
        }
    } else {
        match parse(format, text) {
            Some(node) => {
                let twin = as_json(&node);
                let other = match format {
                    Format::Yaml => Format::Json,
                    Format::Json => Format::Yaml,
                };
                (node, twin, other)
            }
            None => {
                assert_eq!(loaded, None);
                return Corpus::Keep;
            }
        }
    };
    let json = as_json(&node);
    let from_json = parse(Format::Json, &json).expect("a tree within the limits");
    assert_eq!(from_json, node, "JSON changed the tree");
    // Nem todo caractere pode ser escrito diretamente em YAML.
    if json.chars().all(is_printable) {
        if has_long_key(&node) {
            assert!(parse(Format::Yaml, &json).is_none());
            return Corpus::Keep;
        }
        let from_yaml = parse(Format::Yaml, &json).expect("JSON is valid YAML");
        assert_eq!(from_yaml, node, "YAML changed the tree");
        if twin.len() <= FILE_MAX {
            assert_eq!(PLACES.1.load(kind, other, twin.as_bytes()), loaded);
        }
    }

    if kind == Kind::Server
        && let Node::Map(fields) = &node
        && fields.iter().any(|(name, _)| name == "token")
        && let Some(loaded) = loaded
    {
        assert!(loaded.contains("token: Some("), "the token was ignored");
    }
    Corpus::Keep
});

fuzz_mutator!(|data: &mut [u8], size: usize, max_size: usize, seed: u32| {
    mutate(data, size, max_size, seed, |text, random| {
        let (first, text) = text.split_once('\n')?;
        let Some((header, body)) = text
            .strip_prefix("---\n")
            .and_then(|it| it.split_once("\n---\n"))
        else {
            return Some(format!("{first}\n{}", change(text, random)?));
        };
        Some(format!(
            "{first}\n---\n{}\n---\n{body}",
            change(header, random)?
        ))
    })
});

// --- Leitura -------------------------------------------------------------------

/// Duas pastas: a do arquivo recebido e a do equivalente.
static PLACES: LazyLock<(Place, Place)> =
    LazyLock::new(|| (Place::new("definitions-a"), Place::new("definitions-b")));

struct Place {
    root: PathBuf,
    site: Arc<Site>,
}

impl Place {
    fn new(name: &str) -> Self {
        let root = folder(name);
        write(&root, "resources/a.txt", "x");
        write(&root, "resources/b/c", "x");
        fs::create_dir_all(root.join("tools")).unwrap();
        let site = Self::site(&root);
        Self { root, site }
    }

    fn site(root: &std::path::Path) -> Arc<Site> {
        let max = format!("{}KiB", FILE_MAX / 1024);
        let config = config(&[
            (
                "WLM_ROOT",
                root.to_str().expect("the temporary folder is UTF-8"),
            ),
            ("WLM_MODE", "single"),
            ("WLM_CACHE_MAX_FILE", &max),
        ]);
        let mut site = Site::new(&config.unwrap()).expect("the folder exists");
        site.variable = |name| (name == "TOKEN").then(|| "t0ken".into());
        Arc::new(site)
    }

    /// O que o servidor publicaria. `None` se o arquivo ficou de fora.
    fn load(&self, kind: Kind, format: Format, bytes: &[u8]) -> Option<String> {
        let extension = |format| match (kind, format) {
            (Kind::Prompt | Kind::Skill, _) => "",
            (_, Format::Json) => ".json",
            (_, Format::Yaml) => ".yaml",
        };
        let file = format!("{}{}", kind.file(), extension(format));
        write(&self.root, &file, bytes);
        let result = match kind {
            Kind::Server => self.load_server(&file, bytes),
            _ => load(&open(&self.site), kind),
        };
        fs::remove_file(self.root.join(file)).expect("the file was just written");
        result
    }

    fn load_server(&self, file: &str, bytes: &[u8]) -> Option<String> {
        // O fuzzing não lê arquivos da máquina.
        if bytes.windows(4).any(|it| it == b"file") {
            return None;
        }
        // Um arquivo recém-escrito esperaria a escrita terminar.
        let past = SystemTime::now() - Duration::from_secs(60);
        let written = fs::File::options().write(true).open(self.root.join(file));
        written
            .and_then(|it| it.set_modified(past))
            .expect("the file was just written");
        assert!(Stamp::of_path(&self.root.join(file)).is_some());
        // O servidor lembra se já teve token: cada leitura começa do zero.
        let loaded = server::load(&open(&Self::site(&self.root)), None).ok()?;
        let server = loaded.server?;
        let timeout = server.limits.tool_timeout;
        assert!((Duration::from_millis(100)..=Duration::from_hours(168)).contains(&timeout));
        assert!((1024..=64 << 20).contains(&server.limits.tool_max_output));
        assert!(!server.identity.name.trim().is_empty());
        Some(format!("{server:?}"))
    }
}

fn open(site: &Arc<Site>) -> Folder {
    match site.open("", &"fuzz".into(), None) {
        Ok(folder) => folder,
        Err(error) => panic!("the folder can be read: {error:?}"),
    }
}

fn load(folder: &Folder, kind: Kind) -> Option<String> {
    let mut out = String::new();
    match kind {
        Kind::Server => unreachable!(),
        Kind::Tools | Kind::Tool => {
            let tools = tools::load(folder, None).expect("the folder can be read");
            for tool in tools.list.items() {
                check_tool(tool);
                write!(out, "{tool:?}").unwrap();
            }
        }
        Kind::Resources => {
            let meta = resources::load_meta(folder, None).expect("the folder can be read");
            let skills = skills::load(folder, None, |_, _| None).unwrap();
            let list = resources::load(folder, None, &skills, &meta, |_| false)
                .unwrap()
                .list;
            assert_eq!(list.items().len(), 2);
            for item in list.items() {
                if let Some(mime) = &item.mime_type {
                    assert!(mime.is_ascii() && mime.contains('/'));
                    assert!(!mime.contains(char::is_control));
                }
                if item.title.is_some() || item.description.is_some() || item.mime_type.is_some() {
                    write!(out, "{item:?}").unwrap();
                }
            }
            // Sem descrições, só resta o tipo que a extensão dá.
            if !out.contains("title: Some") && !out.contains("description: Some") {
                out.clear();
            }
        }
        Kind::Prompt => {
            let body = prompts::load_body(folder, "p", None).expect("the folder can be read");
            let prompt = body?.prompt;
            assert!(prompt.info().arguments.len() <= PARAMS_MAX);
            assert!(
                prompt
                    .info()
                    .arguments
                    .iter()
                    .all(|it| is_item_name(&it.name))
            );
            // Cada valor é uma marcação: nenhuma pode ser trocada de novo.
            let value = |name: &str| format!("{{{{{name}}}}}");
            let values: Vec<_> = prompt
                .info()
                .arguments
                .iter()
                .map(|it| value(&it.name))
                .collect();
            let find = |name: &str| values.iter().find(|it| **it == value(name));
            let text = prompt.render(|name| find(name).map(String::as_str));
            assert_eq!(text, Ok(prompt.body().as_str().to_owned()));
            write!(out, "{prompt:?}").unwrap();
        }
        Kind::Skill => {
            let skills = skills::load(folder, None, |_, _| None).expect("the folder can be read");
            for skill in skills.list.items() {
                assert_eq!(&*skill.name, "s");
                assert!((1..=1024).contains(&skill.description.chars().count()));
                let header: Value = serde_json::from_str(skill.frontmatter.get()).unwrap();
                assert_eq!(header["name"], *skill.name);
                assert_eq!(header["description"], *skill.description);
                write!(out, "{} {}", skill.name, skill.description).unwrap();
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

/// 006 RF-02 a RF-09.
fn check_tool(tool: &Tool) {
    assert!(is_item_name(tool.name()));
    let schema: Value = serde_json::from_str(tool.input_schema().get()).expect("JSON");
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["additionalProperties"], false);
    let Action::Command(command) = tool.action() else {
        panic!("not a command");
    };
    let Command {
        program, params, ..
    } = command;
    assert!(!program.is_empty() && !program.contains('\0'));
    let program = white_label_mcp::content::model::Template::new(program.clone());
    assert!(
        program.params().next().is_none(),
        "the program must be fixed"
    );
    assert!(params.len() <= PARAMS_MAX);
    assert_eq!(
        schema["properties"].as_object().unwrap().len(),
        params.len()
    );
    let required = schema["required"].as_array().map_or(0, Vec::len);
    assert_eq!(required, params.iter().filter(|it| it.required).count());
    for param in params {
        assert!(is_item_name(&param.name));
        assert!(
            param
                .default
                .as_ref()
                .is_none_or(|it| param.check(it).is_ok())
        );
    }
    for argument in &command.arguments {
        assert!(!argument.as_str().contains('\0'));
        let pieces = Vec::from_iter(argument.pieces());
        for piece in &pieces {
            if let Piece::Param(name) = piece {
                let param = params.iter().find(|it| *it.name == **name);
                let kind = param.expect("the parameter is declared").kind;
                assert!(matches!(kind, ParamType::One(_)) || pieces.len() == 1);
            }
        }
    }
    let limits = Duration::from_millis(100)..=Duration::from_hours(168);
    assert!(command.timeout.is_none_or(|it| limits.contains(&it)));
}

// --- Árvore --------------------------------------------------------------------

fn parse(format: Format, text: &str) -> Option<Node> {
    match node::parse(format, text) {
        Ok(node) => {
            check_node(&node, text);
            Some(node)
        }
        Err(reason) => {
            let (reason, _) = reason.rsplit_once(" at ").expect("the position");
            assert!(REASONS.contains(&reason), "unknown reason");
            None
        }
    }
}

fn check_node(node: &Node, text: &str) {
    let mut size = Size::default();
    size.add(node, 0);
    assert!(size.depth <= DEPTH_MAX && size.nodes <= NODES_MAX);
    assert!(size.text <= 2 * text.len() + EXTRA_TEXT);
}

#[derive(Default)]
struct Size {
    depth: usize,
    nodes: usize,
    text: usize,
}

impl Size {
    fn add(&mut self, node: &Node, depth: usize) {
        self.nodes += 1;
        self.depth = self.depth.max(depth);
        match node {
            Node::Text(text) => self.text += text.len(),
            Node::List(items) => {
                self.depth = self.depth.max(depth + 1);
                items.iter().for_each(|it| self.add(it, depth + 1));
            }
            Node::Map(fields) => {
                self.depth = self.depth.max(depth + 1);
                let mut names = Vec::from_iter(fields.iter().map(|(name, _)| name));
                names.sort_unstable();
                assert!(names.windows(2).all(|it| it[0] != it[1]), "repeated key");
                for (name, node) in fields {
                    self.text += name.len();
                    self.add(node, depth + 1);
                }
            }
            Node::Null | Node::Bool(_) | Node::Number(_) => {}
        }
    }
}

fn as_json(node: &Node) -> String {
    serde_json::to_string(node).expect("a tree is always valid JSON")
}

/// Uma chave escrita em uma linha tem até 1024 caracteres em YAML (YAML 1.2.2,
/// 7.4.2). O mesmo texto vale em JSON.
fn has_long_key(node: &Node) -> bool {
    match node {
        Node::List(items) => items.iter().any(has_long_key),
        Node::Map(fields) => fields.iter().any(|(name, value)| {
            serde_json::to_string(name).unwrap().chars().count() > 1024 || has_long_key(value)
        }),
        _ => false,
    }
}

/// Caracteres que o YAML aceita sem escape.
fn is_printable(it: char) -> bool {
    !it.is_control() && !matches!(it, '\u{feff}' | '\u{fffe}' | '\u{ffff}')
}
