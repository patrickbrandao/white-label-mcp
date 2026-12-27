//! O estado do cache, protegido por uma única trava: itens, uso e teto global.
//!
//! Nada aqui espera, lê o disco nem descarta conteúdo grande. O que sai do cache
//! é devolvido como [`Garbage`], para ser descartado sem a trava.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use tokio::{
    sync::{Notify, watch},
    time::Instant,
};

use super::value::{Key, ListKind, Name, Value};
use crate::content::{
    changes::{Change, ChangeHub},
    disk::Stamp,
    model::Revision,
    source::LoadFailed,
    uri::ResourceUri,
};

/// Valores retirados. Descarte-os depois de soltar a trava.
pub type Garbage = Vec<Value>;
/// Resultado de uma leitura, entregue a todos os que esperam por ela.
pub type Flight = watch::Receiver<Option<Result<Option<Value>, LoadFailed>>>;

pub struct Shelf {
    max_bytes: u64,
    bytes: u64,
    items: usize,
    pub servers: HashMap<Name, State>,
    /// Do item usado há mais tempo ao mais recente.
    order: BTreeMap<u64, (Name, Key)>,
    tick: u64,
    next_id: u64,
    /// Leituras em andamento. Sobrevivem à liberação do servidor.
    pub flights: HashMap<(Name, Key), Flight>,
    pub releases: u64,
    evictions: u64,
    /// Nome do servidor único no log, que sobrevive à liberação.
    pub label: Option<Arc<str>>,
}

/// Um servidor MCP em uso, em cache ou com canal de avisos aberto.
pub struct State {
    /// Distingue este estado de outro criado depois para a mesma pasta.
    pub id: u64,
    pub hub: ChangeHub,
    entries: BTreeMap<Key, Entry>,
    bytes: u64,
    /// Requisições, tools e leituras em partes em andamento.
    pub uses: usize,
    pub last_use: Instant,
    /// Há uma tarefa que o checa e libera?
    pub monitored: bool,
    /// O monitor quer saber quando o último uso terminar.
    pub waits_for_idle: bool,
    pub check_at: Option<Instant>,
    /// Acorda o monitor.
    pub wake: Arc<Notify>,
    /// Resumo das listas, por [`ListKind`]. Sobrevive à liberação enquanto
    /// houver canal aberto (005 RF-14).
    known: [Known; 3],
    /// Resources assinados e a última versão vista. O valor é `None` até a
    /// primeira checagem; a versão, se o arquivo não existir.
    pub followed: BTreeMap<ResourceUri, Option<Option<Stamp>>>,
}

struct Entry {
    value: Value,
    cost: u64,
    tick: u64,
    /// O arquivo mudou: vale só até a próxima leitura, ou se ela falhar.
    stale: bool,
}

/// O que se sabe de uma lista publicada.
#[derive(Clone, Copy, Default)]
struct Known {
    /// Resumo dos arquivos na última checagem.
    signature: Option<u64>,
    /// Última lista montada.
    revision: Option<Revision>,
    /// A lista foi montada depois da checagem, sem outra anterior para comparar:
    /// se os arquivos tiverem mudado entre as duas, é preciso avisar.
    unsure: bool,
}

/// O que fazer com uma lista depois de checar os arquivos.
#[derive(Debug, PartialEq, Eq)]
pub enum ListCheck {
    Same,
    /// Montar a lista de novo: [`State::note`] avisa se ela mudou.
    Rebuild,
}

