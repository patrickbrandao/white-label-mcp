//! Leitura única de cada item e acesso ao disco.

use std::{
    io,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, SystemTime},
};

use tokio::{
    sync::{Semaphore, watch},
    time::{Instant, sleep},
};

use super::{
    Stats,
    shelf::{Flight, Garbage, Landing, Shelf},
    value::{Key, Name, Opened, Unit, Value},
    watch::Watcher,
};
use crate::{
    config::{Config, RefreshMode},
    content::{
        disk::{DiskError, Trace},
        grant::Requirement,
        resources::Progress,
        server,
        site::{Folder, RESCAN_DELAY, Site},
        source::{LoadFailed, PART_MAX},
    },
};

/// Operações de disco simultâneas. Cada uma ocupa uma thread e, no pior caso, a
/// RAM de um arquivo de `WLM_CACHE_MAX_FILE`, que ainda não está no cache.
const DISK_MAX: usize = 4;
/// Intervalo até descartar o que saiu do cache enquanto era enviado.
const SWEEP_INTERVAL: Duration = Duration::from_secs(1);
/// Espera para tentar de novo guardar um arquivo que não coube no cache, ou
/// calcular o digest de um que não para de mudar. Cada tentativa o lê inteiro.
pub const RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Quanto a leitura inicial pode atrasar a partida do servidor.
const FIRST_READ_WAIT: Duration = Duration::from_secs(1);

pub struct Store {
    pub site: Arc<Site>,
    pub refresh_mode: RefreshMode,
    pub refresh_interval: Duration,
    pub idle_timeout: Duration,
    /// Só no modo `watch`.
    pub watcher: Option<Watcher>,
    shelf: Mutex<Shelf>,
    disk: Arc<Semaphore>,
    disk_operations: AtomicU64,
    /// `true` quando [`Self::read_servers`] termina.
    pub first_read: watch::Receiver<bool>,
}

/// O que uma leitura encontrou.
type Loaded = Result<Option<Value>, DiskError>;

impl Store {
    pub fn new(site: Arc<Site>, config: &Config, first_read: watch::Receiver<bool>) -> Self {
        Self {
            site,
            refresh_mode: config.refresh_mode,
            refresh_interval: config.refresh_interval,
            idle_timeout: config.idle_timeout,
            watcher: (config.refresh_mode == RefreshMode::Watch).then(Watcher::new),
            shelf: Mutex::new(Shelf::new(config.cache_max_bytes)),
            disk: Arc::new(Semaphore::new(DISK_MAX)),
            disk_operations: AtomicU64::new(0),
            first_read,
        }
    }

    /// Lê o arquivo de cada servidor MCP, só para conhecer as variáveis que
    /// guardam tokens e os servidores que os pedem: um arquivo pode sumir antes
    /// do primeiro acesso, a variável continuaria no ambiente (006 RF-13) e o
    /// servidor abriria (005 RF-17). Nada fica em cache.
    ///
    /// Com muitas pastas, continua em uma thread depois de [`FIRST_READ_WAIT`]; só
    /// as tools que herdam variáveis esperam por ela. Não precisa do runtime.
    pub fn read_servers(self: &Arc<Self>, over: watch::Sender<bool>) -> io::Result<()> {
        let store = Arc::clone(self);
        let permit = Arc::clone(&self.disk).try_acquire_owned();
        let (sender, is_over) = mpsc::channel::<()>();
        self.site.guards.set_first_read(Some(SystemTime::now()));
        let work = move || {
            // Uma falha já está no log, e cada tool que herda variáveis confere
            // tudo de novo.
            let label = store.site.default_label("").into();
            match store.site.open("", &label, None) {
                Ok(folder) => drop(server::load_secrets(&folder)),
                Err(error) => drop(store.site.journal(&label).disk("", None, &error)),
            }
            drop(permit);
            store.site.guards.set_first_read(None);
            // Sem isto, em um panic, as tools que herdam variáveis falham.
            over.send_replace(true);
            drop(sender);
        };
        thread::Builder::new()
            .name("first-read".to_owned())
            .spawn(work)?;
        // Termina quando `sender` é descartado.
        let _ = is_over.recv_timeout(FIRST_READ_WAIT);
        Ok(())
    }

