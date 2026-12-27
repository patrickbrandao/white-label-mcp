//! Varredura de uma pasta publicada inteira, sem ler os arquivos.

use std::path::PathBuf;

use super::disk::{Dir, DiskError, Found, Stamp, TOO_MANY};

/// Níveis de subpastas publicados.
const DEPTH_MAX: usize = 32;

/// Percorre a pasta e as subpastas, em ordem de nome. `file` recebe o caminho
/// relativo e a versão de cada arquivo; `problem`, o que não será publicado e o
/// motivo. Falha se houver mais de `max` itens.
pub fn walk(
    dir: &Dir,
    max: usize,
    file: &mut dyn FnMut(&str, Stamp),
    problem: &mut dyn FnMut(&str, &'static str),
) -> Result<(), DiskError> {
    let mut walk = Walk {
        left: max,
        chain: Vec::new(),
        file,
        problem,
    };
    walk.visit(dir, "")
}

struct Walk<'a> {
    left: usize,
    /// Pastas em visita, pelo caminho real: um link para uma delas é um ciclo.
    chain: Vec<PathBuf>,
    file: &'a mut dyn FnMut(&str, Stamp),
    problem: &'a mut dyn FnMut(&str, &'static str),
}

impl Walk<'_> {
    fn visit(&mut self, dir: &Dir, prefix: &str) -> Result<(), DiskError> {
        let names = dir.names(self.left)?;
        self.left -= names.len();
        self.chain.push(dir.path().to_owned());
        let depth = self.chain.len();
        for name in names {
            let Some(text) = name.to_str().filter(|it| !it.contains(char::is_control)) else {
                let path = format!("{prefix}{}", name.to_string_lossy());
                (self.problem)(&path, "the name is not UTF-8 or has control characters");
                continue;
            };
            let path = format!("{prefix}{text}");
            match dir.find(text) {
                Ok(Found::File(found)) => (self.file)(&path, found.stamp),
                Ok(Found::Dir(_)) if depth == DEPTH_MAX => {
                    (self.problem)(&path, "too many nested folders");
                }
                Ok(Found::Dir(child)) if self.chain.iter().any(|it| it == child.path()) => {
                    (self.problem)(&path, "the link leads to a folder that contains it");
                }
                Ok(Found::Dir(child)) => match self.visit(&child, &format!("{path}/")) {
                    // Falta de permissão só tira a própria subpasta.
                    Err(DiskError::Refused(reason)) if reason != TOO_MANY => {
                        (self.problem)(&path, reason);
                        self.chain.truncate(depth);
                    }
                    result => result?,
                },
                Err(DiskError::Refused(reason)) => (self.problem)(&path, reason),
                // Removido depois da listagem.
                Err(DiskError::Missing) => {}
                Err(error) => return Err(error),
            }
        }
        self.chain.pop();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::content::site::testing::write;

    #[test]
    fn walk_lists_files_and_survives_loops() {
        let root = tempfile::TempDir::new().unwrap();
        for path in ["b/c/file", "a", "b/.hidden", ".x/file", "z"] {
            write(root.path(), path, "x");
        }
        symlink("..", root.path().join("b/up")).unwrap();
        symlink("/etc", root.path().join("etc")).unwrap();
        symlink("b/c", root.path().join("same")).unwrap();
        let dir = Dir::open(root.path(), None).unwrap();
        let (mut files, mut problems) = (Vec::new(), Vec::new());
        let mut run = |max| {
            walk(
                &dir,
                max,
                &mut |path, _| files.push(path.to_owned()),
                &mut |path, _| problems.push(path.to_owned()),
            )
        };
        run(100).unwrap();
        assert!(matches!(run(3), Err(DiskError::Refused(TOO_MANY))));
        assert_eq!(files[..4], ["a", "b/c/file", "same/file", "z"]);
        assert_eq!(problems[..2], ["b/up", "etc"]);
    }

    #[test]
    fn unreadable_folder_leaves_only_itself_out() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let root = tempfile::TempDir::new().unwrap();
        for path in ["closed/file", "open/file"] {
            write(root.path(), path, "x");
        }
        let closed = root.path().join("closed");
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        // O root lê tudo, e o teste não teria o que conferir.
        let is_root = fs::read_dir(&closed).is_ok();
        let dir = Dir::open(root.path(), None).unwrap();
        let mut files = Vec::new();
        let result = walk(
            &dir,
            9,
            &mut |path, _| files.push(path.to_owned()),
            &mut |_, _| {},
        );
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
        result.unwrap();
        assert!(is_root || files == ["open/file"]);
    }
}
