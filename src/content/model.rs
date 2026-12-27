//! Modelo do conteúdo: o que os arquivos dizem, já validado. Sem caminhos do
//! disco, sem tipos do MCP e sem estado.
//!
//! Os itens são imutáveis e compartilhados por `Arc`: atender uma requisição não
//! copia conteúdo. Uma mudança no arquivo cria outro item, e quem segurava o
//! anterior o usa até o fim.
//!
//! Os construtores conferem só o que está documentado em cada um. As demais
//! regras de 003, 006 e 007 são de quem lê os arquivos.

use std::{
    collections::BTreeSet,
    fmt,
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
    time::Duration,
};

use serde_json::{Map, Number, Value, json, value::RawValue};

use super::uri::ResourceUri;

/// Arquivo principal de uma skill.
pub const SKILL_FILE: &str = "SKILL.md";
/// Nomes das tools automáticas de skills (007 RF-16).
pub const LIST_SKILLS: &str = "list_skills";
pub const READ_SKILL: &str = "read_skill";

/// Nome de tool, prompt, argumento ou parâmetro: `^[A-Za-z0-9_-]{1,64}$`.
pub fn is_item_name(text: &str) -> bool {
    (1..=64).contains(&text.len()) && text.bytes().all(is_name_byte)
}

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

/// Nome de skill: de 1 a 64 caracteres `a-z`, `0-9` e hífen, sem hífen no
/// início, no fim ou repetido (007 RF-12).
pub fn is_skill_name(text: &str) -> bool {
    text.len() <= 64
        && text.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

// --- Servidor ----------------------------------------------------------------

/// Identidade de um servidor MCP, já com os valores padrão de 003.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub name: Box<str>,
    pub title: Box<str>,
    pub version: Box<str>,
}

/// Limites que valem neste servidor MCP: os de `server.json/yaml` sobre os da
/// configuração do processo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Tempo máximo de uma tool que não declare o próprio.
    pub tool_timeout: Duration,
    /// Saída máxima de uma tool, em bytes. Vale também para as automáticas.
    pub tool_max_output: u64,
}

// --- Listas ------------------------------------------------------------------

/// Item que aparece em uma lista publicada.
pub trait Listed {
    /// Chave única, que define a ordem da lista e serve de cursor.
    fn key(&self) -> &str;

    /// Alimenta `state` com tudo o que o cliente vê deste item na lista, e só
    /// com isso.
    fn hash_published(&self, state: &mut DefaultHasher);
}

/// Resumo do que uma lista publica. Muda se, e só se, o cliente veria outra
/// lista; por isso continua igual quando a RAM é liberada e o mesmo conteúdo é
/// relido (005 RF-14). Só tem sentido dentro do mesmo processo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Revision(u64);

/// Lista publicada, em ordem de chave e sem repetição.
#[derive(Debug)]
pub struct List<T> {
    items: Box<[Arc<T>]>,
    revision: Revision,
}

impl<T: Listed> List<T> {
    /// Ordena os itens. Chaves repetidas devem ser resolvidas antes, com o aviso
    /// no log; se restarem, vale a primeira.
    pub fn new(mut items: Vec<Arc<T>>) -> Self {
        items.sort_by(|a, b| a.key().cmp(b.key()));
        items.dedup_by(|a, b| a.key() == b.key());
        let mut state = DefaultHasher::new();
        for item in &items {
            item.hash_published(&mut state);
        }
        Self {
            items: items.into(),
            revision: Revision(state.finish()),
        }
    }

    pub fn items(&self) -> &[Arc<T>] {
        &self.items
    }

    pub fn revision(&self) -> Revision {
        self.revision
    }

    pub fn get(&self, key: &str) -> Option<&Arc<T>> {
        let index = self.items.binary_search_by(|item| item.key().cmp(key));
        index.ok().map(|index| &self.items[index])
    }

    /// Até `limit` itens depois da chave `after`, ou do início.
    ///
    /// O cursor é a chave do último item entregue. Assim, uma mudança entre duas
    /// páginas não repete nem pula os demais itens, e o servidor não guarda
    /// nada. Qualquer texto é um cursor válido.
    pub fn page(&self, after: Option<&str>, limit: usize) -> Page<'_, T> {
        let start = after.map_or(0, |key| self.items.partition_point(|it| it.key() <= key));
        let rest = &self.items[start..];
        let items = &rest[..rest.len().min(limit)];
        let next = match items.last() {
            Some(last) if items.len() < rest.len() => Some(last.key()),
            _ => None,
        };
        Page { items, next }
    }
}

