//! Preparo do processo: programa, ambiente e criação.

use std::{
    ffi::{OsStr, OsString},
    fs, io,
    os::{
        fd::OwnedFd,
        unix::{fs::PermissionsExt, process::CommandExt},
    },
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};

use super::{
    arguments::{TOO_LONG, Texts},
    supervisor::Running,
};
use crate::content::model::Environment;

/// Sempre presente, no lugar do `PATH` do container (006 RF-12).
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Nunca repassadas (006 RF-13).
const SECRETS: [&str; 2] = ["WLM_TOKEN", "WLM_TOKEN_FILE"];

/// Tudo o que a criação do processo usa, para ir a outra thread.
pub struct Launch {
    pub mount: PathBuf,
    pub root: PathBuf,
    pub program: Box<str>,
    pub arguments: Texts,
    pub environment: Vec<(OsString, OsString)>,
}

/// Processo criado, com as pontas de leitura da saída padrão e da de erro.
pub struct Launched {
    pub running: Running,
    pub stdout: OwnedFd,
    pub stderr: OwnedFd,
}

impl Launch {
    /// Bloqueia a thread até o programa começar.
    pub fn start(self, mut running: Running) -> io::Result<Launched> {
        // Com um caminho, a biblioteca padrão usa `posix_spawn`, que não copia a
        // memória do servidor nem para as outras threads.
        let path = resolve(&self.mount, &self.root, &self.program)?;
        let mut command = Command::new(path);
        command
            .arg0(&*self.program)
            .args(self.arguments.iter())
            .env_clear()
            .envs(self.environment)
            .current_dir(&self.root)
            // Fim de arquivo imediato. Fechada de fato, o primeiro arquivo que o
            // programa abrisse viraria a entrada padrão.
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let child = running.spawn(&mut command)?;
        match (child.stdout, child.stderr) {
            (Some(stdout), Some(stderr)) => Ok(Launched {
                running,
                stdout: stdout.into(),
                stderr: stderr.into(),
            }),
            _ => Err(io::Error::other("the output was not captured")),
        }
    }
}

/// Acha o programa. Um caminho relativo parte da raiz do servidor MCP, não sai
/// dela por `..` nem da pasta montada por links simbólicos; um nome é procurado
/// no [`PATH`].
fn resolve(mount: &Path, root: &Path, program: &str) -> io::Result<PathBuf> {
    if program.starts_with('/') {
        return Ok(program.into());
    }
    if !program.contains('/') {
        return search(PATH, program).ok_or_else(|| io::ErrorKind::NotFound.into());
    }
    let require_inside = |path: &Path, folder: &Path| {
        if path.canonicalize()?.starts_with(folder.canonicalize()?) {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the program is outside the server folder",
        ))
    };
    let mut path = root.to_owned();
    for part in Path::new(program).components() {
        if part == Component::CurDir {
            continue;
        }
        path.push(part);
        // Depois de um link, `..` é a pasta acima do destino dele.
        if part == Component::ParentDir {
            require_inside(&path, root)?;
        }
    }
    require_inside(&path, mount)?;
    // O caminho declarado, e não o destino do link: scripts usam o próprio nome.
    Ok(path)
}

/// O primeiro diretório de `path`, na ordem, que tem o programa executável.
fn search(path: &str, program: &str) -> Option<PathBuf> {
    let mut candidates = path.split(':').map(|dir| Path::new(dir).join(program));
    candidates.find(|path| {
        let metadata = fs::metadata(path);
        metadata.is_ok_and(|it| it.is_file() && it.permissions().mode() & 0o111 != 0)
    })
}

/// Variáveis da tool. `secrets` são as citadas em `token.env` por qualquer
/// servidor MCP; elas saem mesmo que a tool as peça (006 RF-11 a RF-13).
pub fn environment(
    declared: &Environment,
    secrets: &[Box<str>],
    container: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    let is_wanted = |name: &OsStr| match declared {
        Environment::None => false,
        Environment::All => true,
        Environment::Only(names) => names.iter().any(|it| **it == *name),
    };
    let is_secret = |name: &OsStr| {
        SECRETS.iter().any(|it| *it == name) || secrets.iter().any(|it| **it == *name)
    };
    let mut variables: Vec<_> = container
        .into_iter()
        .filter(|(name, _)| is_wanted(name) && !is_secret(name) && name != "PATH")
        .collect();
    variables.push(("PATH".into(), PATH.into()));
    variables
}

