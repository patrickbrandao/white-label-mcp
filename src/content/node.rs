//! Leitura de JSON e YAML para uma árvore própria, com limites.
//!
//! Os dois formatos passam pela mesma árvore e pelas mesmas regras: chave
//! repetida é erro, a ordem das chaves é mantida, e um arquivo pequeno não vira
//! uma árvore enorme por meio de âncoras. As mensagens de erro nunca trazem
//! valores do arquivo.

use std::{
    cell::{Cell, RefCell},
    fmt,
};

use serde::{
    Deserializer, Serialize, Serializer,
    de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor},
    ser::{SerializeMap, SerializeSeq},
};
use serde_json::{Map, Number, Value};

/// Níveis de listas e mapas.
const DEPTH_MAX: usize = 64;
/// Chaves e valores da árvore, contados depois de resolver as âncoras.
const NODES_MAX: usize = 100_000;
/// Eventos do analisador YAML, inclusive os repetidos por âncoras.
const EVENTS_MAX: usize = 4 * NODES_MAX;
/// Texto que as âncoras podem acrescentar, além de repetir o arquivo uma vez.
const EXTRA_TEXT: usize = 64 * 1024;

const TOO_MANY_ITEMS: &str = "the file has too many items";
const TOO_MUCH_TEXT: &str = "the anchors expand to too much text";
const TOO_DEEP: &str = "the file has too many nested levels";
const REPEATED_KEY: &str = "repeated key";
const UNKNOWN_PLACE: &str = "unknown position";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Json,
    Yaml,
}

/// Valor lido de um arquivo.
#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Null,
    Bool(bool),
    Number(Number),
    Text(String),
    List(Vec<Node>),
    /// Na ordem do arquivo, sem repetição.
    Map(Vec<(String, Node)>),
}

/// Interpreta um documento. O erro é o motivo, para o log.
pub fn parse(format: Format, text: &str) -> Result<Node, String> {
    read(format, text, &[]).map_err(|(problem, place)| format!("{problem} at {place}"))
}

/// Posição de um campo de um documento já interpretado. `path` são os nomes dos
/// campos, a partir da raiz. Só um erro precisa dela, e por isso o documento é
/// lido de novo, em vez de todo [`Node`] guardar a sua.
pub fn position(format: Format, text: &str, path: &[&str]) -> String {
    match read(format, text, path) {
        Err((_, place)) => place,
        Ok(_) => UNKNOWN_PLACE.to_owned(),
    }
}

/// O erro é o motivo e a posição. Com `wanted`, a leitura para nesse campo.
fn read(format: Format, text: &str, wanted: &[&str]) -> Result<Node, (String, String)> {
    let limits = Limits {
        nodes: Cell::new(NODES_MAX),
        text: Cell::new(text.len().saturating_mul(2).saturating_add(EXTRA_TEXT)),
        problem: RefCell::new(None),
    };
    let result = match format {
        Format::Json => {
            let mut deserializer = serde_json::Deserializer::from_str(text);
            let seed = Seed(&limits, 0, wanted);
            seed.deserialize(&mut deserializer)
                .and_then(|node| deserializer.end().map(|()| node))
                .map_err(|error| {
                    let place = format!("line {}, column {}", error.line(), error.column());
                    ("invalid JSON".to_owned(), place)
                })
        }
        Format::Yaml => serde_saphyr::with_deserializer_from_str_with_options(
            text,
            yaml_options(),
            |deserializer| Seed(&limits, 0, wanted).deserialize(deserializer),
        )
        .map_err(|error| {
            let place = error.location().map_or_else(
                || UNKNOWN_PLACE.to_owned(),
                |it| format!("line {}, column {}", it.line(), it.column()),
            );
            (yaml_problem(&error).to_owned(), place)
        }),
    };
    result.map_err(|(problem, place)| (limits.problem.take().unwrap_or(problem), place))
}

/// Regras do YAML 1.2, para que `no` e `010` continuem texto.
fn yaml_options() -> serde_saphyr::Options {
    serde_saphyr::options! {
        budget: serde_saphyr::budget! {
            max_depth: DEPTH_MAX,
            flow_nesting_limit: DEPTH_MAX,
            // Conta o que não chega à árvore, como a chave `<<`: quem limita os
            // itens, do mesmo modo que em JSON, é `Limits`.
            max_nodes: EVENTS_MAX,
            max_events: EVENTS_MAX,
            max_anchors: 1_000,
            max_aliases: 10_000,
            max_documents: 2,
            max_recorded_anchor_events: EVENTS_MAX,
            max_recorded_anchor_bytes: 4 * 1024 * 1024,
        },
        alias_limits: serde_saphyr::alias_limits! {
            max_total_replayed_events: EVENTS_MAX,
            max_replay_stack_depth: DEPTH_MAX,
        },
        strict_booleans: true,
        leading_zero_numbers_as_strings: true,
        allow_numeric_underscores: false,
        with_snippet: false,
    }
}

