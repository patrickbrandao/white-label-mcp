//! Montagem do comando de uma tool (006 RF-04 a RF-09).
//!
//! Entrada: a declaração em YAML, uma linha `===` e os argumentos em JSON.
//!
//! Nenhum processo é criado: a declaração e os argumentos são aleatórios, e o
//! fuzzing não pode executar nada na máquina. Quem confere o programa que de fato
//! roda é `tests/tools_command.rs`.

// Propriedade: o programa é fixo e nenhum valor o altera; cada valor vira um só
// argumento, sem byte nulo, sem trocar marcações que vieram em um valor e sem deixar
// um texto virar opção.
#![no_main]

use std::{cell::RefCell, collections::HashMap, fs, path::PathBuf, sync::Arc};

use libfuzzer_sys::{Corpus, fuzz_mutator, fuzz_target};
use serde_json::{Number, Value, value::RawValue};
use white_label_mcp::{
    content::{
        model::{Action, Command, Param, ParamType, Piece, Scalar, Template, Tool},
        node::{self, Format},
        site::Site,
        tools,
    },
    fuzzing_arguments::{TOO_LONG, prepare},
};
use white_label_mcp_fuzz::{
    config, folder,
    mutate::{change, mutate},
    pairs, write,
};

/// Teto da soma dos argumentos (006 RF-10).
const TOTAL_MAX: usize = 1024 * 1024;

thread_local!(static PLACE: RefCell<Place> = RefCell::new(Place::new()));

fuzz_target!(|data: &[u8]| -> Corpus {
    let Some((declaration, arguments)) = str::from_utf8(data)
        .ok()
        .and_then(|it| it.split_once("\n===\n"))
    else {
        return Corpus::Reject;
    };
    // O protocolo só entrega objetos JSON.
    let is_object = arguments.starts_with('{') && arguments.ends_with('}');
    if !is_object || serde_json::from_str::<&RawValue>(arguments).is_err() {
        return Corpus::Reject;
    }
    PLACE.with_borrow_mut(|place| {
        let Some(tool) = place.tool(declaration) else {
            return Corpus::Keep;
        };
        let Action::Command(command) = tool.action() else {
            panic!("not a command");
        };
        let prepared = prepare(command, arguments);
        let expected = expected(command, arguments);
        match (&prepared, &expected) {
            (Ok(texts), Some(expected)) => {
                let texts: Vec<_> = texts.iter().map(|it| it.to_str().unwrap()).collect();
                assert_eq!(&texts, expected);
                assert!(texts.iter().all(|it| !it.contains('\0')));
                assert!(texts.iter().map(|it| it.len()).sum::<usize>() <= TOTAL_MAX);
                check_dashes(command, arguments);
            }
            (Ok(_), None) => panic!("invalid arguments were accepted"),
            (Err(reason), Some(_)) => {
                assert!(reason == TOO_LONG || reason.contains("must not be empty"));
            }
            (Err(reason), None) => check_reason(reason, command, declaration, arguments),
        }
        Corpus::Keep
    })
});

fuzz_mutator!(|data: &mut [u8], size: usize, max_size: usize, seed: u32| {
    mutate(data, size, max_size, seed, |text, random| {
        let (mut declaration, mut arguments) = text
            .split_once("\n===\n")
            .map(|(declaration, arguments)| (declaration.to_owned(), arguments.to_owned()))?;
        // Os argumentos variam mais: cada declaração nova é lida do disco.
        match random.below(4) {
            0 => declaration = change(&declaration, random)?,
            _ => arguments = change(&arguments, random)?,
        }
        Some(format!("{declaration}\n===\n{arguments}"))
    })
});

// --- O que se espera -------------------------------------------------------------

