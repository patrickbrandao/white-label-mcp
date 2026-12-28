//! Mutação que respeita a sintaxe. Trocar bytes quase sempre estraga o JSON e o
//! YAML, e a entrada morre no leitor; aqui, um valor inteiro dá lugar a outro.

use libfuzzer_sys::fuzzer_mutate;
use serde_json::{Map, Value, json};
use white_label_mcp::content::node::{self, Format};

/// Altera `data` e devolve o novo tamanho. `structured` recebe o texto e devolve
/// outro, e é tentada em metade das vezes.
pub fn mutate(
    data: &mut [u8],
    size: usize,
    max_size: usize,
    seed: u32,
    structured: impl FnOnce(&str, &mut Random) -> Option<String>,
) -> usize {
    let mut random = Random(u64::from(seed) | 1 << 40);
    if random.below(2) == 0
        && let Ok(text) = str::from_utf8(&data[..size])
        && let Some(text) = structured(text, &mut random)
        && text.len() <= max_size
    {
        data[..text.len()].copy_from_slice(text.as_bytes());
        return text.len();
    }
    fuzzer_mutate(data, size, max_size)
}

/// Altera um valor de um documento em JSON ou YAML. O resultado é JSON, que os
/// dois leitores aceitam. `None` se o texto não puder ser lido.
pub fn change(text: &str, random: &mut Random) -> Option<String> {
    let mut value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => Value::from(node::parse(Format::Yaml, text).ok()?),
    };
    let whole = value.clone();
    let target = random.below(count(&value));
    let place = nth(&mut value, &mut { target })?;
    match (place, random.below(4)) {
        (Value::Object(fields), 0) if !fields.is_empty() => {
            let name = key(fields, random);
            fields.remove(&name);
        }
        (Value::Object(fields), 1) if !fields.is_empty() => {
            // Um campo com o nome de outro, ou com um que não existe.
            let name = key(fields, random);
            let value = fields.remove(&name)?;
            let names = ["a", "b", "x", "name", "", "id", "token", "default"];
            fields.insert(names[random.below(names.len())].to_owned(), value);
        }
        (Value::Array(items), 0) if !items.is_empty() => {
            items.remove(random.below(items.len()));
        }
        (Value::Array(items), 1) => items.push(other(&whole, random)),
        (place, _) => *place = other(&whole, random),
    }
    serde_json::to_string(&value).ok()
}

/// Um valor que costuma causar problema, ou outro do próprio documento.
fn other(whole: &Value, random: &mut Random) -> Value {
    let known = [
        json!(null),
        json!(true),
        json!(false),
        json!(0),
        json!(-1),
        json!(1.5),
        json!(-0.0),
        json!(1e300),
        json!(u64::MAX),
        json!(i64::MIN),
        json!([]),
        json!({}),
        json!(""),
        json!("-"),
        json!("-x"),
        json!("a"),
        json!("0"),
        json!("null"),
        json!("a b\n"),
        json!("a\0b"),
        json!("{{a}}"),
        json!("{{b}}{{a}}"),
        json!("é🦀\u{2028}"),
        json!("x".repeat(65)),
        json!(["-x", "", null]),
        json!({"a": "{{a}}"}),
    ];
    let index = random.below(known.len() * 2);
    known.get(index).cloned().unwrap_or_else(|| {
        let mut whole = whole.clone();
        let target = random.below(count(&whole));
        nth(&mut whole, &mut { target }).map_or(Value::Null, |it| it.take())
    })
}

fn key(fields: &Map<String, Value>, random: &mut Random) -> String {
    let index = random.below(fields.len());
    fields.keys().nth(index).cloned().unwrap_or_default()
}

fn count(value: &Value) -> usize {
    1 + match value {
        Value::Array(items) => items.iter().map(count).sum(),
        Value::Object(fields) => fields.values().map(count).sum(),
        _ => 0,
    }
}

/// O valor de número `left`, contando a partir da raiz.
fn nth<'a>(value: &'a mut Value, left: &mut usize) -> Option<&'a mut Value> {
    if *left == 0 {
        return Some(value);
    }
    *left -= 1;
    match value {
        Value::Array(items) => items.iter_mut().find_map(|it| nth(it, left)),
        Value::Object(fields) => fields.values_mut().find_map(|it| nth(it, left)),
        _ => None,
    }
}

/// Números a partir da semente que a libFuzzer dá, para que ela possa repetir.
pub struct Random(u64);

impl Random {
    pub fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % limit.max(1) as u64).unwrap_or_default()
    }
}
