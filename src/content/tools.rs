//! Declaração das tools: arquivo central e pasta `tools/`.

use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use serde_json::Value;

use super::{
    disk::{DiskError, Stamp, existing},
    footprint::{block, shared},
    model::{
        Command, Environment, LIST_SKILLS, List, PARAMS_MAX, Param, ParamType, Pattern, READ_SKILL,
        Scalar, Template, Tool, compare, is_integer, is_item_name,
    },
    node::{Fields, Node},
    report::Journal,
    server::is_variable_name,
    site::{Folder, Item, items_signature},
};
use crate::config::value;

const FOLDER: &str = "tools";

/// Tools de um servidor MCP, com o que evita reler o que não mudou.
#[derive(Debug)]
pub struct Tools {
    /// Tools do usuário.
    pub list: Arc<List<Tool>>,
    /// As mesmas e as automáticas, para quando houver skills.
    pub(super) with_skills: Arc<List<Tool>>,
    pub(super) pieces: Box<[Piece]>,
    signature: u64,
}

/// Tools de um arquivo.
#[derive(Debug)]
pub(super) struct Piece {
    file: Box<str>,
    stamp: Option<Stamp>,
    /// Válidas, inclusive as mantidas de uma versão anterior.
    tools: Box<[Arc<Tool>]>,
}

impl Piece {
    /// RAM fora da peça, com a das tools.
    pub fn heap(&self) -> usize {
        let tools = self.tools.iter().map(|it| shared(&**it));
        block(self.file.len()) + block(size_of_val(&*self.tools)) + tools.sum::<usize>()
    }
}

struct Scan {
    central: Option<Item>,
    /// Com o nome da tool, que é o do arquivo.
    individual: Vec<(String, Item)>,
}

impl Scan {
    fn new(folder: &Folder) -> Result<Self, DiskError> {
        Ok(Self {
            central: folder.definition(FOLDER)?,
            individual: folder.definitions(FOLDER)?,
        })
    }

    fn signature(&self) -> u64 {
        let individual = self.individual.iter().map(|(_, item)| item);
        items_signature(self.central.iter().chain(individual))
    }
}

/// Resumo dos arquivos de tools como estão no disco.
pub fn signature(folder: &Folder) -> Result<u64, DiskError> {
    Ok(Scan::new(folder)?.signature())
}

impl Tools {
    pub fn signature(&self) -> u64 {
        self.signature
    }

    /// Lista com as tools automáticas. Avisa das que o usuário substituiu (007
    /// RF-18).
    pub fn with_skills(&self, journal: Journal<'_>) -> &Arc<List<Tool>> {
        for name in [LIST_SKILLS, READ_SKILL] {
            if self.list.get(name).is_some() {
                let reason = "this tool replaces the automatic one with the same name";
                journal.warn("automatic_tool_replaced", name, None, reason);
            }
        }
        &self.with_skills
    }
}

/// Lê o que mudou desde `previous`. Um item inválido mantém a versão anterior
/// dele, se houver.
pub fn load(folder: &Folder, previous: Option<&Tools>) -> Result<Tools, DiskError> {
    folder.rescan(|| load_once(folder, previous))
}

