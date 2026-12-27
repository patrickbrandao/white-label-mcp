//! Identificador de uma requisição JSON-RPC.

use serde::{Serialize, Serializer};
use serde_json::value::RawValue;

/// Maior identificador aceito, em bytes. Ele fica na RAM enquanto a chamada ou o
/// canal de avisos durar.
const ID_MAX: usize = 1024;

/// Texto ou número inteiro. `1` e `"1"` são diferentes, e o número volta com os
/// mesmos dígitos, qualquer que seja o tamanho.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RequestId {
    Number(Box<str>),
    Text(Box<str>),
}

impl RequestId {
    /// `None` se não for texto nem inteiro. `null` não é aceito pelo MCP.
    pub(super) fn parse(raw: &RawValue) -> Option<Self> {
        let raw = raw.get();
        let id = if raw.starts_with('"') {
            Self::Text(serde_json::from_str(raw).ok()?)
        } else {
            let digits = raw.strip_prefix('-').unwrap_or(raw);
            // O texto já passou pelo leitor de JSON: só dígitos é um inteiro.
            digits
                .bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| Self::Number(raw.into()))?
        };
        let (Self::Number(text) | Self::Text(text)) = &id;
        (text.len() <= ID_MAX).then_some(id)
    }
}

impl Serialize for RequestId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text(text) => serializer.serialize_str(text),
            Self::Number(digits) => serde_json::from_str::<&RawValue>(digits)
                .map_err(serde::ser::Error::custom)?
                .serialize(serializer),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Option<RequestId> {
        RequestId::parse(serde_json::from_str(text).unwrap())
    }

    #[test]
    fn the_id_returns_exactly_as_it_came() {
        for text in [
            "0",
            "-7",
            "123456789012345678901234567890",
            r#""""#,
            r#""1""#,
            r#""a\"b\\é""#,
        ] {
            let id = parse(text).unwrap();
            assert_eq!(serde_json::to_string(&id).unwrap(), text);
        }
        assert_ne!(parse("1"), parse(r#""1""#));
    }

    #[test]
    fn other_types_are_refused() {
        for text in ["null", "true", "1.5", "1e3", "[]", "{}", r#""\ud800""#] {
            assert_eq!(parse(text), None, "{text}");
        }
        assert!(parse(&"9".repeat(ID_MAX)).is_some());
        assert!(parse(&"9".repeat(ID_MAX + 1)).is_none());
        assert!(parse(&format!("\"{}\"", "a".repeat(ID_MAX + 1))).is_none());
    }
}
