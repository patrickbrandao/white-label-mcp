//! Módulos do white-label-mcp. O binário os liga em `src/main.rs`; a biblioteca
//! existe para que testes de integração e fuzzing os usem diretamente.
//!
//! As responsabilidades e as dependências permitidas estão em
//! `specs/001-arquitetura.md`.

pub mod access;
pub mod cache;
pub mod config;
pub mod content;
pub mod observability;
pub mod protocol;
pub mod tools;
pub mod transport;

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    /// Lê todo o código de um módulo, sem as linhas de comentário.
    fn read_module(dir: &Path, code: &mut String) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                read_module(&path, code);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                for line in fs::read_to_string(&path).unwrap().lines() {
                    if !line.trim_start().starts_with("//") {
                        code.push_str(line);
                        code.push('\n');
                    }
                }
            }
        }
    }

    fn assert_absent(module: &str, forbidden: &[&str]) {
        let mut code = String::new();
        read_module(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src")
                .join(module),
            &mut code,
        );
        for item in forbidden {
            assert!(
                !code.contains(item),
                "`{module}` não pode depender de `{item}` (specs/001-arquitetura.md)"
            );
        }
    }

    #[test]
    fn protocol_knows_neither_http_nor_files() {
        assert_absent(
            "protocol",
            &[
                "axum",
                "hyper",
                "crate::transport",
                "crate::access",
                "crate::cache",
                "std::fs",
                "std::path",
                "tokio::fs",
                // Dá a pasta do servidor; é só para `tools`.
                "ToolHost",
            ],
        );
    }

    #[test]
    fn content_does_not_know_the_protocol() {
        assert_absent(
            "content",
            &[
                "axum",
                "hyper",
                "crate::protocol",
                "crate::transport",
                "crate::cache",
            ],
        );
    }
}
