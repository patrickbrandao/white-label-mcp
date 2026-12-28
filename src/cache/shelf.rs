//! O estado do cache, protegido por uma única trava: itens, uso e teto global.
//!
//! Nada aqui espera, lê o disco nem descarta conteúdo grande. O que sai do cache
//! é devolvido como [`Garbage`], para ser descartado sem a trava.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Instant as Moment,
};

use tokio::{
    sync::{Notify, watch},
    time::Instant,
};

use super::value::{Key, ListKind, Name, Value, Version};
use crate::content::{
    changes::{Change, ChangeHub, Interest},
    disk::Stamp,
    model::{Revision, SKILL_FILE},
    resources::FileBody,
    source::LoadFailed,
    uri::ResourceUri,
};

/// Valores retirados. Descarte-os depois de soltar a trava.
pub type Garbage = Vec<Value>;
/// Resultado de uma leitura, entregue a todos os que esperam por ela.
pub type Landing = watch::Receiver<Option<Result<Option<Value>, LoadFailed>>>;

/// Leitura em andamento.
pub struct Flight {
    pub landing: Landing,
    pub began: Moment,
}

pub struct Shelf {
    max_bytes: u64,
    /// De `servers` e de `leaving`.
    bytes: u64,
    items: usize,
    /// O que saiu do cache enquanto era enviado a um cliente, com o tamanho.
    /// Continua no teto até o envio terminar (005 RF-05). Dois valores daqui e
    /// de `servers` nunca têm o mesmo conteúdo.
    leaving: Vec<(Value, u64)>,
    /// Há uma tarefa que descarta o que terminou de ser enviado?
    pub is_swept: bool,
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
    /// Resources assinados.
    pub followed: BTreeMap<ResourceUri, Followed>,
    /// Avisa quem abre um canal de que uma checagem terminou.
    pub checked: Arc<Notify>,
    /// Quando a última mudança foi percebida. Uma leitura que começou antes pode
    /// trazer o que havia antes dela.
    changed: Option<Moment>,
}

/// O que se sabe de um resource assinado.
pub struct Followed {
    /// Última versão vista. `None` até a primeira checagem; a versão, se o
    /// arquivo não existir.
    pub seen: Option<Option<Stamp>>,
    /// Um canal se abriu sem que fosse possível ver a versão: é preciso avisar.
    unsure: bool,
    /// Canais que o assinam.
    channels: u32,
}

struct Entry {
    value: Value,
    cost: u64,
    tick: u64,
    /// Distingue este item de outro guardado depois com a mesma chave.
    id: u64,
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
    /// Não há com o que comparar, e na próxima diferença é preciso avisar: a lista
    /// foi montada depois da checagem, sem outra anterior, ou um canal se abriu
    /// sem que os arquivos pudessem ser conferidos.
    unsure: bool,
}

/// O que fazer com uma lista depois de checar os arquivos.
#[derive(Debug, PartialEq, Eq)]
pub enum ListCheck {
    Same,
    /// Montar a lista de novo: [`State::note`] avisa se ela mudou.
    Rebuild,
}

