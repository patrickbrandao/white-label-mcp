//! Dos argumentos em JSON aos argumentos do processo (006 RF-04 a RF-08).
//!
//! Nada aqui vira árvore: um corpo de 1 MiB, com uma lista de números, ocuparia
//! dezenas de vezes mais. Os motivos das recusas não trazem valores.

use std::{ffi::OsStr, fmt, os::unix::ffi::OsStrExt};

use serde::{
    Deserializer as _,
    de::{Error as _, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Value, value::RawValue};

use crate::content::model::{Command, PARAMS_MAX, Param, ParamType, Piece, Scalar, Template};

/// Teto da soma dos argumentos, com [`OVERHEAD`] por argumento. O do Linux
/// costuma ser de 2 MiB, com o ambiente; cada argumento tem até 128 KiB, e isso
/// só ele confere.
const TOTAL_MAX: usize = 1024 * 1024;
/// O que um argumento custa além do texto. Limita uma lista de itens minúsculos.
const OVERHEAD: usize = 16;

/// Motivo de recusa por tamanho, aqui ou no sistema operacional.
pub const TOO_LONG: &str = "the arguments are too long for a command";

/// Textos sem o caractere nulo, em um só bloco de memória.
#[derive(Debug, Default)]
pub struct Texts {
    /// Cada um seguido de um byte nulo.
    bytes: Vec<u8>,
    count: usize,
}

impl Texts {
    fn push<'a>(&mut self, pieces: impl IntoIterator<Item = &'a str>) -> Result<(), String> {
        self.count += 1;
        for piece in pieces {
            // O conteúdo e a declaração já foram conferidos; isto garante que um
            // texto nunca vire dois.
            if piece.contains('\0') {
                return Err("must not have null characters".to_owned());
            }
            if self.bytes.len() + piece.len() + self.count * OVERHEAD > TOTAL_MAX {
                return Err(TOO_LONG.to_owned());
            }
            self.bytes.extend_from_slice(piece.as_bytes());
        }
        self.bytes.push(0);
        Ok(())
    }

    fn slices(&self) -> impl Iterator<Item = &[u8]> {
        let texts = self.bytes.split_inclusive(|byte| *byte == 0);
        texts.map(|text| &text[..text.len() - 1])
    }

    pub fn iter(&self) -> impl Iterator<Item = &OsStr> {
        self.slices().map(OsStr::from_bytes)
    }
}

/// Valor de um parâmetro, já como texto.
enum Given {
    One(String),
    List(Texts),
}

/// Confere `arguments` e monta os argumentos do comando, sem o programa. O erro é
/// o motivo, para o agente.
pub fn prepare(command: &Command, arguments: &str) -> Result<Texts, String> {
    let params = &command.params;
    let mut values: Vec<Option<Given>> = params.iter().map(|_| None).collect();
    for (name, raw) in fields(arguments)? {
        let Some(index) = params.iter().position(|param| *param.name == *name) else {
            let name: String = name.chars().take(64).collect();
            return Err(format!("unknown parameter {name:?}"));
        };
        if values[index].is_some() {
            return Err(format!("{name}: repeated"));
        }
        let value = given(&params[index], raw.get());
        values[index] = Some(value.map_err(|reason| format!("{name}: {reason}"))?);
    }
    for (param, value) in params.iter().zip(&mut values) {
        if value.is_some() {
            continue;
        }
        if param.required {
            return Err(format!("{}: required", param.name));
        }
        if let Some(default) = &param.default {
            *value = Some(from_default(param, default)?);
        }
    }

    let value_of = |name: &str| {
        let index = params.iter().position(|param| *param.name == *name)?;
        values[index].as_ref()
    };
    let mut texts = Texts::default();
    for template in &command.arguments {
        push_element(&mut texts, params, template, &value_of)?;
    }
    Ok(texts)
}

