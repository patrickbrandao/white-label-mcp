//! Arquivos Markdown com cabeçalho YAML entre linhas `---`.

use super::node::{self, Format, Node};

/// Divide o texto em cabeçalho e corpo. Sem a primeira linha `---`, não há
/// cabeçalho. O erro é o motivo, para o log.
pub fn split(text: &str) -> Result<(Option<Node>, &str), String> {
    let Some(start) = after_marker(text) else {
        return Ok((None, text));
    };
    let mut position = start;
    for line in text[start..].split_inclusive('\n') {
        if is_marker(line) {
            // Com o marcador inicial, as linhas do erro são as do arquivo.
            let header = node::parse(Format::Yaml, &text[..position])
                .map_err(|reason| format!("header: {reason}"))?;
            return Ok((Some(header), &text[position + line.len()..]));
        }
        position += line.len();
    }
    Err("the header has no closing --- line".to_owned())
}

fn after_marker(text: &str) -> Option<usize> {
    let line = text.split_inclusive('\n').next()?;
    is_marker(line).then_some(line.len())
}

fn is_marker(line: &str) -> bool {
    line.trim_end() == "---"
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn header_and_body_are_separated() {
        for text in [
            "---\na: 1\n---\nbody\n---\nend",
            "---\r\na: 1\r\n--- \r\nbody\n---\nend",
        ] {
            let (header, body) = split(text).unwrap();
            assert_eq!(Value::from(header.unwrap()), json!({"a": 1}));
            assert_eq!(body, "body\n---\nend");
        }
        assert_eq!(split("---\n---\nx").unwrap(), (Some(Node::Null), "x"));
        assert_eq!(split("---\na: 1\n---").unwrap().1, "");
        for text in ["", "body", "body\n---\na: 1\n---\n", "----\nx\n----\n"] {
            assert_eq!(split(text).unwrap(), (None, text));
        }
    }

    #[test]
    fn broken_header_is_an_error() {
        assert!(split("---\na: 1\n").unwrap_err().contains("closing"));
        let error = split("---\na: 1\nb: [\n---\nbody").unwrap_err();
        assert!(error.starts_with("header: invalid YAML at line"), "{error}");
    }
}
