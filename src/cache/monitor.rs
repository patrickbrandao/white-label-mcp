//! Uso dos servidores MCP, checagem de mudanças e liberação por ociosidade.
//!
//! Cada servidor em uso tem uma tarefa, que dorme até a próxima checagem ou até
//! o fim do prazo de ociosidade. Uma requisição não a acorda: ela só anota o
//! momento do uso, e a tarefa refaz a conta quando o prazo antigo vence.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{Arc, PoisonError},
    time::Duration,
};

use tokio::{
    sync::Notify,
    time::{Instant, sleep_until},
};

use super::{
    shelf::{Garbage, ListCheck, Shelf, State},
    store::Store,
    value::{Checker, Key, ListKind, Name, Value, Version},
    watch::Owner,
};
use crate::{
    config::RefreshMode,
    content::{
        changes::{Interest, Subscription},
        disk::{DiskError, Stamp, Trace},
        grant::{Grant, Requirement},
        site::Folder,
        source::LoadFailed,
        uri::ResourceUri,
    },
};

/// Espera entre um aviso do sistema e a checagem: uma gravação gera vários.
const WATCH_DELAY: Duration = Duration::from_millis(200);

/// Uso em andamento de um servidor MCP. Impede a liberação até ser descartado.
pub struct Use {
    pub store: Arc<Store>,
    pub name: Name,
    id: u64,
}

impl Use {
    pub fn new(store: &Arc<Store>, name: &Name) -> Self {
        Self::begin(store, store.shelf().state(name), name)
    }

    fn begin(store: &Arc<Store>, state: &mut State, name: &Name) -> Self {
        state.uses += 1;
        state.last_use = Instant::now();
        store.ensure_monitor(state, name);
        Self {
            store: Arc::clone(store),
            name: Arc::clone(name),
            id: state.id,
        }
    }
}

impl Drop for Use {
    fn drop(&mut self) {
        let mut shelf = self.store.shelf();
        if let Some(state) = shelf.same_state(&self.name, self.id) {
            state.uses -= 1;
            state.last_use = Instant::now();
            if state.uses == 0 && std::mem::take(&mut state.waits_for_idle) {
                state.wake.notify_one();
            }
        }
    }
}

/// Esquece o que só um canal de avisos acompanhava, quando ele se fecha, e o
/// servidor já liberado, quando o canal era o último.
struct ForgetOnClose {
    uris: Vec<ResourceUri>,
    store: Arc<Store>,
    name: Name,
    id: u64,
}

impl Drop for ForgetOnClose {
    fn drop(&mut self) {
        let mut shelf = self.store.shelf();
        let Some(state) = shelf.same_state(&self.name, self.id) else {
            return;
        };
        self.uris.iter().for_each(|uri| state.unfollow(uri));
        if !state.monitored && !state.hub.has_subscribers() {
            shelf.servers.remove(&self.name);
        }
    }
}

/// O que uma checagem confere.
pub struct Plan {
    /// Os itens guardados depois disto não estão em `cached`.
    tick: u64,
    /// Itens em cache que ainda valem, com o identificador de cada um.
    cached: Vec<(Key, u64, Version)>,
    lists: Vec<ListKind>,
    followed: Vec<ResourceUri>,
}

/// Pasta do arquivo de um segredo, que fica fora da pasta montada.
fn secret_dir(file: &Path) -> Option<PathBuf> {
    file.parent()?.canonicalize().ok()
}

/// O que ela encontrou.
#[derive(Default)]
pub struct Findings {
    /// O de [`Plan`].
    tick: u64,
    /// Pastas a acompanhar além das percorridas.
    dirs: BTreeSet<PathBuf>,
    stale: Vec<(Key, u64)>,
    lists: Vec<(ListKind, u64)>,
    followed: Vec<(ResourceUri, Option<Stamp>)>,
    /// As pastas acompanhadas mudaram durante a checagem.
    again: bool,
    /// Algo não pôde ser conferido.
    failed: bool,
}

impl Findings {
    #[cfg(test)]
    pub fn stale_items(&self) -> usize {
        self.stale.len()
    }
}

impl Store {
    /// Modo em vigor: `watch` vira `poll` se os avisos falharem.
    pub fn refresh(&self) -> RefreshMode {
        match &self.watcher {
            Some(watcher) if watcher.has_failed() => RefreshMode::Poll,
            _ => self.refresh_mode,
        }
    }

