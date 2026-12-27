//! Token de acesso, sem formas de mostrá-lo por engano.

use std::{fmt, fs::File, io::Read, path::Path};

/// Maior token aceito, em bytes.
const TOKEN_MAX: u64 = 4096;

/// Token de acesso. `Debug` não mostra o valor, e não há `Display` nem
/// `Serialize`; por isso um token não compila como campo de log:
///
/// ```compile_fail
/// use white_label_mcp::{config::Token, observability::log};
///
/// log::info("x").field("token", Token::new("a").unwrap()).emit();
/// ```
///
/// Também não há `PartialEq`: a comparação precisa ser em tempo constante.
#[derive(Clone)]
pub struct Token(Box<str>);

impl Token {
    /// Aceita só o que cabe em `Authorization: Bearer`: caracteres ASCII
    /// visíveis, sem espaços. O motivo da recusa não contém o valor.
    pub fn new(text: &str) -> Result<Self, String> {
        if text.is_empty() {
            Err("the token is empty".to_owned())
        } else if text.len() as u64 > TOKEN_MAX {
            Err(format!("the token is longer than {TOKEN_MAX} bytes"))
        } else if !text.bytes().all(|byte| byte.is_ascii_graphic()) {
            Err("the token must have only visible ASCII characters, without spaces".to_owned())
        } else {
            Ok(Self(text.into()))
        }
    }

    /// Lê o token de um arquivo, sem os espaços e quebras de linha das pontas.
    ///
    /// O motivo da recusa não cita o caminho: um engano comum é informar o
    /// próprio token no lugar dele.
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let unreadable = |error| format!("cannot read the token file: {error}");
        // Antes de abrir: a abertura de um pipe sem escritor não retornaria.
        if !path.metadata().map_err(unreadable)?.is_file() {
            return Err("the token path is not a regular file".to_owned());
        }
        let mut content = Vec::new();
        File::open(path)
            // Folga para as quebras de linha do fim.
            .and_then(|file| file.take(TOKEN_MAX + 16).read_to_end(&mut content))
            .map_err(unreadable)?;
        match str::from_utf8(content.trim_ascii()) {
            Ok(text) => Self::new(text),
            Err(_) => Err("the token file is not UTF-8 text".to_owned()),
        }
    }

    /// Valor do token, para a comparação. Nunca o registre.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(***)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_content(content: &[u8]) -> Result<Token, String> {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), content).unwrap();
        Token::from_file(file.path())
    }

    #[test]
    fn debug_hides_the_value() {
        let token = Token::new("s3cret-value").unwrap();
        assert_eq!(token.expose(), "s3cret-value");
        assert_eq!(format!("{token:?}"), "Token(***)");
    }

    #[test]
    fn refusal_does_not_contain_the_value() {
        let long = "s3cret".repeat(1000);
        for text in ["", " ", "s3cret value", "s3cret\n", "s3cretá", &long] {
            assert!(!Token::new(text).unwrap_err().contains("s3cret"));
        }
        assert!(Token::new(&"x".repeat(4096)).is_ok());
    }

    #[test]
    fn file_content_is_trimmed() {
        assert_eq!(from_content(b" s3cret\r\n").unwrap().expose(), "s3cret");
        let longest = format!("{}\n", "x".repeat(4096));
        assert!(from_content(longest.as_bytes()).is_ok());
    }

    #[test]
    fn unusable_file_is_refused_without_its_content_or_path() {
        for content in [&b""[..], b" \n", b"s3cret\nsecond", b"s3cret\xff"] {
            assert!(!from_content(content).unwrap_err().contains("s3cret"));
        }
        assert!(from_content(&[b'x'; 8192]).is_err());
        assert!(
            !Token::from_file(Path::new("s3cret"))
                .unwrap_err()
                .contains("s3cret")
        );
        assert!(Token::from_file(&std::env::temp_dir()).is_err());
    }
}