/// Motivo de o processo não ter começado, para o agente. Sem caminhos.
pub fn explain(error: &io::Error) -> &'static str {
    const NO_FORMAT: i32 = rustix::io::Errno::NOEXEC.raw_os_error();
    match error.kind() {
        io::ErrorKind::ArgumentListTooLong => TOO_LONG,
        io::ErrorKind::NotFound => "the program was not found",
        io::ErrorKind::PermissionDenied => "the program cannot be executed",
        _ if error.raw_os_error() == Some(NO_FORMAT) => {
            "the program has no known format; a script must start with #!"
        }
        _ => "the operating system refused to start it",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::site::testing::TestFolder;

    #[test]
    fn programs_are_found_in_the_fixed_path() {
        let root = Path::new("/");
        // Onde `/bin` é um link para `/usr/bin`, o `sh` está nos dois.
        let dirs = [
            "/usr/local/sbin",
            "/usr/local/bin",
            "/usr/sbin",
            "/usr/bin",
            "/sbin",
            "/bin",
        ];
        assert_eq!(PATH, dirs.join(":"));
        let mut shells = dirs.iter().map(|dir| Path::new(dir).join("sh"));
        let shell = shells.find(|path| path.exists()).unwrap();
        let find = |program: &str| resolve(root, root, program);
        assert_eq!(find("sh").unwrap(), shell);
        assert_eq!(find("/any/x").unwrap(), Path::new("/any/x"));
        let missing = find("no-such-program").unwrap_err();
        assert_eq!(explain(&missing), "the program was not found");
    }

    #[test]
    fn the_first_executable_in_the_path_wins() {
        let folder = TestFolder::new(&[("a/x", ""), ("b/x/file", ""), ("c/x", ""), ("d/x", "")]);
        for file in ["c/x", "d/x"] {
            let executable = fs::Permissions::from_mode(0o755);
            fs::set_permissions(folder.path().join(file), executable).unwrap();
        }
        // Um ausente, um sem permissão e uma pasta não servem.
        let path = |dirs: &[&str]| {
            let dirs: Vec<_> = dirs
                .iter()
                .map(|dir| folder.path().join(dir).display().to_string())
                .collect();
            dirs.join(":")
        };
        for (dirs, expected) in [
            (path(&["none", "a", "b", "c", "d"]), Some("c/x")),
            (path(&["none", "a", "b", "d", "c"]), Some("d/x")),
            (path(&["none", "a", "b"]), None),
        ] {
            let expected = expected.map(|file| folder.path().join(file));
            assert_eq!(search(&dirs, "x"), expected);
        }
    }

    #[test]
    fn relative_programs_stay_in_the_mounted_folder() {
        let outside = TestFolder::new(&[("x.sh", "")]);
        let folder = TestFolder::new(&[
            ("a/bin/a.sh", ""),
            ("shared/x.sh", ""),
            ("shared/deep/y.sh", ""),
        ]);
        folder.link("a.sh", "a/bin/link.sh");
        folder.link("../../shared/x.sh", "a/bin/shared.sh");
        folder.link("../shared/deep", "a/deep");
        folder.link(outside.path().join("x.sh"), "a/bin/out.sh");
        folder.link(outside.path(), "a/out");
        let mount = folder.path().canonicalize().unwrap();
        let root = mount.join("a");
        for program in [
            "./bin/a.sh",
            "bin/a.sh",
            "./bin/../bin/a.sh",
            "././bin/link.sh",
            // Para outro ponto da pasta montada.
            "./bin/shared.sh",
            "./deep/y.sh",
        ] {
            let path = resolve(&mount, &root, program).unwrap();
            assert!(path.starts_with(&root), "{program}");
        }
        assert!(
            resolve(&mount, &root, "./bin/link.sh")
                .unwrap()
                .ends_with("link.sh")
        );
        for program in [
            "./bin/out.sh",
            "./out/x.sh",
            "./../../../../../../../../bin/sh",
            "../shared/x.sh",
            "./bin/../../shared/x.sh",
            // Sai da raiz e volta a ela.
            "./../a/bin/a.sh",
            // `..` a partir do destino do link.
            "./deep/../x.sh",
        ] {
            let error = resolve(&mount, &root, program).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{program}");
        }
    }

    #[test]
    fn no_declaration_exposes_a_token() {
        let container = [
            ("WLM_TOKEN", "s3cret"),
            ("WLM_TOKEN_FILE", "s3cret"),
            ("OTHER_SERVER", "s3cret"),
            ("OTHER_SERVER", "s3cret"),
            ("API_URL", "url"),
            ("PATH", "/evil"),
        ]
        .map(|(name, value)| (OsString::from(name), OsString::from(value)));
        let secrets = ["OTHER_SERVER".into()];
        let all = container
            .iter()
            .map(|(name, _)| name.to_str().unwrap().into());
        for (declared, expected) in [
            (Environment::None, vec!["PATH"]),
            (Environment::All, vec!["API_URL", "PATH"]),
            (Environment::Only(all.collect()), vec!["API_URL", "PATH"]),
            (Environment::Only(["ABSENT".into()].into()), vec!["PATH"]),
        ] {
            let variables = environment(&declared, &secrets, container.clone());
            let names: Vec<_> = variables.iter().map(|it| it.0.to_str().unwrap()).collect();
            assert_eq!(names, expected);
            assert_eq!(variables.last().unwrap().1, PATH);
            assert!(variables.iter().all(|(_, value)| value != "s3cret"));
        }
    }
}