fn load_once(folder: &Folder, previous: Option<&Tools>) -> Result<Tools, DiskError> {
    let mut scan = Scan::new(folder)?;
    let known: HashMap<&str, &Piece> = previous
        .iter()
        .flat_map(|it| &it.pieces)
        .map(|piece| (&*piece.file, piece))
        .collect();
    let old = |file: &str| known.get(file).copied();
    let mut pieces = Vec::new();
    let mut tools = Vec::new();
    let mut taken = BTreeSet::new();
    let mut found = Vec::with_capacity(scan.individual.len());
    for (name, item) in scan.individual {
        let piece = load_piece(folder, &item, old(&item.file), |node| {
            let tool = individual(node, &name)?;
            Ok(vec![(Some(name.clone()), Ok(tool))])
        });
        let Some(piece) = existing(piece)? else {
            continue;
        };
        tools.extend(piece.tools.iter().cloned());
        pieces.push(piece);
        // Mesmo inválido, o arquivo de `tools/` vale sobre o central.
        taken.insert(name.clone());
        found.push((name, item));
    }
    scan.individual = found;
    let piece = match &scan.central {
        Some(item) => existing(load_piece(folder, item, old(&item.file), central))?,
        None => None,
    };
    // O que sumiu depois de achado não faz parte do que foi visto.
    scan.central = scan.central.filter(|_| piece.is_some());
    if let (Some(item), Some(piece)) = (&scan.central, piece) {
        for tool in &piece.tools {
            if taken.contains(tool.name()) {
                let reason = format!(
                    "{:?} is also declared in tools/, which prevails",
                    tool.name()
                );
                let journal = folder.journal();
                journal.warn("tool_overridden", &item.file, item.version(), &reason);
            } else {
                tools.push(Arc::clone(tool));
            }
        }
        pieces.push(piece);
    }
    // Depois das do usuário, que valem em caso de nome repetido.
    let automatic = [Tool::list_skills(), Tool::read_skill()].map(Arc::new);
    let with_skills = tools.iter().cloned().chain(automatic).collect();
    Ok(Tools {
        list: Arc::new(List::new(tools)),
        with_skills: Arc::new(List::new(with_skills)),
        pieces: pieces.into(),
        signature: scan.signature(),
    })
}

/// Tools lidas de um arquivo, com o nome quando a falha permite sabê-lo.
type Parsed = Vec<(Option<String>, Result<Tool, String>)>;

fn load_piece(
    folder: &Folder,
    item: &Item,
    old: Option<&Piece>,
    parse: impl FnOnce(Node) -> Result<Parsed, String>,
) -> Result<Piece, DiskError> {
    if let Some(old) = old
        && old.stamp.is_some()
        && old.stamp == item.version()
    {
        return Ok(Piece {
            file: old.file.clone(),
            stamp: old.stamp,
            tools: old.tools.clone(),
        });
    }
    let kept = old.map_or(&[][..], |it| &it.tools);
    let journal = folder.journal();
    let read = folder.read_node(item)?;
    let parsed = read.and_then(|(node, stamp)| match parse(node) {
        Ok(parsed) => Ok((parsed, stamp)),
        Err(reason) => Err((Some(stamp), reason)),
    });
    let (stamp, tools) = match parsed {
        Err((stamp, reason)) => {
            journal.invalid(&item.file, stamp, &reason);
            (stamp, kept.to_vec())
        }
        Ok((parsed, stamp)) => {
            if parsed.iter().all(|(_, result)| result.is_ok()) {
                journal.valid(&item.file);
            }
            let mut tools = Vec::with_capacity(parsed.len());
            for (name, result) in parsed {
                match result {
                    Ok(tool) => tools.push(Arc::new(tool)),
                    Err(reason) => {
                        journal.invalid(&item.file, Some(stamp), &reason);
                        let is_same = |tool: &&Arc<Tool>| Some(tool.name()) == name.as_deref();
                        tools.extend(kept.iter().find(is_same).cloned());
                    }
                }
            }
            (Some(stamp), tools)
        }
    };
    Ok(Piece {
        file: item.file.as_str().into(),
        stamp,
        tools: tools.into(),
    })
}

fn individual(node: Node, file_name: &str) -> Result<Tool, String> {
    let mut fields = Fields::new(node, "")?;
    if let Some(name) = fields.text("name")?
        && name != file_name
    {
        return Err("name must be equal to the file name".to_owned());
    }
    tool(fields, file_name)
}

