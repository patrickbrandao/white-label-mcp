//! Qual sessão cede lugar no teto (004 RF-18): uma do cliente que tem mais
//! sessões, para que ele não derrube as dos outros.
//!
//! Tudo fica sempre em ordem. A escolha só percorre sessões com chamada em
//! andamento, que são poucas, mesmo com o teto cheio, que é quando cada sessão
//! nova precisa dela.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap},
    net::IpAddr,
};

use super::session::SessionId;

/// Ordem em que uma sessão cede lugar: antes as sem canal aberto e, entre elas,
/// a sem uso há mais tempo.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Place {
    pub has_channel: bool,
    /// Momento do último uso. Não se repete.
    pub turn: u64,
}

impl Place {
    const FIRST: Self = Self {
        has_channel: false,
        turn: 0,
    };
}

/// Sessões por cliente. Quem chama traduz o IP com
/// [`client_of`](crate::access::client_of).
#[derive(Default)]
pub(super) struct Ranking {
    sessions: BTreeMap<(IpAddr, Place), SessionId>,
    /// Sessões de cada cliente. Sem nenhuma, ele não está aqui.
    counts: HashMap<IpAddr, usize>,
    /// Um por cliente, na ordem em que cedem lugar.
    clients: BTreeSet<Rank>,
}

/// Quantas sessões um cliente tem e a primeira delas a ceder lugar, que também
/// decide os empates.
type Rank = (Reverse<usize>, Place, IpAddr);

impl Ranking {
    /// A próxima sessão a ceder lugar.
    ///
    /// O cliente vem antes da chamada: com a ordem contrária, quem mantivesse uma
    /// chamada aberta em cada sessão derrubaria as dos outros. Uma sessão ocupada
    /// só sai se todas as dos clientes empatados com mais sessões estiverem.
    pub fn next(&self, is_busy: impl Fn(SessionId) -> bool) -> Option<SessionId> {
        let (most, first, client) = self.clients.first()?;
        let mut free: Option<(Place, SessionId)> = None;
        for (count, place, client) in &self.clients {
            // As dos clientes seguintes foram usadas ainda depois.
            if count != most || free.is_some_and(|(found, _)| found < *place) {
                break;
            }
            let sessions = self.sessions.range((*client, Place::FIRST)..);
            let mut sessions = sessions.take_while(|((owner, _), _)| owner == client);
            if let Some(((_, place), id)) = sessions.find(|(_, id)| !is_busy(**id))
                && free.is_none_or(|(found, _)| *place < found)
            {
                free = Some((*place, *id));
            }
        }
        let first = || self.sessions.get(&(*client, *first)).copied();
        free.map(|(_, id)| id).or_else(first)
    }

    pub fn insert(&mut self, client: IpAddr, place: Place, id: SessionId) {
        self.change(client, |it| {
            it.sessions.insert((client, place), id);
            *it.counts.entry(client).or_default() += 1;
        });
    }

    pub fn remove(&mut self, client: IpAddr, place: Place) {
        self.change(client, |it| {
            if it.sessions.remove(&(client, place)).is_none() {
                return;
            }
            if let Some(count) = it.counts.get_mut(&client) {
                *count -= 1;
                if *count == 0 {
                    it.counts.remove(&client);
                }
            }
        });
    }

    /// A sessão foi usada, ou o canal dela se abriu ou se fechou.
    pub fn renew(&mut self, client: IpAddr, old: Place, new: Place) {
        self.change(client, |it| {
            if let Some(id) = it.sessions.remove(&(client, old)) {
                it.sessions.insert((client, new), id);
            }
        });
    }

    fn change(&mut self, client: IpAddr, apply: impl FnOnce(&mut Self)) {
        let old = self.rank(client);
        apply(self);
        let new = self.rank(client);
        if old != new {
            if let Some(old) = old {
                self.clients.remove(&old);
            }
            self.clients.extend(new);
        }
    }

    fn rank(&self, client: IpAddr) -> Option<Rank> {
        let count = *self.counts.get(&client)?;
        let mut sessions = self.sessions.range((client, Place::FIRST)..);
        let ((_, place), _) = sessions.next()?;
        Some((Reverse(count), *place, client))
    }

    /// Confere tudo contra as sessões que existem.
    #[cfg(test)]
    pub fn assert_consistent(&self, expected: BTreeMap<(IpAddr, Place), u128>) {
        let found = self.sessions.iter().map(|(key, id)| (*key, id.key()));
        assert_eq!(found.collect::<BTreeMap<_, _>>(), expected);
        let mut clients = BTreeMap::<IpAddr, (usize, Place)>::new();
        for (client, place) in expected.into_keys() {
            clients.entry(client).or_insert((0, place)).0 += 1;
        }
        let ranks = clients.iter();
        let ranks = ranks.map(|(client, (count, place))| (Reverse(*count), *place, *client));
        assert_eq!(self.clients, ranks.collect());
        let counts = clients.iter().map(|(client, (count, _))| (*client, *count));
        assert_eq!(self.counts, counts.collect());
    }
}