/// Um elemento de `command`: nenhum, um ou, com uma lista, vários argumentos.
fn push_element<'v>(
    texts: &mut Texts,
    params: &[Param],
    template: &Template,
    value_of: &impl Fn(&str) -> Option<&'v Given>,
) -> Result<(), String> {
    if let Some(Given::List(items)) = template.sole_param().and_then(value_of) {
        return items.slices().try_for_each(|item| {
            let item = str::from_utf8(item).map_err(|error| error.to_string())?;
            texts.push([item])
        });
    }
    let mut pieces = Vec::new();
    for piece in template.pieces() {
        pieces.push(match piece {
            Piece::Text(text) => text,
            Piece::Param(name) => match value_of(name) {
                Some(Given::One(text)) => text,
                // Opcional ausente: o elemento inteiro sai (RF-06).
                None => return Ok(()),
                // A leitura da declaração já recusa (RF-05).
                Some(Given::List(_)) => {
                    return Err(format!("{name}: an array must be alone in its element"));
                }
            },
        });
    }
    // O valor do primeiro parâmetro já foi conferido. Se for vazio, o começo do
    // argumento é o que vem depois, e pode virar uma opção (RF-08).
    if let Some(Piece::Param(name)) = template.pieces().next()
        && pieces[0].is_empty()
        && pieces
            .iter()
            .find(|it| !it.is_empty())
            .is_some_and(|it| it.starts_with('-'))
        && !params
            .iter()
            .any(|it| *it.name == *name && it.allow_leading_dash)
    {
        return Err(format!(
            "{name}: must not be empty, because the argument would start with a dash"
        ));
    }
    texts.push(pieces)
}

fn given(param: &Param, raw: &str) -> Result<Given, String> {
    match param.kind {
        ParamType::One(scalar) => one(param, scalar, raw).map(Given::One),
        ParamType::List(scalar) => {
            let mut texts = Texts::default();
            let mut index = 0;
            each_item(raw, |item| {
                index += 1;
                let text = one(param, scalar, item.get());
                let text = text.map_err(|reason| format!("item {index}: {reason}"))?;
                texts.push([&*text])
            })?;
            Ok(Given::List(texts))
        }
    }
}

fn one(param: &Param, scalar: Scalar, raw: &str) -> Result<String, String> {
    // Um valor aninhado nunca é aceito e não deve virar árvore.
    if raw.starts_with(['[', '{']) {
        return Err(format!("must be of type {}", scalar.name()));
    }
    let value: Value = serde_json::from_str(raw).map_err(|_| "is not a valid value".to_owned())?;
    param.check_one(&value)?;
    Ok(text(scalar, value, Some(raw)))
}

fn from_default(param: &Param, value: &Value) -> Result<Given, String> {
    match (param.kind, value) {
        (ParamType::List(scalar), Value::Array(items)) => {
            let mut texts = Texts::default();
            for item in items {
                texts.push([&*text(scalar, item.clone(), None)])?;
            }
            Ok(Given::List(texts))
        }
        (ParamType::One(scalar) | ParamType::List(scalar), value) => {
            Ok(Given::One(text(scalar, value.clone(), None)))
        }
    }
}

/// Valor já conferido, como texto. Números vão como o cliente os escreveu, para
/// não perder precisão; `3.0` e `3e0`, em um parâmetro inteiro, viram `3`, e zero
/// negativo é `0` (RF-08).
fn text(scalar: Scalar, value: Value, raw: Option<&str>) -> String {
    let is_plain = |raw: &str| {
        scalar == Scalar::Number || raw.bytes().all(|it| it == b'-' || it.is_ascii_digit())
    };
    match value {
        Value::String(text) => text,
        Value::Number(number) => {
            let text = match raw {
                Some(raw) if is_plain(raw) => raw.to_owned(),
                _ => match number.as_f64() {
                    Some(float) if scalar == Scalar::Integer && number.is_f64() => {
                        format!("{float:.0}")
                    }
                    _ => number.to_string(),
                },
            };
            if is_negative_zero(&text) {
                "0".to_owned()
            } else {
                text
            }
        }
        other => other.to_string(),
    }
}

