//! Sessões das versões com `initialize` no Streamable HTTP (004 RF-14 a RF-18).

use std::{
    collections::{BTreeMap, HashMap},
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use tokio::{sync::Notify, time::Instant};

use super::ranking::{Place, Ranking};
use crate::{
    access::client_of,
    observability::log::{self, Throttle},
    protocol::{Calls, Version},
};

/// Intervalo entre avisos de teto atingido.
const WARNING_INTERVAL: Duration = Duration::from_secs(60);

/// Identificador de uma sessão ou de uma conexão HTTP+SSE: 128 bits aleatórios.
/// Vale como credencial, por isso não implementa `Debug` e nunca vai para o log.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct SessionId(u128);

impl SessionId {
    /// Falha só se o sistema não tiver uma fonte aleatória.
    pub fn random() -> Option<Self> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).ok()?;
        Some(Self(u128::from_ne_bytes(bytes)))
    }

    pub fn parse(text: &[u8]) -> Option<Self> {
        let is_digit = |byte: &u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
        if text.len() != 32 || !text.iter().all(is_digit) {
            return None;
        }
        let text = str::from_utf8(text).ok()?;
        u128::from_str_radix(text, 16).ok().map(Self)
    }

    pub fn to_text(self) -> String {
        format!("{:032x}", self.0)
    }

    /// Chave das chamadas da sessão em [`Calls`].
    pub fn key(self) -> u128 {
        self.0
    }
}

/// Sessões abertas de todos os servidores MCP.
///
/// Não há varredura: como o prazo é o mesmo para todas, a ordem de uso é também
/// a de vencimento, e cada operação retira do começo da fila as vencidas.
pub(super) struct Sessions {
    table: Mutex<Table>,
    calls: Calls,
    timeout: Duration,
    max: usize,
}

struct Table {
    sessions: HashMap<SessionId, Session>,
    /// Ordem do último uso das sessões sem canal aberto. As que têm não vencem.
    idle: BTreeMap<u64, SessionId>,
    /// Quem cede lugar no teto.
    ranking: Ranking,
    next_turn: u64,
    warnings: Throttle,
}

/// O que se guarda de cada sessão (004 RF-17).
struct Session {
    /// Nome que veio na URL; `None` no modo único.
    server: Option<Box<str>>,
    version: Version,
    created_by: IpAddr,
    used: Instant,
    /// Posição em `idle` e em `ranking`.
    turn: u64,
    /// Fecha o canal de avisos, se houver um.
    channel: Option<Arc<Notify>>,
}

impl Session {
    fn client(&self) -> IpAddr {
        client_of(self.created_by)
    }

    fn place(&self) -> Place {
        Place {
            has_channel: self.channel.is_some(),
            turn: self.turn,
        }
    }
}

impl Sessions {
    pub fn new(timeout: Duration, max: usize, calls: Calls) -> Self {
        Self {
            table: Mutex::new(Table {
                sessions: HashMap::new(),
                idle: BTreeMap::new(),
                ranking: Ranking::default(),
                next_turn: 0,
                warnings: Throttle::new(WARNING_INTERVAL),
            }),
            calls,
            timeout,
            max,
        }
    }

    /// Cria uma sessão e, se for preciso, encerra uma do cliente que tem mais
    /// (004 RF-18). `created_by` é o IP do cliente, já resolvido. `None` se o
    /// sistema não tiver uma fonte aleatória.
    pub fn create(
        &self,
        server: Option<&str>,
        version: Version,
        created_by: IpAddr,
    ) -> Option<SessionId> {
        let id = SessionId::random()?;
        let mut table = self.current();
        while table.sessions.len() >= self.max {
            let is_busy = |id: SessionId| self.calls.is_active(id.key());
            let Some(next) = table.ranking.next(is_busy) else {
                break;
            };
            table.remove(next, "limit");
            if let Some(skipped) = table.warnings.pass(std::time::Instant::now()) {
                log::warn("session_limit_reached")
                    .field("limit", self.max)
                    .field("skipped", skipped)
                    .emit();
            }
        }
        let turn = table.take_turn();
        let session = Session {
            server: server.map(Into::into),
            version,
            created_by,
            used: Instant::now(),
            turn,
            channel: None,
        };
        table.idle.insert(turn, id);
        table.ranking.insert(session.client(), session.place(), id);
        table.sessions.insert(id, session);
        Some(id)
    }

