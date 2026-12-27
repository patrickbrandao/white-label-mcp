//! URIs publicadas: `wlm://resources/<caminho>` e `skill://<nome>/<arquivo>`.
//!
//! Este é o único lugar que decodifica uma URI vinda do cliente. Um
//! [`ResourceUri`] nunca contém `..`, item oculto nem barra codificada. Falta a
//! quem lê o disco conferir os links simbólicos.

use std::{
    fmt::{self, Write},
    sync::Arc,
};

use super::model::is_skill_name;

const RESOURCES: &str = "wlm://resources/";
const SKILLS: &str = "skill://";
/// Maior caminho aceito, igual ao `PATH_MAX` do Linux.
const PATH_MAX: usize = 4096;

/// URI de um arquivo publicado. Duas grafias da mesma URI são iguais depois de
/// interpretadas; [`Display`](fmt::Display) escreve sempre a forma canônica.
/// Clonar não copia os textos: uma assinatura aparece em várias estruturas.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResourceUri {
    /// Arquivo de `resources/`, com o caminho relativo a essa pasta.
    Resource { path: Arc<str> },
    /// Arquivo de `skills/<name>/`, com o caminho relativo à pasta da skill.
    Skill { name: Arc<str>, path: Arc<str> },
}

impl ResourceUri {
    /// Arquivo de `resources/`. `None` se o caminho não pode ser publicado:
    /// vazio, longo demais, com item oculto ou com caractere de controle.
    pub fn resource(path: &str) -> Option<Self> {
        is_publishable(path).then(|| Self::Resource { path: path.into() })
    }

    /// Arquivo de uma skill. `None` nos casos de [`Self::resource`] e quando o
    /// nome da skill é inválido.
    pub fn skill(name: &str, path: &str) -> Option<Self> {
        (is_skill_name(name) && is_publishable(path)).then(|| Self::Skill {
            name: name.into(),
            path: path.into(),
        })
    }

    /// Interpreta a URI enviada por um cliente. `None` equivale a recurso
    /// inexistente (007 RF-10).
    pub fn parse(text: &str) -> Option<Self> {
        if let Some(path) = text.strip_prefix(RESOURCES) {
            return Self::resource(&decode(path)?);
        }
        let (name, path) = text.strip_prefix(SKILLS)?.split_once('/')?;
        Self::skill(name, &decode(path)?)
    }
}

impl fmt::Display for ResourceUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = match self {
            Self::Resource { path } => {
                f.write_str(RESOURCES)?;
                path
            }
            Self::Skill { name, path } => {
                write!(f, "{SKILLS}{name}/")?;
                path
            }
        };
        for byte in path.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                    f.write_char(byte.into())?;
                }
                _ => write!(f, "%{byte:02X}")?,
            }
        }
        Ok(())
    }
}

/// Itens iniciados por ponto são ignorados em todo o projeto (003 RF-03), o que
/// já exclui `.` e `..`.
fn is_publishable(path: &str) -> bool {
    path.len() <= PATH_MAX
        && !path.contains(char::is_control)
        && path
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.'))
}

/// Decodifica `%XX`. Recusa a barra codificada, que mudaria a divisão do
/// caminho, e os delimitadores de consulta e fragmento.
fn decode(text: &str) -> Option<String> {
    if text.contains(['?', '#']) {
        return None;
    }
    let mut bytes = Vec::with_capacity(text.len());
    let mut pieces = text.split('%');
    bytes.extend_from_slice(pieces.next()?.as_bytes());
    for piece in pieces {
        let (code, rest) = piece.as_bytes().split_at_checked(2)?;
        let digit = |byte: u8| char::from(byte).to_digit(16);
        let byte = u8::try_from(digit(code[0])? * 16 + digit(code[1])?).ok()?;
        if byte == b'/' {
            return None;
        }
        bytes.push(byte);
        bytes.extend_from_slice(rest);
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_characters_survive_the_round_trip() {
        for (path, uri) in [
            ("a.md", "wlm://resources/a.md"),
            (
                "manual/guia rápido.md",
                "wlm://resources/manual/guia%20r%C3%A1pido.md",
            ),
            ("100%?#.txt", "wlm://resources/100%25%3F%23.txt"),
            ("a\\b", "wlm://resources/a%5Cb"),
        ] {
            let parsed = ResourceUri::resource(path).unwrap();
            assert_eq!(parsed.to_string(), uri);
            assert_eq!(ResourceUri::parse(uri), Some(parsed));
        }
        let skill = ResourceUri::skill("code-review", "references/a b.md").unwrap();
        assert_eq!(skill.to_string(), "skill://code-review/references/a%20b.md");
        assert_eq!(ResourceUri::parse(&skill.to_string()), Some(skill));
    }

    #[test]
    fn other_spellings_become_the_canonical_form() {
        for text in ["wlm://resources/%61%2emd", "wlm://resources/a%2Emd"] {
            let uri = ResourceUri::parse(text).unwrap();
            assert_eq!(uri.to_string(), "wlm://resources/a.md");
        }
    }

    #[test]
    fn escapes_and_malformed_uris_are_refused() {
        for text in [
            "",
            "a.md",
            "file:///etc/passwd",
            "wlm://other/a.md",
            "wlm://resources",
            "wlm://resources/",
            "wlm://resources//etc/passwd",
            "wlm://resources/a/",
            "wlm://resources/../server.json",
            "wlm://resources/a/../../server.json",
            "wlm://resources/%2e%2e/server.json",
            "wlm://resources/.%2E/server.json",
            "wlm://resources/..%2Fserver.json",
            "wlm://resources/a%2Fb",
            "wlm://resources/a%2fb",
            "wlm://resources/.hidden",
            "wlm://resources/a%00b",
            "wlm://resources/a%0Ab",
            "wlm://resources/%",
            "wlm://resources/%2",
            "wlm://resources/%zz",
            "wlm://resources/%+1",
            "wlm://resources/%ff",
            "wlm://resources/a.md?x=1",
            "wlm://resources/a.md#x",
            "skill://code-review",
            "skill://code-review/",
            "skill://../server.json",
            "skill://%2e%2e/server.json",
            "skill://Code/SKILL.md",
            "skill://code/../../server.json",
        ] {
            assert_eq!(ResourceUri::parse(text), None, "{text}");
        }
        assert!(ResourceUri::resource(&"a".repeat(PATH_MAX)).is_some());
        assert!(ResourceUri::resource(&"a".repeat(PATH_MAX + 1)).is_none());
    }
}
