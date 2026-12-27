//! Escrita de JSON direto em bytes, sem montar árvores.
//!
//! Tudo o que sai daqui ocupa uma única linha, para caber em um evento SSE.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Serialize;
use serde_json::{ser::Formatter, value::RawValue};

/// JSON em construção. Quem escreve abre e fecha objetos e listas; as vírgulas
/// são automáticas.
#[derive(Debug, Default)]
pub struct Json(Vec<u8>);

impl Json {
    pub fn with_capacity(bytes: usize) -> Self {
        Self(Vec::with_capacity(bytes))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    /// Texto JSON já pronto.
    pub fn raw(&mut self, text: &str) -> &mut Self {
        self.0.extend_from_slice(text.as_bytes());
        self
    }

    /// Começa mais um item: põe a vírgula, se não for o primeiro. Só pode ser
    /// chamado entre valores completos.
    pub fn item(&mut self) -> &mut Self {
        if !matches!(self.0.last(), None | Some(b'{' | b'[' | b':')) {
            self.0.push(b',');
        }
        self
    }

    /// Começa mais um campo. O valor vem em seguida.
    pub fn key(&mut self, name: &str) -> &mut Self {
        self.item().value(name).raw(":")
    }

    pub fn value(&mut self, value: &(impl Serialize + ?Sized)) -> &mut Self {
        serde_json::to_writer(&mut self.0, value)
            .expect("writing text and numbers to memory cannot fail");
        self
    }

    pub fn field(&mut self, name: &str, value: &(impl Serialize + ?Sized)) -> &mut Self {
        self.key(name).value(value)
    }

    pub fn optional(&mut self, name: &str, value: Option<&str>) -> &mut Self {
        match value {
            Some(value) => self.field(name, value),
            None => self,
        }
    }

    /// Valor que veio pronto do conteúdo. Uma quebra de linha em JSON válido só
    /// existe entre valores, e vira espaço.
    pub fn embed(&mut self, value: &RawValue) -> &mut Self {
        let start = self.0.len();
        self.raw(value.get());
        for byte in &mut self.0[start..] {
            if matches!(byte, b'\n' | b'\r') {
                *byte = b' ';
            }
        }
        self
    }
}

/// Acrescenta `text` com os escapes de uma string JSON, sem as aspas. Partes
/// escritas em sequência formam a mesma string que o texto inteiro formaria.
pub fn push_escaped(out: &mut Vec<u8>, text: &str) {
    /// Formato padrão, sem as aspas.
    struct Unquoted;

    impl Formatter for Unquoted {
        fn begin_string<W: ?Sized + std::io::Write>(&mut self, _: &mut W) -> std::io::Result<()> {
            Ok(())
        }

        fn end_string<W: ?Sized + std::io::Write>(&mut self, _: &mut W) -> std::io::Result<()> {
            Ok(())
        }
    }

    text.serialize(&mut serde_json::Serializer::with_formatter(out, Unquoted))
        .expect("writing text to memory cannot fail");
}

/// Acrescenta `bytes` em Base64. Só a última parte de um arquivo pode ter
/// tamanho que não seja múltiplo de 3.
pub fn push_base64(out: &mut Vec<u8>, bytes: &[u8]) {
    let start = out.len();
    out.resize(start + bytes.len().div_ceil(3) * 4, 0);
    STANDARD
        .encode_slice(bytes, &mut out[start..])
        .expect("the space was computed for this input");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commas_go_only_between_items() {
        let mut out = Json::default();
        out.raw("{").field("a", &1).optional("b", None);
        out.optional("c", Some("x\"")).key("d").raw("[");
        out.item().value(&1).item().value("y").raw("]}");
        let text = String::from_utf8(out.into_bytes()).unwrap();
        assert_eq!(text, r#"{"a":1,"c":"x\"","d":[1,"y"]}"#);
    }

    #[test]
    fn embedded_json_stays_in_one_line() {
        let raw = RawValue::from_string("{\r\n \"a\": \"x\\ny\"\n}".into()).unwrap();
        let mut out = Json::default();
        out.embed(&raw);
        let text = String::from_utf8(out.into_bytes()).unwrap();
        assert_eq!(text, "{   \"a\": \"x\\ny\" }");
    }

    #[test]
    fn escaped_parts_equal_the_whole_string() {
        let text = "a\"b\\c\n\r\t\u{0}\u{1f}\u{7f}é世🦀\u{2028}</script>";
        let whole = serde_json::to_vec(text).unwrap();
        for (split, _) in text.char_indices() {
            let mut out = b"\"".to_vec();
            push_escaped(&mut out, &text[..split]);
            push_escaped(&mut out, &text[split..]);
            out.push(b'"');
            assert_eq!(out, whole);
        }
    }

    #[test]
    fn base64_parts_equal_the_whole_file() {
        let bytes = Vec::from_iter(0..=255_u8);
        for size in [0, 1, 2, 3, 254, 255, 256] {
            let mut out = Vec::new();
            for part in bytes[..size].chunks(99) {
                push_base64(&mut out, part);
            }
            assert_eq!(out, STANDARD.encode(&bytes[..size]).into_bytes());
        }
    }
}
