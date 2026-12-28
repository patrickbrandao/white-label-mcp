//! Modo `watch`: avisos do sistema operacional, com o inotify do Linux.
//!
//! Só as pastas são acompanhadas, e um aviso apenas adianta a checagem comum do
//! servidor MCP, que compara os arquivos. Assim, um aviso perdido, repetido ou
//! de uma troca atômica não muda o resultado. Se os avisos falharem em algum
//! volume, todo o processo passa a `poll` (005 RF-09).

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use super::value::Name;
#[cfg(not(target_os = "linux"))]
pub use other::Watcher;
#[cfg(target_os = "linux")]
pub use system::Watcher;

/// Quem acompanha uma pasta: uma tarefa de `monitor`, de um servidor MCP.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Owner {
    /// Único por tarefa: a que termina não desfaz o que a seguinte registrou.
    number: u64,
    pub name: Name,
    pub state: u64,
}

impl Owner {
    pub fn new(name: &Name, state: u64) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self {
            number: NEXT.fetch_add(1, Ordering::Relaxed),
            name: Arc::clone(name),
            state,
        }
    }
}

fn warn_unavailable(reason: &str) {
    crate::observability::log::warn("watch_unavailable")
        .field("reason", reason)
        .field("fallback", "poll")
        .emit();
}

#[cfg(target_os = "linux")]
mod system {
    use std::{
        collections::{BTreeMap, BTreeSet, HashMap},
        mem::MaybeUninit,
        os::fd::OwnedFd,
        path::{Path, PathBuf},
        sync::{
            Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak,
            atomic::{AtomicBool, Ordering},
        },
        thread,
    };

    use rustix::{
        fs::{
            inotify::{self, CreateFlags, Event, ReadFlags, Reader, WatchFlags},
            statfs,
        },
        io::Errno,
    };

    use super::{Owner, warn_unavailable};
    use crate::cache::store::Store;

    /// Pilha da thread que espera os avisos.
    const STACK: usize = 64 * 1024;

    const EVENTS: WatchFlags = WatchFlags::ATTRIB
        .union(WatchFlags::CLOSE_WRITE)
        .union(WatchFlags::CREATE)
        .union(WatchFlags::DELETE)
        .union(WatchFlags::DELETE_SELF)
        .union(WatchFlags::MODIFY)
        .union(WatchFlags::MOVE)
        .union(WatchFlags::MOVE_SELF)
        .union(WatchFlags::ONLYDIR)
        .union(WatchFlags::DONT_FOLLOW);

    /// Sistemas de arquivos que aceitam o pedido, mas não avisam do que outra
    /// máquina ou o sistema hospedeiro muda.
    const REMOTE: [(u32, &str); 9] = [
        (0x6969, "NFS"),
        (0x517b, "SMB"),
        (0xff53_4d42, "CIFS"),
        (0xfe53_4d42, "SMB2"),
        (0x6573_5546, "FUSE"),
        (0x0102_1997, "9p"),
        (0x00c3_6400, "Ceph"),
        (0x5346_414f, "AFS"),
        (0x786f_4256, "vboxsf"),
    ];

    /// Pastas acompanhadas. Clonar aponta para o mesmo.
    #[derive(Clone)]
    pub struct Watcher(Arc<Inner>);

    struct Inner {
        /// `None` se o sistema recusou o pedido.
        fd: Option<Arc<OwnedFd>>,
        watches: Mutex<Watches>,
        /// Mantida durante todo um registro. As pastas de dois servidores podem
        /// ser a mesma, com um só número no sistema.
        registering: Mutex<()>,
        /// Preenchido quando os avisos começam a ser recebidos.
        store: OnceLock<Weak<Store>>,
        failed: AtomicBool,
    }

    /// Pastas pelo número que o sistema dá a cada uma.
    #[derive(Default)]
    struct Watches {
        owners: HashMap<i32, BTreeSet<Owner>>,
        numbers: BTreeMap<Owner, BTreeSet<i32>>,
    }