fn central(node: Node) -> Result<Parsed, String> {
    let mut fields = Fields::new(node, "")?;
    let Some(Node::List(items)) = fields.take("tools") else {
        return Err("the file must have a list in tools".to_owned());
    };
    fields.finish()?;
    let repeated = repeated_names(&items);
    let mut parsed = Vec::new();
    for (index, node) in items.into_iter().enumerate() {
        let mut name = None;
        let result = Fields::new(node, format!("tools[{index}]")).and_then(|mut fields| {
            let text = fields.text("name")?;
            let text = text.ok_or_else(|| fields.error("name is required"))?;
            if repeated.contains(&text) {
                // Sem o nome, a versão anterior não volta no lugar delas.
                return Err(fields.error(format_args!("the name {text:?} is repeated")));
            }
            name = Some(text.clone());
            tool(fields, &text)
        });
        parsed.push((name, result));
    }
    Ok(parsed)
}

/// Nomes que mais de uma tool do arquivo central tem. Valer uma delas seria uma
/// escolha escondida, e todas saem do ar (006 RF-01).
fn repeated_names(items: &[Node]) -> BTreeSet<String> {
    let name = |node: &Node| match node {
        Node::Map(fields) => fields.iter().find_map(|(field, value)| match value {
            Node::Text(name) if field == "name" => Some(name.clone()),
            _ => None,
        }),
        _ => None,
    };
    let mut seen = BTreeSet::new();
    let names = items.iter().filter_map(name);
    names.filter(|name| !seen.insert(name.clone())).collect()
}

/// Lê os campos comuns aos dois tipos de arquivo, já sem o nome.
fn tool(mut fields: Fields, name: &str) -> Result<Tool, String> {
    if !is_item_name(name) {
        return Err(fields.error(format_args!(
            "the name {name:?} must have 1 to 64 letters, digits, _ or -"
        )));
    }
    let description = fields.text("description")?;
    let params = match fields.take("params") {
        None => Vec::new(),
        Some(Node::Map(params)) if params.len() > PARAMS_MAX => {
            let reason = format_args!("there are more than {PARAMS_MAX} params");
            return Err(fields.error(reason));
        }
        Some(Node::Map(params)) => params
            .into_iter()
            .map(|(name, node)| param(&name, node))
            .collect::<Result<_, _>>()
            .map_err(|reason| fields.error(reason))?,
        Some(_) => return Err(fields.error("params must have fields")),
    };
    let elements = match fields.take("command") {
        Some(Node::List(elements)) if !elements.is_empty() => elements,
        _ => return Err(fields.error("command must be a list with the program and its arguments")),
    };
    let mut texts = Vec::with_capacity(elements.len());
    for element in elements {
        match element {
            Node::Text(text) if !text.contains('\0') => texts.push(Template::new(text)),
            _ => return Err(fields.error("every element of command must be text, in quotes")),
        }
    }
    let program = texts.remove(0);
    if program.as_str().is_empty() || program.params().next().is_some() {
        return Err(fields.error("the program in command must be fixed, without parameters"));
    }
    let declared = params.iter().map(|it| (&*it.name, it)).collect();
    for argument in &texts {
        check_argument(argument, &declared).map_err(|reason| fields.error(reason))?;
    }
    let environment = match fields.take("env") {
        None => Environment::None,
        Some(node) => environment(node).ok_or_else(|| {
            fields.error("env must be none, all or a list with names of variables")
        })?,
    };
    let command = Command {
        program: program.as_str().into(),
        arguments: texts.into(),
        params: params.into(),
        environment,
        timeout: fields.parsed("timeout", value::duration)?,
    };
    fields.finish()?;
    Ok(Tool::command(name, description.as_deref(), command))
}

fn check_argument(argument: &Template, params: &HashMap<&str, &Param>) -> Result<(), String> {
    for name in argument.params() {
        let Some(param) = params.get(name) else {
            return Err(format!("command uses {name:?}, which is not in params"));
        };
        if matches!(param.kind, ParamType::List(_)) && argument.sole_param().is_none() {
            return Err(format!("the array {name:?} must be alone in its element"));
        }
    }
    Ok(())
}

fn environment(node: Node) -> Option<Environment> {
    match node {
        Node::Text(text) if text == "none" => Some(Environment::None),
        Node::Text(text) if text == "all" => Some(Environment::All),
        Node::List(names) => {
            let names = names.into_iter().map(|name| match name {
                Node::Text(name) if is_variable_name(&name) => Some(name.into()),
                _ => None,
            });
            names.collect::<Option<_>>().map(Environment::Only)
        }
        _ => None,
    }
}

