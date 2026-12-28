//! Acesso ao disco sem sair da pasta permitida.
//!
//! Um caminho é percorrido um item por vez, a partir de uma pasta já aberta, e
//! cada item é aberto sem seguir links. O link é lido aqui, e o destino é
//! percorrido do mesmo modo: não há intervalo entre conferir e abrir em que uma
//! troca de arquivo por link leve para fora (TOCTOU). Só arquivos comuns são
//! abertos; um FIFO ou dispositivo nunca é tocado.
//!
//! Tudo aqui bloqueia a thread. Quem chama usa as threads de disco.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs::File,
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Read},
    os::{
        fd::OwnedFd,
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rustix::{
    fs::{self, AtFlags, FileType, Mode, OFlags},
    io::Errno,
};

/// Links seguidos em um caminho, como no Linux.
const LINKS_MAX: usize = 40;
/// Níveis de pastas. Cada um mantém um descritor aberto durante a operação. Passa
/// do que é listado: o que está abaixo ainda pode ser lido (007 RF-06).
const DEPTH_MAX: usize = 128;
/// Tentativas quando algo muda durante a leitura.
const TRIES: usize = 3;
const RETRY_DELAY: Duration = Duration::from_millis(5);
/// Nomes de pastas anteriores que um [`Names`] mantém: 512 KiB.
const NAMES_MAX: usize = 64 * 1024;
/// O que uma pasta ocupa em [`Names`] além dos nomes, em nomes.
const FOLDER_NAMES: usize = 16;

/// Por que um item do disco não pôde ser usado.
#[derive(Debug)]
pub enum DiskError {
    /// Não existe.
    Missing,
    /// Existe, mas não deve ou não pode ser lido. Só muda se alguém mexer nele.
    Refused(&'static str),
    /// A pasta de itens existe, mas não pode ser lida: nada se sabe do que há
    /// nela, e vale o que está em cache (005 RF-16). O motivo já está no log.
    Closed,
    /// Falha passageira.
    Failed(io::Error),
}

impl From<io::Error> for DiskError {
    fn from(error: io::Error) -> Self {
        match error.raw_os_error().map(Errno::from_raw_os_error) {
            Some(errno) => errno.into(),
            None => Self::Failed(error),
        }
    }
}

impl From<Errno> for DiskError {
    fn from(errno: Errno) -> Self {
        match errno {
            Errno::NOENT | Errno::NOTDIR | Errno::NAMETOOLONG | Errno::ILSEQ | Errno::INVAL => {
                Self::Missing
            }
            Errno::ACCESS | Errno::PERM => Self::Refused(DENIED),
            _ => Self::Failed(errno.into()),
        }
    }
}

impl DiskError {
    /// O item virou outro tipo entre ser conferido e aberto: um link no lugar de um
    /// arquivo, por exemplo. Só [`changed`] produz estes códigos.
    fn is_swap(&self) -> bool {
        let Self::Failed(error) = self else {
            return false;
        };
        let errno = error.raw_os_error().map(Errno::from_raw_os_error);
        matches!(errno, Some(Errno::LOOP | Errno::NOTDIR | Errno::MLINK))
    }
}

/// `None` no lugar da falta do item.
pub fn existing<T>(result: Result<T, DiskError>) -> Result<Option<T>, DiskError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(DiskError::Missing) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Versão de um arquivo: se nada disto mudou, ele não é relido.
///
/// O instante de `changed` percebe a troca por outro arquivo de mesma data e
/// tamanho, e o caminho real, a de um link: dois arquivos gravados juntos podem
/// ter os mesmos instantes. O número do inode fica de fora, porque alguns
/// volumes de rede e do Docker para macOS e Windows não o mantêm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Stamp {
    pub size: u64,
    modified: i64,
    changed: i64,
    /// Resumo do caminho real.
    place: u64,
}

impl Stamp {
    fn new(place: u64, size: u64, modified: (i128, i128), changed: (i128, i128)) -> Self {
        let nanos =
            |(seconds, nanos)| i64::try_from(seconds * 1_000_000_000 + nanos).unwrap_or(i64::MAX);
        Self {
            size,
            modified: nanos(modified),
            changed: nanos(changed),
            place,
        }
    }

    fn of_stat(place: u64, stat: &fs::Stat) -> Self {
        Self::new(
            place,
            u64::try_from(stat.st_size).unwrap_or_default(),
            (stat.st_mtime.into(), stat.st_mtime_nsec.into()),
            (stat.st_ctime.into(), stat.st_ctime_nsec.into()),
        )
    }

    fn of_metadata(place: u64, metadata: &std::fs::Metadata) -> Self {
        Self::new(
            place,
            metadata.size(),
            (metadata.mtime().into(), metadata.mtime_nsec().into()),
            (metadata.ctime().into(), metadata.ctime_nsec().into()),
        )
    }

    /// Versão de um arquivo de fora da pasta montada, como o de um segredo.
    pub fn of_path(path: &Path) -> Option<Self> {
        let path = path.canonicalize().ok()?;
        let metadata = path.metadata().ok()?;
        Some(Self::of_metadata(place_of(&path), &metadata))
    }

    /// Mudou depois de `moment`? Vale o instante que ninguém pode ajustar.
    pub fn is_after(&self, moment: SystemTime) -> bool {
        let changed = Duration::from_nanos(u64::try_from(self.changed).unwrap_or_default());
        moment
            .duration_since(UNIX_EPOCH)
            .is_ok_and(|moment| changed > moment)
    }

    /// Mudou há menos de `age`? Um arquivo tão novo pode ainda estar sendo
    /// escrito. Uma data no futuro também conta: ela vem de outro relógio, e nada
    /// diz da idade.
    pub fn is_newer_than(&self, age: Duration) -> bool {
        let modified = Duration::from_nanos(u64::try_from(self.modified).unwrap_or_default());
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .is_ok_and(|now| now.checked_sub(modified).is_none_or(|it| it < age))
    }
}

fn place_of(path: &Path) -> u64 {
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    hasher.finish()
}

/// Pastas abertas durante uma operação, para o modo `watch`.
pub type Trace = Arc<Mutex<BTreeSet<PathBuf>>>;

/// Pasta aberta. Clonar é barato.
#[derive(Clone)]
pub struct Dir(Arc<OpenDir>);

struct OpenDir {
    fd: Arc<OwnedFd>,
    /// Caminho real, sem links.
    path: PathBuf,
    /// Pasta acima. `None` na pasta que serve de limite.
    parent: Option<Dir>,
    depth: usize,
    /// Outro caminho pelo qual o limite é conhecido, para links absolutos.
    alias: Option<Arc<Path>>,
    trace: Option<Trace>,
}

/// O que há em um caminho.
pub enum Found {
    Dir(Dir),
    File(FoundFile),
}

impl Found {
    pub fn dir(self) -> Result<Dir, DiskError> {
        match self {
            Self::Dir(dir) => Ok(dir),
            Self::File(_) => Err(DiskError::Missing),
        }
    }

    pub fn file(self) -> Result<FoundFile, DiskError> {
        match self {
            Self::File(file) => Ok(file),
            Self::Dir(_) => Err(DiskError::Refused("not a regular file")),
        }
    }
}

/// Como um nome pedido é comparado com o do disco.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Match {
    /// Pelas regras do volume.
    System,
    /// Byte a byte.
    Exact,
}