    impl Watcher {
        pub fn new() -> Self {
            let fd = inotify::init(CreateFlags::CLOEXEC);
            let error = fd.as_ref().err().copied();
            let watcher = Self(Arc::new(Inner {
                fd: fd.ok().map(Arc::new),
                watches: Mutex::default(),
                registering: Mutex::default(),
                store: OnceLock::new(),
                failed: AtomicBool::new(false),
            }));
            if let Some(error) = error {
                watcher.fail(&error.to_string());
            }
            watcher
        }

        pub fn has_failed(&self) -> bool {
            self.0.failed.load(Ordering::Relaxed)
        }

        fn fail(&self, reason: &str) {
            if self.0.failed.swap(true, Ordering::Relaxed) {
                return;
            }
            warn_unavailable(reason);
            // Os outros servidores esperariam por um aviso, e o que passassem a ler
            // não seria mais acompanhado.
            if let Some(store) = self.0.store.get().and_then(Weak::upgrade) {
                store.poll_all();
            }
        }

        /// Começa a receber os avisos, na primeira chamada.
        ///
        /// A espera é em uma thread própria, até o fim do processo: ela usa
        /// poucos KiB, e o Tokio só acompanha um descritor assim por uma função
        /// `unsafe`.
        pub fn start(&self, store: &Arc<Store>) {
            let weak = Arc::downgrade(store);
            if self.0.store.set(Weak::clone(&weak)).is_err() {
                return;
            }
            let Some(fd) = self.0.fd.clone() else { return };
            let watcher = self.clone();
            let thread = thread::Builder::new()
                .name("watch".to_owned())
                .stack_size(STACK)
                .spawn(move || {
                    if let Err(error) = watcher.receive(&fd, &weak) {
                        watcher.fail(&error.to_string());
                    }
                });
            if let Err(error) = thread {
                self.fail(&error.to_string());
            }
        }

        /// Repassa os avisos até o cache deixar de existir.
        fn receive(&self, fd: &OwnedFd, store: &Weak<Store>) -> Result<(), Errno> {
            let mut buffer = [MaybeUninit::uninit(); 4096];
            let mut reader = Reader::new(fd, &mut buffer);
            let mut touched = BTreeSet::new();
            loop {
                match reader.next() {
                    Ok(event) => self.find_owners(&event, &mut touched),
                    Err(Errno::INTR) => {}
                    Err(error) => return Err(error),
                }
                // Os avisos que chegaram juntos viram um só.
                if reader.is_buffer_empty() && !touched.is_empty() {
                    let Some(store) = store.upgrade() else {
                        return Ok(());
                    };
                    store.touch(std::mem::take(&mut touched));
                }
            }
        }

        fn find_owners(&self, event: &Event<'_>, touched: &mut BTreeSet<Owner>) {
            let watches = self.watches();
            if event.events().contains(ReadFlags::QUEUE_OVERFLOW) {
                // Houve perda: qualquer um pode ter mudado.
                touched.extend(watches.numbers.keys().cloned());
            } else if let Some(owners) = watches.owners.get(&event.wd()) {
                touched.extend(owners.iter().cloned());
            }
        }

        /// Passa a acompanhar exatamente `dirs`. Devolve se é preciso checar de
        /// novo, porque algo pode ter mudado antes do registro. Bloqueia a
        /// thread.
        ///
        /// Todas são registradas de novo a cada vez: se uma pasta foi trocada
        /// por outra de mesmo nome, o número muda.
        pub fn sync(&self, owner: &Owner, dirs: &BTreeSet<PathBuf>) -> bool {
            let Some(fd) = &self.0.fd else { return false };
            let _registering = lock(&self.0.registering);
            let mut numbers = BTreeSet::new();
            let mut incomplete = false;
            for dir in dirs {
                match add(fd, dir) {
                    Ok(number) => {
                        numbers.insert(number);
                    }
                    // Removida ou trocada depois da checagem.
                    Err(Problem::Gone) => incomplete = true,
                    Err(Problem::Unavailable(reason)) => {
                        self.fail(&reason);
                        return true;
                    }
                }
            }
            let unused;
            let is_new;
            {
                let mut watches = self.watches();
                let old = watches.numbers.insert(owner.clone(), numbers.clone());
                let old = old.unwrap_or_default();
                is_new = numbers.difference(&old).next().is_some();
                for number in numbers.difference(&old) {
                    let owners = watches.owners.entry(*number).or_default();
                    owners.insert(owner.clone());
                }
                unused = watches.release(owner, old.difference(&numbers));
            }
            remove(fd, unused);
            is_new || incomplete
        }