    /// Garante a tarefa do servidor. Se ele estava ocioso e há canal aberto, a
    /// primeira checagem é imediata (005 RF-14).
    fn ensure_monitor(self: &Arc<Self>, state: &mut State, name: &Name) {
        if state.monitored {
            return;
        }
        let now = Instant::now();
        state.monitored = true;
        state.last_use = now;
        state.check_at = if state.hub.has_subscribers() {
            Some(now)
        } else {
            self.next_check()
        };
        tokio::spawn(Arc::clone(self).monitor(Arc::clone(name), state.id));
    }

    fn next_check(&self) -> Option<Instant> {
        (self.refresh() == RefreshMode::Poll).then(|| Instant::now() + self.refresh_interval)
    }

    /// Um item foi lido. Pode não ter ficado no cache, se não coube.
    pub fn after_load(self: &Arc<Self>, shelf: &mut Shelf, name: &Name, key: &Key) {
        // Um item maior que o teto não cria o estado.
        let Some(state) = shelf.servers.get_mut(name) else {
            return;
        };
        self.ensure_monitor(state, name);
        // Sem o item no cache, uma checagem não o veria, e a de um canal o leria de
        // novo, sem fim.
        if self.refresh() == RefreshMode::Watch && state.peek(key).is_some() {
            // Para passar a acompanhar as pastas do item novo.
            state.check_by(Instant::now() + WATCH_DELAY);
        }
    }

    /// Abre um canal. Só termina quando há com o que comparar o que ele acompanha:
    /// nenhuma mudança posterior se perde (004 RF-11).
    pub async fn subscribe(
        self: &Arc<Self>,
        name: &Name,
        interest: Interest,
        grant: Grant,
    ) -> Subscription {
        let (subscription, usage, checked) = self.open_channel(name, interest, grant);
        loop {
            // Criada antes de conferir, não perde uma checagem que termine agora.
            let next = checked.notified();
            let is_ready = {
                let mut shelf = self.shelf();
                let state = shelf.same_state(name, usage.id);
                // Sem ele, a pasta sumiu e o canal já se encerrou.
                state.is_none_or(|it| it.has_baseline(subscription.interest()))
            };
            if is_ready {
                return subscription;
            }
            next.await;
        }
    }

    /// O canal, um uso, que impede a liberação antes da primeira checagem, e quem
    /// avisa do fim dela.
    fn open_channel(
        self: &Arc<Self>,
        name: &Name,
        interest: Interest,
        grant: Grant,
    ) -> (Subscription, Use, Arc<Notify>) {
        let mut shelf = self.shelf();
        let state = shelf.state(name);
        interest.uris.iter().for_each(|uri| state.follow(uri));
        let uris = interest.uris.clone();
        let subscription = state.hub.subscribe_with(interest, grant);
        // O arquivo do servidor pode ter sido relido depois de o acesso ser
        // conferido. Se não estiver em cache, a checagem abaixo o lê.
        if let Some(Value::Opened(opened)) = state.peek(&Key::Server) {
            subscription.review(&Requirement::of(opened.loaded.server.as_deref()));
        }
        let guard = ForgetOnClose {
            uris,
            store: Arc::clone(self),
            name: Arc::clone(name),
            id: state.id,
        };
        let usage = Use::begin(self, state, name);
        // Registra o ponto de partida do que o canal acompanha.
        state.check_by(Instant::now());
        let checked = Arc::clone(&state.checked);
        (subscription.on_close(guard), usage, checked)
    }

    async fn monitor(self: Arc<Self>, name: Name, id: u64) {
        let owner = Owner::new(&name, id);
        while self.wait(&name, id).await {
            self.check(&name, id, &owner).await;
        }
        if let Some(watcher) = self.watcher.clone() {
            // Só chamadas ao sistema, sem leitura de disco.
            let _ = tokio::task::spawn_blocking(move || watcher.forget(&owner)).await;
        }
    }

    /// Espera a hora da próxima checagem. `false` se o servidor foi liberado ou
    /// deixou de existir.
    async fn wait(self: &Arc<Self>, name: &Name, id: u64) -> bool {
        loop {
            let (wake, until) = {
                let mut shelf = self.shelf();
                let Some(state) = shelf.same_state(name, id) else {
                    return false;
                };
                let now = Instant::now();
                let idle_at = (state.uses == 0).then(|| state.last_use + self.idle_timeout);
                if idle_at.is_some_and(|at| at <= now) {
                    let garbage = Self::release(&mut shelf, name);
                    self.sweep_later(&mut shelf);
                    drop(shelf);
                    drop(garbage);
                    return false;
                }
                state.waits_for_idle = idle_at.is_none();
                if state.check_at.is_some_and(|at| at <= now) {
                    state.check_at = self.next_check();
                    return true;
                }
                let until = [idle_at, state.check_at].into_iter().flatten().min();
                (Arc::clone(&state.wake), until)
            };
            match until {
                Some(until) => tokio::select! {
                    () = sleep_until(until) => {}
                    () = wake.notified() => {}
                },
                None => wake.notified().await,
            }
        }
    }