/// Nomes gravados nas pastas, para conferir muitos caminhos do cliente lendo cada
/// pasta uma só vez. Dura uma checagem: guardado por mais tempo, aceitaria um nome
/// que já mudou.
///
/// Só ficam os nomes que serão procurados, e deles só um resumo de 8 bytes: a RAM
/// depende do que está em cache, e não do tamanho das pastas. O item já foi achado
/// pelas regras do volume, e uma colisão só importaria entre duas grafias dele.
#[derive(Default)]
pub struct Names {
    wanted: HashSet<u64>,
    folders: HashMap<u64, Listing>,
    /// Ocupação de `folders`, em nomes.
    size: usize,
    round: u32,
}

/// O que há em uma pasta, entre os nomes procurados.
struct Listing {
    /// Versão da pasta antes de ser lida.
    stamp: Stamp,
    /// Em ordem.
    found: Vec<u64>,
    /// Quando `stamp` foi conferido pela última vez.
    round: u32,
}

impl Names {
    /// `path` será procurado: um nome ou um caminho relativo.
    pub fn want(&mut self, path: &str) {
        let parts = path.split('/').map(|part| digest_of(part.as_bytes()));
        self.wanted.extend(parts);
    }

    /// O que for conferido a partir daqui precisa ser posterior a este momento. Uma
    /// pasta que não mudou não é lida de novo.
    pub fn renew(&mut self) {
        self.round += 1;
    }

    /// O nome está gravado assim em `dir`? `None` se ele não era esperado.
    fn has(&mut self, dir: &Dir, name: &[u8]) -> Result<Option<bool>, DiskError> {
        let name = digest_of(name);
        if !self.wanted.contains(&name) {
            return Ok(None);
        }
        let place = place_of(&dir.0.path);
        if let Some(listing) = self.folders.get_mut(&place) {
            let is_found = listing.found.binary_search(&name).is_ok();
            if is_found && listing.round == self.round {
                return Ok(Some(true));
            }
            // Um item que falta pode ter sido criado depois da leitura.
            if listing.stamp == dir.stamp()? {
                listing.round = self.round;
                return Ok(Some(is_found));
            }
        }
        let listing = self.list(dir)?;
        let is_found = listing.found.binary_search(&name).is_ok();
        self.keep(place, listing);
        Ok(Some(is_found))
    }

    fn list(&self, dir: &Dir) -> Result<Listing, DiskError> {
        let stamp = dir.stamp()?;
        let mut found = Vec::new();
        for entry in dir.entries()? {
            let name = digest_of(entry?.file_name().to_bytes());
            if self.wanted.contains(&name) {
                found.push(name);
            }
        }
        found.sort_unstable();
        Ok(Listing {
            stamp,
            found,
            round: self.round,
        })
    }

    /// Os itens vêm em ordem de caminho: ao passar do limite, as pastas anteriores
    /// dificilmente voltam a ser procuradas.
    fn keep(&mut self, place: u64, listing: Listing) {
        let size = |it: &Listing| it.found.len() + FOLDER_NAMES;
        if let Some(old) = self.folders.remove(&place) {
            self.size -= size(&old);
        }
        if self.size + size(&listing) > NAMES_MAX {
            self.folders = HashMap::new();
            self.size = 0;
        }
        self.size += size(&listing);
        self.folders.insert(place, listing);
    }
}

fn digest_of(name: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    hasher.write(name);
    hasher.finish()
}

