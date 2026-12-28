//! Skills: cabeçalhos, limites e digests dos arquivos.

use std::{collections::HashMap, io::Read, sync::Arc};

use sha2::{Digest as _, Sha256};

use super::{
    disk::{Dir, DiskError, Found, FoundFile, Stamp, TOO_MANY, existing},
    markdown,
    model::{Digest, List, SKILL_FILE, Skill, SkillFile, SkillInfo, is_skill_name},
    node::{Fields, Format, Node},
    site::{Folder, Item, signature as summary},
    source::PART_MAX,
    tree,
};

const FOLDER: &str = "skills";
/// Limites da extensão oficial (007 RF-15).
const FILES_MAX: usize = 512;
/// Subpastas, que a extensão não limita.
const FOLDERS_MAX: usize = 512;
const BYTES_MAX: u64 = 16 * 1024 * 1024;
const DESCRIPTION_MAX: usize = 1024;
/// Tentativas de calcular o digest de um arquivo em mudança.
const TRIES: usize = 3;

/// Cabeçalhos das skills, com o que evita reler o que não mudou.
#[derive(Debug, Default)]
pub struct Skills {
    pub list: Arc<List<SkillInfo>>,
    pub(super) pieces: Box<[Piece]>,
    signature: u64,
}

#[derive(Debug)]
pub(super) struct Piece {
    pub name: Box<str>,
    seen: Seen,
    /// Versão do `SKILL.md` de onde veio `info`, que pode ser anterior à atual.
    valid: Option<Stamp>,
    info: Option<Arc<SkillInfo>>,
}

impl Piece {
    /// Versão no ar que não é mais a do disco, por ele estar quebrado.
    fn held(&self) -> Option<Stamp> {
        self.info
            .as_ref()
            .and(self.valid)
            .filter(|valid| self.seen.main != Ok(Some(*valid)))
    }

    fn version(&self) -> Option<(Arc<SkillInfo>, Stamp)> {
        self.info.clone().zip(self.valid)
    }
}

/// Uma pasta de skill como está no disco.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Seen {
    /// `Ok(None)` se não houver `SKILL.md`.
    main: Result<Option<Stamp>, &'static str>,
    /// Resumo de todos os arquivos, ou por que a skill passa dos limites.
    tree: Result<u64, &'static str>,
}

impl Seen {
    /// Com o `SKILL.md` quebrado, a versão anterior pode continuar no ar? Uma
    /// skill acima dos limites não pode: os outros arquivos da versão anterior
    /// não estão em cache, só os digests. Sem `SKILL.md`, ela foi removida.
    fn allows_previous(&self) -> bool {
        self.tree.is_ok() && self.main != Ok(None)
    }
}

/// Pasta de uma skill. Nem outra skill, que pode ser inválida, é alcançada por
/// links a partir dela.
pub fn skill_dir(folder: &Folder, name: &str) -> Result<Dir, DiskError> {
    let base = folder.content(FOLDER)?;
    let dir = base.find_dir(name);
    dir.map(|dir| dir.confined())
        .map_err(|error| folder.explain(FOLDER, &base, error))
}

/// Arquivos publicados de uma skill, em ordem de caminho.
fn files(folder: &Folder, dir: &Dir, name: &str) -> Result<Vec<(String, Stamp)>, DiskError> {
    let mut files = Vec::new();
    let journal = folder.journal();
    let label = format!("{FOLDER}/{name}");
    let is_whole = tree::walk(
        dir,
        tree::Room {
            files: FILES_MAX,
            folders: Some(FOLDERS_MAX),
        },
        &mut |path, file| {
            // Aberto ou não, o `SKILL.md` só está correto depois de lido.
            if path != SKILL_FILE {
                folder.seen(&label, dir, path);
            }
            files.push((path.to_owned(), file.stamp));
        },
        &mut |path, reason| journal.invalid(&format!("{label}/{path}"), None, reason),
    );
    // A própria pasta também pode ter sumido, depois de aberta.
    if matches!(is_whole, Ok(false) | Err(DiskError::Missing)) {
        folder.lose();
    }
    is_whole?;
    if files.iter().map(|(_, stamp)| stamp.size).sum::<u64>() > BYTES_MAX {
        return Err(DiskError::Refused("the skill is larger than 16 MiB"));
    }
    files.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    Ok(files)
}