fn param(name: &str, node: Node) -> Result<Param, String> {
    if !is_item_name(name) {
        return Err(format!(
            "the parameter {name:?} must have 1 to 64 letters, digits, _ or -"
        ));
    }
    let mut fields = Fields::new(node, format!("params.{name}"))?;
    let kind = fields.text("type")?;
    let items = fields.text("items")?;
    let kind = match (kind.as_deref(), items) {
        (Some("array"), Some(items)) => scalar(&items).map(ParamType::List),
        (Some(kind), None) => scalar(kind).map(ParamType::One),
        _ => None,
    }
    .ok_or_else(|| {
        fields
            .error("type must be string, integer, number, boolean or array, and array needs items")
    })?;
    let (ParamType::One(scalar) | ParamType::List(scalar)) = kind;

    let mut param = Param::new(name, kind);
    param.description = fields.text("description")?.map(Into::into);
    param.required = fields.boolean("required")?.unwrap_or_default();
    param.pattern = fields.parsed("pattern", Pattern::new)?;
    param.minimum = fields.number("minimum")?;
    param.maximum = fields.number("maximum")?;
    let dash = fields.boolean("allowLeadingDash")?;
    param.allow_leading_dash = dash.unwrap_or_default();

    if scalar != Scalar::String && (param.pattern.is_some() || dash.is_some()) {
        return Err(fields.error("pattern and allowLeadingDash are only for strings"));
    }
    let limits = [&param.minimum, &param.maximum];
    if !matches!(scalar, Scalar::Integer | Scalar::Number) && limits.iter().any(|it| it.is_some()) {
        return Err(fields.error("minimum and maximum are only for numbers"));
    }
    if scalar == Scalar::Integer && limits.into_iter().flatten().any(|it| !is_integer(it)) {
        return Err(fields.error("minimum and maximum of an integer must be integers"));
    }
    if let (Some(minimum), Some(maximum)) = (&param.minimum, &param.maximum)
        && compare(minimum, maximum).is_gt()
    {
        return Err(fields.error("minimum is greater than maximum"));
    }
    if let Some(node) = fields.take("default") {
        let default = Value::from(node);
        let checked = param.check(&default);
        checked.map_err(|reason| fields.error(format_args!("default {reason}")))?;
        param.default = Some(default);
    }
    fields.finish()?;
    Ok(param)
}