/// Arquivo comum encontrado, ainda fechado.
pub struct FoundFile {
    parent: Dir,
    name: OsString,
    pub stamp: Stamp,
    /// Dono, grupo e outros têm permissão de leitura.
    is_public: bool,
    /// De onde ele foi procurado, se houve links no caminho: o destino pode ter
    /// mudado de lugar.
    origin: Option<(Dir, PathBuf)>,
    /// Ver [`Self::only`].
    expected: Option<Stamp>,
}

/// Conteúdo lido de um arquivo.
pub enum Content {
    Whole(Vec<u8>, Stamp),
    /// Passa do limite; nada foi lido.
    TooLarge(Stamp),
}

impl Dir {
    /// Abre a pasta que limita tudo o que for aberto a partir dela.
    pub fn open(path: &Path, trace: Option<Trace>) -> io::Result<Self> {
        Self::open_as(path, path, trace)
    }

    /// [`Self::open`] de uma pasta que os links absolutos também citam por `alias`.
    pub fn open_as(path: &Path, alias: &Path, trace: Option<Trace>) -> io::Result<Self> {
        let real = path.canonicalize()?;
        let fd = fs::open(&real, DIR_FLAGS, Mode::empty())?;
        let dir = Self(Arc::new(OpenDir {
            fd: Arc::new(fd),
            alias: (real != alias && alias.is_absolute()).then(|| alias.into()),
            path: real,
            parent: None,
            depth: 0,
            trace,
        }));
        dir.record();
        Ok(dir)
    }

    /// Caminho real da pasta.
    pub fn path(&self) -> &Path {
        &self.0.path
    }

    pub fn stamp(&self) -> Result<Stamp, DiskError> {
        let stat = fs::fstat(&self.0.fd)?;
        Ok(Stamp::of_stat(place_of(&self.0.path), &stat))
    }

    /// A mesma pasta como limite: nada acima dela é alcançado, nem por links.
    pub fn confined(&self) -> Self {
        let limit = self.limit();
        let alias = limit.0.alias.as_ref().and_then(|alias| {
            let inside = self.0.path.strip_prefix(&limit.0.path).ok()?;
            Some(alias.join(inside).into())
        });
        Self(Arc::new(OpenDir {
            fd: Arc::clone(&self.0.fd),
            path: self.0.path.clone(),
            parent: None,
            depth: 0,
            alias,
            trace: self.0.trace.clone(),
        }))
    }

    /// A pasta que limita esta.
    fn limit(&self) -> &Self {
        let mut dir = self;
        while let Some(parent) = &dir.0.parent {
            dir = parent;
        }
        dir
    }

    /// Acha o que houver em `path`, relativo a esta pasta, seguindo links que
    /// não saiam do limite.
    pub fn find(&self, path: impl AsRef<Path>) -> Result<Found, DiskError> {
        self.find_by(path.as_ref(), Match::System, None)
    }

    /// [`Self::find`] de um caminho vindo do cliente: cada nome precisa ser
    /// idêntico ao gravado no disco. O destino de um link, escrito pelo autor do
    /// conteúdo, segue as regras do volume.
    pub fn find_exact(&self, path: impl AsRef<Path>) -> Result<Found, DiskError> {
        self.find_exact_in(path, None)
    }

    /// [`Self::find_exact`] em uma checagem de muitos itens, com os nomes que ela já
    /// leu.
    pub fn find_exact_in(
        &self,
        path: impl AsRef<Path>,
        known: Option<&mut Names>,
    ) -> Result<Found, DiskError> {
        self.find_by(path.as_ref(), Match::Exact, known)
    }

    fn find_by(
        &self,
        path: &Path,
        names: Match,
        mut known: Option<&mut Names>,
    ) -> Result<Found, DiskError> {
        let mut attempt = 1;
        loop {
            let mut links = 0;
            match self.walk(path, names, known.as_deref_mut(), &mut links) {
                // Um ConfigMap do Kubernetes troca o link `..data` e apaga a
                // pasta anterior: o destino pode sumir no meio do caminho.
                Err(DiskError::Missing | DiskError::Refused(NO_TARGET))
                    if links > 0 && attempt < TRIES =>
                {
                    attempt += 1;
                }
                Err(error) if error.is_swap() && attempt < TRIES => attempt += 1,
                Ok(Found::File(mut file)) => {
                    file.origin = (links > 0).then(|| (self.clone(), path.to_owned()));
                    return Ok(Found::File(file));
                }
                result => return result,
            }
        }
    }

    /// Falha se os itens da pasta, já aberta, não puderem ser alcançados.
    pub fn check(&self) -> Result<(), DiskError> {
        fs::statat(&self.0.fd, ".", AtFlags::empty())?;
        Ok(())
    }

    pub fn find_dir(&self, path: impl AsRef<Path>) -> Result<Self, DiskError> {
        self.find(path)?.dir()
    }

    pub fn find_file(&self, path: impl AsRef<Path>) -> Result<FoundFile, DiskError> {
        self.find(path)?.file()
    }