/// O que o volume acha como `SKILL.md` tem outro nome, como `skill.md`? Só ocorre
/// nos que não diferenciam maiúsculas.
fn has_other_name(dir: &Dir) -> bool {
    dir.find_file(SKILL_FILE).is_ok()
        && matches!(dir.find_exact(SKILL_FILE), Err(DiskError::Missing))
}

fn scan(folder: &Folder) -> Result<Vec<(String, Seen)>, DiskError> {
    let mut skills = Vec::new();
    let base = match folder.content(FOLDER) {
        Ok(base) => base,
        Err(error) => {
            return match error {
                DiskError::Missing => Ok(skills),
                error => Err(error),
            };
        }
    };
    for name in folder.names_in(FOLDER, &base)? {
        let label = format!("{FOLDER}/{name}");
        let found = base.find(&name);
        if matches!(found, Err(DiskError::Missing)) {
            folder.lose();
        }
        let dir = match found.and_then(Found::dir) {
            Ok(dir) => dir.confined(),
            Err(error) => {
                let error = folder.explain(FOLDER, &base, error);
                if folder.journal().disk(&label, None, &error) {
                    return Err(error);
                }
                // Um arquivo solto, ou algo removido depois da listagem.
                continue;
            }
        };
        let mut main = match dir.find_file(SKILL_FILE) {
            Ok(file) => Ok(Some(file.stamp)),
            Err(DiskError::Missing) => Ok(None),
            Err(DiskError::Refused(reason)) => Err(reason),
            Err(error) => return Err(folder.failed(&label, error)),
        };
        let tree = match files(folder, &dir, &name) {
            Ok(files) => {
                let is_found = main.is_ok_and(|it| it.is_some());
                let is_listed = files.iter().any(|(path, _)| path == SKILL_FILE);
                // Sumiu ou voltou entre os dois passos, a não ser que o achado seja
                // `skill.md`, que não é o nome publicado.
                if is_found != is_listed {
                    if is_listed || !has_other_name(&dir) {
                        folder.lose();
                        continue;
                    }
                    main = Ok(None);
                }
                Ok(summary(files))
            }
            Err(DiskError::Refused(TOO_MANY)) => {
                Err("the skill has more than 512 files or 512 folders")
            }
            Err(DiskError::Refused(reason)) => Err(reason),
            Err(DiskError::Missing) => continue,
            Err(error) => return Err(folder.failed(&label, error)),
        };
        skills.push((name, Seen { main, tree }));
    }
    Ok(skills)
}

/// Resumo das skills como estão no disco.
pub fn signature(folder: &Folder) -> Result<u64, DiskError> {
    Ok(summary(scan(folder)?))
}

/// Lê os `SKILL.md` que mudaram desde `previous`.
///
/// `kept` devolve o texto do `SKILL.md` de uma skill em uma versão, se estiver em
/// cache. Sem ele, a versão anterior de um arquivo quebrado não pode ser lida
/// pelo cliente, e a skill sai de todas as vias (007 RF-15).
pub fn load(
    folder: &Folder,
    previous: Option<&Skills>,
    kept: impl Fn(&str, Stamp) -> Option<Arc<str>>,
) -> Result<Skills, DiskError> {
    folder.rescan(|| load_once(folder, previous, &kept))
}

fn load_once(
    folder: &Folder,
    previous: Option<&Skills>,
    kept: impl Fn(&str, Stamp) -> Option<Arc<str>>,
) -> Result<Skills, DiskError> {
    let scan = scan(folder)?;
    let known: HashMap<&str, &Piece> = previous
        .iter()
        .flat_map(|it| &it.pieces)
        .map(|piece| (&*piece.name, piece))
        .collect();
    let mut pieces = Vec::with_capacity(scan.len());
    let mut found = Vec::with_capacity(scan.len());
    for (name, mut seen) in scan {
        let old = known.get(name.as_str()).copied();
        let current = match old {
            Some(old) if old.seen == seen => old.version().filter(|_| old.held().is_none()),
            _ => match existing(read(folder, &name, &seen, old))? {
                Some(read) => read,
                None => continue,
            },
        };
        found.push((name.clone(), seen.clone()));
        let version = if let Some((_, stamp)) = &current {
            // Pode ter mudado entre a varredura e a leitura.
            seen.main = Ok(Some(*stamp));
            current
        } else {
            let previous = old.filter(|_| seen.allows_previous());
            let previous = previous.and_then(Piece::version);
            previous.filter(|(_, stamp)| kept(&name, *stamp).is_some())
        };
        let (info, valid) = version.unzip();
        pieces.push(Piece {
            name: name.into(),
            seen,
            valid,
            info,
        });
    }
    let infos = pieces.iter().filter_map(|piece| piece.info.clone());
    Ok(Skills {
        list: Arc::new(List::new(infos.collect())),
        pieces: pieces.into(),
        signature: summary(found),
    })
}