/// Argumentos que a spec manda montar. `None` se a chamada deve ser recusada.
fn expected(command: &Command, arguments: &str) -> Option<Vec<String>> {
    let mut values: HashMap<&str, Vec<String>> = HashMap::new();
    for (name, raw) in pairs(arguments)? {
        let param = command.params.iter().find(|it| *it.name == *name)?;
        let value: Value = serde_json::from_str(raw.get()).ok()?;
        param.check(&value).ok()?;
        let raws: Vec<&RawValue> = match param.kind {
            ParamType::One(_) => vec![raw],
            ParamType::List(_) => serde_json::from_str(raw.get()).ok()?,
        };
        let texts = raws.iter().map(|it| text(param, it.get())).collect();
        if values.insert(&param.name, texts).is_some() {
            return None;
        }
    }
    for param in &command.params {
        if values.contains_key(&*param.name) {
            continue;
        }
        if param.required {
            return None;
        }
        let texts = match &param.default {
            None => continue,
            Some(Value::Array(items)) => items
                .iter()
                .map(|it| text(param, &it.to_string()))
                .collect(),
            Some(value) => vec![text(param, &value.to_string())],
        };
        values.insert(&param.name, texts);
    }
    let mut elements = Vec::new();
    for template in &command.arguments {
        if let Some(name) = template.sole_param() {
            elements.extend(values.get(name).into_iter().flatten().cloned());
            continue;
        }
        let pieces = template.pieces().map(|piece| match piece {
            Piece::Text(text) => Some(text),
            Piece::Param(name) => match values.get(name).map(Vec::as_slice) {
                Some([text]) => Some(text.as_str()),
                _ => None,
            },
        });
        elements.extend(pieces.collect::<Option<String>>());
    }
    Some(elements)
}

/// Um valor válido, como texto. Um número vai como foi escrito; se for inteiro,
/// só com algarismos. Zero negativo vai como `0` (RF-08).
fn text(param: &Param, raw: &str) -> String {
    let (ParamType::One(scalar) | ParamType::List(scalar)) = param.kind;
    let is_digits = |it: &str| {
        it.trim_start_matches('-')
            .bytes()
            .all(|it| it.is_ascii_digit())
    };
    let is_zero = |it: &str| {
        let digits = it.split(['e', 'E']).next().unwrap_or_default();
        !digits.contains(|it: char| matches!(it, '1'..='9'))
    };
    match scalar {
        Scalar::Integer | Scalar::Number if raw.starts_with('-') && is_zero(raw) => "0".to_owned(),
        Scalar::String => serde_json::from_str(raw).unwrap(),
        Scalar::Integer if !is_digits(raw) => {
            let digits = format!("{:.0}", raw.parse::<f64>().unwrap() + 0.0);
            assert!(is_digits(&digits), "not an integer");
            digits
        }
        Scalar::Integer | Scalar::Number | Scalar::Boolean => raw.to_owned(),
    }
}

/// 006 RF-08: um elemento que começa por um texto do agente só começa por `-` com
/// permissão.
fn check_dashes(command: &Command, arguments: &str) {
    for template in &command.arguments {
        let Some(Piece::Param(name)) = template.pieces().next() else {
            continue;
        };
        let param = command.params.iter().find(|it| *it.name == *name).unwrap();
        let is_text = matches!(
            param.kind,
            ParamType::One(Scalar::String) | ParamType::List(Scalar::String)
        );
        if !is_text || param.allow_leading_dash {
            continue;
        }
        let only = Command {
            program: command.program.clone(),
            arguments: Box::new([template.clone()]),
            params: command.params.clone(),
            environment: command.environment.clone(),
            timeout: command.timeout,
        };
        let texts = prepare(&only, arguments).expect("the whole command was accepted");
        assert!(
            texts
                .iter()
                .all(|it| !it.as_encoded_bytes().starts_with(b"-"))
        );
    }
}