    /// O nome está gravado assim nesta pasta? O item já foi achado por ele, mas
    /// os volumes do macOS, do Windows e do Docker Desktop também o acham por
    /// outra grafia: maiúsculas, acentos compostos ou não.
    ///
    /// Em um volume que diferencia maiúsculas, o caso comum em produção, custa uma
    /// chamada ao sistema: se o nome com as letras trocadas não existe, o achado é
    /// o pedido. Só quando isso não decide a pasta é lida, ou vale o que `known` leu
    /// dela.
    fn has_exact(&self, name: &OsStr, known: Option<&mut Names>) -> Result<bool, DiskError> {
        let name = name.as_bytes();
        if name.is_ascii() && name.iter().any(u8::is_ascii_alphabetic) {
            let swapped: Vec<u8> = name
                .iter()
                .map(|byte| match byte.is_ascii_lowercase() {
                    true => byte.to_ascii_uppercase(),
                    false => byte.to_ascii_lowercase(),
                })
                .collect();
            let found = fs::statat(&self.0.fd, &*swapped, AtFlags::SYMLINK_NOFOLLOW);
            if found.is_err_and(|errno| errno == Errno::NOENT) {
                return Ok(true);
            }
        }
        if let Some(known) = known
            && let Some(is_found) = known.has(self, name)?
        {
            return Ok(is_found);
        }
        for entry in self.entries()? {
            if entry?.file_name().to_bytes() == name {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Itens da pasta, na ordem do volume.
    fn entries(&self) -> Result<fs::Dir, DiskError> {
        #[cfg(test)]
        {
            testing::LISTINGS.set(testing::LISTINGS.get() + 1);
            testing::reach(testing::Step::List, &self.0.path);
        }
        Ok(fs::Dir::read_from(&self.0.fd)?)
    }

    fn walk(
        &self,
        path: &Path,
        names: Match,
        mut known: Option<&mut Names>,
        links: &mut usize,
    ) -> Result<Found, DiskError> {
        const OUTSIDE: DiskError = DiskError::Refused("the link leaves the allowed folder");
        // O próximo item fica no fim.
        let mut pending = Vec::new();
        push_parts(&mut pending, path);
        let mut current = self.clone();
        // Itens que restam depois do link mais externo. Enquanto houver mais que
        // isso, os da vez vêm do destino dele, e não de `path`.
        let mut rest = usize::MAX;
        // O que falta no destino de um link não é um item ausente (003 RF-04).
        let missing = |is_target| match is_target {
            true => DiskError::Refused(NO_TARGET),
            false => DiskError::Missing,
        };
        while let Some(name) = pending.pop() {
            if name == ".." {
                current = current.0.parent.clone().ok_or(OUTSIDE)?;
                continue;
            }
            let is_target = pending.len() >= rest;
            let explain = |error| match error {
                DiskError::Missing => missing(is_target),
                error => error,
            };
            let stat = fs::statat(&current.0.fd, &name, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|errno| explain(errno.into()))?;
            if names == Match::Exact
                && !is_target
                && !current.has_exact(&name, known.as_deref_mut())?
            {
                return Err(DiskError::Missing);
            }
            match FileType::from_raw_mode(stat.st_mode) {
                FileType::Symlink => {
                    *links += 1;
                    if *links > LINKS_MAX {
                        return Err(DiskError::Refused("too many links"));
                    }
                    rest = rest.min(pending.len());
                    let target = fs::readlinkat(&current.0.fd, &name, Vec::new())
                        .map_err(|errno| explain(errno.into()))?;
                    let target = Path::new(OsStr::from_bytes(target.as_bytes()));
                    if target.is_absolute() {
                        current = current.limit().clone();
                        let alias = current.0.alias.as_deref();
                        let inside = [Some(current.path()), alias]
                            .into_iter()
                            .flatten()
                            .find_map(|base| target.strip_prefix(base).ok())
                            .ok_or(OUTSIDE)?;
                        push_parts(&mut pending, inside);
                    } else {
                        push_parts(&mut pending, target);
                    }
                }
                FileType::Directory => current = current.child(&name).map_err(explain)?,
                // Um arquivo no lugar de uma pasta: falta o item seguinte.
                _ if !pending.is_empty() => return Err(missing(pending.len() > rest)),
                FileType::RegularFile => {
                    return Ok(Found::File(FoundFile {
                        stamp: Stamp::of_stat(place_of(&current.0.path.join(&name)), &stat),
                        is_public: Mode::from_raw_mode(stat.st_mode).contains(READABLE),
                        parent: current,
                        name,
                        origin: None,
                        expected: None,
                    }));
                }
                _ => return Err(DiskError::Refused("not a regular file")),
            }
        }
        Ok(Found::Dir(current))
    }

    fn child(&self, name: &OsStr) -> Result<Self, DiskError> {
        if self.0.depth == DEPTH_MAX {
            return Err(DiskError::Refused("too many nested folders"));
        }
        #[cfg(test)]
        testing::reach(testing::Step::Open, &self.0.path.join(name));
        let fd = fs::openat(&self.0.fd, name, DIR_FLAGS, Mode::empty()).map_err(changed)?;
        let dir = Self(Arc::new(OpenDir {
            fd: Arc::new(fd),
            path: self.0.path.join(name),
            parent: Some(self.clone()),
            depth: self.0.depth + 1,
            alias: None,
            trace: self.0.trace.clone(),
        }));
        dir.record();
        Ok(dir)
    }

    fn record(&self) {
        if let Some(trace) = &self.0.trace {
            let mut dirs = trace.lock().unwrap_or_else(PoisonError::into_inner);
            dirs.insert(self.0.path.clone());
        }
    }

    /// A pasta foi apagada depois de aberta? Lida assim, ela só parece vazia. No
    /// Linux, ela não tem mais nenhum nome; o macOS e os volumes do Docker Desktop
    /// não dizem isso, e resta procurar o caminho.
    fn is_removed(&self) -> Result<bool, DiskError> {
        let is_missing = || fs::stat(&self.0.path).is_err_and(|errno| errno == Errno::NOENT);
        Ok(fs::fstat(&self.0.fd)?.st_nlink == 0 || is_missing())
    }

    /// Nomes dos itens, em ordem, sem os iniciados por ponto (003 RF-03). Falha
    /// se passarem de `max`, antes de guardar os demais, ou se a pasta foi apagada.
    pub fn names(&self, max: usize) -> Result<Vec<OsString>, DiskError> {
        let mut names = Vec::new();
        for entry in self.entries()? {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name.starts_with(b".") {
                continue;
            }
            if names.len() == max {
                return Err(DiskError::Refused(TOO_MANY));
            }
            names.push(OsStr::from_bytes(name).to_owned());
        }
        if names.is_empty() && self.is_removed()? {
            return Err(DiskError::Missing);
        }
        names.sort_unstable();
        Ok(names)
    }
}

/// Motivo da recusa do que existe, mas o sistema não deixa ler.
pub const DENIED: &str = "permission denied";
/// Leitura para todos.
const READABLE: Mode = Mode::RUSR.union(Mode::RGRP).union(Mode::ROTH);
/// Motivo da recusa de um link quebrado.
pub const NO_TARGET: &str = "the link target does not exist";
/// Motivo da recusa de uma pasta com itens demais.
pub const TOO_MANY: &str = "too many files";

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
// `NONBLOCK`: se o arquivo virar um FIFO depois de conferido, abri-lo não
// espera por um escritor.
const FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY)
    .union(OFlags::CLOEXEC);

fn push_parts(pending: &mut Vec<OsString>, path: &Path) {
    let parts = path.components().rev().filter_map(|part| match part {
        Component::Normal(name) => Some(name.to_owned()),
        Component::ParentDir => Some("..".into()),
        _ => None,
    });
    pending.extend(parts);
}

/// O item deixou de ser o que era quando foi conferido.
fn changed(errno: Errno) -> DiskError {
    match errno {
        Errno::LOOP | Errno::NOTDIR | Errno::MLINK => DiskError::Failed(errno.into()),
        _ => errno.into(),
    }
}

impl FoundFile {
    /// Falta permissão para ler o arquivo? Só abre, sem ler, aquele cujo modo
    /// deixa dúvida.
    pub fn is_denied(&self) -> bool {
        !self.is_public && matches!(self.open(), Err(DiskError::Refused(DENIED)))
    }

    /// Abre o arquivo e confere, no descritor, se é comum. Se o destino de um
    /// link sumiu depois de achado, ou se há um link no lugar do arquivo, ele é
    /// procurado de novo, com as mesmas regras.
    pub fn open(&self) -> Result<(File, Stamp), DiskError> {
        match (self.open_here(), &self.origin) {
            (Err(DiskError::Missing), Some((dir, path))) => dir.find_file(path)?.open_here(),
            (Err(error), _) if error.is_swap() => self.parent.find_file(&self.name)?.open_here(),
            (result, _) => result,
        }
    }

    fn open_here(&self) -> Result<(File, Stamp), DiskError> {
        #[cfg(test)]
        testing::reach(testing::Step::Open, &self.parent.0.path.join(&self.name));
        let fd = fs::openat(&self.parent.0.fd, &self.name, FILE_FLAGS, Mode::empty());
        let file = File::from(fd.map_err(changed)?);
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(DiskError::Refused("not a regular file"));
        }
        Ok((file, Stamp::of_metadata(self.stamp.place, &metadata)))
    }

    /// O mesmo arquivo, para ler só a versão `expected`: com outra no lugar, antes
    /// ou depois da leitura, [`Self::read`] devolve [`DiskError::Missing`].
    pub fn only(mut self, expected: Option<Stamp>) -> Self {
        self.expected = expected;
        self
    }

    fn check_version(&self, stamp: Stamp) -> Result<(), DiskError> {
        match self.expected {
            Some(expected) if expected != stamp => Err(DiskError::Missing),
            _ => Ok(()),
        }
    }

    /// Lê o arquivo inteiro, se couber em `max` bytes.
    pub fn read(&self, max: u64) -> Result<Content, DiskError> {
        let mut attempt = 1;
        loop {
            let (file, stamp) = self.open()?;
            self.check_version(stamp)?;
            if stamp.size > max {
                return Ok(Content::TooLarge(stamp));
            }
            #[cfg(test)]
            testing::reach(testing::Step::Read, &self.parent.0.path.join(&self.name));
            let mut bytes = Vec::with_capacity(usize::try_from(stamp.size).unwrap_or_default());
            (&file).take(max + 1).read_to_end(&mut bytes)?;
            let after = Stamp::of_metadata(stamp.place, &file.metadata()?);
            self.check_version(after)?;
            let stable = after == stamp && bytes.len() as u64 == stamp.size;
            if stable || attempt == TRIES {
                // Em mudança constante, vale a versão anterior à leitura: a
                // próxima checagem a verá como diferente.
                return Ok(if bytes.len() as u64 > max {
                    Content::TooLarge(stamp)
                } else {
                    Content::Whole(bytes, stamp)
                });
            }
            attempt += 1;
            thread::sleep(RETRY_DELAY);
        }
    }
}

#[cfg(test)]
pub mod testing {
    use std::{
        cell::Cell,
        path::{Path, PathBuf},
        sync::{Mutex, PoisonError},
    };