/// Lê o cabeçalho de uma skill. `None` se ela for inválida, já com o registro.
/// [`DiskError::Missing`] se o `SKILL.md` sumiu depois de achado.
fn read(
    folder: &Folder,
    name: &str,
    seen: &Seen,
    old: Option<&Piece>,
) -> Result<Option<(Arc<SkillInfo>, Stamp)>, DiskError> {
    let journal = folder.journal();
    let label = format!("{FOLDER}/{name}");
    if let Err(reason) = seen.tree {
        journal.invalid(&label, seen.main.ok().flatten(), reason);
        return Ok(None);
    }
    let stamp = match seen.main {
        Ok(Some(stamp)) => Ok(stamp),
        Ok(None) => {
            journal.invalid(&label, None, "the folder has no SKILL.md");
            return Ok(None);
        }
        Err(reason) => Err(reason),
    };
    let file = format!("{label}/{SKILL_FILE}");
    if let Some(old) = old
        && let (Some(valid), Some(info)) = (old.valid, &old.info)
        && stamp == Ok(valid)
    {
        // Só os outros arquivos mudaram, ou o `SKILL.md` voltou a ser o que era.
        journal.valid(&label);
        journal.valid(&file);
        return Ok(Some((Arc::clone(info), valid)));
    }
    let item = Item {
        file,
        format: Format::Yaml,
        stamp,
    };
    let found = skill_dir(folder, name).and_then(|dir| dir.find_file(SKILL_FILE));
    let read = folder.read_found(&item, found)?;
    let info = read.and_then(|(text, stamp)| match parse(name, &text) {
        Ok(info) => Ok((Arc::new(info), stamp)),
        Err(reason) => Err((Some(stamp), reason)),
    });
    if info.is_ok() {
        journal.valid(&label);
        journal.valid(&item.file);
    }
    Ok(info
        .map_err(|(stamp, reason)| journal.invalid(&item.file, stamp, &reason))
        .ok())
}

fn parse(folder_name: &str, text: &str) -> Result<SkillInfo, String> {
    let (header, _) = markdown::split(text)?;
    let header = header.ok_or("the file must start with a header between --- lines")?;
    let mut fields = Fields::new(header.clone(), "header")?;
    let name = fields.text("name")?.unwrap_or_default();
    if !is_skill_name(&name) {
        return Err(
            "name must have 1 to 64 characters: a-z, 0-9 and single hyphens in the middle"
                .to_owned(),
        );
    }
    if name != folder_name {
        return Err("name must be equal to the folder name".to_owned());
    }
    let description = fields.text("description")?.unwrap_or_default();
    if !(1..=DESCRIPTION_MAX).contains(&description.chars().count()) {
        return Err("description must have 1 to 1024 characters".to_owned());
    }
    Ok(SkillInfo {
        name: name.into(),
        description: description.into(),
        frontmatter: raw_json(&header)?,
    })
}

fn raw_json(node: &Node) -> Result<Box<serde_json::value::RawValue>, String> {
    serde_json::value::to_raw_value(node).map_err(|_| "the header is not valid JSON".to_owned())
}

impl Skills {
    pub fn signature(&self) -> u64 {
        self.signature
    }

    fn piece(&self, name: &str) -> Option<&Piece> {
        // A varredura segue a ordem dos nomes.
        let found = self.pieces.binary_search_by(|it| (*it.name).cmp(name));
        Some(&self.pieces[found.ok()?])
    }

    /// Versão do `SKILL.md` que está no ar.
    pub fn valid_stamp(&self, name: &str) -> Option<Stamp> {
        let piece = self.piece(name)?;
        piece.info.as_ref().and(piece.valid)
    }

    /// A mesma, se só existir em cache, porque o arquivo do disco está quebrado.
    pub fn held_stamp(&self, name: &str) -> Option<Stamp> {
        self.piece(name)?.held()
    }