/// Descrição sem o texto do erro original, que cita trechos do arquivo.
fn yaml_problem(error: &serde_saphyr::Error) -> &'static str {
    use serde_saphyr::Error;
    match error {
        Error::WithSnippet { error, .. } => yaml_problem(error),
        Error::DuplicateMappingKey { .. } => REPEATED_KEY,
        Error::MultipleDocuments { .. } => "the file has more than one YAML document",
        Error::NonFiniteFloat { .. } => "the number is not finite",
        Error::Budget { .. }
        | Error::AliasReplayLimitExceeded { .. }
        | Error::AliasExpansionLimitExceeded { .. }
        | Error::AliasReplayStackDepthExceeded { .. } => "the YAML is too complex",
        _ => "invalid YAML",
    }
}

struct Limits {
    nodes: Cell<usize>,
    text: Cell<usize>,
    /// Motivo definido por este módulo, que não contém valores do arquivo.
    problem: RefCell<Option<String>>,
}

impl Limits {
    fn fail<E: de::Error>(&self, problem: &str) -> E {
        self.problem.replace(Some(problem.to_owned()));
        E::custom(problem)
    }

    fn take_item<E: de::Error>(&self) -> Result<(), E> {
        let left = self.nodes.get().checked_sub(1);
        self.nodes
            .set(left.ok_or_else(|| self.fail(TOO_MANY_ITEMS))?);
        Ok(())
    }

    fn take_text<E: de::Error>(&self, length: usize) -> Result<(), E> {
        let left = self.text.get().checked_sub(length);
        self.text.set(left.ok_or_else(|| self.fail(TOO_MUCH_TEXT))?);
        Ok(())
    }
}

/// Lê um [`Node`] no nível indicado. Por último, o que falta do caminho até o
/// campo procurado, vazio fora dele.
#[derive(Clone, Copy)]
struct Seed<'a>(&'a Limits, usize, &'a [&'a str]);

impl Seed<'_> {
    fn inner<E: de::Error>(self) -> Result<Self, E> {
        if self.1 == DEPTH_MAX {
            return Err(self.0.fail(TOO_DEEP));
        }
        Ok(Self(self.0, self.1 + 1, &[]))
    }

    /// Para o valor do campo `name`. Falha se ele for o procurado.
    fn field<E: de::Error>(self, name: &str) -> Result<Self, E> {
        let inner = self.inner()?;
        match self.2 {
            // O leitor de YAML só põe a posição da chave neste tipo de erro.
            [last] if *last == name => Err(E::unknown_field("", &[])),
            [first, rest @ ..] if *first == name => Ok(Self(inner.0, inner.1, rest)),
            _ => Ok(inner),
        }
    }
}