    /// Momento em que um teste pode mudar o disco.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum Step {
        /// O item já foi achado, e será aberto.
        Open,
        /// O arquivo já foi aberto, e será lido.
        Read,
        /// A pasta já foi aberta, e será lida.
        List,
        /// Algo sumiu, e o servidor MCP desta pasta será varrido de novo.
        Rescan,
    }

    type Action = Box<dyn FnOnce() + Send>;

    /// Vale para todas as threads: cada teste usa a sua pasta temporária.
    static ACTIONS: Mutex<Vec<(Step, PathBuf, Action)>> = Mutex::new(Vec::new());

    /// Roda `action` uma vez, logo antes de `step` em `path`. As do mesmo momento
    /// rodam uma por vez, na ordem em que foram registradas.
    pub fn before(step: Step, path: &Path, action: impl FnOnce() + Send + 'static) {
        let parent = path.parent().unwrap().canonicalize().unwrap();
        let path = parent.join(path.file_name().unwrap());
        let mut actions = ACTIONS.lock().unwrap_or_else(PoisonError::into_inner);
        actions.push((step, path, Box::new(action)));
    }

    pub fn reach(step: Step, path: &Path) {
        let action = {
            let mut actions = ACTIONS.lock().unwrap_or_else(PoisonError::into_inner);
            let place = actions.iter().position(|it| it.0 == step && it.1 == path);
            place.map(|place| actions.remove(place).2)
        };
        // Sem a trava: a ação pode registrar outra.
        if let Some(action) = action {
            action();
        }
    }