impl State {
    fn new(id: u64) -> Self {
        Self {
            id,
            hub: ChangeHub::new(),
            entries: BTreeMap::new(),
            bytes: 0,
            uses: 0,
            last_use: Instant::now(),
            monitored: false,
            waits_for_idle: false,
            check_at: None,
            wake: Arc::default(),
            known: Default::default(),
            followed: BTreeMap::new(),
        }
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Itens que ainda valem.
    pub fn fresh(&self) -> Vec<(Key, Value)> {
        let fresh = self.entries.iter().filter(|(_, entry)| !entry.stale);
        fresh
            .map(|(key, entry)| (key.clone(), entry.value.clone()))
            .collect()
    }

    pub fn peek(&self, key: &Key) -> Option<&Value> {
        self.entries.get(key).map(|entry| &entry.value)
    }

    /// O item precisa ser relido.
    pub fn mark_stale(&mut self, key: &Key) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.stale = true;
        }
    }

    /// Marca o item, se ele ainda for o que foi conferido.
    pub fn mark_value_stale(&mut self, key: &Key, value: &Value) {
        if self.peek(key).is_some_and(|it| it.is_same(value)) {
            self.mark_stale(key);
        }
    }

    /// Adianta a próxima checagem para `at`.
    pub fn check_by(&mut self, at: Instant) {
        if self.check_at.is_none_or(|current| at < current) {
            self.check_at = Some(at);
            self.wake.notify_one();
        }
    }

    /// Uma lista foi montada. Avisa os canais se o cliente a veria diferente da
    /// anterior.
    pub fn note(&mut self, kind: ListKind, revision: Revision) {
        let known = &mut self.known[kind as usize];
        match known.revision.replace(revision) {
            None => known.unsure = known.signature.is_some(),
            Some(old) if old != revision => self.publish(kind),
            Some(_) => {}
        }
    }

    /// Compara o resumo dos arquivos de uma lista com o da última checagem.
    pub fn check_list(&mut self, kind: ListKind, signature: u64) -> ListCheck {
        let known = &mut self.known[kind as usize];
        let old = known.signature.replace(signature);
        let was_unsure = std::mem::take(&mut known.unsure);
        let has_revision = known.revision.is_some();
        if old == Some(signature) {
            return ListCheck::Same;
        }
        if old.is_some() && (was_unsure || !has_revision) {
            // Não há com o que comparar a lista nova: na dúvida, avisa.
            self.publish(kind);
        }
        if has_revision {
            ListCheck::Rebuild
        } else {
            ListCheck::Same
        }
    }

    /// A lista não pôde ser montada: compara de novo em `at`.
    pub fn retry_list(&mut self, kind: ListKind, at: Instant) {
        self.known[kind as usize].signature = None;
        self.check_by(at);
    }

    fn publish(&self, kind: ListKind) {
        self.hub.publish(&match kind {
            ListKind::Tools => Change::Tools,
            ListKind::Prompts => Change::Prompts,
            ListKind::Resources => Change::Resources,
        });
    }

    /// Versão em cache de um arquivo assinado, como ponto de partida.
    pub fn follow(&mut self, uri: &ResourceUri) {
        if !self.followed.contains_key(uri) {
            let key = Key::File(Arc::new(uri.clone()));
            let seen = match self.peek(&key) {
                Some(Value::File(file)) => Some(Some(file.stamp)),
                _ => None,
            };
            self.followed.insert(uri.clone(), seen);
        }
    }

    /// O digest de um arquivo de skill e o conteúdo em cache precisam ser da
    /// mesma versão (007 RF-14). Chegou `key`: o outro lado é relido se diferir.
    fn reconcile(&mut self, key: &Key) {
        match (key, self.peek(key)) {
            (Key::File(uri), Some(Value::File(file))) => {
                let ResourceUri::Skill { name, path } = &**uri else {
                    return;
                };
                let skill = Key::Skill(name.as_ref().into());
                if let Some(Value::Digests(digests)) = self.peek(&skill)
                    && digests.stamp(path) != Some(file.stamp)
                {
                    self.mark_stale(&skill);
                }
            }
            (Key::Skill(name), Some(Value::Digests(digests))) => {
                let digests = Arc::clone(digests);
                for (key, entry) in &mut self.entries {
                    if let (Key::File(uri), Value::File(file)) = (key, &entry.value)
                        && let ResourceUri::Skill { name: skill, path } = &**uri
                        && **skill == **name
                        && digests.stamp(path) != Some(file.stamp)
                    {
                        entry.stale = true;
                    }
                }
            }
            _ => {}
        }
    }
}