impl<'de> DeserializeSeed<'de> for Seed<'_> {
    type Value = Node;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Node, D::Error> {
        self.0.take_item()?;
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Seed<'_> {
    type Value = Node;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Node, E> {
        Ok(Node::Null)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Node, E> {
        Ok(Node::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Node, E> {
        Ok(Node::Number(value.into()))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Node, E> {
        Ok(Node::Number(value.into()))
    }

    // Só chega aqui o que não cabe em 64 bits. O texto preserva os algarismos.
    fn visit_i128<E: de::Error>(self, value: i128) -> Result<Node, E> {
        self.visit_string(value.to_string())
    }

    fn visit_u128<E: de::Error>(self, value: u128) -> Result<Node, E> {
        self.visit_string(value.to_string())
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Node, E> {
        Number::from_f64(value)
            .map(Node::Number)
            .ok_or_else(|| self.0.fail("the number is not finite"))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Node, E> {
        self.0.take_text(value.len())?;
        Ok(Node::Text(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Node, E> {
        self.0.take_text(value.len())?;
        Ok(Node::Text(value))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut access: A) -> Result<Node, A::Error> {
        let inner = self.inner()?;
        let mut items = Vec::new();
        while let Some(item) = access.next_element_seed(inner)? {
            items.push(item);
        }
        Ok(Node::List(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Node, A::Error> {
        // Mesmo sem campos, este nível conta.
        self.inner()?;
        let mut fields: Vec<(String, Node)> = Vec::new();
        while let Some(name) = access.next_key::<String>()? {
            self.0.take_item()?;
            self.0.take_text(name.len())?;
            let inner = self.field(&name)?;
            fields.push((name, access.next_value_seed(inner)?));
        }
        // O leitor de YAML já recusa a repetição; o de JSON, não.
        let mut names: Vec<_> = fields.iter().map(|(name, _)| name).collect();
        names.sort_unstable();
        if names.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(self.0.fail(REPEATED_KEY));
        }
        Ok(Node::Map(fields))
    }
}

impl Serialize for Node {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Bool(value) => serializer.serialize_bool(*value),
            Self::Number(value) => value.serialize(serializer),
            Self::Text(value) => serializer.serialize_str(value),
            Self::List(items) => {
                let mut list = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    list.serialize_element(item)?;
                }
                list.end()
            }
            Self::Map(fields) => {
                let mut map = serializer.serialize_map(Some(fields.len()))?;
                for (name, value) in fields {
                    map.serialize_entry(name, value)?;
                }
                map.end()
            }
        }
    }
}

impl From<Node> for Value {
    fn from(node: Node) -> Self {
        match node {
            Node::Null => Self::Null,
            Node::Bool(value) => Self::Bool(value),
            Node::Number(value) => Self::Number(value),
            Node::Text(value) => Self::String(value),
            Node::List(items) => Self::Array(items.into_iter().map(Into::into).collect()),
            Node::Map(fields) => {
                let fields = fields.into_iter().map(|(name, node)| (name, node.into()));
                Self::Object(Map::from_iter(fields))
            }
        }
    }
}

/// Campos de um mapa, retirados um a um. O que sobrar é campo desconhecido.
///
/// Os erros começam pelo lugar, como `params.host: pattern must be text`.
pub struct Fields {
    place: String,
    left: Vec<(String, Node)>,
}

impl Fields {
    /// `place` é vazio na raiz do arquivo.
    pub fn new(node: Node, place: impl Into<String>) -> Result<Self, String> {
        let place = place.into();
        match node {
            Node::Map(left) => Ok(Self { place, left }),
            _ if place.is_empty() => Err("the file must have fields".to_owned()),
            _ => Err(format!("{place} must have fields")),
        }
    }

    /// Acrescenta o lugar ao motivo.
    pub fn error(&self, reason: impl fmt::Display) -> String {
        if self.place.is_empty() {
            reason.to_string()
        } else {
            format!("{}: {reason}", self.place)
        }
    }

    pub fn take(&mut self, name: &str) -> Option<Node> {
        let index = self.left.iter().position(|(field, _)| field == name)?;
        Some(self.left.remove(index).1)
    }

    pub fn text(&mut self, name: &str) -> Result<Option<String>, String> {
        match self.take(name) {
            None => Ok(None),
            Some(Node::Text(text)) => Ok(Some(text)),
            Some(_) => Err(self.error(format_args!(
                "{name} must be text; numbers and dates need quotes"
            ))),
        }
    }

    pub fn boolean(&mut self, name: &str) -> Result<Option<bool>, String> {
        match self.take(name) {
            None => Ok(None),
            Some(Node::Bool(value)) => Ok(Some(value)),
            Some(_) => Err(self.error(format_args!("{name} must be true or false"))),
        }
    }

    pub fn number(&mut self, name: &str) -> Result<Option<Number>, String> {
        match self.take(name) {
            None => Ok(None),
            Some(Node::Number(value)) => Ok(Some(value)),
            Some(_) => Err(self.error(format_args!("{name} must be a number"))),
        }
    }

    /// Texto interpretado por `parse`, que devolve o motivo da recusa.
    pub fn parsed<T>(
        &mut self,
        name: &str,
        parse: impl FnOnce(&str) -> Result<T, String>,
    ) -> Result<Option<T>, String> {
        let Some(text) = self.text(name)? else {
            return Ok(None);
        };
        let value = parse(&text).map_err(|reason| self.error(format_args!("{name}: {reason}")))?;
        Ok(Some(value))
    }

    /// Confere se não sobrou campo.
    pub fn finish(self) -> Result<(), String> {
        match self.left.first() {
            None => Ok(()),
            Some((name, _)) => Err(self.error(format_args!("unknown field {name:?}"))),
        }
    }

    /// O mesmo sem citar o nome, que pode ser um token digitado no lugar errado.
    /// `position` acha um campo pelo nome, e `accepted` são os que existem.
    pub fn finish_unnamed(
        self,
        accepted: &[&str],
        position: impl FnOnce(&str) -> String,
    ) -> Result<(), String> {
        let Some((name, _)) = self.left.first() else {
            return Ok(());
        };
        let (place, accepted) = (position(name), accepted.join(", "));
        Err(self.error(format_args!(
            "unknown field at {place}; accepted: {accepted}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn yaml(text: &str) -> Result<Value, String> {
        parse(Format::Yaml, text).map(Into::into)
    }

    fn json_text(text: &str) -> Result<Value, String> {
        parse(Format::Json, text).map(Into::into)
    }

    #[test]
    fn both_formats_give_the_same_tree_in_file_order() {
        let from_yaml = parse(Format::Yaml, "b: [1, 2.5, x]\na: {c: null, d: true}\n").unwrap();
        let from_json = parse(
            Format::Json,
            r#"{"b": [1, 2.5, "x"], "a": {"c": null, "d": true}}"#,
        );
        assert_eq!(Ok(&from_yaml), from_json.as_ref());
        let text = serde_json::to_string(&from_yaml).unwrap();
        assert_eq!(text, r#"{"b":[1,2.5,"x"],"a":{"c":null,"d":true}}"#);
    }

    #[test]
    fn yaml_scalars_keep_what_was_written() {
        let value = yaml(
            "a: no\nb: 010\nc: 1_000\nd: 2026-01-02\ne: '1'\nf: 1.0\n1: g\n\
             h: 99999999999999999999\ni: !custom x\n",
        );
        let expected = json!({
            "a": "no", "b": "010", "c": "1_000", "d": "2026-01-02", "e": "1", "f": 1.0,
            "1": "g", "h": "99999999999999999999", "i": "x",
        });
        assert_eq!(value.unwrap(), expected);
    }

    #[test]
    fn small_use_of_anchors_works() {
        let value = yaml("base: &b {x: 1}\nother: *b\nmerged: {<<: *b, y: 2}\n").unwrap();
        assert_eq!(value["other"], json!({"x": 1}));
        assert_eq!(value["merged"], json!({"x": 1, "y": 2}));
    }

    #[test]
    fn hostile_files_are_refused_quickly() {
        // "Billion laughs", em listas e em texto.
        let mut laughs = "a0: &a0 [x, x, x, x, x, x, x, x, x]\n".to_owned();
        for level in 1..12 {
            let previous = level - 1;
            let aliases = vec![format!("*a{previous}"); 9].join(", ");
            laughs += &format!("a{level}: &a{level} [{aliases}]\n");
        }
        let long = "x".repeat(200_000);
        let copies = format!("a: &a {long}\nb: [{}]\n", vec!["*a"; 9_000].join(", "));
        let started = std::time::Instant::now();
        for text in [
            laughs,
            copies,
            "[".repeat(100_000),
            "- ".repeat(100_000),
            "a: ".to_owned() + &"{a: ".repeat(5_000),
            "a: &a [*a]\n".to_owned(),
            format!("[{}]", "1,".repeat(NODES_MAX + 1)),
            "a: *missing\n".to_owned(),
            "a: \t- b\n\"".to_owned(),
        ] {
            assert!(yaml(&text).is_err(), "{:.40}", text);
        }
        for text in [
            "[".repeat(100_000),
            "[".repeat(100) + &"]".repeat(100),
            format!("[{}1]", "1,".repeat(NODES_MAX)),
        ] {
            assert!(json_text(&text).is_err(), "{:.40}", text);
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }

    #[test]
    fn repeated_keys_and_documents_are_errors_with_position() {
        let error = json_text("{\"a\": 1,\n\"a\": 2}").unwrap_err();
        assert!(error.starts_with("repeated key at line 2"), "{error}");
        let error = yaml("a: 1\nb: 2\na: 3\n").unwrap_err();
        assert!(error.starts_with("repeated key at line 3"), "{error}");
        let error = yaml("a: 1\n---\nb: 2\n").unwrap_err();
        assert!(error.contains("more than one"), "{error}");
        assert!(yaml("a: .nan").unwrap_err().contains("finite"));
        assert!(json_text("{} {}").is_err());
        assert!(json_text("").is_err());
        assert_eq!(yaml("# nothing\n"), Ok(Value::Null));
    }

    #[test]
    fn position_is_the_one_of_the_field_in_its_place() {
        let find = |format, text: &str, path: &[&str]| {
            let place = position(format, text, path);
            assert!(!place.contains("s3cret"), "{place}");
            place
        };
        let text = "x: {s3cret: 1}\nlist:\n- s3cret: 1\na:\n  b: 1\n  s3cret: 2\ns3cret: 3\n";
        for (path, expected) in [
            (["a", "s3cret"].as_slice(), "line 6, column 3"),
            (&["s3cret"], "line 7, column 1"),
            (&["x", "s3cret"], "line 1, column 5"),
            (&["s3cret", "a"], UNKNOWN_PLACE),
            (&[], UNKNOWN_PLACE),
        ] {
            assert_eq!(find(Format::Yaml, text, path), expected, "{path:?}");
        }
        let text = "{\n\"a\": {\n\"s3cret\": 1},\n\"s3cret\": 2}";
        let place = find(Format::Json, text, &["a", "s3cret"]);
        assert!(place.starts_with("line 3,"), "{place}");
        let place = find(Format::Json, text, &["s3cret"]);
        assert!(place.starts_with("line 4,"), "{place}");
    }

    /// 003 RF-18: cada chave e cada valor contam, nos dois formatos.
    #[test]
    fn both_formats_count_the_same_items() {
        // Itens ao todo, com a própria lista.
        let list = |items: usize| format!("[{}1]", "1,".repeat(items - 2));
        let map = |fields: usize| {
            let fields: Vec<_> = (0..fields).map(|it| format!("\"{it}\": 1")).collect();
            format!("{{{}}}", fields.join(", "))
        };
        // Um mapa tem um item, mais dois por campo.
        let half = NODES_MAX / 2;
        for (text, is_accepted) in [
            (list(NODES_MAX), true),
            (list(NODES_MAX + 1), false),
            (map(half - 1), true),
            (map(half), false),
            (format!("{{\"a\": {}}}", map(half - 2)), true),
            (format!("[1, {}]", map(half - 1)), false),
        ] {
            for format in [Format::Json, Format::Yaml] {
                let result = parse(format, &text);
                assert_eq!(result.is_ok(), is_accepted, "{format:?} {text:.20}");
                if let Err(reason) = result {
                    assert!(reason.starts_with(TOO_MANY_ITEMS), "{format:?}: {reason}");
                }
            }
        }
    }

    /// 003 RF-18.
    #[test]
    fn both_formats_accept_64_levels() {
        let list = |levels: usize| "[".repeat(levels) + &"]".repeat(levels);
        let map = |levels: usize| "{\"a\": ".repeat(levels) + "1" + &"}".repeat(levels);
        let block = |levels: usize| "- ".repeat(levels) + "1";
        for (levels, is_accepted) in [(64, true), (65, false)] {
            for text in [list(levels), map(levels)] {
                for format in [Format::Json, Format::Yaml] {
                    let result = parse(format, &text);
                    assert_eq!(result.is_ok(), is_accepted, "{format:?} {levels} {text:.5}");
                }
            }
            assert_eq!(yaml(&block(levels)).is_ok(), is_accepted, "{levels}");
        }
    }

    #[test]
    fn errors_do_not_contain_values() {
        for text in ["a: 's3cret", "s3cret: [", "a: s3cret: b", "{s3cret: s3cret"] {
            assert!(!yaml(text).unwrap_err().contains("s3cret"), "{text}");
        }
        assert!(!json_text("{\"a\": s3cret}").unwrap_err().contains("s3cret"));
    }

    #[test]
    fn fields_explain_what_is_wrong() {
        let fields = |text: &str| Fields::new(parse(Format::Yaml, text).unwrap(), "here");
        let mut some = fields("a: 1\nb: x\nc: yes\n").unwrap();
        assert_eq!(some.text("none"), Ok(None));
        assert!(some.text("a").unwrap_err().starts_with("here: a must be"));
        assert!(some.boolean("c").is_err());
        let error = some.finish().unwrap_err();
        assert_eq!(error, "here: unknown field \"b\"");
        assert!(fields("- a").is_err());
        let mut some = fields("a: x").unwrap();
        let error = some.parsed("a", |_| Err::<(), _>("no".to_owned()));
        assert_eq!(error.unwrap_err(), "here: a: no");
        assert!(fields("a: x").unwrap().number("a").is_err());
    }
}