    thread_local! {
        /// Pastas lidas por esta thread.
        pub static LISTINGS: Cell<usize> = const { Cell::new(0) };
    }

    /// Pastas lidas por `work`.
    pub fn listings<T>(work: impl FnOnce() -> T) -> (T, usize) {
        let before = LISTINGS.get();
        let result = work();
        (result, LISTINGS.get() - before)
    }
}

#[cfg(test)]
mod tests {
    use std::{os::unix::fs::symlink, sync::mpsc, time::Instant};

    use rustix::fs::{CWD, FileType};
    use tempfile::TempDir;

    use super::*;

    fn tree(files: &[(&str, &str)]) -> (TempDir, Dir) {
        let root = TempDir::new().unwrap();
        for (path, text) in files {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let dir = Dir::open(root.path(), None).unwrap();
        (root, dir)
    }

    fn text(dir: &Dir, path: &str) -> Result<String, DiskError> {
        match dir.find_file(path)?.read(1024)? {
            Content::Whole(bytes, _) => Ok(String::from_utf8(bytes).unwrap()),
            Content::TooLarge(_) => panic!("too large"),
        }
    }

    fn is_refused<T>(result: Result<T, DiskError>) -> bool {
        matches!(result, Err(DiskError::Refused(_)))
    }

    #[test]
    fn links_are_followed_only_inside_the_limit() {
        let (outside, _) = tree(&[("secret", "s")]);
        let (root, dir) = tree(&[("a/file", "x"), ("b/other", "y")]);
        let link = |target: &Path, name: &str| symlink(target, root.path().join(name)).unwrap();
        link(Path::new("a/file"), "relative");
        link(Path::new("../b/other"), "a/up");
        link(&root.path().join("a/file"), "absolute");
        link(&dir.path().join("a"), "folder");
        link(&outside.path().join("secret"), "out");
        link(outside.path(), "outdir");
        link(Path::new("../../../../../../../../etc/passwd"), "climb");
        link(Path::new("loop"), "loop");
        link(Path::new("nothing"), "dangling");
        link(Path::new("dangling"), "chain");
        link(Path::new("a/file/x"), "through");

        assert_eq!(text(&dir, "relative").unwrap(), "x");
        assert_eq!(text(&dir, "a/up").unwrap(), "y");
        assert_eq!(text(&dir, "absolute").unwrap(), "x");
        assert_eq!(text(&dir, "folder/file").unwrap(), "x");
        for path in ["out", "outdir/secret", "climb", "loop", "../x"] {
            assert!(is_refused(text(&dir, path)), "{path}");
        }
        // O link existe, e o destino não: não é o mesmo que um item ausente.
        for path in ["dangling", "chain", "through", "dangling/x"] {
            assert!(
                matches!(text(&dir, path), Err(DiskError::Refused(NO_TARGET))),
                "{path}"
            );
        }
        for path in ["none", "a/file/x", "folder/none", "relative/x"] {
            assert!(
                matches!(text(&dir, path), Err(DiskError::Missing)),
                "{path}"
            );
        }
        // Com `a` como limite, `b` fica fora de alcance.
        let confined = dir.find_dir("a").unwrap().confined();
        assert_eq!(text(&confined, "file").unwrap(), "x");
        assert!(is_refused(text(&confined, "up")));
    }

    /// Uma troca de ConfigMap entre achar e abrir: vale a versão nova.
    #[test]
    fn target_that_moves_after_it_is_found_is_followed() {
        let (root, dir) = tree(&[("..v1/file", "one"), ("..v2/file", "two")]);
        let path = |name: &str| root.path().join(name);
        symlink("..v1", path("..data")).unwrap();
        symlink("..data/file", path("file")).unwrap();
        let found = dir.find_file("file").unwrap();
        symlink("..v2", path("..data_tmp")).unwrap();
        std::fs::rename(path("..data_tmp"), path("..data")).unwrap();
        std::fs::remove_dir_all(path("..v1")).unwrap();
        let Content::Whole(bytes, stamp) = found.read(1024).unwrap() else {
            panic!("too large");
        };
        assert_eq!(bytes, b"two");
        assert_eq!(stamp, dir.find_file("file").unwrap().stamp);

        // Sem destino novo, é um link quebrado, e não um arquivo ausente.
        std::fs::remove_dir_all(path("..v2")).unwrap();
        let lost = found.read(1024);
        assert!(matches!(lost, Err(DiskError::Refused(NO_TARGET))));
    }

    /// Um link posto no lugar do que já foi achado é seguido pelas mesmas regras.
    #[test]
    fn link_in_the_place_of_a_found_item_is_followed_inside_the_limit() {
        use super::testing::{Step, before};

        let (outside, _) = tree(&[("secret", "secret")]);
        let (root, dir) = tree(&[
            ("file", "old"),
            ("new", "new"),
            ("a/x", "old"),
            ("b/x", "b"),
        ]);
        let path = |name: &str| root.path().join(name);
        let swap = |name: &str, target: PathBuf| {
            let path = path(name);
            before(Step::Open, &path.clone(), move || {
                if path.is_dir() {
                    std::fs::remove_dir_all(&path).unwrap();
                } else {
                    std::fs::remove_file(&path).unwrap();
                }
                symlink(target, path).unwrap();
            });
        };
        swap("file", "new".into());
        assert_eq!(text(&dir, "file").unwrap(), "new");
        swap("a", "b".into());
        assert_eq!(text(&dir, "a/x").unwrap(), "b");

        swap("new", outside.path().join("secret"));
        assert!(is_refused(text(&dir, "new")));
        swap("b", outside.path().to_owned());
        assert!(is_refused(text(&dir, "b/secret")));
    }

    #[test]
    fn swapping_a_file_for_a_link_never_leads_outside() {
        let (outside, _) = tree(&[("secret", "secret")]);
        let (root, dir) = tree(&[("file", "public")]);
        let (stop, stopped) = mpsc::channel::<()>();
        let swapper = {
            let (path, target) = (root.path().to_owned(), outside.path().join("secret"));
            thread::spawn(move || {
                while stopped.try_recv() == Err(mpsc::TryRecvError::Empty) {
                    symlink(&target, path.join("new")).unwrap();
                    std::fs::rename(path.join("new"), path.join("file")).unwrap();
                    std::fs::write(path.join("new"), "public").unwrap();
                    std::fs::rename(path.join("new"), path.join("file")).unwrap();
                }
            })
        };
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(300) {
            if let Ok(text) = text(&dir, "file") {
                assert_eq!(text, "public");
            }
        }
        stop.send(()).unwrap();
        swapper.join().unwrap();
    }

    #[test]
    fn special_files_are_refused_without_blocking() {
        let (root, dir) = tree(&[]);
        let fifo = root.path().join("fifo");
        // `mkfifoat` não existe em todas as plataformas do rustix.
        #[cfg(target_os = "linux")]
        fs::mknodat(CWD, &fifo, FileType::Fifo, Mode::RUSR, 0).unwrap();
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (CWD, FileType::Fifo);
            let status = std::process::Command::new("mkfifo").arg(&fifo).status();
            assert!(status.unwrap().success());
        }
        assert!(is_refused(dir.find("fifo")));
        // Mesmo que a troca ocorra depois de conferido.
        let file = FoundFile {
            parent: dir.clone(),
            name: "fifo".into(),
            stamp: Stamp::new(0, 0, (0, 0), (0, 0)),
            is_public: true,
            origin: None,
            expected: None,
        };
        assert!(is_refused(file.open()));
    }