    /// Libera a RAM de um servidor ocioso. Só o resumo das listas fica, se
    /// houver canal aberto.
    fn release(shelf: &mut Shelf, name: &Name) -> Garbage {
        let items = shelf.items();
        let garbage = shelf.clear(name);
        if shelf.items() < items {
            shelf.releases += 1;
        }
        if let Some(state) = shelf.servers.get_mut(name) {
            state.monitored = false;
            state.check_at = None;
            if !state.hub.has_subscribers() {
                shelf.servers.remove(name);
            }
        }
        garbage
    }

    async fn check(self: &Arc<Self>, name: &Name, id: u64, owner: &Owner) {
        let Some(plan) = self.plan(name, id) else {
            return;
        };
        let watcher = match self.refresh() {
            RefreshMode::Watch => self.watcher.clone(),
            _ => None,
        };
        if let Some(watcher) = &watcher {
            watcher.start(self);
        }
        let trace = watcher.is_some().then(Trace::default);
        let owner = owner.clone();
        let work = self.on_disk(name, trace.clone(), move |folder| {
            let mut findings = plan.run(&folder?);
            if let (Some(watcher), Some(trace)) = (watcher, trace) {
                let mut dirs = trace.lock().unwrap_or_else(PoisonError::into_inner);
                dirs.append(&mut findings.dirs);
                findings.again = watcher.sync(&owner, &dirs);
            }
            Ok(findings)
        });
        match work.await {
            Ok(Ok(findings)) => self.apply(name, id, findings).await,
            Ok(Err(DiskError::Missing)) => {
                let mut shelf = self.shelf();
                if shelf.same_state(name, id).is_some() {
                    let garbage = self.remove_server(&mut shelf, name);
                    self.sweep_later(&mut shelf);
                    drop(shelf);
                    drop(garbage);
                }
            }
            // O que há em cache continua, e a checagem se repete.
            result => {
                if let Ok(Err(error)) = result {
                    let label = self.label(name);
                    self.site.journal(&label).disk("", None, &error);
                }
                let mut shelf = self.shelf();
                if let Some(state) = shelf.same_state(name, id) {
                    state.check_by(Instant::now() + self.refresh_interval);
                    state.miss();
                    state.checked.notify_waiters();
                }
            }
        }
    }

    pub fn plan(&self, name: &Name, id: u64) -> Option<Plan> {
        let mut shelf = self.shelf();
        let tick = shelf.tick();
        let state = shelf.same_state(name, id)?;
        let wanted = state.hub.wanted();
        let is_wanted = |kind: &ListKind| match kind {
            ListKind::Tools => wanted.tools,
            ListKind::Prompts => wanted.prompts,
            ListKind::Resources => wanted.resources,
        };
        Some(Plan {
            tick,
            // Em `off`, o que está em cache não é checado (005 RF-10).
            cached: match self.refresh() {
                RefreshMode::Off => Vec::new(),
                _ => state.fresh(),
            },
            lists: ListKind::ALL.into_iter().filter(is_wanted).collect(),
            followed: state.followed.keys().cloned().collect(),
        })
    }

    /// Lê o arquivo do servidor, se ele mudou ou saiu do cache, quando há canal
    /// que depende dele: é a leitura que confere os canais (008 RF-21). Com o
    /// arquivo em cache, nada é lido.
    async fn review_channels(self: &Arc<Self>, name: &Name, id: u64) {
        let is_needed = {
            let mut shelf = self.shelf();
            let state = shelf.same_state(name, id);
            state.is_some_and(|state| state.hub.has_conditional())
        };
        if !is_needed {
            return;
        }
        let is_settled = match self.open(name).await {
            Ok(Some(opened)) => opened.loaded.is_settled(),
            // A pasta sumiu, e os canais já se encerraram.
            Ok(None) => true,
            Err(LoadFailed) => false,
        };
        let is_watching = self.refresh() == RefreshMode::Watch;
        let mut shelf = self.shelf();
        let Some(state) = shelf.same_state(name, id) else {
            return;
        };
        // Se não coube no cache, a pasta do destino de um link ou do segredo não é
        // acompanhada, e uma mudança nela não geraria aviso.
        let is_unwatched = is_watching && state.peek(&Key::Server).is_none();
        if !is_settled || is_unwatched {
            // Fora de `poll`, nada mais traria a checagem de volta.
            state.check_by(Instant::now() + self.refresh_interval);
        }
    }