/// Parte de uma lista.
#[derive(Debug)]
pub struct Page<'a, T> {
    pub items: &'a [Arc<T>],
    /// Cursor da página seguinte, se houver.
    pub next: Option<&'a str>,
}

// --- Texto com parâmetros ----------------------------------------------------

/// Texto com marcações `{{nome}}`, usado no corpo dos prompts e nos argumentos
/// das tools.
///
/// Só é marcação o que tiver, entre as chaves e sem espaços, um nome válido
/// ([`is_item_name`]). O restante é texto comum.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Template(Box<str>);

/// Pedaço de um [`Template`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Piece<'a> {
    Text(&'a str),
    /// Nome do parâmetro a ser trocado pelo valor.
    Param(&'a str),
}

impl Template {
    pub fn new(text: impl Into<Box<str>>) -> Self {
        Self(text.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Pedaços na ordem do texto. O valor de um parâmetro entra no lugar do
    /// pedaço e não é interpretado de novo.
    pub fn pieces(&self) -> Pieces<'_> {
        Pieces(&self.0)
    }

    /// Nomes dos parâmetros citados, com repetição.
    pub fn params(&self) -> impl Iterator<Item = &str> {
        self.pieces().filter_map(|piece| match piece {
            Piece::Param(name) => Some(name),
            Piece::Text(_) => None,
        })
    }

    /// Nome do parâmetro, se o texto for só ele. É a única posição aceita para
    /// um parâmetro do tipo lista (006 RF-05).
    pub fn sole_param(&self) -> Option<&str> {
        match self.pieces().next() {
            Some(Piece::Param(name)) if name.len() + 4 == self.0.len() => Some(name),
            _ => None,
        }
    }
}

/// Iterador de [`Template::pieces`]. Percorre o texto uma vez, sem alocar.
#[derive(Clone, Debug)]
pub struct Pieces<'a>(&'a str);

impl<'a> Iterator for Pieces<'a> {
    type Item = Piece<'a>;

    fn next(&mut self) -> Option<Piece<'a>> {
        if self.0.is_empty() {
            return None;
        }
        if let Some(name) = param_at_start(self.0) {
            self.0 = &self.0[name.len() + 4..];
            return Some(Piece::Param(name));
        }
        let end = self
            .0
            .match_indices('{')
            .map(|(index, _)| index)
            .find(|index| param_at_start(&self.0[*index..]).is_some());
        let (text, rest) = self.0.split_at(end.unwrap_or(self.0.len()));
        self.0 = rest;
        Some(Piece::Text(text))
    }
}

fn param_at_start(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("{{")?;
    // Um byte além do maior nome basta para recusá-lo.
    let length = rest
        .bytes()
        .take(65)
        .take_while(|byte| is_name_byte(*byte))
        .count();
    let (name, rest) = rest.split_at(length);
    (is_item_name(name) && rest.starts_with("}}")).then_some(name)
}

// --- Prompts -----------------------------------------------------------------

/// O que a lista de prompts publica.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PromptInfo {
    pub name: Box<str>,
    pub description: Option<Box<str>>,
    /// Na ordem do arquivo.
    pub arguments: Box<[PromptArgument]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PromptArgument {
    pub name: Box<str>,
    pub description: Option<Box<str>>,
    pub required: bool,
}

impl Listed for PromptInfo {
    fn key(&self) -> &str {
        &self.name
    }

    fn hash_published(&self, state: &mut DefaultHasher) {
        self.hash(state);
    }
}

/// Prompt completo. O corpo fica fora da lista, para que listar não o mantenha
/// na RAM.
#[derive(Debug)]
pub struct Prompt {
    info: Arc<PromptInfo>,
    body: Template,
}

impl Prompt {
    /// Confere os nomes do prompt e dos argumentos e se o corpo só cita
    /// argumentos declarados (007 RF-01 e RF-05). O erro é o motivo, para o log.
    pub fn new(info: Arc<PromptInfo>, body: Template) -> Result<Self, String> {
        if !is_item_name(&info.name) {
            return Err(format!("invalid prompt name: {:?}", info.name));
        }
        let mut names = BTreeSet::new();
        for argument in &info.arguments {
            if !is_item_name(&argument.name) {
                return Err(format!("invalid argument name: {:?}", argument.name));
            }
            if !names.insert(&*argument.name) {
                return Err(format!("repeated argument: {:?}", argument.name));
            }
        }
        if let Some(name) = body.params().find(|name| !names.contains(name)) {
            return Err(format!("the body uses an undeclared argument: {name:?}"));
        }
        Ok(Self { info, body })
    }