    /// Registra um uso e devolve a versão negociada. `None` se a sessão não
    /// existe, venceu ou é de outro servidor MCP.
    pub fn enter(&self, id: SessionId, server: Option<&str>) -> Option<Version> {
        let mut table = self.current();
        let version = table.find(id, server)?.version;
        table.touch(id);
        Some(version)
    }

    /// A sessão ainda existe? Conferido depois de registrar uma chamada, garante
    /// que [`Self::end`] a alcança.
    pub fn contains(&self, id: SessionId) -> bool {
        self.current().sessions.contains_key(&id)
    }

    /// Registra o fim de uma chamada demorada, se a sessão ainda existir.
    pub fn touch(&self, id: SessionId) {
        self.current().touch(id);
    }

    /// Encerra a sessão, o canal e as chamadas dela. `false` nos casos em que
    /// [`Self::enter`] devolve `None`.
    pub fn end(&self, id: SessionId, server: Option<&str>) -> bool {
        let mut table = self.current();
        if table.find(id, server).is_none() {
            return false;
        }
        table.remove(id, "deleted");
        drop(table);
        // Nesta ordem: quem registra uma chamada confere depois a sessão.
        self.calls.cancel_all(id.key());
        true
    }

    /// Abre o canal de avisos da sessão e fecha o anterior: cada aviso deve ir
    /// por um só canal, e o cliente que volta depois de uma queda não pode
    /// esperar que ela seja percebida. `None` como em [`Self::enter`].
    pub fn connect(self: &Arc<Self>, id: SessionId, server: Option<&str>) -> Option<Channel> {
        let mut table = self.current();
        table.find(id, server)?;
        let closed = Arc::new(Notify::new());
        table.set_channel(id, Some(Arc::clone(&closed)));
        Some(Channel {
            sessions: Arc::clone(self),
            id,
            closed,
        })
    }

    /// A tabela, já sem as sessões vencidas.
    fn current(&self) -> MutexGuard<'_, Table> {
        // As seções protegidas não deixam estado pela metade em um panic.
        let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        while let Some(id) = table.idle.values().next().copied() {
            let used = table.sessions.get(&id).map(|session| session.used);
            if used.is_some_and(|used| now.duration_since(used) < self.timeout) {
                break;
            }
            if self.calls.is_active(id.key()) {
                // Uma tool pode levar mais que o prazo da sessão.
                table.touch(id);
            } else {
                table.remove(id, "expired");
            }
        }
        table
    }

    /// Sessões abertas, já sem as vencidas.
    pub fn len(&self) -> usize {
        self.current().sessions.len()
    }
}

impl Table {
    fn find(&self, id: SessionId, server: Option<&str>) -> Option<&Session> {
        let session = self.sessions.get(&id)?;
        (session.server.as_deref() == server).then_some(session)
    }

    fn take_turn(&mut self) -> u64 {
        self.next_turn += 1;
        self.next_turn
    }

    /// Põe a sessão no fim da fila de uso.
    fn touch(&mut self, id: SessionId) {
        self.renew(id, |_| {});
    }

    /// Troca o canal e conta como uso.
    fn set_channel(&mut self, id: SessionId, channel: Option<Arc<Notify>>) {
        self.renew(id, |session| {
            if let Some(previous) = std::mem::replace(&mut session.channel, channel) {
                previous.notify_one();
            }
        });
    }

    fn renew(&mut self, id: SessionId, change: impl FnOnce(&mut Session)) {
        let turn = self.take_turn();
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        let old = session.place();
        change(session);
        session.turn = turn;
        session.used = Instant::now();
        self.idle.remove(&old.turn);
        if session.channel.is_none() {
            self.idle.insert(turn, id);
        }
        self.ranking.renew(session.client(), old, session.place());
    }

    fn remove(&mut self, id: SessionId, reason: &'static str) {
        let Some(session) = self.sessions.remove(&id) else {
            return;
        };
        self.idle.remove(&session.turn);
        self.ranking.remove(session.client(), session.place());
        if let Some(channel) = session.channel {
            channel.notify_one();
        }
        let event = log::debug("session_ended");
        let event = match &session.server {
            Some(server) => event.server(server),
            None => event,
        };
        event
            .field("reason", reason)
            .field("client_ip", session.created_by)
            .emit();
    }
}