    /// Marca o que será relido e avisa os canais.
    async fn apply(self: &Arc<Self>, name: &Name, id: u64, findings: Findings) {
        if let Some(state) = self.shelf().same_state(name, id) {
            for (key, id) in &findings.stale {
                state.mark_same_stale(key, *id);
            }
            let mut lists = findings.lists.iter();
            let mut followed = findings.followed.iter();
            if !lists.all(|(kind, signature)| state.is_same_list(*kind, *signature))
                || !followed.all(|(uri, stamp)| state.is_same_resource(uri, *stamp))
            {
                state.distrust_since(findings.tick);
            }
        }
        // Antes dos avisos: quem perdeu o acesso não os recebe.
        self.review_channels(name, id).await;
        let rebuild: Vec<_> = {
            let mut shelf = self.shelf();
            let Some(state) = shelf.same_state(name, id) else {
                return;
            };
            for (uri, stamp) in findings.followed {
                state.check_resource(uri, stamp);
            }
            if findings.again {
                state.check_by(Instant::now() + WATCH_DELAY);
            }
            let lists = findings.lists.into_iter();
            let rebuild = lists
                .filter(|(kind, signature)| {
                    state.check_list(*kind, *signature) == ListCheck::Rebuild
                })
                .map(|(kind, _)| kind)
                .collect();
            if findings.failed {
                state.check_by(Instant::now() + self.refresh_interval);
                state.miss();
            }
            state.checked.notify_waiters();
            rebuild
        };
        for kind in rebuild {
            if self.rebuild(name, kind).await.is_err()
                && let Some(state) = self.shelf().same_state(name, id)
            {
                state.retry_list(kind, Instant::now() + self.refresh_interval);
            }
        }
    }

    /// Avisos do sistema operacional para estes servidores.
    #[cfg(target_os = "linux")]
    pub fn touch(&self, owners: impl IntoIterator<Item = Owner>) {
        let at = Instant::now() + WATCH_DELAY;
        let mut shelf = self.shelf();
        for owner in owners {
            if let Some(state) = shelf.same_state(&owner.name, owner.state) {
                state.check_by(at);
            }
        }
    }

    /// Os avisos do sistema falharam: todos passam a ser checados por intervalo.
    #[cfg(target_os = "linux")]
    pub fn poll_all(&self) {
        for state in self.shelf().servers.values_mut() {
            if state.monitored {
                state.check_by(Instant::now());
            }
        }
    }
}

impl Plan {
    /// O que não puder ser conferido fica como está, sem impedir o resto. O
    /// motivo já foi para o log.
    ///
    /// O que gera avisos vem antes: um item em cache só é dado como atual depois
    /// disso, e o aviso de uma mudança nunca sai com a versão antiga no ar. As
    /// listas ficam no meio porque `checker` guarda o que elas viram das pastas.
    pub fn run(self, folder: &Folder) -> Findings {
        let mut checker = Checker::new(folder);
        let mut findings = Findings {
            tick: self.tick,
            ..Findings::default()
        };
        for uri in &self.followed {
            checker.expect_resource(uri);
        }
        for (key, ..) in &self.cached {
            checker.expect(key);
        }
        for uri in self.followed {
            match checker.stamp(&uri) {
                Ok(stamp) => findings.followed.push((uri, stamp)),
                Err(_) => findings.failed = true,
            }
        }
        for kind in self.lists {
            match checker.list(kind) {
                Ok(signature) => findings.lists.push((kind, signature)),
                Err(_) => findings.failed = true,
            }
        }
        checker.renew();
        for (key, id, version) in self.cached {
            if let Version::Whole(Value::Opened(opened)) = &version {
                let secret = opened.loaded.token_file.as_deref();
                findings.dirs.extend(secret.and_then(secret_dir));
            }
            match checker.is_current(&key, &version) {
                Ok(true) => {}
                Ok(false) => findings.stale.push((key, id)),
                Err(_) => findings.failed = true,
            }
        }
        findings
    }
}