impl Shelf {
    pub fn new(max_bytes: u64) -> Self {
        Self {
            max_bytes,
            bytes: 0,
            items: 0,
            servers: HashMap::new(),
            order: BTreeMap::new(),
            tick: 0,
            next_id: 0,
            flights: HashMap::new(),
            releases: 0,
            evictions: 0,
            label: None,
        }
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn items(&self) -> usize {
        self.items
    }

    pub fn evictions(&self) -> u64 {
        self.evictions
    }

    /// Estado de um servidor MCP, criado se faltar.
    pub fn state(&mut self, name: &Name) -> &mut State {
        let next_id = &mut self.next_id;
        self.servers.entry(Arc::clone(name)).or_insert_with(|| {
            *next_id += 1;
            State::new(*next_id)
        })
    }

    /// Estado, se ainda for o de identificador `id`.
    pub fn same_state(&mut self, name: &str, id: u64) -> Option<&mut State> {
        self.servers.get_mut(name).filter(|state| state.id == id)
    }

    /// Valor em cache e se ele está desatualizado. Conta como uso do item.
    pub fn get(&mut self, name: &Name, key: &Key) -> Option<(&Value, bool)> {
        let entry = self.servers.get_mut(name)?.entries.get_mut(key)?;
        if entry.tick != self.tick {
            let place = self.order.remove(&entry.tick);
            self.tick += 1;
            entry.tick = self.tick;
            // A ordem e os itens mudam sempre juntos.
            self.order.extend(place.map(|place| (self.tick, place)));
        }
        Some((&entry.value, entry.stale))
    }

    /// Guarda um item lido, abrindo espaço antes. Um item maior que o teto não
    /// fica em cache.
    #[must_use]
    pub fn insert(&mut self, name: &Name, key: Key, value: Value) -> Garbage {
        let mut garbage = Garbage::from_iter(self.remove(name, &key));
        let cost = value.cost(&key);
        if cost > self.max_bytes {
            garbage.push(value);
            return garbage;
        }
        while self.bytes + cost > self.max_bytes {
            let Some((_, (name, key))) = self.order.pop_first() else {
                break;
            };
            garbage.extend(self.remove(&name, &key));
            self.evictions += 1;
        }
        self.tick += 1;
        let tick = self.tick;
        self.order.insert(tick, (Arc::clone(name), key.clone()));
        self.bytes += cost;
        self.items += 1;
        let state = self.state(name);
        state.bytes += cost;
        let entry = Entry {
            value,
            cost,
            tick,
            stale: false,
        };
        state.entries.insert(key.clone(), entry);
        state.reconcile(&key);
        garbage
    }

    #[must_use]
    pub fn remove(&mut self, name: &str, key: &Key) -> Option<Value> {
        let state = self.servers.get_mut(name)?;
        let entry = state.entries.remove(key)?;
        state.bytes -= entry.cost;
        self.forget(&entry);
        Some(entry.value)
    }

    fn forget(&mut self, entry: &Entry) {
        self.bytes -= entry.cost;
        self.items -= 1;
        self.order.remove(&entry.tick);
    }

    /// Tira do cache tudo o que é de um servidor MCP.
    #[must_use]
    pub fn clear(&mut self, name: &str) -> Garbage {
        let Some(state) = self.servers.get_mut(name) else {
            return Garbage::new();
        };
        state.bytes = 0;
        let entries = std::mem::take(&mut state.entries);
        entries.values().for_each(|entry| self.forget(entry));
        entries.into_values().map(|entry| entry.value).collect()
    }

    /// Confere a contabilidade.
    #[cfg(test)]
    pub fn assert_consistent(&self) {
        let entries = || self.servers.values().flat_map(|it| &it.entries);
        let cost: u64 = entries().map(|(key, it)| it.value.cost(key)).sum();
        assert_eq!(self.bytes, cost);
        assert_eq!(self.servers.values().map(|it| it.bytes).sum::<u64>(), cost);
        assert_eq!(self.items, entries().count());
        assert_eq!(self.order.len(), self.items);
        for (tick, (name, key)) in &self.order {
            assert_eq!(self.servers[name].entries[key].tick, *tick);
        }
        assert!(self.bytes <= self.max_bytes);
    }
}