    pub fn info(&self) -> &Arc<PromptInfo> {
        &self.info
    }

    pub fn body(&self) -> &Template {
        &self.body
    }

    /// Monta o texto com os valores de `value`. Argumento opcional ausente vira
    /// texto vazio; o erro traz o nome do primeiro obrigatório ausente.
    pub fn render<'v>(&self, value: impl Fn(&str) -> Option<&'v str>) -> Result<String, &str> {
        for argument in &self.info.arguments {
            if argument.required && value(&argument.name).is_none() {
                return Err(&argument.name);
            }
        }
        let pieces = self.body.pieces().map(|piece| match piece {
            Piece::Text(text) => text,
            Piece::Param(name) => value(name).unwrap_or_default(),
        });
        Ok(pieces.collect())
    }
}

// --- Resources ---------------------------------------------------------------

/// O que a lista de resources publica: arquivos de `resources/` e o `SKILL.md`
/// de cada skill (007 RF-20).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ResourceInfo {
    /// Forma canônica de um [`ResourceUri`]. É a chave: a lista segue a ordem
    /// das URIs, porque nomes podem se repetir.
    pub uri: Box<str>,
    /// Caminho relativo a `resources/`, ou o nome da skill.
    pub name: Box<str>,
    pub title: Option<Box<str>>,
    pub description: Option<Box<str>>,
    /// Ausente quando só o conteúdo diria o tipo: listar não lê os arquivos. O
    /// tipo definitivo vem na leitura.
    pub mime_type: Option<Box<str>>,
}

impl Listed for ResourceInfo {
    fn key(&self) -> &str {
        &self.uri
    }

    fn hash_published(&self, state: &mut DefaultHasher) {
        self.hash(state);
    }
}

// --- Skills ------------------------------------------------------------------

/// Cabeçalho de uma skill, sem os arquivos. Basta para `list_skills` e para a
/// lista de resources, e não exige calcular digests.
#[derive(Debug)]
pub struct SkillInfo {
    pub name: Box<str>,
    pub description: Box<str>,
    /// Objeto JSON com todos os campos do cabeçalho, sem alteração.
    pub frontmatter: Box<RawValue>,
}

impl SkillInfo {
    /// URI do `SKILL.md`. `None` só se o nome for inválido, o que quem lê os
    /// arquivos já recusou.
    pub fn uri(&self) -> Option<ResourceUri> {
        ResourceUri::skill(&self.name, SKILL_FILE)
    }
}

impl Listed for SkillInfo {
    fn key(&self) -> &str {
        &self.name
    }

    fn hash_published(&self, state: &mut DefaultHasher) {
        // O cabeçalho completo contém o nome e a descrição.
        self.frontmatter.get().hash(state);
    }
}

/// Skill completa, com os digests de todos os arquivos.
#[derive(Debug)]
pub struct Skill {
    pub info: Arc<SkillInfo>,
    /// Todos os arquivos, inclusive o `SKILL.md`, em ordem de caminho.
    pub files: Box<[SkillFile]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillFile {
    /// Caminho relativo à pasta da skill. A URI vem de [`ResourceUri::skill`].
    pub path: Box<str>,
    pub digest: Digest,
    pub size: u64,
}

/// SHA-256 de um arquivo. [`Display`](fmt::Display) escreve
/// `sha256:<hexadecimal>`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Digest(pub [u8; 32]);

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("sha256:")?;
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

// --- Tools -------------------------------------------------------------------

/// Tool publicada, do usuário ou automática.
#[derive(Debug)]
pub struct Tool {
    name: Box<str>,
    description: Option<Box<str>>,
    input_schema: Box<RawValue>,
    action: Action,
}

/// O que a chamada de uma tool faz.
#[derive(Debug)]
pub enum Action {
    /// Executa um processo.
    Command(Command),
    /// Lista nome e descrição das skills. Não cria processo.
    ListSkills,
    /// Lê um arquivo de uma skill, pelos parâmetros `name` e `file`; sem `file`,
    /// o `SKILL.md`. Não cria processo.
    ReadSkill,
}

impl Tool {
    /// Tool declarada pelo usuário. O esquema publicado é gerado aqui, uma vez.
    /// Quem lê a declaração já validou o nome e o comando (006 RF-02 a RF-09).
    pub fn command(name: &str, description: Option<&str>, command: Command) -> Self {
        Self {
            name: name.into(),
            description: description.map(Into::into),
            input_schema: input_schema(&command.params),
            action: Action::Command(command),
        }
    }