        /// Deixa de acompanhar as pastas de uma tarefa que terminou.
        pub fn forget(&self, owner: &Owner) {
            let Some(fd) = &self.0.fd else { return };
            let _registering = lock(&self.0.registering);
            let unused = {
                let mut watches = self.watches();
                let numbers = watches.numbers.remove(owner).unwrap_or_default();
                watches.release(owner, &numbers)
            };
            remove(fd, unused);
        }

        fn watches(&self) -> MutexGuard<'_, Watches> {
            lock(&self.0.watches)
        }

        #[cfg(test)]
        pub fn fail_for_tests(&self) {
            self.fail("test");
        }

        /// Pastas acompanhadas no momento.
        #[cfg(test)]
        pub fn count(&self) -> usize {
            self.watches().owners.len()
        }
    }

    impl Watches {
        /// Tira `owner` das pastas e devolve as que ficaram sem ninguém.
        fn release<'a>(
            &mut self,
            owner: &Owner,
            numbers: impl IntoIterator<Item = &'a i32>,
        ) -> Vec<i32> {
            let mut unused = Vec::new();
            for number in numbers {
                if let Some(owners) = self.owners.get_mut(number) {
                    owners.remove(owner);
                    if owners.is_empty() {
                        self.owners.remove(number);
                        unused.push(*number);
                    }
                }
            }
            unused
        }
    }

    enum Problem {
        Gone,
        Unavailable(String),
    }

    fn add(fd: &OwnedFd, dir: &Path) -> Result<i32, Problem> {
        let problem = |error| match error {
            Errno::NOENT | Errno::NOTDIR | Errno::LOOP => Problem::Gone,
            // Não muda sozinho: repetir a checagem a cada instante não ajudaria.
            Errno::ACCESS => {
                Problem::Unavailable("a folder cannot be watched: permission denied".to_owned())
            }
            Errno::NOSPC => {
                Problem::Unavailable("the limit fs.inotify.max_user_watches was reached".to_owned())
            }
            error => Problem::Unavailable(error.to_string()),
        };
        let kind = statfs(dir).map_err(problem)?.f_type;
        // O tipo tem 32 bits; o sinal e o tamanho do campo variam.
        let remote = REMOTE.iter().find(|(magic, _)| kind as u32 == *magic);
        if let Some((_, name)) = remote {
            let reason = format!("the volume is of type {name}, which does not report changes");
            return Err(Problem::Unavailable(reason));
        }
        inotify::add_watch(fd, dir, EVENTS).map_err(problem)
    }

    fn remove(fd: &OwnedFd, numbers: Vec<i32>) {
        for number in numbers {
            // Só falha se a pasta já não existir.
            let _ = inotify::remove_watch(fd, number);
        }
    }

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(not(target_os = "linux"))]
mod other {
    use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

    use super::{Owner, warn_unavailable};
    use crate::cache::store::Store;

    /// Fora do Linux, só em desenvolvimento, `watch` é sempre `poll`.
    #[derive(Clone)]
    pub struct Watcher;

    impl Watcher {
        pub fn new() -> Self {
            warn_unavailable("only available on Linux");
            Self
        }

        pub fn has_failed(&self) -> bool {
            true
        }

        pub fn start(&self, _: &Arc<Store>) {}

        pub fn sync(&self, _: &Owner, _: &BTreeSet<PathBuf>) -> bool {
            false
        }

        pub fn forget(&self, _: &Owner) {}
    }
}