    pub fn stats(&self) -> Stats {
        let shelf = self.shelf();
        Stats {
            bytes: shelf.bytes(),
            items: shelf.items(),
            releases: shelf.releases,
            evictions: shelf.evictions(),
            disk_operations: self.disk_operations.load(Ordering::Relaxed),
        }
    }

    pub fn server_bytes(&self, name: &str) -> u64 {
        let shelf = self.shelf();
        shelf.servers.get(name).map_or(0, |state| state.bytes())
    }

    /// As seções protegidas não deixam estado pela metade em um panic.
    pub fn shelf(&self) -> MutexGuard<'_, Shelf> {
        self.shelf.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Campo `server` do log.
    pub fn label(&self, name: &Name) -> Arc<str> {
        if self.site.multi {
            return Arc::clone(name);
        }
        let known = self.shelf().label.clone();
        known.unwrap_or_else(|| self.site.default_label(name).into())
    }

    /// Roda `work` em uma thread de disco, com a pasta do servidor aberta.
    /// Descartar a future não interrompe o que já começou.
    pub async fn on_disk<T: Send + 'static>(
        &self,
        name: &Name,
        trace: Option<Trace>,
        work: impl FnOnce(Result<Folder, DiskError>) -> T + Send + 'static,
    ) -> Result<T, LoadFailed> {
        let permit = Arc::clone(&self.disk).acquire_owned().await;
        self.disk_operations.fetch_add(1, Ordering::Relaxed);
        let (site, name, label) = (Arc::clone(&self.site), Arc::clone(name), self.label(name));
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work(site.open(&name, &label, trace))
        });
        // Um panic já foi para o log.
        task.await.map_err(|_| LoadFailed)
    }

    /// Entrega um item do cache, se `is_valid` o aceitar, ou o lê com `load`.
    /// Pedidos simultâneos esperam pela mesma leitura.
    ///
    /// `load` recebe a versão anterior e devolve `None` se o item não existir.
    /// Em uma falha passageira, a versão anterior continua valendo.
    pub async fn fetch<T: Unit>(
        self: &Arc<Self>,
        name: &Name,
        key: Key,
        is_valid: impl Fn(&T) -> bool,
        load: impl FnOnce(&Folder, Option<&T>) -> Result<Option<T>, DiskError> + Send + 'static,
    ) -> Result<Option<Arc<T>>, LoadFailed> {
        let mut load = Some(load);
        let step = move |folder: &Folder, previous: Option<&T>| {
            // `Done` encerra a leitura: não há segunda chamada.
            let load = load.take().ok_or(DiskError::Missing)?;
            load(folder, previous).map(Progress::Done)
        };
        self.fetch_in_steps(name, key, is_valid, step).await
    }

    /// [`Self::fetch`] de um item cuja leitura é longa: `step` é chamada até
    /// terminar, e o disco fica livre para outras leituras entre as chamadas.
    pub async fn fetch_in_steps<T: Unit>(
        self: &Arc<Self>,
        name: &Name,
        key: Key,
        is_valid: impl Fn(&T) -> bool,
        step: impl FnMut(&Folder, Option<&T>) -> Result<Progress<T>, DiskError> + Send + 'static,
    ) -> Result<Option<Arc<T>>, LoadFailed> {
        let mut step = Some(step);
        loop {
            let (mut landing, is_mine, is_outdated) = {
                let mut shelf = self.shelf();
                let cached = shelf.get(name, &key).map(|(it, stale)| (it.clone(), stale));
                let cached = cached.as_ref();
                let cached = cached.and_then(|(it, stale)| Some((T::unwrap(it)?, *stale)));
                if let Some((value, false)) = cached
                    && is_valid(value)
                {
                    return Ok(Some(Arc::clone(value)));
                }
                let place = (Arc::clone(name), key.clone());
                if let Some(flight) = shelf.flights.get(&place) {
                    let state = shelf.servers.get(name);
                    let is_outdated = state.is_some_and(|it| it.is_outdated(flight.began));
                    (flight.landing.clone(), false, is_outdated)
                } else if let Some(step) = step.take() {
                    let previous = cached.map(|(value, _)| Arc::clone(value));
                    let (sender, landing) = watch::channel(None);
                    let flight = Flight {
                        landing: landing.clone(),
                        began: std::time::Instant::now(),
                    };
                    shelf.flights.insert(place, flight);
                    let store = Arc::clone(self);
                    let (name, key) = (Arc::clone(name), key.clone());
                    // Em outra tarefa: quem pediu pode desistir, e os outros não.
                    tokio::spawn(async move {
                        let result = store.load(&name, &key, previous, step).await;
                        // Ninguém mais espera, se der erro.
                        let _ = sender.send(Some(result));
                    });
                    (landing, true, false)
                } else {
                    // Só quem inicia a leitura consome `step`, e ele retorna.
                    return Err(LoadFailed);
                }
            };
            let result = landed(&mut landing).await;
            if is_outdated {
                // Pode ser de antes de uma mudança já avisada: lê de novo.
                continue;
            }
            let result = result?;
            match result.as_ref().and_then(T::unwrap) {
                // A leitura de outro pode ter partido de dados anteriores.
                Some(value) if !is_mine && !is_valid(value) => {}
                value => return Ok(value.map(Arc::clone)),
            }
        }
    }

    /// Lê um item e o guarda. Roda até o fim mesmo que ninguém espere.
    async fn load<T: Unit>(
        self: &Arc<Self>,
        name: &Name,
        key: &Key,
        previous: Option<Arc<T>>,
        mut step: impl FnMut(&Folder, Option<&T>) -> Result<Progress<T>, DiskError> + Send + 'static,
    ) -> Result<Option<Value>, LoadFailed> {
        // A pasta do servidor existia quando ele foi aberto: ela pode estar em troca.
        // Um nome que nunca existiu não custa uma espera.
        let mut may_be_back = *key != Key::Server;
        let loaded: Result<(bool, Loaded), LoadFailed> = loop {
            let old = previous.clone();
            let work = self.on_disk(name, None, move |folder| {
                let result = match folder {
                    Ok(folder) => (true, step(&folder, old.as_deref())),
                    Err(error) => (false, Err(error)),
                };
                (result, step)
            });
            match work.await {
                Ok(((_, Ok(Progress::More)), next)) => step = next,
                Ok(((false, Err(DiskError::Missing)), next)) if may_be_back => {
                    may_be_back = false;
                    step = next;
                    sleep(RESCAN_DELAY).await;
                }
                Ok(((has_folder, Ok(Progress::Done(value))), _)) => {
                    let value = value.map(|it| T::wrap(Arc::new(it)));
                    break Ok((has_folder, Ok(value)));
                }
                Ok(((has_folder, Err(error)), _)) => break Ok((has_folder, Err(error))),
                Err(error) => break Err(error),
            }
        };
        if let Ok((false, Err(error))) = &loaded {
            // A pasta do servidor não pôde ser aberta.
            let label = self.label(name);
            self.site.journal(&label).disk("", None, error);
        }
        // Só uma falha ainda precisa dela. Mantê-la contaria como uso e a deixaria
        // no teto junto com a versão nova.
        let previous = previous.filter(|_| matches!(loaded, Ok((_, Err(_)))));
        let mut garbage = Garbage::new();
        let mut is_crowded = false;
        let mut shelf = self.shelf();
        let flight = shelf.flights.remove(&(Arc::clone(name), key.clone()));
        let result = match loaded {
            Ok((_, Ok(Some(value)))) => {
                if let Value::Opened(opened) = &value {
                    if !self.site.multi {
                        shelf.label = Some(Arc::clone(&opened.label));
                    }
                    if let Some(state) = shelf.servers.get(name) {
                        let server = opened.loaded.server.as_deref();
                        state.hub.review(&Requirement::of(server));
                    }
                }
                let delivered = self.keep(&mut shelf, &mut garbage, name, key, value);
                if let (Some(flight), Some(state)) = (flight, shelf.servers.get_mut(name))
                    && state.is_outdated(flight.began)
                {
                    state.mark_stale(key);
                }
                is_crowded = delivered.is_err();
                self.after_load(&mut shelf, name, key);
                delivered.map(Some)
            }
            Ok((has_folder, Ok(None) | Err(DiskError::Missing))) => {
                garbage.extend(shelf.remove(name, key));
                if !has_folder {
                    garbage.extend(self.remove_server(&mut shelf, name));
                }
                Ok(None)
            }
            Ok((_, Err(_))) => previous.map(|it| Some(T::wrap(it))).ok_or(LoadFailed),
            Err(LoadFailed) => Err(LoadFailed),
        };
        self.sweep_later(&mut shelf);
        // O descarte do que saiu do cache não segura a trava.
        drop(shelf);
        drop(garbage);
        if is_crowded {
            let reason = "slow clients are holding the whole cache";
            let label = self.label(name);
            let journal = self.site.journal(&label);
            journal.failed(&key.file(), &io::Error::other(reason));
        }
        result
    }

    /// Guarda o que foi lido e o prepara para quem o pediu. Sem espaço, porque
    /// clientes lentos ocupam o cache, um conteúdo grande não pode ser entregue
    /// na RAM: um arquivo vai em partes, e o resto falha (005 RF-05).
    fn keep(
        &self,
        shelf: &mut Shelf,
        garbage: &mut Garbage,
        name: &Name,
        key: &Key,
        value: Value,
    ) -> Result<Value, LoadFailed> {
        // Conta como uso até chegar a quem pediu.
        let landed = value.clone();
        let (removed, is_kept) = shelf.insert(name, key.clone(), value);
        garbage.extend(removed);
        // Um conteúdo pequeno é copiado para a resposta e não fica preso.
        let size = landed.content().map_or(0, |it| it.size());
        if is_kept || size <= PART_MAX {
            return Ok(landed);
        }
        let Value::File(file) = &landed else {
            // O que nunca caberia é entregue: só ocorre com um teto minúsculo.
            return if landed.cost(key) > shelf.max_bytes() {
                Ok(landed)
            } else {
                Err(LoadFailed)
            };
        };
        let file = file.without_content(Instant::now() + RETRY_INTERVAL);
        let value = Value::File(Arc::new(file));
        let (removed, _) = shelf.insert(name, key.clone(), value.clone());
        garbage.extend(removed);
        Ok(value)
    }

    /// Descarta o que saiu do cache quando terminar de ser enviado. Não há aviso
    /// do fim de um envio; a tarefa só existe enquanto houver algum.
    pub fn sweep_later(self: &Arc<Self>, shelf: &mut Shelf) {
        if !shelf.has_leaving() || std::mem::replace(&mut shelf.is_swept, true) {
            return;
        }
        let store = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                sleep(SWEEP_INTERVAL).await;
                let mut shelf = store.shelf();
                let garbage = shelf.sweep();
                shelf.is_swept = shelf.has_leaving();
                let is_over = !shelf.is_swept;
                drop(shelf);
                drop(garbage);
                if is_over {
                    break;
                }
            }
        });
    }

    /// A pasta do servidor não existe mais: encerra os canais e o esquece.
    pub fn remove_server(&self, shelf: &mut Shelf, name: &Name) -> Garbage {
        let garbage = shelf.clear(name);
        if let Some(state) = shelf.servers.remove(name) {
            state.hub.close();
            state.wake.notify_one();
            state.checked.notify_waiters();
        }
        garbage
    }

    /// Abre o arquivo do servidor. `None` se a pasta não existir.
    pub async fn open(self: &Arc<Self>, name: &Name) -> Result<Option<Arc<Opened>>, LoadFailed> {
        let default_label = Arc::clone(name);
        let load = move |folder: &Folder, previous: Option<&Opened>| {
            let loaded = server::load(folder, previous.map(|it| &it.loaded))?;
            let label = match &loaded.server {
                Some(server) if !folder.site.multi => (*server.identity.name).into(),
                _ if folder.site.multi => default_label,
                _ => folder.site.default_label("").into(),
            };
            Ok(Some(Opened {
                loaded,
                path: folder.path().into(),
                label,
            }))
        };
        let is_valid = |it: &Opened| it.loaded.is_final();
        self.fetch(name, Key::Server, is_valid, load).await
    }

    /// O item será relido no próximo pedido.
    pub fn mark_stale(&self, name: &str, key: &Key) {
        if let Some(state) = self.shelf().servers.get_mut(name) {
            state.mark_stale(key);
        }
    }
}

/// Espera uma leitura terminar.
async fn landed(landing: &mut Landing) -> Result<Option<Value>, LoadFailed> {
    let result = landing.wait_for(Option::is_some).await;
    // Só há erro se o runtime estiver sendo encerrado.
    let result = result.map_err(|_| LoadFailed)?;
    result.clone().unwrap_or(Err(LoadFailed))
}