    /// Skills no ar com um `SKILL.md` que só existe em cache.
    pub fn held(&self) -> impl Iterator<Item = (&str, Stamp)> {
        let pieces = self.pieces.iter();
        pieces.filter_map(|piece| Some((&*piece.name, piece.held()?)))
    }
}

/// Skill com os digests.
#[derive(Clone, Debug)]
pub struct Digests {
    pub skill: Arc<Skill>,
    /// Um arquivo não parou de mudar, e não há digests: `skill` não tem arquivos.
    /// A partir deste momento vale tentar de novo.
    pub retry_at: Option<tokio::time::Instant>,
    /// Versão de cada arquivo, na ordem de `skill.files`.
    pub(super) stamps: Box<[Stamp]>,
    /// Resumo dos arquivos no disco quando os digests foram calculados.
    signature: u64,
}

/// Resultado de [`load_digests`].
pub enum DigestsResult {
    Ready(Digests),
    /// A skill não existe mais ou está fora do ar.
    Gone,
    /// Um arquivo sem digest anterior não para de mudar.
    Changing,
    /// O `SKILL.md` do disco não é o que `skills` leu.
    Outdated,
}

/// Calcula os digests que faltam. Se o `SKILL.md` atual for inválido, o da
/// versão no ar vem de `previous` ou do texto em `kept`, como em [`load`]. Um
/// arquivo que não para de mudar fica com o digest anterior (007 RF-13).
pub fn load_digests(
    folder: &Folder,
    name: &str,
    skills: &Skills,
    previous: Option<&Digests>,
    kept: impl Fn(&str, Stamp) -> Option<Arc<str>>,
) -> Result<DigestsResult, DiskError> {
    folder.rescan(|| load_digests_once(folder, name, skills, previous, &kept))
}

fn load_digests_once(
    folder: &Folder,
    name: &str,
    skills: &Skills,
    previous: Option<&Digests>,
    kept: impl Fn(&str, Stamp) -> Option<Arc<str>>,
) -> Result<DigestsResult, DiskError> {
    let (Some(info), Some(valid)) = (skills.list.get(name), skills.valid_stamp(name)) else {
        return Ok(DigestsResult::Gone);
    };
    let found = skill_dir(folder, name).and_then(|dir| Ok((files(folder, &dir, name)?, dir)));
    let (mut seen, dir) = match found {
        Ok(found) => found,
        Err(DiskError::Missing) => {
            // Ela está na lista: pode estar em troca.
            folder.lose();
            return Ok(DigestsResult::Gone);
        }
        Err(DiskError::Refused(_)) => return Ok(DigestsResult::Gone),
        Err(error) => return Err(folder.failed(FOLDER, error)),
    };
    // O que sumir até ser lido não faz parte do que foi visto.
    let mut listed = seen.clone();
    let held = skills.held_stamp(name).is_some();
    if let Err(place) = seen.binary_search_by(|(path, _)| (**path).cmp(SKILL_FILE)) {
        if !held {
            folder.lose();
            return Ok(DigestsResult::Gone);
        }
        // O do disco não pode ser publicado, mas o do cache está no ar.
        seen.insert(place, (SKILL_FILE.to_owned(), valid));
    }
    let known = |path: &str, stamp: Stamp| {
        let previous = previous.filter(|it| it.stamp(path) == Some(stamp))?;
        previous.file(path).cloned()
    };
    let mut files = Vec::with_capacity(seen.len());
    let mut stamps = Vec::with_capacity(seen.len());
    for (path, stamp) in seen {
        let is_main = path == SKILL_FILE;
        let wanted = if is_main { valid } else { stamp };
        if let Some(file) = known(&path, wanted) {
            files.push(file);
            stamps.push(wanted);
            continue;
        }
        if is_main && (held || stamp != valid) {
            let Some(text) = held.then(|| kept(name, valid)).flatten() else {
                return Ok(DigestsResult::Outdated);
            };
            files.push(SkillFile {
                path: path.into(),
                digest: Digest(Sha256::digest(text.as_bytes()).into()),
                size: text.len() as u64,
            });
            stamps.push(valid);
            continue;
        }
        match dir.find_file(&path).and_then(|found| hash(&found)) {
            Ok(None) if is_main => return Ok(DigestsResult::Outdated),
            Ok(Some((_, stamp))) if is_main && stamp != valid => {
                return Ok(DigestsResult::Outdated);
            }
            Ok(None) => {
                let journal = folder.journal();
                journal.changing(&format!("{FOLDER}/{name}/{path}"));
                let last = previous.and_then(|it| it.file(&path).cloned().zip(it.stamp(&path)));
                let Some((file, stamp)) = last else {
                    return Ok(DigestsResult::Changing);
                };
                files.push(file);
                stamps.push(stamp);
            }
            Ok(Some((digest, stamp))) => {
                files.push(SkillFile {
                    path: path.into(),
                    digest,
                    size: stamp.size,
                });
                stamps.push(stamp);
            }
            Err(error) => {
                if matches!(error, DiskError::Missing) {
                    folder.lose();
                    if is_main {
                        // Sem ele, não há skill para publicar.
                        return Ok(DigestsResult::Outdated);
                    }
                    listed.retain(|(it, _)| *it != path);
                }
                let label = format!("{FOLDER}/{name}/{path}");
                if folder.journal().disk(&label, None, &error) {
                    return Err(error);
                }
                // Sem permissão ou removido depois da listagem: não é publicado.
            }
        }
    }
    Ok(DigestsResult::Ready(Digests {
        skill: Arc::new(Skill {
            info: Arc::clone(info),
            files: files.into(),
        }),
        retry_at: None,
        stamps: stamps.into(),
        signature: summary(listed),
    }))
}