fn kinds(interest: &Interest) -> impl Iterator<Item = ListKind> {
    let wanted = [
        (interest.tools, ListKind::Tools),
        (interest.prompts, ListKind::Prompts),
        (interest.resources, ListKind::Resources),
    ];
    wanted
        .into_iter()
        .filter_map(|(is, kind)| is.then_some(kind))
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
            checked: Arc::default(),
            changed: None,
        }
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Itens que ainda valem, para conferir no disco.
    pub fn fresh(&self) -> Vec<(Key, u64, Version)> {
        let fresh = self.entries.iter().filter(|(_, entry)| !entry.stale);
        fresh
            .map(|(key, entry)| (key.clone(), entry.id, entry.value.version()))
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
    pub fn mark_same_stale(&mut self, key: &Key, id: u64) {
        if let Some(entry) = self.entries.get_mut(key).filter(|it| it.id == id) {
            entry.stale = true;
        }
    }

    /// Adianta a próxima checagem para `at`.
    pub fn check_by(&mut self, at: Instant) {
        if self.check_at.is_none_or(|current| at < current) {
            self.check_at = Some(at);
            self.wake.notify_one();
        }
    }

    /// Uma mudança foi percebida. O que foi lido desde `tick`, ou ainda está
    /// sendo, pode ser de antes dela, e não é entregue a quem pedir depois.
    pub fn distrust_since(&mut self, tick: u64) {
        self.changed = Some(Moment::now());
        for entry in self.entries.values_mut().filter(|it| it.id > tick) {
            entry.stale = true;
        }
    }

    /// A lista mudou: os itens dela são conferidos antes de serem entregues.
    pub fn distrust_items(&mut self, kind: ListKind) {
        self.changed = Some(Moment::now());
        for (key, entry) in &mut self.entries {
            entry.stale |= match kind {
                ListKind::Tools => false,
                ListKind::Prompts => matches!(key, Key::Prompt(_)),
                ListKind::Resources => matches!(key, Key::File(_)),
            };
        }
    }

    /// A leitura começou antes da última mudança percebida?
    pub fn is_outdated(&self, began: Moment) -> bool {
        self.changed.is_some_and(|changed| began <= changed)
    }

    /// Uma mudança no que `interest` acompanha já seria percebida?
    pub fn has_baseline(&self, interest: &Interest) -> bool {
        let is_known = |kind: &ListKind| {
            let known = &self.known[*kind as usize];
            known.signature.is_some() || known.revision.is_some() || known.unsure
        };
        let is_seen = |uri: &ResourceUri| {
            let followed = self.followed.get(uri);
            followed.is_none_or(|it| it.seen.is_some() || it.unsure)
        };
        kinds(interest).all(|kind| is_known(&kind)) && interest.uris.iter().all(is_seen)
    }

    /// Algo não pôde ser conferido. Os canais não esperam: o que não tem ponto de
    /// partida gera um aviso quando puder ser visto.
    pub fn miss(&mut self) {
        for kind in kinds(&self.hub.wanted()) {
            let known = &mut self.known[kind as usize];
            known.unsure |= known.signature.is_none() && known.revision.is_none();
        }
        for followed in self.followed.values_mut() {
            followed.unsure |= followed.seen.is_none();
        }
    }

    /// Uma lista foi montada. Avisa os canais se o cliente a veria diferente da
    /// anterior, e diz se avisou.
    pub fn note(&mut self, kind: ListKind, revision: Revision) -> bool {
        let known = &mut self.known[kind as usize];
        match known.revision.replace(revision) {
            None => known.unsure |= known.signature.is_some(),
            Some(old) if old != revision => {
                self.publish(kind);
                return true;
            }
            Some(_) => {}
        }
        false
    }

    /// A lista ou o resource está como na última checagem?
    pub fn is_same_list(&self, kind: ListKind, signature: u64) -> bool {
        self.known[kind as usize].signature == Some(signature)
    }

    pub fn is_same_resource(&self, uri: &ResourceUri, stamp: Option<Stamp>) -> bool {
        let followed = self.followed.get(uri);
        followed.is_none_or(|it| it.seen == Some(stamp))
    }

    /// Compara a versão de um resource assinado com a da última checagem.
    pub fn check_resource(&mut self, uri: ResourceUri, stamp: Option<Stamp>) {
        let Some(followed) = self.followed.get_mut(&uri) else {
            return;
        };
        let was_unsure = std::mem::take(&mut followed.unsure);
        let old = followed.seen.replace(stamp);
        if old.map_or(was_unsure, |old| old != stamp) {
            self.hub.publish(&Change::Resource(uri));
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
        if was_unsure || (old.is_some() && !has_revision) {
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

    /// Mais um canal assina `uri`. A versão em cache é o ponto de partida.
    pub fn follow(&mut self, uri: &ResourceUri) {
        if let Some(followed) = self.followed.get_mut(uri) {
            followed.channels += 1;
        } else {
            let key = Key::File(Arc::new(uri.clone()));
            let seen = match self.peek(&key) {
                Some(Value::File(file)) => Some(Some(file.stamp)),
                _ => None,
            };
            let followed = Followed {
                seen,
                unsure: false,
                channels: 1,
            };
            self.followed.insert(uri.clone(), followed);
        }
    }

    /// Um canal que assinava `uri` se fechou.
    pub fn unfollow(&mut self, uri: &ResourceUri) {
        if let Some(followed) = self.followed.get_mut(uri) {
            followed.channels -= 1;
            if followed.channels == 0 {
                self.followed.remove(uri);
            }
        }
    }

    /// Texto do `SKILL.md` de uma skill nesta versão, mesmo desatualizado.
    pub fn skill_text(&self, skill: &str, stamp: Stamp) -> Option<Arc<str>> {
        let uri = ResourceUri::skill(skill, SKILL_FILE)?;
        match self.peek(&Key::File(Arc::new(uri)))? {
            Value::File(file) if file.stamp == stamp => match &file.body {
                FileBody::Text(text) => Some(Arc::clone(text)),
                _ => None,
            },
            _ => None,
        }
    }

    /// O arquivo está em cache, mesmo desatualizado? O que é grande demais não
    /// conta: o conteúdo dele só existe no disco.
    pub fn has_resource(&self, uri: &Arc<ResourceUri>) -> bool {
        let value = self.peek(&Key::File(Arc::clone(uri)));
        matches!(value, Some(Value::File(it)) if !matches!(it.body, FileBody::Large(_)))
    }

    /// Com o `SKILL.md` do disco quebrado, a skill só fica no ar enquanto o texto
    /// anterior estiver em cache (007 RF-15). `key` entrou ou saiu: se o texto de
    /// alguma se perdeu, as listas são refeitas sem ela.
    fn check_held(&mut self, key: &Key) {
        self.check_held_prompts(key);
        self.check_held_resources(key);
        let Some(Value::Skills(skills)) = self.peek(&Key::Skills) else {
            return;
        };
        let is_lost = |(name, stamp)| self.skill_text(name, stamp).is_none();
        let has_lost = match key {
            Key::Skills => skills.held().any(is_lost),
            Key::File(uri) => match &**uri {
                ResourceUri::Skill { name, path } if **path == *SKILL_FILE => {
                    let held = skills.held_stamp(name);
                    held.is_some_and(|stamp| is_lost((name, stamp)))
                }
                _ => false,
            },
            _ => false,
        };
        if !has_lost {
            return;
        }
        self.mark_stale(&Key::Skills);
        self.relist(&[ListKind::Tools, ListKind::Resources]);
    }

    /// O mesmo para um prompt de arquivo quebrado, que está na lista só enquanto
    /// puder ser entregue (005 RF-15).
    fn check_held_prompts(&mut self, key: &Key) {
        let Some(Value::Prompts(prompts)) = self.peek(&Key::Prompts) else {
            return;
        };
        let is_lost = |name: &str| self.peek(&Key::Prompt(name.into())).is_none();
        let has_lost = match key {
            Key::Prompts => prompts.held().any(is_lost),
            Key::Prompt(name) => is_lost(name) && prompts.held().any(|it| *it == **name),
            _ => false,
        };
        if has_lost {
            self.mark_stale(&Key::Prompts);
            self.relist(&[ListKind::Prompts]);
        }
    }

    /// O mesmo para um arquivo de `resources/`.
    fn check_held_resources(&mut self, key: &Key) {
        let Some(Value::Resources(resources)) = self.peek(&Key::Resources) else {
            return;
        };
        let held = resources.held();
        let has_lost = match key {
            Key::Resources => held.iter().any(|it| !self.has_resource(it)),
            Key::File(uri) => held.contains(uri) && !self.has_resource(uri),
            _ => false,
        };
        if has_lost {
            self.mark_stale(&Key::Resources);
            self.relist(&[ListKind::Resources]);
        }
    }

    /// Monta as listas de novo, se houver canal: nada mudou no disco, e a checagem
    /// não perceberia.
    fn relist(&mut self, kinds: &[ListKind]) {
        if !self.hub.has_subscribers() {
            return;
        }
        for kind in kinds {
            let known = &mut self.known[*kind as usize];
            if known.revision.is_some() {
                known.signature = None;
            }
        }
        self.check_by(Instant::now());
    }

    /// O digest de um arquivo de skill e o conteúdo em cache precisam ser da
    /// mesma versão (007 RF-14). Chegou `key`: o outro lado é relido se diferir.
    fn reconcile(&mut self, key: &Key) {
        self.check_held(key);
        match (key, self.peek(key)) {
            (Key::File(uri), Some(Value::File(file))) => {
                let ResourceUri::Skill { name, path } = &**uri else {
                    return;
                };
                let skill = Key::Skill(name.as_ref().into());
                if let Some(Value::Digests(digests)) = self.peek(&skill)
                    && digests.retry_at.is_none()
                    && digests.stamp(path) != Some(file.stamp)
                {
                    self.mark_stale(&skill);
                }
            }
            (Key::Skill(name), Some(Value::Digests(digests))) if digests.retry_at.is_none() => {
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
            leaving: Vec::new(),
            is_swept: false,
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

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    pub fn items(&self) -> usize {
        self.items
    }

    /// Um item guardado depois disto tem um identificador maior.
    pub fn tick(&self) -> u64 {
        self.tick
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

    /// Guarda um item lido, abrindo espaço antes. `false` se ele não couber: por
    /// ser maior que o teto ou porque o resto está sendo enviado a clientes.
    #[must_use]
    pub fn insert(&mut self, name: &Name, key: Key, value: Value) -> (Garbage, bool) {
        let cost = value.cost(&key);
        let mut garbage = Garbage::new();
        // O conteúdo pode ser o da versão anterior, que está no cache ou, se saiu
        // dele durante a leitura, em `leaving`. Passa a contar só no item novo.
        let mut same = self.take_leaving(&value);
        if let Some((old, cost)) = self.take(name, &key) {
            if old.shares_content(&value) {
                same = Some((old, cost));
            } else {
                garbage.extend(self.retire(old, cost));
            }
        }
        if !self.make_room(cost, &mut garbage) {
            // Quem tem o conteúdo continua com ele.
            garbage.extend(same.and_then(|(old, cost)| self.retire(old, cost)));
            garbage.push(value);
            return (garbage, false);
        }
        garbage.extend(same.map(|(old, _)| old));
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
            id: tick,
            stale: false,
        };
        state.entries.insert(key.clone(), entry);
        state.reconcile(&key);
        debug_assert!(self.bytes <= self.max_bytes);
        (garbage, true)
    }

    /// Tira do cache os itens usados há mais tempo, até caberem mais `cost`
    /// bytes. Se não for possível, não tira nenhum. O que está sendo enviado não
    /// devolveria a RAM e fica.
    fn make_room(&mut self, cost: u64, garbage: &mut Garbage) -> bool {
        if cost > self.max_bytes {
            return false;
        }
        if self.bytes + cost > self.max_bytes {
            garbage.extend(self.sweep());
        }
        let mut excess = (self.bytes + cost).saturating_sub(self.max_bytes);
        let (mut unused, mut used) = (Vec::new(), Vec::new());
        for (tick, (name, key)) in &self.order {
            if excess == 0 {
                break;
            }
            let entry = self.servers.get(name).and_then(|it| it.entries.get(key));
            let Some(entry) = entry else { continue };
            if entry.value.is_in_use() {
                used.push(*tick);
            } else {
                excess = excess.saturating_sub(entry.cost);
                unused.push((Arc::clone(name), key.clone()));
            }
        }
        if excess > 0 {
            return false;
        }
        // Em uso agora: deixam de ser os mais antigos, e a próxima busca não
        // passa por eles.
        for tick in used {
            if let Some((name, key)) = self.order.get(&tick).cloned() {
                let _ = self.get(&name, &key);
            }
        }
        self.evictions += unused.len() as u64;
        for (name, key) in unused {
            garbage.extend(self.remove(&name, &key));
        }
        true
    }

    #[must_use]
    pub fn remove(&mut self, name: &str, key: &Key) -> Option<Value> {
        let (value, cost) = self.take(name, key)?;
        if let Some(state) = self.servers.get_mut(name) {
            state.check_held(key);
        }
        self.retire(value, cost)
    }

    fn take(&mut self, name: &str, key: &Key) -> Option<(Value, u64)> {
        let state = self.servers.get_mut(name)?;
        let entry = state.entries.remove(key)?;
        state.bytes -= entry.cost;
        self.forget(&entry);
        Some((entry.value, entry.cost))
    }

    fn forget(&mut self, entry: &Entry) {
        self.bytes -= entry.cost;
        self.items -= 1;
        self.order.remove(&entry.tick);
    }

    /// Destino do que saiu do cache: o descarte ou, se estiver sendo enviado,
    /// `leaving`.
    fn retire(&mut self, value: Value, cost: u64) -> Option<Value> {
        if !value.is_in_use() {
            return Some(value);
        }
        self.bytes += cost;
        self.leaving.push((value, cost));
        None
    }

    /// Retira de `leaving` o valor com o mesmo conteúdo de `value`.
    fn take_leaving(&mut self, value: &Value) -> Option<(Value, u64)> {
        let mut leaving = self.leaving.iter();
        let index = leaving.position(|(it, _)| it.shares_content(value))?;
        let (value, cost) = self.leaving.swap_remove(index);
        self.bytes -= cost;
        Some((value, cost))
    }

    /// Retira o que terminou de ser enviado.
    #[must_use]
    pub fn sweep(&mut self) -> Garbage {
        let done = self.leaving.extract_if(.., |(value, _)| !value.is_in_use());
        let mut garbage = Garbage::new();
        for (value, cost) in done {
            self.bytes -= cost;
            garbage.push(value);
        }
        garbage
    }

    pub fn has_leaving(&self) -> bool {
        !self.leaving.is_empty()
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
        let entries = entries.into_values();
        entries
            .filter_map(|entry| self.retire(entry.value, entry.cost))
            .collect()
    }

    /// Confere a contabilidade.
    #[cfg(test)]
    pub fn assert_consistent(&self) {
        let entries = || self.servers.values().flat_map(|it| &it.entries);
        let cost: u64 = entries().map(|(key, it)| it.value.cost(key)).sum();
        let leaving: u64 = self.leaving.iter().map(|(_, cost)| cost).sum();
        assert_eq!(self.bytes, cost + leaving);
        assert_eq!(self.servers.values().map(|it| it.bytes).sum::<u64>(), cost);
        assert_eq!(self.items, entries().count());
        assert_eq!(self.order.len(), self.items);
        for (tick, (name, key)) in &self.order {
            assert_eq!(self.servers[name].entries[key].tick, *tick);
        }
        assert!(self.bytes <= self.max_bytes);
    }
}