/// Se o motivo é, por inteiro, o nome de um parâmetro declarado e um texto que não
/// depende do que foi enviado. Sem isto, um valor igual a um pedaço do texto, como
/// `s not match the p`, passaria por vazamento.
fn is_fixed(reason: &str, command: &Command) -> bool {
    command.params.iter().any(|param| {
        let text = reason.strip_prefix(&*param.name);
        let Some(text) = text.and_then(|it| it.strip_prefix(": ")) else {
            return false;
        };
        let item = text
            .strip_prefix("item ")
            .and_then(|it| it.split_once(": "));
        let text = match item {
            Some((index, text)) if index.parse::<usize>().is_ok() => text,
            _ => text,
        };
        let limit = |text: &str, limit: &Option<Number>| {
            let limit = limit.as_ref().map(ToString::to_string);
            limit.is_some_and(|it| text == it)
        };
        match text {
            "repeated"
            | "required"
            | "must be an array"
            | "must not be empty"
            | "is not a valid value"
            | "must not start with a dash"
            | "does not match the pattern"
            | "must not have null characters"
            | "an array must be alone in its element" => true,
            _ => {
                let least = text.strip_prefix("must be at least ");
                let most = text.strip_prefix("must be at most ");
                let kind = text.strip_prefix("must be of type ");
                least.is_some_and(|it| limit(it, &param.minimum))
                    || most.is_some_and(|it| limit(it, &param.maximum))
                    || kind
                        .is_some_and(|it| matches!(it, "string" | "integer" | "number" | "boolean"))
            }
        }
    })
}

/// O motivo vai para o agente e pode ir ao log: não traz os valores (006 e 010
/// RF-15).
fn check_reason(reason: &str, command: &Command, declaration: &str, arguments: &str) {
    if reason.starts_with("unknown parameter") || is_fixed(reason, command) {
        return;
    }
    for (_, raw) in pairs(arguments).unwrap_or_default() {
        if let Ok(value) = serde_json::from_str::<String>(raw.get())
            && value.len() >= 16
            && !declaration.contains(&value)
        {
            assert!(!reason.contains(&value), "the reason has a value");
        }
    }
}

/// O primeiro elemento de `command`, direto do arquivo.
fn declared_program(declaration: &str) -> Option<String> {
    let text = declaration.strip_prefix('\u{feff}').unwrap_or(declaration);
    let node = Value::from(node::parse(Format::Yaml, text).ok()?);
    node["command"][0].as_str().map(str::to_owned)
}

// --- Leitura -------------------------------------------------------------------

struct Place {
    root: PathBuf,
    site: Arc<Site>,
    /// Declarações já lidas: o disco é a parte mais lenta.
    known: HashMap<String, Option<Arc<Tool>>>,
}

impl Place {
    fn new() -> Self {
        let root = folder("command");
        fs::create_dir_all(root.join("tools")).unwrap();
        let config = config(&[
            (
                "WLM_ROOT",
                root.to_str().expect("the temporary folder is UTF-8"),
            ),
            ("WLM_MODE", "single"),
        ]);
        Self {
            site: Arc::new(Site::new(&config.unwrap()).unwrap()),
            known: HashMap::new(),
            root,
        }
    }

    fn tool(&mut self, declaration: &str) -> Option<Arc<Tool>> {
        if let Some(tool) = self.known.get(declaration) {
            return tool.clone();
        }
        write(&self.root, "tools/t.yaml", declaration);
        let folder = self.site.open("", &"fuzz".into(), None).ok().unwrap();
        let tool = tools::load(&folder, None).unwrap().list.get("t").cloned();
        if let Some(Action::Command(command)) = tool.as_deref().map(Tool::action) {
            assert_eq!(
                Some(&*command.program),
                declared_program(declaration).as_deref()
            );
            assert!(
                Template::new(command.program.clone())
                    .params()
                    .next()
                    .is_none()
            );
        }
        if self.known.len() == 4096 {
            self.known.clear();
        }
        self.known.insert(declaration.to_owned(), tool.clone());
        tool
    }
}
