//! Leitura única de cada item e acesso ao disco.

use std::{
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::sync::{Semaphore, watch};

use super::{
    Stats,
    shelf::{Flight, Garbage, Shelf},
    value::{Key, Name, Opened, Unit, Value},
    watch::Watcher,
};
use crate::{
    config::{Config, RefreshMode},
    content::{
        disk::{DiskError, Trace},
        server,
        site::{Folder, Site},
        source::LoadFailed,
    },
};

/// Operações de disco simultâneas. Cada uma ocupa uma thread e, no pior caso, a
/// RAM de um arquivo de `WLM_CACHE_MAX_FILE`, que ainda não está no cache.
const DISK_MAX: usize = 4;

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
}

/// O que uma leitura encontrou.
type Loaded = Result<Option<Value>, DiskError>;

impl Store {
    pub fn new(site: Arc<Site>, config: &Config) -> Self {
        Self {
            site,
            refresh_mode: config.refresh_mode,
            refresh_interval: config.refresh_interval,
            idle_timeout: config.idle_timeout,
            watcher: (config.refresh_mode == RefreshMode::Watch).then(Watcher::new),
            shelf: Mutex::new(Shelf::new(config.cache_max_bytes)),
            disk: Arc::new(Semaphore::new(DISK_MAX)),
            disk_operations: AtomicU64::new(0),
        }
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
        loop {
            let (mut flight, is_mine) = {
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
                    (flight.clone(), false)
                } else if let Some(load) = load.take() {
                    let previous = cached.map(|(value, _)| Arc::clone(value));
                    let (sender, flight) = watch::channel(None);
                    shelf.flights.insert(place, flight.clone());
                    let store = Arc::clone(self);
                    let (name, key) = (Arc::clone(name), key.clone());
                    // Em outra tarefa: quem pediu pode desistir, e os outros não.
                    tokio::spawn(async move {
                        let result = store.load(&name, &key, previous, load).await;
                        // Ninguém mais espera, se der erro.
                        let _ = sender.send(Some(result));
                    });
                    (flight, true)
                } else {
                    // Só quem inicia a leitura consome `load`, e ele retorna.
                    return Err(LoadFailed);
                }
            };
            let result = landed(&mut flight).await?;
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
        load: impl FnOnce(&Folder, Option<&T>) -> Result<Option<T>, DiskError> + Send + 'static,
    ) -> Result<Option<Value>, LoadFailed> {
        let old = previous.clone();
        let loaded: Result<(bool, Loaded), LoadFailed> = self
            .on_disk(name, None, move |folder| match folder {
                Ok(folder) => {
                    let value = load(&folder, old.as_deref());
                    (true, value.map(|it| it.map(|it| T::wrap(Arc::new(it)))))
                }
                Err(error) => (false, Err(error)),
            })
            .await;
        if let Ok((false, Err(error))) = &loaded {
            // A pasta do servidor não pôde ser aberta.
            let label = self.label(name);
            self.site.journal(&label).disk("", None, error);
        }
        let mut garbage = Garbage::new();
        let mut shelf = self.shelf();
        shelf.flights.remove(&(Arc::clone(name), key.clone()));
        let result = match loaded {
            Ok((_, Ok(Some(value)))) => {
                if let Value::Opened(opened) = &value
                    && !self.site.multi
                {
                    shelf.label = Some(Arc::clone(&opened.label));
                }
                garbage = shelf.insert(name, key.clone(), value.clone());
                self.after_load(&mut shelf, name);
                Ok(Some(value))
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
        // O descarte do que saiu do cache não segura a trava.
        drop(shelf);
        drop(garbage);
        result
    }

    /// A pasta do servidor não existe mais: encerra os canais e o esquece.
    pub fn remove_server(&self, shelf: &mut Shelf, name: &Name) -> Garbage {
        let garbage = shelf.clear(name);
        if let Some(state) = shelf.servers.remove(name) {
            state.hub.close();
            state.wake.notify_one();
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
        self.fetch(name, Key::Server, |_| true, load).await
    }

    /// O item será relido no próximo pedido.
    pub fn mark_stale(&self, name: &str, key: &Key) {
        if let Some(state) = self.shelf().servers.get_mut(name) {
            state.mark_stale(key);
        }
    }
}

/// Espera uma leitura terminar.
async fn landed(flight: &mut Flight) -> Result<Option<Value>, LoadFailed> {
    let result = flight.wait_for(Option::is_some).await;
    // Só há erro se o runtime estiver sendo encerrado.
    let result = result.map_err(|_| LoadFailed)?;
    result.clone().unwrap_or(Err(LoadFailed))
}