/// `-0`, `-0.0`, `-0e5`... Um valor pequeno demais para o tipo não é zero.
fn is_negative_zero(number: &str) -> bool {
    let digits = number.split(['e', 'E']).next().unwrap_or_default();
    digits
        .strip_prefix('-')
        .is_some_and(|it| it.bytes().all(|byte| matches!(byte, b'0' | b'.')))
}

/// Campos do objeto, sem interpretar os valores.
fn fields(arguments: &str) -> Result<Vec<(String, &RawValue)>, String> {
    struct Fields;

    impl<'de> Visitor<'de> for Fields {
        type Value = Vec<(String, &'de RawValue)>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut fields = Vec::new();
            while let Some(field) = map.next_entry()? {
                if fields.len() == PARAMS_MAX {
                    return Err(M::Error::custom("too many parameters"));
                }
                fields.push(field);
            }
            Ok(fields)
        }
    }

    let mut json = serde_json::Deserializer::from_str(arguments);
    let fields = json.deserialize_map(Fields);
    fields.map_err(|_| format!("must be an object with up to {PARAMS_MAX} parameters"))
}

/// Entrega os itens de uma lista, um a um, e para na primeira recusa.
fn each_item<'a>(
    raw: &'a str,
    action: impl FnMut(&'a RawValue) -> Result<(), String>,
) -> Result<(), String> {
    struct Items<'r, F> {
        action: F,
        refusal: &'r mut Option<String>,
    }

    impl<'de, F: FnMut(&'de RawValue) -> Result<(), String>> Visitor<'de> for Items<'_, F> {
        type Value = ();

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an array")
        }

        fn visit_seq<S: SeqAccess<'de>>(mut self, mut items: S) -> Result<(), S::Error> {
            while let Some(item) = items.next_element()? {
                if let Err(reason) = (self.action)(item) {
                    *self.refusal = Some(reason);
                    // Sem o resto: a lista pode ser grande.
                    return Err(S::Error::custom("refused"));
                }
            }
            Ok(())
        }
    }

    let mut refusal = None;
    let visitor = Items {
        action,
        refusal: &mut refusal,
    };
    let mut json = serde_json::Deserializer::from_str(raw);
    let result = json.deserialize_seq(visitor);
    result.map_err(|_| refusal.unwrap_or_else(|| "must be an array".to_owned()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::content::{
        model::{Action, Tool},
        site::testing::TestFolder,
        tools,
    };

    /// Monta os argumentos de uma tool declarada em YAML.
    fn build(declaration: &str, arguments: &str) -> Result<Vec<String>, String> {
        let folder = TestFolder::new(&[("tools/t.yaml", declaration)]);
        let tools = tools::load(&folder.open(), None).unwrap();
        assert!(folder.log().is_empty(), "{:?}", folder.log());
        let tool: &Tool = tools.list.get("t").unwrap();
        let Action::Command(command) = tool.action() else {
            panic!("not a command");
        };
        let texts = prepare(command, arguments)?;
        let texts = texts.iter().map(|it| it.to_str().unwrap().to_owned());
        Ok(texts.collect())
    }

    const TEXT: &str = "command: [x, '{{a}}']\nparams: {a: {type: string, required: true}}";

    #[test]
    fn a_text_is_always_a_single_argument() {
        for text in [
            "; rm -rf /",
            "$(id) `id` ${HOME}",
            "\"a\" 'b' \\",
            " two  words ",
            "line\nbreak\r\n\ttab",
            "",
            "é {{a}} 🦀",
            "* ? [a] ~ | & < >",
        ] {
            let arguments = json!({ "a": text }).to_string();
            assert_eq!(build(TEXT, &arguments).unwrap(), [text]);
        }
    }

    #[test]
    fn elements_follow_the_declaration() {
        let tool = "command: [x, -v, '--a={{a}}-{{b}}', '{{ a }}', '{{list}}', '{{b}}', end]\n\
                    params:\n  a: {type: string}\n  b: {type: integer, default: 3}\n  \
                    list: {type: array, items: string}";
        for (arguments, expected) in [
            // Opcional ausente: sai o elemento inteiro.
            ("{}", &["-v", "{{ a }}", "3", "end"][..]),
            (
                r#"{"a":"{{b}}","list":["1 2","","{{a}}"],"b":7}"#,
                &[
                    "-v",
                    "--a={{b}}-7",
                    "{{ a }}",
                    "1 2",
                    "",
                    "{{a}}",
                    "7",
                    "end",
                ],
            ),
            (r#"{"list":[]}"#, &["-v", "{{ a }}", "3", "end"]),
        ] {
            assert_eq!(build(tool, arguments).unwrap(), expected, "{arguments}");
        }
    }

    #[test]
    fn numbers_keep_what_the_client_wrote() {
        let tool = |kind: &str| {
            format!("command: [x, '{{{{a}}}}']\nparams: {{a: {{type: {kind}, required: true}}}}")
        };
        for (kind, value, expected) in [
            ("integer", "3", "3"),
            ("integer", "-3", "-3"),
            ("integer", "3.0", "3"),
            ("integer", "-0.0", "0"),
            ("integer", "-0", "0"),
            // Sem `float_roundtrip`, seria lido como o número anterior.
            ("integer", "9007199254740991.0", "9007199254740991"),
            ("number", "-0", "0"),
            ("number", "-0.0", "0"),
            ("number", "-0.00E5", "0"),
            ("number", "0.0", "0.0"),
            ("number", "-0.05", "-0.05"),
            ("number", "-1e-5", "-1e-5"),
            ("integer", "1e3", "1000"),
            (
                "integer",
                "123456789012345678901234",
                "123456789012345678901234",
            ),
            ("number", "1.50", "1.50"),
            ("number", "-1E5", "-1E5"),
            ("boolean", "true", "true"),
        ] {
            let result = build(&tool(kind), &format!(r#"{{"a":{value}}}"#));
            assert_eq!(result.unwrap(), [expected], "{kind} {value}");
        }
        let defaults = "command: [x, '{{a}}', '{{b}}', '{{c}}']\nparams:\n  \
                        a: {type: integer, default: 3.0}\n  b: {type: number, default: 1.5}\n  \
                        c: {type: array, items: boolean, default: [true, false]}";
        assert_eq!(
            build(defaults, "{}").unwrap(),
            ["3", "1.5", "true", "false"]
        );
        let zeros = "command: [x, '{{a}}', '{{b}}', '{{c}}']\nparams:\n  \
                     a: {type: integer, default: -0.0}\n  b: {type: number, default: -0.0}\n  \
                     c: {type: array, items: number, default: [-0.0, -1.5]}";
        assert_eq!(build(zeros, "{}").unwrap(), ["0", "0", "0", "-1.5"]);
        assert_eq!(build(zeros, r#"{"c":[-0,-0e1]}"#).unwrap(), ["0"; 4]);
    }

    #[test]
    fn refusals_give_the_reason_without_the_value() {
        let tool = "command: [x, '{{a}}', '{{n}}', '{{l}}']\nparams:\n  \
                    a: {type: string, required: true, pattern: '^[a-z-]+$'}\n  \
                    n: {type: integer, minimum: 1, maximum: 5}\n  \
                    l: {type: array, items: integer}";
        for (arguments, reason) in [
            ("{}", "a: required"),
            (r#"{"a":null}"#, "a: must be of type string"),
            (r#"{"a":["secret"]}"#, "a: must be of type string"),
            (r#"{"a":"Secret"}"#, "a: does not match the pattern"),
            (r#"{"a":"-secret"}"#, "a: must not start with a dash"),
            (
                r#"{"a":"a\u0000secret"}"#,
                "a: must not have null characters",
            ),
            (r#"{"a":"\ud800"}"#, "a: is not a valid value"),
            (r#"{"a":"a","a":"b"}"#, "a: repeated"),
            (r#"{"a":"a","n":6}"#, "n: must be at most 5"),
            (r#"{"a":"a","n":"6"}"#, "n: must be of type integer"),
            (r#"{"a":"a","n":1.5}"#, "n: must be of type integer"),
            (r#"{"a":"a","n":1e999}"#, "n: is not a valid value"),
            (r#"{"a":"a","l":1}"#, "l: must be an array"),
            (
                r#"{"a":"a","l":[1,"x"]}"#,
                "l: item 2: must be of type integer",
            ),
            (
                r#"{"a":"a","l":[[1]]}"#,
                "l: item 1: must be of type integer",
            ),
            (r#"{"a":"a","other":1}"#, "unknown parameter \"other\""),
            ("[]", "must be an object with up to 256 parameters"),
        ] {
            assert_eq!(
                build(tool, arguments),
                Err(reason.to_owned()),
                "{arguments}"
            );
        }
        let many: Vec<_> = (0..=PARAMS_MAX).map(|it| format!("\"p{it}\":1")).collect();
        let many = format!("{{{}}}", many.join(","));
        assert!(build(tool, &many).unwrap_err().contains("up to 256"));
    }

    #[test]
    fn a_leading_dash_needs_permission() {
        let tool = "command: [x, '{{a}}']\nparams: {a: {type: array, items: string, \
                    allowLeadingDash: true}}";
        assert_eq!(build(tool, r#"{"a":["-n","b"]}"#).unwrap(), ["-n", "b"]);
    }

    #[test]
    fn an_empty_text_does_not_let_a_dash_lead() {
        let tool = |elements: &str, dash: bool| {
            format!(
                "command: [x, {elements}]\nparams:\n  \
                 a: {{type: string, default: '', allowLeadingDash: {dash}}}\n  \
                 b: {{type: string, default: ''}}\n  c: {{type: integer, default: -5}}"
            )
        };
        let refusal = "a: must not be empty, because the argument would start with a dash";
        for (elements, arguments) in [
            ("'{{a}}-{{b}}'", r#"{"a":"","b":"rf"}"#),
            // O valor padrão também conta.
            ("'{{a}}-{{b}}'", "{}"),
            ("'{{a}}{{b}}-x'", "{}"),
            ("'{{a}}{{c}}'", "{}"),
        ] {
            let result = build(&tool(elements, false), arguments);
            assert_eq!(result, Err(refusal.to_owned()), "{elements} {arguments}");
            // Com a permissão, o começo já é escolha do agente.
            let result = build(&tool(elements, true), arguments).unwrap();
            assert!(result[0].starts_with('-'), "{result:?}");
        }
        for (elements, arguments, expected) in [
            ("'{{a}}-{{b}}'", r#"{"a":"x"}"#, "x-"),
            ("'{{c}}-{{b}}'", "{}", "-5-"),
            // O começo é de quem declarou a tool.
            ("'-{{a}}{{b}}'", "{}", "-"),
            ("'{{a}}{{b}}'", "{}", ""),
        ] {
            let result = build(&tool(elements, false), arguments);
            assert_eq!(result.unwrap(), [expected], "{elements} {arguments}");
        }
    }

    #[test]
    fn size_has_a_limit() {
        let list = "command: [x, '{{a}}']\nparams: {a: {type: array, items: integer}}";
        let items = |count: usize| format!(r#"{{"a":[{}1]}}"#, "1,".repeat(count - 1));
        assert_eq!(build(list, &items(50_000)).unwrap().len(), 50_000);
        assert!(build(list, &items(100_000)).unwrap_err().contains(TOO_LONG));
        // Um valor citado muitas vezes também não ocupa mais do que o teto.
        let element = "'{{a}}', ".repeat(200);
        let tool = format!("command: [x, {element}]\nparams: {{a: {{type: string}}}}");
        let arguments = json!({ "a": "b".repeat(100_000) }).to_string();
        assert_eq!(build(&tool, &arguments), Err(TOO_LONG.to_owned()));
    }
}