/// Digest e versão de um arquivo, lido em partes. `None` se ele não parar de
/// mudar.
fn hash(file: &FoundFile) -> Result<Option<(Digest, Stamp)>, DiskError> {
    let mut buffer = vec![0; PART_MAX];
    for _ in 0..TRIES {
        let (open, before) = file.open()?;
        let mut hasher = Sha256::new();
        // Um byte além do tamanho basta para saber que o arquivo cresceu.
        let mut limited = (&open).take(before.size + 1);
        let mut size = 0;
        loop {
            let read = limited.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            size += read as u64;
            hasher.update(&buffer[..read]);
        }
        let (_, after) = file.open()?;
        if size == before.size && after == before {
            return Ok(Some((Digest(hasher.finalize().into()), before)));
        }
    }
    Ok(None)
}

impl Digests {
    /// Marca, no lugar dos digests, que um arquivo não para de mudar.
    pub fn changing(info: &Arc<SkillInfo>, retry_at: tokio::time::Instant) -> Self {
        Self {
            skill: Arc::new(Skill {
                info: Arc::clone(info),
                files: Box::default(),
            }),
            retry_at: Some(retry_at),
            stamps: Box::default(),
            signature: 0,
        }
    }

    pub fn is_current(&self, folder: &Folder) -> Result<bool, DiskError> {
        let name = &self.skill.info.name;
        match skill_dir(folder, name).and_then(|dir| files(folder, &dir, name)) {
            Ok(files) => Ok(summary(files) == self.signature),
            Err(DiskError::Missing | DiskError::Refused(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn index(&self, path: &str) -> Option<usize> {
        let files = &self.skill.files;
        files.binary_search_by(|file| (*file.path).cmp(path)).ok()
    }

    fn file(&self, path: &str) -> Option<&SkillFile> {
        self.index(path).map(|index| &self.skill.files[index])
    }

    /// Versão do arquivo cujo digest foi publicado.
    pub fn stamp(&self, path: &str) -> Option<Stamp> {
        self.index(path).map(|index| self.stamps[index])
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::content::{
        disk::testing::{Step, before},
        site::testing::TestFolder,
    };

    const MAIN: &str = "skills/review/SKILL.md";
    /// `SKILL.md` que os testes dizem estar em cache.
    const OLD: &str = "---\nname: review\ndescription: old\n---\nbody\n";

    fn main(description: &str) -> String {
        format!("---\nname: review\ndescription: {description}\n---\nbody\n")
    }

    fn load_all(folder: &TestFolder, previous: Option<&Skills>) -> Skills {
        load(&folder.open(), previous, |_, _| Some(OLD.into())).unwrap()
    }

    fn try_digests(
        folder: &TestFolder,
        skills: &Skills,
        previous: Option<&Digests>,
        kept: Option<&str>,
    ) -> DigestsResult {
        let kept = |_: &str, _| kept.map(Into::into);
        load_digests(&folder.open(), "review", skills, previous, kept).unwrap()
    }

    fn digests(folder: &TestFolder, skills: &Skills, previous: Option<&Digests>) -> Digests {
        match try_digests(folder, skills, previous, Some(OLD)) {
            DigestsResult::Ready(digests) => digests,
            DigestsResult::Gone => panic!("gone"),
            DigestsResult::Changing => panic!("changing"),
            DigestsResult::Outdated => panic!("outdated"),
        }
    }

    fn paths(digests: &Digests) -> Vec<&str> {
        digests.skill.files.iter().map(|it| &*it.path).collect()
    }

    #[test]
    fn header_is_published_unchanged() {
        let text = "---\nname: review\nlicense: Apache-2.0\ndescription: >\n  Revisa\n  textos\n\
                    metadata: {z: 1, a: [x, 2.5, null, true], version: '1.10'}\n---\n# Body";
        let folder = TestFolder::new(&[(MAIN, text), ("skills/loose.md", "x")]);
        let skills = load_all(&folder, None);
        let info = skills.list.get("review").unwrap();
        assert_eq!(&*info.description, "Revisa textos\n");
        assert_eq!(
            info.frontmatter.get(),
            r#"{"name":"review","license":"Apache-2.0","description":"Revisa textos\n","metadata":{"z":1,"a":["x",2.5,null,true],"version":"1.10"}}"#
        );
        assert!(folder.log().is_empty(), "{:?}", folder.log());
    }

    #[test]
    fn invalid_skills_are_left_out() {
        for text in [
            "no header",
            "---\nname: review\n---\n",
            "---\ndescription: x\n---\n",
            "---\nname: other\ndescription: x\n---\n",
            "---\nname: Review\ndescription: x\n---\n",
            "---\nname: review\ndescription: ''\n---\n",
            "---\nname: review\ndescription: 1\n---\n",
            &main(&"x".repeat(1025)),
        ] {
            let ok = "---\nname: ok\ndescription: x\n---\n";
            let folder = TestFolder::new(&[(MAIN, text), ("skills/ok/SKILL.md", ok)]);
            let skills = load_all(&folder, None);
            assert_eq!(skills.list.items().len(), 1, "{text:.60}");
            assert_eq!(folder.log().len(), 1, "{text:.60}");
        }
        assert!(parse("review", &main(&"é".repeat(1024))).is_ok());
        let folder = TestFolder::new(&[("skills/empty/x", "")]);
        assert!(load_all(&folder, None).list.items().is_empty());
        assert!(folder.log()[0].contains("no SKILL.md"));
    }

    /// O mesmo resultado em volumes que diferenciam maiúsculas e nos que não.
    #[test]
    fn main_file_must_have_the_exact_name() {
        let text = "---\nname: review\ndescription: Reviews\n---\n";
        let folder = TestFolder::new(&[("skills/review/skill.md", text)]);
        let is_rescanned = Arc::new(AtomicBool::new(false));
        let mark = Arc::clone(&is_rescanned);
        before(Step::Rescan, folder.path(), move || {
            mark.store(true, Ordering::Relaxed);
        });
        let skills = load(&folder.open(), None, |_, _| None).unwrap();
        assert!(skills.list.items().is_empty());
        let log = folder.log().join("\n");
        assert!(log.contains("the folder has no SKILL.md"), "{log}");
        assert!(!is_rescanned.load(Ordering::Relaxed), "nada sumiu");
    }

    #[test]
    fn limits_of_the_extension() {
        let folder = TestFolder::new(&[(MAIN, &main("x"))]);
        for index in 0..FILES_MAX - 1 {
            std::fs::write(folder.path().join(format!("skills/review/{index}")), "").unwrap();
        }
        assert_eq!(load_all(&folder, None).list.items().len(), 1);
        folder.write("skills/review/one-more", "");
        assert!(load_all(&folder, None).list.items().is_empty());
        assert!(folder.log()[0].contains("512"));

        let folder = TestFolder::new(&[(MAIN, &main("x"))]);
        let large = std::fs::File::create(folder.path().join("skills/review/large")).unwrap();
        large.set_len(BYTES_MAX).unwrap();
        assert!(load_all(&folder, None).list.items().is_empty());
        assert!(folder.log()[0].contains("16 MiB"));
    }

    /// 007 RF-15: as subpastas têm o próprio teto.
    #[test]
    fn folders_do_not_count_as_files() {
        let folder = TestFolder::new(&[(MAIN, &main("x"))]);
        let path = |name: &str| folder.path().join("skills/review").join(name);
        for index in 0..FILES_MAX - 1 {
            let place = path(&format!("d{index}"));
            std::fs::create_dir(&place).unwrap();
            std::fs::write(place.join("file"), "").unwrap();
        }
        let skills = load_all(&folder, None);
        assert_eq!(skills.list.items().len(), 1, "{:?}", folder.log());
        assert_eq!(paths(&digests(&folder, &skills, None)).len(), FILES_MAX);
        std::fs::create_dir_all(path("d0/last")).unwrap();
        assert_eq!(load_all(&folder, None).list.items().len(), 1);
        std::fs::create_dir(path("d1/one-more")).unwrap();
        assert!(load_all(&folder, None).list.items().is_empty());
        let log = folder.log();
        assert!(log[0].contains("512 folders"), "{log:?}");
    }

    #[test]
    fn digests_cover_every_file_and_follow_changes() {
        let folder = TestFolder::new(&[
            (MAIN, &main("x")),
            ("skills/review/references/a.md", "abc"),
            ("skills/review/.hidden", "x"),
        ]);
        folder.write("skills/review/data.bin", vec![7; 3 * PART_MAX]);
        folder.link("/etc/hosts", "skills/review/hosts");
        let skills = load_all(&folder, None);
        let first = digests(&folder, &skills, None);
        assert_eq!(paths(&first), [SKILL_FILE, "data.bin", "references/a.md"]);
        assert_eq!(
            first.skill.files[2].digest.to_string(),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(first.skill.files[1].size, 3 * PART_MAX as u64);
        assert!(first.is_current(&folder.open()).unwrap());

        folder.write("skills/review/references/a.md", "abd");
        assert!(!first.is_current(&folder.open()).unwrap());
        assert_ne!(signature(&folder.open()).unwrap(), skills.signature());
        let skills = load_all(&folder, Some(&skills));
        let second = digests(&folder, &skills, Some(&first));
        assert_ne!(second.skill.files[2].digest, first.skill.files[2].digest);
        assert_eq!(second.skill.files[1], first.skill.files[1]);
        assert_ne!(
            second.stamp("references/a.md"),
            first.stamp("references/a.md")
        );
        assert_eq!(second.stamp("none"), None);
    }

    /// Um arquivo que some nas três varreduras e volta como era, dentro da pasta que
    /// o contém, tem o mesmo instante de mudança.
    #[test]
    fn file_that_comes_back_unchanged_is_not_left_out() {
        let folder = TestFolder::new(&[(MAIN, &main("x")), ("skills/review/refs/a.md", "a")]);
        let skills = load_all(&folder, None);
        let refs = folder.path().join("skills/review/refs");
        let away = folder.path().join("away");
        for scan in 0..3 {
            // A pasta é aberta para ser listada e, depois, para achar o arquivo.
            before(Step::Open, &refs, || {});
            let (from, to) = (refs.clone(), away.clone());
            before(Step::Open, &refs, move || {
                std::fs::rename(from, to).unwrap()
            });
            if scan < 2 {
                let (from, to) = (away.clone(), refs.clone());
                let back = move || std::fs::rename(from, to).unwrap();
                before(Step::Rescan, folder.path(), back);
            }
        }
        let first = digests(&folder, &skills, None);
        assert_eq!(paths(&first), [SKILL_FILE]);
        assert!(first.is_current(&folder.open()).unwrap());
        std::fs::rename(away, refs).unwrap();
        assert!(!first.is_current(&folder.open()).unwrap());
        let second = digests(&folder, &skills, Some(&first));
        assert_eq!(paths(&second), [SKILL_FILE, "refs/a.md"]);
    }

    /// 003 RF-04: uma skill não publica arquivos de outra, mas pode ter os seus
    /// em uma pasta iniciada por ponto.
    #[test]
    fn links_stay_inside_the_skill() {
        let folder = TestFolder::new(&[
            ("skills/review/..data/SKILL.md", &main("x")),
            ("skills/review/..data/a.md", "abc"),
            ("skills/other/secret.md", "s"),
            ("skills/.hidden/secret.md", "s"),
        ]);
        folder.link("..data/SKILL.md", MAIN);
        folder.link("..data/a.md", "skills/review/a.md");
        folder.link("../other/secret.md", "skills/review/b.md");
        folder.link("../.hidden", "skills/review/c");
        let skills = load_all(&folder, None);
        let digests = digests(&folder, &skills, None);
        assert_eq!(paths(&digests), [SKILL_FILE, "a.md"]);

        folder.link("../other/secret.md", "skills/linked/SKILL.md");
        assert!(load_all(&folder, None).list.get("linked").is_none());
        assert!(
            folder
                .log()
                .join("\n")
                .contains("skills/linked/SKILL.md: the link leaves")
        );
    }

    #[test]
    fn broken_skill_keeps_the_previous_version() {
        let folder = TestFolder::new(&[(MAIN, &main("old")), ("skills/review/a", "1")]);
        let first = load_all(&folder, None);
        let first_digests = digests(&folder, &first, None);
        folder.write(MAIN, "broken");
        // Os cabeçalhos ainda são os antigos.
        let result = try_digests(&folder, &first, None, Some(OLD));
        assert!(matches!(result, DigestsResult::Outdated));
        let second = load_all(&folder, Some(&first));
        folder.write("skills/review/a", "2");
        let third = load_all(&folder, Some(&second));
        assert_eq!(&*third.list.get("review").unwrap().description, "old");
        assert_eq!(folder.log().len(), 1);
        assert_eq!(third.valid_stamp("review"), first.valid_stamp("review"));

        let digests = digests(&folder, &third, Some(&first_digests));
        assert_eq!(digests.skill.files[0], first_digests.skill.files[0]);
        assert_ne!(digests.skill.files[1], first_digests.skill.files[1]);
        assert!(digests.is_current(&folder.open()).unwrap());

        std::fs::remove_dir_all(folder.path().join("skills/review")).unwrap();
        let result = try_digests(&folder, &third, None, Some(OLD));
        assert!(matches!(result, DigestsResult::Gone));
        assert!(load_all(&folder, Some(&third)).list.items().is_empty());
    }

    /// Sem digests anteriores, o do `SKILL.md` no ar vem do texto em cache, mesmo
    /// que o do disco nem possa ser aberto.
    #[test]
    fn digest_of_a_broken_file_comes_from_the_cached_text() {
        let folder = TestFolder::new(&[(MAIN, OLD), ("skills/review/a", "1")]);
        let first = load_all(&folder, None);
        let expected = digests(&folder, &first, None);
        folder.write(MAIN, "broken");
        for _ in 0..2 {
            let broken = load_all(&folder, Some(&first));
            assert_eq!(broken.held().count(), 1);
            let found = digests(&folder, &broken, None);
            assert_eq!(found.skill.files, expected.skill.files);
            let result = try_digests(&folder, &broken, None, None);
            assert!(matches!(result, DigestsResult::Outdated));
            std::fs::remove_file(folder.path().join(MAIN)).unwrap();
            folder.link("/etc/hosts", MAIN);
        }
        // Removido, e não quebrado.
        std::fs::remove_file(folder.path().join(MAIN)).unwrap();
        assert!(load_all(&folder, Some(&first)).list.items().is_empty());
    }

    /// 007 RF-15.
    #[test]
    fn previous_version_needs_the_cached_text_and_the_limits() {
        let folder = TestFolder::new(&[(MAIN, OLD)]);
        let first = load_all(&folder, None);
        folder.write(MAIN, "broken");
        let held = load_all(&folder, Some(&first));
        assert_eq!(held.list.items().len(), 1);
        // O texto saiu do cache: nada mudou no disco, e a skill sai do ar.
        for previous in [&first, &held] {
            let lost = load(&folder.open(), Some(previous), |_, _| None).unwrap();
            assert!(lost.list.items().is_empty());
        }
        folder.write(MAIN, OLD);
        let fixed = load_all(&folder, Some(&held));
        let large = std::fs::File::create(folder.path().join("skills/review/large")).unwrap();
        large.set_len(BYTES_MAX).unwrap();
        let result = try_digests(&folder, &fixed, None, Some(OLD));
        assert!(matches!(result, DigestsResult::Gone));
        let over = load_all(&folder, Some(&fixed));
        assert!(over.list.items().is_empty());
        large.set_len(1).unwrap();
        assert_eq!(load_all(&folder, Some(&over)).list.items().len(), 1);
    }
}