    #[test]
    fn names_are_sorted_limited_and_without_hidden_items() {
        let (_root, dir) = tree(&[("b", ""), ("a/x", ""), (".hidden", ""), ("c", "")]);
        assert_eq!(dir.names(3).unwrap(), ["a", "b", "c"]);
        assert!(is_refused(dir.names(2)));
    }

    #[test]
    fn large_files_are_not_read_and_a_swap_changes_the_stamp() {
        let (root, dir) = tree(&[("file", "12345")]);
        let file = dir.find_file("file").unwrap();
        assert!(matches!(file.read(4).unwrap(), Content::TooLarge(_)));
        assert!(matches!(file.read(5).unwrap(), Content::Whole(..)));

        // Outro arquivo, com o mesmo tamanho e a mesma data de modificação.
        let modified = root.path().join("file").metadata().unwrap().modified();
        thread::sleep(Duration::from_millis(20));
        let new = File::create(root.path().join("new")).unwrap();
        std::io::Write::write_all(&mut &new, b"54321").unwrap();
        new.set_modified(modified.unwrap()).unwrap();
        std::fs::rename(root.path().join("new"), root.path().join("file")).unwrap();
        assert_ne!(dir.find_file("file").unwrap().stamp, file.stamp);

        // Um link que passa a outro arquivo, mesmo com instantes iguais.
        let stat = fs::stat(root.path().join("file")).unwrap();
        assert_eq!(Stamp::of_stat(1, &stat), Stamp::of_stat(1, &stat));
        assert_ne!(Stamp::of_stat(1, &stat), Stamp::of_stat(2, &stat));
        symlink("file", root.path().join("link")).unwrap();
        let stamp = dir.find_file("link").unwrap().stamp;
        assert_eq!(stamp, dir.find_file("file").unwrap().stamp);
    }

    #[test]
    fn trace_has_every_folder_visited_by_its_real_path() {
        let (root, _) = tree(&[("real/deep/file", "x")]);
        symlink("real", root.path().join("link")).unwrap();
        let trace = Trace::default();
        let dir = Dir::open(root.path(), Some(Arc::clone(&trace))).unwrap();
        text(&dir, "link/deep/file").unwrap();
        let base = dir.path();
        let expected = [base.to_owned(), base.join("real"), base.join("real/deep")];
        assert_eq!(*trace.lock().unwrap(), BTreeSet::from(expected));
    }

