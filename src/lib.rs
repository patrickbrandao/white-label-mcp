//! Módulos do white-label-mcp. O binário os liga em `src/main.rs`; a biblioteca
//! existe para que testes de integração e fuzzing os usem diretamente.
//!
//! As responsabilidades e as dependências permitidas estão em
//! `specs/001-arquitetura.md`.

pub mod access;
pub mod cache;
pub mod config;
pub mod content;
mod memory;
pub mod observability;
pub mod protocol;
pub mod tools;
pub mod transport;

/// O mesmo arquivo de `tools`, de onde só sai o processo pronto. Existe apenas
/// nos alvos de `fuzz/`, para conferir os argumentos sem criar processos.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
#[path = "tools/arguments.rs"]
pub mod fuzzing_arguments;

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

    /// Caminhos completos de todos os `use`, um por linha: `use a::{b, c::d as e};`
    /// dá `a::b` e `a::c::d`.
    fn imports(code: &str) -> String {
        let mut paths = String::new();
        let mut rest = code;
        while let Some(start) = rest.find("use ") {
            let is_word = !rest[..start].ends_with(|it: char| it.is_alphanumeric() || it == '_');
            rest = &rest[start + 4..];
            if is_word {
                let tree = &rest[..rest.find(';').unwrap_or(rest.len())];
                let lines = tree.lines().map(|it| it.split("//").next().unwrap().trim());
                expand("", &lines.collect::<Vec<_>>().join(" "), &mut paths);
            }
        }
        paths
    }

    fn expand(prefix: &str, tree: &str, paths: &mut String) {
        let tree = tree.trim();
        let Some((head, group)) = tree.split_once('{') else {
            let path = tree.split(" as ").next().unwrap().trim();
            let path = format!("{prefix}{path}");
            paths.push_str(path.strip_suffix("::self").unwrap_or(&path));
            paths.push('\n');
            return;
        };
        let prefix = format!("{prefix}{}", head.trim());
        let group = group.trim_end().strip_suffix('}').unwrap_or(group);
        let mut depth = 0;
        let items = group.split(|it| {
            match it {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            it == ',' && depth == 0
        });
        for item in items.filter(|it| !it.trim().is_empty()) {
            expand(&prefix, item, paths);
        }
    }

    /// O que um código usa de `forbidden`. A raiz inteira, com outro nome ou com
    /// `*`, daria acesso a todos os módulos sem citá-los.
    fn violations<'a>(code: &str, forbidden: &[&'a str]) -> Vec<&'a str> {
        let imports = imports(code);
        let is_used = |item: &&str| code.contains(*item) || imports.contains(*item);
        let mut found: Vec<_> = forbidden.iter().copied().filter(is_used).collect();
        if imports.lines().any(|it| it == "crate" || it == "crate::*") {
            found.push("crate");
        }
        found
    }

    fn assert_absent(module: &str, forbidden: &[&str]) {
        let mut code = String::new();
        read_module(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src")
                .join(module),
            &mut code,
        );
        let found = violations(&code, forbidden);
        assert!(
            found.is_empty(),
            "`{module}` não pode depender de {found:?} (specs/001-arquitetura.md)"
        );
    }

    #[test]
    fn grouped_and_renamed_imports_are_detected() {
        let forbidden = ["crate::transport", "crate::cache", "std::fs"];
        for (code, expected) in [
            ("use crate::transport::Server;", "crate::transport"),
            ("let it = crate::transport::new();", "crate::transport"),
            (
                "use crate::{config as _c, transport as _t};",
                "crate::transport",
            ),
            (
                "pub(crate) use crate::{\n    config::{Config, Mode}, // x\n    \
                 cache::{self, store::{Store}},\n};",
                "crate::cache",
            ),
            ("use {crate::cache, std::path::Path};", "crate::cache"),
            ("    use std::{fs::{self, File}, path::Path};", "std::fs"),
            ("use crate as root;", "crate"),
            ("use crate::{self as root};", "crate"),
            ("use crate::*;", "crate"),
        ] {
            assert_eq!(violations(code, &forbidden), [expected], "{code}");
        }
        for code in [
            "use crate::{config::{Config, Mode}, content::cache};",
            "use super::{cache, transport};",
            "use std::{path::Path, io};",
            "// because of it\nlet reuse = 1; let x = crate::config::Mode::Auto;",
        ] {
            assert!(violations(code, &forbidden).is_empty(), "{code}");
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
                "crate::tools",
                "crate::observability",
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