    /// Tool automática `list_skills`.
    pub fn list_skills() -> Self {
        Self {
            name: LIST_SKILLS.into(),
            description: Some("Lists the available skills, with name and description.".into()),
            input_schema: input_schema(&[]),
            action: Action::ListSkills,
        }
    }

    /// Tool automática `read_skill`.
    pub fn read_skill() -> Self {
        let mut name = Param::new("name", ParamType::One(Scalar::String));
        name.description = Some("Skill name, as returned by list_skills.".into());
        name.required = true;
        let mut file = Param::new("file", ParamType::One(Scalar::String));
        file.description = Some("File path inside the skill.".into());
        file.default = Some(SKILL_FILE.into());
        Self {
            name: READ_SKILL.into(),
            description: Some("Reads a file of a skill. Start with SKILL.md.".into()),
            input_schema: input_schema(&[name, file]),
            action: Action::ReadSkill,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// JSON Schema dos parâmetros, pronto para ser publicado.
    pub fn input_schema(&self) -> &RawValue {
        &self.input_schema
    }

    pub fn action(&self) -> &Action {
        &self.action
    }
}

impl Listed for Tool {
    fn key(&self) -> &str {
        &self.name
    }

    /// O comando fica de fora: mudá-lo não muda o que o cliente vê.
    fn hash_published(&self, state: &mut DefaultHasher) {
        self.name.hash(state);
        self.description.hash(state);
        self.input_schema.get().hash(state);
    }
}

/// Processo de uma tool (006).
#[derive(Debug)]
pub struct Command {
    /// Programa, sem parâmetros. Iniciado por `./`, é relativo à raiz do
    /// servidor MCP.
    pub program: Box<str>,
    /// Demais elementos de `command`, um argumento cada.
    pub arguments: Box<[Template]>,
    /// Na ordem da declaração.
    pub params: Box<[Param]>,
    pub environment: Environment,
    /// Vale sobre [`Limits::tool_timeout`].
    pub timeout: Option<Duration>,
}

/// Variáveis do container que a tool recebe. Os tokens são sempre removidos.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Environment {
    None,
    All,
    Only(Box<[Box<str>]>),
}

/// Parâmetro de uma tool.
#[derive(Clone, Debug)]
pub struct Param {
    pub name: Box<str>,
    pub kind: ParamType,
    pub description: Option<Box<str>>,
    pub required: bool,
    pub default: Option<Value>,
    /// Em uma lista, os quatro campos abaixo valem para cada item.
    pub pattern: Option<Pattern>,
    pub minimum: Option<Number>,
    pub maximum: Option<Number>,
    pub allow_leading_dash: bool,
}

impl Param {
    /// Parâmetro opcional, sem restrições.
    pub fn new(name: &str, kind: ParamType) -> Self {
        Self {
            name: name.into(),
            kind,
            description: None,
            required: false,
            default: None,
            pattern: None,
            minimum: None,
            maximum: None,
            allow_leading_dash: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamType {
    One(Scalar),
    /// `type: array`, com itens deste tipo.
    List(Scalar),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scalar {
    String,
    Integer,
    Number,
    Boolean,
}

impl Scalar {
    /// Nome no arquivo de declaração e no JSON Schema.
    pub fn name(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Integer => "integer",
            Self::Number => "number",
            Self::Boolean => "boolean",
        }
    }
}

/// Expressão regular de um parâmetro, já compilada. Como no JSON Schema, casa
/// com qualquer trecho do texto se não tiver `^` e `$`.
#[derive(Clone, Debug)]
pub struct Pattern(regex_lite::Regex);

impl Pattern {
    /// O erro é o motivo, para o log.
    pub fn new(text: &str) -> Result<Self, String> {
        let regex = regex_lite::Regex::new(text);
        regex.map(Self).map_err(|error| error.to_string())
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn is_match(&self, text: &str) -> bool {
        self.0.is_match(text)
    }
}

fn input_schema(params: &[Param]) -> Box<RawValue> {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for param in params {
        properties.insert(param.name.to_string(), param_schema(param));
        if param.required {
            required.push(&*param.name);
        }
    }
    let mut schema = json!({
        "type": "object",
        "properties": properties,
        // Parâmetro desconhecido é erro (006 RF-07).
        "additionalProperties": false,
    });
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    serde_json::value::to_raw_value(&schema).expect("a JSON value always serializes")
}

fn param_schema(param: &Param) -> Value {
    let (ParamType::One(scalar) | ParamType::List(scalar)) = param.kind;
    let mut schema = json!({ "type": scalar.name() });
    if let Some(pattern) = &param.pattern {
        schema["pattern"] = pattern.as_str().into();
    }
    if let Some(minimum) = &param.minimum {
        schema["minimum"] = minimum.clone().into();
    }
    if let Some(maximum) = &param.maximum {
        schema["maximum"] = maximum.clone().into();
    }
    if matches!(param.kind, ParamType::List(_)) {
        schema = json!({ "type": "array", "items": schema });
    }
    if let Some(description) = &param.description {
        schema["description"] = (**description).into();
    }
    if let Some(default) = &param.default {
        schema["default"] = default.clone();
    }
    schema
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(body: &str, arguments: &[(&str, bool)]) -> Result<Prompt, String> {
        let arguments = arguments.iter().map(|(name, required)| PromptArgument {
            name: (*name).into(),
            description: None,
            required: *required,
        });
        let info = PromptInfo {
            name: "p".into(),
            description: None,
            arguments: arguments.collect(),
        };
        Prompt::new(Arc::new(info), Template::new(body))
    }

    fn command(params: Vec<Param>) -> Command {
        Command {
            program: "ping".into(),
            arguments: Box::default(),
            params: params.into(),
            environment: Environment::None,
            timeout: None,
        }
    }

    fn resource(uri: &str) -> Arc<ResourceInfo> {
        Arc::new(ResourceInfo {
            uri: uri.into(),
            name: uri.into(),
            title: None,
            description: None,
            mime_type: None,
        })
    }

    #[test]
    fn names_follow_the_specs() {
        for name in ["a", "Ping_2-x", &"a".repeat(64)] {
            assert!(is_item_name(name), "{name}");
        }
        for name in ["", "a b", "á", "a.b", &"a".repeat(65)] {
            assert!(!is_item_name(name), "{name}");
        }
        for name in ["a", "code-review-2", &"a".repeat(64)] {
            assert!(is_skill_name(name), "{name}");
        }
        for name in ["", "-a", "a-", "a--b", "A", "a_b", &"a".repeat(65)] {
            assert!(!is_skill_name(name), "{name}");
        }
    }

    #[test]
    fn list_is_sorted_and_finds_by_key() {
        let list = List::new(["c", "a", "b", "a"].map(resource).to_vec());
        let keys: Vec<_> = list.items().iter().map(|item| item.key()).collect();
        assert_eq!(keys, ["a", "b", "c"]);
        assert_eq!(list.get("b").unwrap().key(), "b");
        assert!(list.get("d").is_none());
    }

    #[test]
    fn pages_continue_after_the_cursor_even_if_its_item_is_gone() {
        let list = List::new(["a", "c", "d"].map(resource).to_vec());
        let first = list.page(None, 2);
        assert_eq!((first.items.len(), first.next), (2, Some("c")));
        let last = list.page(Some("c"), 2);
        assert_eq!((last.items.len(), last.next), (1, None));
        let moved = list.page(Some("b"), 9);
        assert_eq!((moved.items[0].key(), moved.next), ("c", None));
        assert!(list.page(Some("z"), 9).items.is_empty());
        assert_eq!(list.page(None, 3).next, None);
    }

    #[test]
    fn revision_changes_only_with_what_the_client_sees() {
        let revision =
            |items: &[&str]| List::new(items.iter().map(|uri| resource(uri)).collect()).revision();
        assert_eq!(revision(&["a", "b"]), revision(&["b", "a"]));
        assert_ne!(revision(&["a", "b"]), revision(&["a"]));

        let tool = |program: &str, description: &str| {
            let mut command = command(vec![]);
            command.program = program.into();
            let tool = Tool::command("t", Some(description), command);
            List::new(vec![Arc::new(tool)]).revision()
        };
        assert_eq!(tool("ping", "x"), tool("./ping", "x"));
        assert_ne!(tool("ping", "x"), tool("ping", "y"));
    }

    #[test]
    fn template_splits_text_and_params() {
        let pieces = |text: &str| -> Vec<String> {
            let show = |piece| match piece {
                Piece::Text(text) => format!("t:{text}"),
                Piece::Param(name) => format!("p:{name}"),
            };
            Template::new(text).pieces().map(show).collect()
        };
        assert_eq!(pieces(""), [""; 0]);
        assert_eq!(pieces("{{a}}{{b}}"), ["p:a", "p:b"]);
        assert_eq!(pieces("é {{a}} ü"), ["t:é ", "p:a", "t: ü"]);
        assert_eq!(pieces("{{{a}}}"), ["t:{", "p:a", "t:}"]);
        for text in ["{{ a }}", "{{}}", "{{a", "{a}", "{{á}}", "{{", "}}"] {
            assert_eq!(pieces(text), [format!("t:{text}")]);
        }
        let long = format!("{{{{{}}}}}", "a".repeat(65));
        assert_eq!(pieces(&long), [format!("t:{long}")]);
    }

    #[test]
    fn sole_param_takes_the_whole_text() {
        let sole = |text: &str| Template::new(text).sole_param().map(str::to_owned);
        assert_eq!(sole("{{hosts}}").as_deref(), Some("hosts"));
        for text in ["--host={{hosts}}", "{{hosts}} ", "{{a}}{{b}}", "x", ""] {
            assert_eq!(sole(text), None, "{text}");
        }
    }

    #[test]
    fn prompt_replaces_each_argument_once() {
        let prompt = prompt("{{a}}-{{b}}-{{a}}", &[("a", true), ("b", false)]).unwrap();
        let text = prompt.render(|name| (name == "a").then_some("{{b}}"));
        assert_eq!(text.unwrap(), "{{b}}--{{b}}");
        assert_eq!(prompt.render(|_| None), Err("a"));
    }

    #[test]
    fn prompt_refuses_undeclared_and_invalid_arguments() {
        assert!(prompt("{{b}}", &[("a", true)]).unwrap_err().contains("b"));
        assert!(prompt("", &[("a b", true)]).is_err());
        assert!(prompt("", &[("a", true), ("a", false)]).is_err());
        let info = PromptInfo {
            name: "a/b".into(),
            description: None,
            arguments: Box::default(),
        };
        assert!(Prompt::new(Arc::new(info), Template::new("")).is_err());
    }

    #[test]
    fn schema_describes_the_params() {
        let mut host = Param::new("host", ParamType::One(Scalar::String));
        host.description = Some("Nome ou IP".into());
        host.required = true;
        host.pattern = Some(Pattern::new("^[a-z]+$").unwrap());
        let mut ports = Param::new("ports", ParamType::List(Scalar::Integer));
        ports.minimum = Some(1.into());
        ports.maximum = Some(10.into());
        ports.default = Some(json!([1]));
        let tool = Tool::command("ping", None, command(vec![host, ports]));
        let schema: Value = serde_json::from_str(tool.input_schema().get()).unwrap();
        assert_eq!(
            schema,
            json!({
                "type": "object",
                "properties": {
                    "host": {
                        "type": "string",
                        "description": "Nome ou IP",
                        "pattern": "^[a-z]+$",
                    },
                    "ports": {
                        "type": "array",
                        "items": { "type": "integer", "minimum": 1, "maximum": 10 },
                        "default": [1],
                    },
                },
                "required": ["host"],
                "additionalProperties": false,
            })
        );
    }

    #[test]
    fn automatic_tools_describe_their_params() {
        let tool = Tool::read_skill();
        let schema: Value = serde_json::from_str(tool.input_schema().get()).unwrap();
        assert_eq!(schema["required"], json!(["name"]));
        assert_eq!(schema["properties"]["file"]["default"], SKILL_FILE);
        assert!(matches!(tool.action(), Action::ReadSkill));
        assert_eq!(Tool::list_skills().name(), LIST_SKILLS);
    }

    #[test]
    fn pattern_reports_why_it_is_invalid() {
        assert!(Pattern::new("^a+$").unwrap().is_match("aa"));
        assert!(!Pattern::new("^a+$").unwrap().is_match("ab"));
        assert!(!Pattern::new("(").unwrap_err().is_empty());
    }

    #[test]
    fn digest_uses_the_format_of_the_extension() {
        let text = Digest([0xab; 32]).to_string();
        assert_eq!(text, format!("sha256:{}", "ab".repeat(32)));
    }
}