fn scalar(name: &str) -> Option<Scalar> {
    [
        Scalar::String,
        Scalar::Integer,
        Scalar::Number,
        Scalar::Boolean,
    ]
    .into_iter()
    .find(|scalar| scalar.name() == name)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::content::{model::Action, site::testing::TestFolder};

    fn names(tools: &Tools) -> Vec<&str> {
        tools.list.items().iter().map(|tool| tool.name()).collect()
    }

    fn command_of(tools: &Tools, name: &str) -> String {
        let Action::Command(command) = tools.list.get(name).unwrap().action() else {
            panic!("not a command");
        };
        command.program.to_string()
    }

    fn load_all(folder: &TestFolder, previous: Option<&Tools>) -> Tools {
        load(&folder.open(), previous).unwrap()
    }

    #[test]
    fn params_have_a_limit() {
        let tool = |count: usize| {
            let params = (0..count).map(|it| format!("  p{it}: {{type: string}}\n"));
            format!("command: [x]\nparams:\n{}", params.collect::<String>())
        };
        let files = [
            ("tools/ok.yaml", tool(PARAMS_MAX)),
            ("tools/bad.yaml", tool(PARAMS_MAX + 1)),
        ];
        let folder = TestFolder::new(&files.each_ref().map(|(path, text)| (*path, &**text)));
        assert_eq!(names(&load_all(&folder, None)), ["ok"]);
        assert!(folder.log()[0].contains("more than 256 params"));
    }

    #[test]
    fn declaration_of_the_spec_is_read() {
        let folder = TestFolder::new(&[(
            "tools/ping.yaml",
            r#"
name: ping
description: Testa a resposta de um host
command: ["ping", "-c", "{{count}}", "{{host}}", "{{ports}}"]
params:
  host:
    type: string
    description: Nome ou IP
    required: true
    pattern: "^[A-Za-z0-9.:-]+$"
  count:
    type: integer
    default: 3
    minimum: 1
    maximum: 10
  ports:
    type: array
    items: integer
    minimum: 1
env: [API_URL]
timeout: 45s
"#,
        )]);
        let tools = load_all(&folder, None);
        assert!(folder.log().is_empty());
        let tool = tools.list.get("ping").unwrap();
        assert_eq!(tool.description(), Some("Testa a resposta de um host"));
        let schema: Value = serde_json::from_str(tool.input_schema().get()).unwrap();
        assert_eq!(schema["required"], json!(["host"]));
        assert_eq!(schema["properties"]["count"]["default"], 3);
        assert_eq!(schema["properties"]["ports"]["items"]["minimum"], 1);
        let Action::Command(command) = tool.action() else {
            panic!("not a command");
        };
        assert_eq!(&*command.program, "ping");
        assert_eq!(command.arguments.len(), 4);
        let order: Vec<_> = command.params.iter().map(|it| &*it.name).collect();
        assert_eq!(order, ["host", "count", "ports"]);
        assert_eq!(
            command.environment,
            Environment::Only(["API_URL".into()].into())
        );
        assert_eq!(command.timeout, Some(Duration::from_secs(45)));
    }

    #[test]
    fn invalid_declarations_are_refused_with_the_reason() {
        for (text, reason) in [
            ("command: [x]\nname: other", "file name"),
            ("command: [x]\nother: 1", "unknown field \"other\""),
            ("command: x", "command must be a list"),
            ("command: []", "command must be a list"),
            ("command: [x, 5]", "must be text"),
            ("command: [\"x\", \"a\\0b\"]", "must be text"),
            ("command: ['']", "must be fixed"),
            (
                "command: ['{{a}}']\nparams: {a: {type: string}}",
                "must be fixed",
            ),
            ("command: [x, '{{a}}']", "not in params"),
            (
                "command: [x, '-a={{a}}']\nparams: {a: {type: array, items: string}}",
                "alone",
            ),
            ("command: [x]\nenv: some", "env must be"),
            ("command: [x]\nenv: [1]", "env must be"),
            ("command: [x]\ntimeout: 30", "timeout must be text"),
            ("command: [x]\ntimeout: 1d", "timeout"),
            ("command: [x]\nparams: [a]", "params must have fields"),
            ("command: [x]\nparams: {'a b': {type: string}}", "parameter"),
            ("command: [x]\nparams: {a: {}}", "type must be"),
            ("command: [x]\nparams: {a: {type: object}}", "type must be"),
            ("command: [x]\nparams: {a: {type: array}}", "type must be"),
            (
                "command: [x]\nparams: {a: {type: string, items: string}}",
                "type must be",
            ),
            (
                "command: [x]\nparams: {a: {type: array, items: array}}",
                "type must be",
            ),
            (
                "command: [x]\nparams: {a: {type: string, enum: [b]}}",
                "unknown field",
            ),
            (
                "command: [x]\nparams: {a: {type: string, minimum: 1}}",
                "only for numbers",
            ),
            (
                "command: [x]\nparams: {a: {type: integer, pattern: b}}",
                "only for strings",
            ),
            (
                "command: [x]\nparams: {a: {type: integer, minimum: 1.5}}",
                "integers",
            ),
            (
                "command: [x]\nparams: {a: {type: number, minimum: 2, maximum: 1}}",
                "greater",
            ),
            (
                "command: [x]\nparams: {a: {type: string, pattern: '('}}",
                "pattern",
            ),
            (
                "command: [x]\nparams: {a: {type: integer, default: b}}",
                "default must",
            ),
            (
                "command: [x]\nparams: {a: {type: string, default: -b}}",
                "dash",
            ),
            ("command: [", "invalid YAML"),
        ] {
            let folder =
                TestFolder::new(&[("tools/t.yaml", text), ("tools/ok.yaml", "command: [x]")]);
            assert_eq!(names(&load_all(&folder, None)), ["ok"], "{text}");
            let log = folder.log();
            assert_eq!(log.len(), 1, "{text}: {log:?}");
            assert!(log[0].starts_with("content_invalid tools/t.yaml: "));
            assert!(log[0].contains(reason), "{text}: {log:?}");
        }
        let folder = TestFolder::new(&[("tools/a b.yaml", "command: [x]")]);
        assert!(names(&load_all(&folder, None)).is_empty());
        assert_eq!(folder.log().len(), 1);
    }

    #[test]
    fn central_file_and_folder_are_combined() {
        let folder = TestFolder::new(&[
            (
                "tools.yaml",
                "tools:\n- {name: a, command: [central]}\n- {name: b, command: [central]}\n\
                 - {name: c}\n- {command: [x]}\n- {name: a, command: [again]}\n",
            ),
            ("tools/b.json", r#"{"command": ["single"]}"#),
            ("tools/d.yaml", "command: [single]"),
            ("tools/script.sh", "echo"),
        ]);
        let tools = load_all(&folder, None);
        // As duas `a` saem: valer uma delas seria uma escolha escondida (RF-01).
        assert_eq!(names(&tools), ["b", "d"]);
        assert_eq!(command_of(&tools, "b"), "single");
        let log = folder.log().join("\n");
        for expected in [
            "tools[0]: the name \"a\" is repeated",
            "tools[2]",
            "tools[3]: name is required",
            "tools[4]: the name \"a\" is repeated",
            "tool_overridden",
        ] {
            assert!(log.contains(expected), "{expected}: {log}");
        }

        // O arquivo de `tools/` vale mesmo inválido.
        folder.write("tools/b.json", "{");
        assert_eq!(names(&load_all(&folder, None)), ["d"]);
        for text in ["", "[]", "tools: {}", "tools: []\nother: 1"] {
            let folder = TestFolder::new(&[("tools.yaml", text)]);
            assert!(names(&load_all(&folder, None)).is_empty());
            assert_eq!(folder.log().len(), 1, "{text}");
        }
    }

    #[test]
    fn invalid_json_hides_the_valid_yaml() {
        let folder = TestFolder::new(&[
            ("tools.json", "{"),
            ("tools.yaml", "tools: [{name: a, command: [x]}]"),
            ("tools/b.json", "{"),
            ("tools/b.yaml", "command: [x]"),
        ]);
        assert!(names(&load_all(&folder, None)).is_empty());
        let log = folder.log();
        let count = |event: &str| log.iter().filter(|it| it.starts_with(event)).count();
        assert_eq!((count("yaml_ignored"), count("content_invalid")), (2, 2));
    }

    #[test]
    fn broken_file_keeps_the_previous_version_and_logs_once() {
        let central = |b: &str| format!("tools:\n- {{name: a, command: [x]}}\n- {{name: b, {b}}}");
        let folder = TestFolder::new(&[
            ("tools.yaml", &central("command: [old]")),
            ("tools/c.yaml", "command: [old]"),
        ]);
        let first = load_all(&folder, None);
        folder.write("tools.yaml", central("command: 1"));
        folder.write("tools/c.yaml", "command: 1");
        assert_ne!(signature(&folder.open()).unwrap(), first.signature());
        let second = load_all(&folder, Some(&first));
        assert_eq!(names(&second), ["a", "b", "c"]);
        assert_eq!(command_of(&second, "b"), "old");
        assert_eq!(command_of(&second, "c"), "old");
        assert_eq!(folder.log().len(), 2);
        // Outra tool muda: as quebradas não são relidas nem registradas de novo.
        folder.write("tools/d.yaml", "command: [x]");
        let third = load_all(&folder, Some(&second));
        assert_eq!(names(&third), ["a", "b", "c", "d"]);
        assert!(Arc::ptr_eq(
            third.list.get("c").unwrap(),
            first.list.get("c").unwrap()
        ));
        assert!(folder.log().is_empty());

        folder.write("tools.yaml", "tools: 1");
        let fourth = load_all(&folder, Some(&third));
        assert_eq!(names(&fourth), ["a", "b", "c", "d"]);
        std::fs::remove_file(folder.path().join("tools/c.yaml")).unwrap();
        assert!(load_all(&folder, Some(&fourth)).list.get("c").is_none());
        assert_eq!(names(&load_all(&folder, None)), ["d"]);
    }

    /// 006 RF-01: nem a versão anterior volta, nem uma declaração inválida deixa
    /// valer a outra. O arquivo de `tools/` continua acima do central.
    #[test]
    fn repeated_names_leave_together() {
        let central = |more: &str| format!("tools:\n- {{name: a, command: [one]}}\n{more}");
        let folder = TestFolder::new(&[("tools.yaml", &central("- {name: b, command: [x]}\n"))]);
        let first = load_all(&folder, None);
        assert_eq!(names(&first), ["a", "b"]);
        for second in ["{name: a, command: [two]}", "{name: a, command: 1}"] {
            folder.write("tools.yaml", central(&format!("- {second}\n")));
            assert!(
                names(&load_all(&folder, Some(&first))).is_empty(),
                "{second}"
            );
            let log = folder.log();
            assert_eq!(log.len(), 2, "{log:?}");
            assert!(
                log.iter()
                    .all(|it| it.contains("the name \"a\" is repeated"))
            );
        }
        folder.write("tools/a.yaml", "command: [single]");
        let tools = load_all(&folder, Some(&first));
        assert_eq!(command_of(&tools, "a"), "single");
    }

    /// 007 RF-18.
    #[test]
    fn invalid_tool_gives_its_name_back_to_the_automatic_one() {
        let folder = TestFolder::new(&[
            ("tools/read_skill.yaml", "command: 1"),
            ("tools.yaml", "tools: [{name: list_skills}]"),
        ]);
        let open = folder.open();
        let tools = load(&open, None).unwrap();
        let list = tools.with_skills(open.journal());
        let automatic: Vec<_> = list.items().iter().map(|it| it.action()).collect();
        assert!(matches!(
            automatic[..],
            [Action::ListSkills, Action::ReadSkill]
        ));
        let log = folder.log();
        assert_eq!(log.len(), 2, "{log:?}");
        for file in ["tools/read_skill.yaml", "tools.yaml"] {
            let start = format!("content_invalid {file}: ");
            assert!(log.iter().any(|it| it.starts_with(&start)), "{log:?}");
        }
    }

    #[test]
    fn automatic_tools_give_way_to_the_user() {
        let folder = TestFolder::new(&[("tools/read_skill.yaml", "command: [mine]")]);
        let open = folder.open();
        let tools = load(&open, None).unwrap();
        assert_eq!(names(&tools), [READ_SKILL]);
        assert!(folder.log().is_empty());
        let list = tools.with_skills(open.journal());
        let names: Vec<_> = list.items().iter().map(|it| it.name()).collect();
        assert_eq!(names, [LIST_SKILLS, READ_SKILL]);
        assert_eq!(command_of(&tools, READ_SKILL), "mine");
        assert!(Arc::ptr_eq(&list.items()[1], &tools.list.items()[0]));
        assert_eq!(folder.log().len(), 1);
    }

    #[test]
    fn link_to_outside_is_not_read() {
        let outside = TestFolder::new(&[("x.yaml", "command: [x]")]);
        let folder = TestFolder::new(&[("shared/ok.yaml", "command: [x]")]);
        folder.link(outside.path().join("x.yaml"), "tools/out.yaml");
        folder.link("../shared/ok.yaml", "tools/ok.yaml");
        assert_eq!(names(&load_all(&folder, None)), ["ok"]);
        assert_eq!(folder.log().len(), 1);
    }
}