#[cfg(test)]
impl Table {
    fn assert_consistent(&self) {
        let sessions = || self.sessions.iter();
        let idle = sessions().filter(|(_, session)| session.channel.is_none());
        let idle: BTreeMap<_, _> = idle.map(|(id, it)| (it.turn, id.key())).collect();
        let found = self.idle.iter().map(|(turn, id)| (*turn, id.key()));
        assert_eq!(found.collect::<BTreeMap<_, _>>(), idle);
        let all = sessions().map(|(id, it)| ((it.client(), it.place()), id.key()));
        self.ranking.assert_consistent(all.collect());
    }
}

/// Canal de avisos aberto. Sair de escopo o retira da sessão, que volta a ter
/// prazo.
pub(super) struct Channel {
    sessions: Arc<Sessions>,
    id: SessionId,
    closed: Arc<Notify>,
}

impl Channel {
    /// Termina quando a sessão acaba ou abre outro canal.
    pub async fn closed(self) {
        self.closed.notified().await;
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        let mut table = self.sessions.current();
        let session = table.sessions.get(&self.id);
        let current = session.and_then(|session| session.channel.as_ref());
        // Outro canal pode já ter tomado o lugar deste.
        if current.is_some_and(|channel| Arc::ptr_eq(channel, &self.closed)) {
            table.set_channel(self.id, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use tokio::time::{advance, timeout};

    use super::*;
    use crate::protocol::{Incoming, RequestId};

    const TIMEOUT: Duration = Duration::from_secs(60);
    const VERSION: Version = Version::V2025_11_25;

    fn sessions(max: usize) -> Arc<Sessions> {
        Arc::new(Sessions::new(TIMEOUT, max, Calls::default()))
    }

    impl Sessions {
        fn open(&self, server: Option<&str>) -> SessionId {
            let ip = Ipv4Addr::LOCALHOST.into();
            self.create(server, VERSION, ip).unwrap()
        }

        fn open_from(&self, ip: &str) -> SessionId {
            self.create(None, VERSION, ip.parse().unwrap()).unwrap()
        }

        fn alive(&self, ids: &[SessionId]) -> usize {
            ids.iter().filter(|id| self.contains(**id)).count()
        }
    }

    async fn is_closed(channel: &Channel) -> bool {
        timeout(Duration::from_millis(1), channel.closed.notified())
            .await
            .is_ok()
    }

    #[test]
    fn identifiers_are_random_and_strict() {
        let id = SessionId::random().unwrap();
        let text = id.to_text();
        assert_eq!(text.len(), 32);
        assert!(SessionId::parse(text.as_bytes()) == Some(id));
        assert!(SessionId::random() != Some(id));
        assert!(SessionId::parse(SessionId(1).to_text().as_bytes()) == Some(SessionId(1)));
        for text in ["", "0", &"+".repeat(32), &"A".repeat(32), &"0".repeat(33)] {
            assert!(SessionId::parse(text.as_bytes()).is_none(), "{text}");
        }
    }

    #[test]
    fn a_session_belongs_to_one_server() {
        let sessions = sessions(10);
        let id = sessions.open(Some("a"));
        assert!(sessions.enter(id, Some("a")) == Some(VERSION));
        for other in [Some("b"), None] {
            assert!(sessions.enter(id, other).is_none());
            assert!(sessions.connect(id, other).is_none());
            assert!(!sessions.end(id, other));
        }
        assert!(sessions.end(id, Some("a")));
        assert!(!sessions.end(id, Some("a")));
        assert!(sessions.enter(id, Some("a")).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn use_renews_the_deadline() {
        let sessions = sessions(10);
        let (used, forgotten) = (sessions.open(None), sessions.open(None));
        for _ in 0..3 {
            advance(TIMEOUT / 2).await;
            sessions.enter(used, None);
        }
        assert!(sessions.contains(used));
        assert!(!sessions.contains(forgotten));
        advance(TIMEOUT).await;
        assert_eq!(sessions.len(), 0);
        assert!(sessions.current().idle.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn open_channel_keeps_the_session() {
        let sessions = sessions(10);
        let id = sessions.open(None);
        let channel = sessions.connect(id, None).unwrap();
        advance(10 * TIMEOUT).await;
        assert!(sessions.contains(id));
        // O prazo recomeça quando ele se fecha.
        drop(channel);
        advance(TIMEOUT / 2).await;
        assert!(sessions.contains(id));
        advance(TIMEOUT / 2).await;
        assert!(!sessions.contains(id));
    }

    #[tokio::test(start_paused = true)]
    async fn call_in_progress_keeps_the_session() {
        let sessions = sessions(10);
        let id = sessions.open(None);
        let body = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let accepted = Incoming::parse(body).unwrap().with_version(VERSION);
        let Ok(crate::protocol::Accepted::Request(request)) = accepted else {
            panic!("ping must be accepted");
        };
        let call = sessions.calls.start(id.key(), request.id().clone());
        advance(3 * TIMEOUT).await;
        assert!(sessions.contains(id));
        drop(call);
        advance(TIMEOUT).await;
        assert!(!sessions.contains(id));
    }

    #[tokio::test]
    async fn the_limit_ends_the_least_used_without_a_channel_first() {
        let sessions = sessions(3);
        let connected = sessions.open(None);
        let channel = sessions.connect(connected, None).unwrap();
        let (first, second) = (sessions.open(None), sessions.open(None));
        sessions.enter(first, None);

        let third = sessions.open(None);
        assert!(!sessions.contains(second));
        assert!(
            [connected, first, third]
                .iter()
                .all(|id| sessions.contains(*id))
        );

        // Só com canais, sai a menos usada, e o canal dela se fecha.
        let channels = [first, third].map(|id| sessions.connect(id, None).unwrap());
        let last = sessions.open(None);
        assert!(!sessions.contains(connected));
        assert!(is_closed(&channel).await);
        drop(channel);
        assert_eq!(sessions.len(), 3);
        assert!(sessions.contains(last));
        assert!(!is_closed(&channels[0]).await);
    }

    /// 004 RF-18.
    #[tokio::test]
    async fn a_client_with_many_sessions_only_ends_its_own() {
        let sessions = sessions(10);
        // As mais antigas do container, uma delas com canal.
        let others = ["45.80.10.1", "45.80.10.2", "2804:1:2:3::1"];
        let others = others.map(|ip| sessions.open_from(ip));
        let channel = sessions.connect(others[1], None).unwrap();
        let greedy = "45.80.10.9";
        let connected = sessions.open_from(greedy);
        let greedy_channel = sessions.connect(connected, None).unwrap();
        let mut last = connected;
        for _ in 0..1000 {
            last = sessions.open_from(greedy);
        }
        assert_eq!(sessions.len(), 10);
        assert_eq!(sessions.alive(&others), 3);
        assert!(!is_closed(&channel).await);
        // Das dele, saem antes as que não têm canal.
        assert!(sessions.contains(connected) && sessions.contains(last));
        assert!(!is_closed(&greedy_channel).await);

        // Quem chega depois também toma o lugar das dele.
        let late = sessions.open_from("45.80.10.3");
        assert_eq!(sessions.alive(&others), 3);
        assert!(sessions.contains(late) && sessions.contains(last));
        sessions.current().assert_consistent();
    }

    #[tokio::test]
    async fn an_ipv6_block_is_a_single_client() {
        let sessions = sessions(5);
        let neighbor = sessions.open_from("2804:1:2:4::1");
        let ipv4 = sessions.open_from("45.80.10.1");
        let mapped = sessions.open_from("::ffff:45.80.10.1");
        let block = ["2804:1:2:3::1", "2804:1:2:3::2", "2804:1:2:3:f:1:2:3"];
        let block = block.map(|ip| sessions.open_from(ip));
        // Com duas de cada, o empate levou a sem uso há mais tempo.
        assert!(!sessions.contains(ipv4));
        assert_eq!(sessions.alive(&block), 3);
        // Só o bloco tem três.
        let next = sessions.open_from("45.80.10.2");
        assert!(
            [neighbor, mapped, next]
                .iter()
                .all(|id| sessions.contains(*id))
        );
        assert_eq!(sessions.alive(&block), 2);
        assert!(!sessions.contains(block[0]));
        sessions.current().assert_consistent();
    }

    #[tokio::test]
    async fn a_tie_between_clients_ends_the_least_used() {
        let sessions = sessions(5);
        // A mais antiga de todas, de quem só tem ela.
        let alone = sessions.open_from("45.80.10.9");
        let ids = [1, 2, 1, 2].map(|it| sessions.open_from(&format!("45.80.10.{it}")));
        // A mais antiga do primeiro foi usada: a vez é da do segundo.
        sessions.enter(ids[0], None);
        let third = sessions.open_from("45.80.10.3");
        assert!(!sessions.contains(ids[1]));
        // Desfeito o empate, sai uma do primeiro.
        let fourth = sessions.open_from("45.80.10.4");
        assert!(!sessions.contains(ids[2]));
        assert!(sessions.contains(alone));
        // Com uma de cada, vale só o uso, e as com canal ficam por último.
        let _channel = sessions.connect(ids[3], None).unwrap();
        sessions.enter(third, None);
        for (client, ended) in [(5, alone), (6, ids[0]), (7, fourth)] {
            assert!(sessions.contains(ended));
            sessions.open_from(&format!("45.80.10.{client}"));
            assert!(!sessions.contains(ended));
        }
        assert!(sessions.contains(third) && sessions.contains(ids[3]));
        sessions.current().assert_consistent();
    }

    /// 004 RF-18: vale entre as sessões do cliente escolhido, e não entre os
    /// clientes. Quem tem mais não protege as suas com chamadas abertas.
    #[tokio::test]
    async fn calls_in_progress_protect_a_session_only_from_its_own_client() {
        let sessions = sessions(6);
        let busy = |id: SessionId| {
            sessions
                .calls
                .start(id.key(), RequestId::Number("1".into()))
        };
        let others = ["45.80.10.1", "45.80.10.2"].map(|ip| sessions.open_from(ip));
        let greedy = "45.80.10.9";
        let [first, second, third, fourth] = [(); 4].map(|()| sessions.open_from(greedy));
        // A ocupada mais antiga fica, e nem o canal salva a sem chamada.
        let _calls = [first, third, fourth].map(busy);
        let _channel = sessions.connect(second, None).unwrap();
        let fifth = sessions.open_from(greedy);
        assert!(!sessions.contains(second));
        assert_eq!(sessions.alive(&[first, third, fourth, fifth]), 4);

        // Todas ocupadas: ainda assim, sai uma dele.
        let _last = busy(fifth);
        let sixth = sessions.open_from(greedy);
        assert!(!sessions.contains(first));
        assert_eq!(sessions.alive(&[third, fourth, fifth, sixth]), 4);
        assert_eq!(sessions.alive(&others), 2);
        sessions.current().assert_consistent();
    }

    #[tokio::test]
    async fn in_a_tie_the_sessions_with_calls_stay() {
        let sessions = sessions(4);
        let busy = |id: SessionId| {
            sessions
                .calls
                .start(id.key(), RequestId::Number("1".into()))
        };
        let ids = [1, 1, 2, 2].map(|it| sessions.open_from(&format!("45.80.10.{it}")));
        // A segunda do primeiro cliente é mais antiga que as do segundo.
        let _calls = [ids[0], ids[2]].map(busy);
        let third = sessions.open_from("45.80.10.3");
        assert!(!sessions.contains(ids[1]));
        // O segundo tem mais, e é a vez da que não tem chamada.
        let fourth = sessions.open_from("45.80.10.4");
        assert!(!sessions.contains(ids[3]));
        // Uma de cada: antes das ocupadas, as outras duas.
        sessions.open_from("45.80.10.5");
        assert!(!sessions.contains(third) && sessions.contains(fourth));
        assert_eq!(sessions.alive(&[ids[0], ids[2]]), 2);
        sessions.current().assert_consistent();
    }

    /// A conta por cliente acompanha todo caminho por onde uma sessão entra, muda
    /// de fila ou sai.
    #[tokio::test(start_paused = true)]
    async fn clients_without_sessions_are_forgotten() {
        let sessions = sessions(50);
        let mut channels = Vec::new();
        for round in 0..400_u32 {
            let id = sessions.open_from(&format!("45.80.{}.{}", round % 7, round % 11));
            match round % 5 {
                0 => channels.extend(sessions.connect(id, None)),
                1 => assert!(sessions.end(id, None)),
                2 => drop(channels.pop()),
                _ => drop(sessions.enter(id, None)),
            }
            sessions.current().assert_consistent();
            advance(TIMEOUT / 20).await;
        }
        assert!(sessions.len() > 0);
        channels.clear();
        advance(TIMEOUT).await;
        assert_eq!(sessions.len(), 0);
        sessions.current().assert_consistent();
    }

    #[tokio::test]
    async fn a_new_channel_replaces_the_previous_one() {
        let sessions = sessions(10);
        let id = sessions.open(None);
        let first = sessions.connect(id, None).unwrap();
        let second = sessions.connect(id, None).unwrap();
        assert!(is_closed(&first).await);
        // Fechado depois, o antigo não leva o novo junto.
        drop(first);
        assert!(!is_closed(&second).await);
        sessions.current().assert_consistent();

        assert!(sessions.end(id, None));
        assert!(is_closed(&second).await);
        drop(second);
        sessions.current().assert_consistent();
    }
}