    #[test]
    fn exact_names_are_the_recorded_ones() {
        let (root, dir) = tree(&[("Folder/file", "x"), ("42/7", "x"), ("a\u{e7}", "x")]);
        let link = |target: &str, name: &str| symlink(target, root.path().join(name)).unwrap();
        link("Folder", "link");
        link("../Folder", "42/up");
        for path in [
            "Folder/file",
            "42/7",
            "a\u{e7}",
            "link/file",
            "42/up/file",
            "link",
        ] {
            assert!(dir.find_exact(path).is_ok(), "{path}");
        }
        for path in [
            "folder/file",
            "FOLDER",
            "Folder/File",
            "A\u{e7}",
            "ac\u{327}",
            "Link/file",
            "link/FILE",
            "42/up/FILE",
            "43",
        ] {
            let found = dir.find_exact(path);
            assert!(matches!(found, Err(DiskError::Missing)), "{path}");
        }

        // O destino do link é de quem montou a pasta, e vale o que o volume aceita.
        link("folder/FILE", "other");
        assert_eq!(dir.find_exact("other").is_ok(), dir.find("other").is_ok());

        // Em um volume que diferencia maiúsculas, são dois itens.
        if dir.find("folder").is_err() {
            std::fs::create_dir(root.path().join("folder")).unwrap();
            assert!(dir.find_exact("folder").is_ok() && dir.find_exact("Folder").is_ok());
        }
    }

    /// Os nomes têm acento para que nenhum volume os decida sem ler a pasta.
    #[test]
    fn known_names_are_read_once_and_follow_changes() {
        const SAME: &str = "p\u{e3}o/a\u{e7}\u{e3}o";
        const OTHER: &str = "p\u{e3}o/A\u{c7}\u{c3}O";
        let (root, dir) = tree(&[(SAME, "x"), ("p\u{e3}o/\u{e9}", "x")]);
        let mut names = Names::default();
        for path in [SAME, OTHER, "p\u{e3}o/\u{e9}", "p\u{e3}o/\u{f1}"] {
            names.want(path);
        }
        let mut read = |path: &str, is_new_round: bool| {
            if is_new_round {
                names.renew();
            }
            let find = || dir.find_exact_in(path, Some(&mut names)).is_ok();
            testing::listings(find)
        };
        // A pasta e a que está acima dela.
        assert_eq!(read(SAME, false), (true, 2));
        assert_eq!(read("p\u{e3}o/\u{e9}", false), (true, 0));
        assert_eq!(read(OTHER, false), (false, 0));
        assert_eq!(read(SAME, true), (true, 0));

        // Criado depois da leitura.
        let path = |name: &str| root.path().join(name);
        thread::sleep(Duration::from_millis(20));
        std::fs::write(path("p\u{e3}o/\u{f1}"), "x").unwrap();
        assert_eq!(read("p\u{e3}o/\u{f1}", false), (true, 1));

        // Trocada a grafia, a anterior não vale mais na rodada seguinte.
        thread::sleep(Duration::from_millis(20));
        std::fs::rename(path(SAME), path("p\u{e3}o/tmp")).unwrap();
        std::fs::rename(path("p\u{e3}o/tmp"), path(OTHER)).unwrap();
        let (is_found, count) = read(SAME, true);
        assert!(!is_found);
        // Onde a grafia importa, o volume já não acha a anterior, e só a nova leva a
        // ler a pasta.
        assert_eq!(read(OTHER, false), (true, 1 - count));

        // Sem aviso prévio, o nome é conferido direto na pasta.
        let mut none = Names::default();
        assert!(dir.find_exact_in(OTHER, Some(&mut none)).is_ok());
        assert!(dir.find_exact_in(SAME, Some(&mut none)).is_err());
        assert!(none.folders.is_empty());
    }

    #[test]
    fn known_names_have_a_limit() {
        let (_root, dir) = tree(&[("\u{e9}", ""), ("other", ""), ("another", "")]);
        let mut names = Names::default();
        names.want("\u{e9}");
        assert!(dir.find_exact_in("\u{e9}", Some(&mut names)).is_ok());
        // Só o que se procura fica na RAM.
        let listing = names.folders.values().next().unwrap();
        assert_eq!((listing.found.len(), names.size), (1, 1 + FOLDER_NAMES));

        let stamp = dir.stamp().unwrap();
        let listing = |length| Listing {
            stamp,
            found: vec![0; length],
            round: 0,
        };
        let mut most = 0;
        for place in 0..100 {
            names.keep(place, listing(NAMES_MAX / 10));
            // A mesma pasta, lida de novo, conta uma vez.
            names.keep(place, listing(NAMES_MAX / 10));
            assert!(names.size <= NAMES_MAX);
            let sizes = names.folders.values().map(|it| it.found.len());
            assert_eq!(names.size, sizes.map(|it| it + FOLDER_NAMES).sum::<usize>());
            most = most.max(names.folders.len());
        }
        assert!(most > 1);
    }

    #[test]
    fn deep_folders_are_refused() {
        let path = vec!["d"; DEPTH_MAX + 1].join("/");
        let (_root, dir) = tree(&[(&format!("{path}/f"), "")]);
        assert!(is_refused(dir.find(&path)));
        assert!(dir.find(&path[2..]).is_ok());
    }
}
