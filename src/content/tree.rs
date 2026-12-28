//! Varredura de uma pasta publicada inteira, sem ler os arquivos.

use std::path::PathBuf;

use super::disk::{Dir, DiskError, Found, FoundFile, TOO_MANY};

/// Níveis de subpastas publicados.
const DEPTH_MAX: usize = 32;

/// Quanto uma varredura comporta.
#[derive(Clone, Copy)]
pub struct Room {
    /// O que não é uma pasta, inclusive o que não será publicado.
    pub files: usize,
    /// `None`: as pastas contam junto com os arquivos.
    pub folders: Option<usize>,
}

impl Room {
    fn left(&self) -> usize {
        self.files.saturating_add(self.folders.unwrap_or_default())
    }

    fn take(&mut self, is_folder: bool) -> Result<(), DiskError> {
        let room = match &mut self.folders {
            Some(folders) if is_folder => folders,
            _ => &mut self.files,
        };
        *room = room.checked_sub(1).ok_or(DiskError::Refused(TOO_MANY))?;
        Ok(())
    }
}

/// Percorre a pasta e as subpastas, em ordem de nome. `file` recebe o caminho
/// relativo e cada arquivo, fechado; `problem`, o que não será publicado e o
/// motivo. Falha se houver mais itens do que cabe em `room`.
///
/// `false` se algo sumiu durante a varredura: ele fica de fora, e só ele.
pub fn walk(
    dir: &Dir,
    room: Room,
    file: &mut dyn FnMut(&str, &FoundFile),
    problem: &mut dyn FnMut(&str, &'static str),
) -> Result<bool, DiskError> {
    let mut walk = Walk {
        room,
        is_whole: true,
        chain: Vec::new(),
        file,
        problem,
    };
    walk.visit(dir, "")?;
    Ok(walk.is_whole)
}

struct Walk<'a> {
    room: Room,
    /// Tudo o que foi listado ainda existia ao ser visitado.
    is_whole: bool,
    /// Pastas em visita, pelo caminho real: um link para uma delas é um ciclo.
    chain: Vec<PathBuf>,
    file: &'a mut dyn FnMut(&str, &FoundFile),
    problem: &'a mut dyn FnMut(&str, &'static str),
}

impl Walk<'_> {
    fn visit(&mut self, dir: &Dir, prefix: &str) -> Result<(), DiskError> {
        let names = dir.names(self.room.left())?;
        self.chain.push(dir.path().to_owned());
        let depth = self.chain.len();
        for name in names {
            let Some(text) = name.to_str().filter(|it| !it.contains(char::is_control)) else {
                self.room.take(false)?;
                let path = format!("{prefix}{}", name.to_string_lossy());
                (self.problem)(&path, "the name is not UTF-8 or has control characters");
                continue;
            };
            let path = format!("{prefix}{text}");
            let found = dir.find(text);
            self.room.take(matches!(found, Ok(Found::Dir(_))))?;
            match found {
                Ok(Found::File(found)) => (self.file)(&path, &found),
                // A própria pasta da varredura não é uma subpasta.
                Ok(Found::Dir(_)) if depth > DEPTH_MAX => {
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
                    // Sem isto, o que vem depois dela ficaria fora da lista.
                    Err(DiskError::Missing) => {
                        self.is_whole = false;
                        self.chain.truncate(depth);
                    }
                    result => result?,
                },
                Err(DiskError::Refused(reason)) => (self.problem)(&path, reason),
                // Removido depois da listagem.
                Err(DiskError::Missing) => self.is_whole = false,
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
        let (mut found, mut problems) = (Vec::new(), Vec::new());
        let mut run = |files, folders| {
            walk(
                &dir,
                Room { files, folders },
                &mut |path, _| found.push(path.to_owned()),
                &mut |path, _| problems.push(path.to_owned()),
            )
        };
        run(100, None).unwrap();
        // Quatro arquivos, um link recusado e quatro pastas: `b`, `b/c`, `same`
        // e a de `b/up`, um ciclo.
        run(9, None).unwrap();
        run(5, Some(4)).unwrap();
        for (files, folders) in [(8, None), (4, Some(4)), (5, Some(3)), (3, None)] {
            let result = run(files, folders);
            assert!(
                matches!(result, Err(DiskError::Refused(TOO_MANY))),
                "{files} {folders:?}"
            );
        }
        assert_eq!(found[..4], ["a", "b/c/file", "same/file", "z"]);
        assert_eq!(problems[..2], ["b/up", "etc"]);
    }

    /// Uma subpasta apagada antes de ser lida não corta a varredura no meio.
    #[test]
    fn removed_folder_leaves_only_itself_out() {
        use crate::content::disk::testing::{Step, before};

        for step in [Step::Open, Step::List] {
            let root = tempfile::TempDir::new().unwrap();
            for path in ["a", "b/file", "c/file", "d"] {
                write(root.path(), path, "x");
            }
            let gone = root.path().join("b");
            before(step, &gone.clone(), move || {
                std::fs::remove_dir_all(gone).unwrap();
            });
            let dir = Dir::open(root.path(), None).unwrap();
            let mut files = Vec::new();
            let room = Room {
                files: 9,
                folders: None,
            };
            let mut file = |path: &str, _: &FoundFile| files.push(path.to_owned());
            let is_whole = walk(&dir, room, &mut file, &mut |_, _| {}).unwrap();
            assert_eq!(files, ["a", "c/file", "d"]);
            // Lida depois de apagada, a pasta pode só parecer vazia.
            assert!(!is_whole || step == Step::List);
        }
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
            Room {
                files: 9,
                folders: None,
            },
            &mut |path, _| files.push(path.to_owned()),
            &mut |_, _| {},
        );
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
        result.unwrap();
        assert!(is_root || files == ["open/file"]);
    }
}
