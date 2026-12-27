//! Avisos de mudança de um servidor MCP (005 RF-11 e RF-14).
//!
//! Cada servidor tem um [`ChangeHub`], que pertence a quem implementa a
//! interface; cada canal aberto por um cliente tem uma [`Subscription`]. Avisos
//! iguais ainda não entregues viram um só, e nenhum se perde: a RAM de um canal
//! depende do que ele assinou, não do ritmo das mudanças.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::Notify;

use super::{footprint::Footprint, uri::ResourceUri};

/// O que mudou. O aviso não traz o conteúdo: o cliente o pede de novo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// A lista de tools, inclusive as automáticas de skills.
    Tools,
    /// A lista de prompts.
    Prompts,
    /// A lista de resources, que inclui o `SKILL.md` de cada skill.
    Resources,
    /// O conteúdo de um arquivo, inclusive ao ser criado ou removido.
    Resource(ResourceUri),
}

/// O que um canal quer receber.
#[derive(Clone, Debug, Default)]
pub struct Interest {
    pub tools: bool,
    pub prompts: bool,
    pub resources: bool,
    /// Resources acompanhados um a um. Podem não existir ainda.
    pub uris: Vec<ResourceUri>,
}

/// RAM das estruturas do canal e do cache por URI assinada, sem o texto dela:
/// as duas listas, a árvore das versões vistas e a folga delas. Medido no Linux,
/// com musl.
const FOLLOWED: usize = 288;

impl Interest {
    /// Máximo de `uris` por canal. Quem recebe a assinatura do cliente
    /// (`protocol`) recusa ou corta acima disso, antes de assinar.
    pub const MAX_URIS: usize = 256;

    /// As três listas: o canal das versões com `initialize`.
    pub fn lists() -> Self {
        Self {
            tools: true,
            prompts: true,
            resources: true,
            uris: Vec::new(),
        }
    }

    /// RAM que as `uris` ocupam enquanto o canal estiver aberto, em bytes, por
    /// cima. Zero em um canal que só acompanha listas.
    pub fn cost(&self) -> usize {
        self.uris.iter().map(|uri| uri.heap() + FOLLOWED).sum()
    }

    fn includes(&self, change: &Change) -> bool {
        match change {
            Change::Tools => self.tools,
            Change::Prompts => self.prompts,
            Change::Resources => self.resources,
            Change::Resource(uri) => self.uris.contains(uri),
        }
    }
}

/// Distribui os avisos de um servidor MCP. Clonar é barato e aponta para o mesmo
/// servidor.
#[derive(Clone, Default)]
pub struct ChangeHub(Arc<Mutex<Channels>>);

#[derive(Default)]
struct Channels {
    closed: bool,
    open: Vec<Arc<Channel>>,
}

struct Channel {
    interest: Interest,
    pending: Mutex<Pending>,
    wake: Notify,
}

#[derive(Default)]
struct Pending {
    closed: bool,
    /// Sem repetição, na ordem em que surgiram.
    changes: Vec<Change>,
}

impl ChangeHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Abre um canal. Só chegam as mudanças publicadas a partir daqui.
    pub fn subscribe(&self, interest: Interest) -> Subscription {
        let mut channels = lock(&self.0);
        let channel = Arc::new(Channel {
            interest,
            pending: Mutex::new(Pending {
                closed: channels.closed,
                changes: Vec::new(),
            }),
            wake: Notify::new(),
        });
        channels.open.push(Arc::clone(&channel));
        Subscription {
            hub: self.clone(),
            channel,
            on_close: None,
        }
    }

    /// Entrega o aviso aos canais interessados, sem esperar por eles.
    pub fn publish(&self, change: &Change) {
        for channel in &lock(&self.0).open {
            if channel.interest.includes(change) {
                let mut pending = lock(&channel.pending);
                if !pending.changes.contains(change) {
                    pending.changes.push(change.clone());
                    channel.wake.notify_one();
                }
            }
        }
    }

    /// Encerra os canais, inclusive os que forem abertos depois. Para quando o
    /// servidor MCP deixa de existir.
    pub fn close(&self) {
        let mut channels = lock(&self.0);
        channels.closed = true;
        for channel in &channels.open {
            lock(&channel.pending).closed = true;
            channel.wake.notify_one();
        }
    }

    /// Há canal aberto? Decide se o resumo das listas fica na RAM.
    pub fn has_subscribers(&self) -> bool {
        !lock(&self.0).open.is_empty()
    }

    /// Listas que algum canal acompanha, sem os resources.
    pub fn wanted(&self) -> Interest {
        let mut wanted = Interest::default();
        for channel in &lock(&self.0).open {
            wanted.tools |= channel.interest.tools;
            wanted.prompts |= channel.interest.prompts;
            wanted.resources |= channel.interest.resources;
        }
        wanted
    }
}

/// Canal de avisos de um cliente. Descartá-lo o fecha.
pub struct Subscription {
    hub: ChangeHub,
    channel: Arc<Channel>,
    /// Descartado por último, com o canal já fora do [`ChangeHub`].
    on_close: Option<Box<dyn Send + Sync>>,
}

impl Subscription {
    /// Guarda um valor que será descartado depois de o canal se fechar, para
    /// quem implementa a interface saber desse momento.
    pub fn on_close(mut self, guard: impl Send + Sync + 'static) -> Self {
        self.on_close = Some(Box::new(guard));
        self
    }

    /// O que este canal acompanha.
    pub fn interest(&self) -> &Interest {
        &self.channel.interest
    }

    /// Espera o próximo aviso. `None`: o servidor MCP deixou de existir, e o
    /// canal deve ser encerrado.
    ///
    /// Pode ser cancelada sem perder avisos, por exemplo em um `select!`.
    pub async fn next(&mut self) -> Option<Change> {
        loop {
            {
                let mut pending = lock(&self.channel.pending);
                if !pending.changes.is_empty() {
                    return Some(pending.changes.remove(0));
                }
                if pending.closed {
                    return None;
                }
            }
            // Um aviso publicado aqui deixa a permissão guardada no `Notify`.
            self.channel.wake.notified().await;
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut channels = lock(&self.hub.0);
        channels.open.retain(|it| !Arc::ptr_eq(it, &self.channel));
    }
}

/// As seções protegidas não deixam estado pela metade em um panic.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::*;

    fn uri(path: &str) -> ResourceUri {
        ResourceUri::resource(path).unwrap()
    }

    async fn is_quiet(subscription: &mut Subscription) -> bool {
        timeout(Duration::from_secs(1), subscription.next())
            .await
            .is_err()
    }

    #[tokio::test(start_paused = true)]
    async fn each_channel_receives_only_what_it_asked_for() {
        let hub = ChangeHub::new();
        let mut lists = hub.subscribe(Interest::lists());
        let mut one = hub.subscribe(Interest {
            uris: vec![uri("a.md")],
            ..Interest::default()
        });
        hub.publish(&Change::Prompts);
        hub.publish(&Change::Resource(uri("a.md")));
        hub.publish(&Change::Resource(uri("b.md")));

        assert_eq!(lists.next().await, Some(Change::Prompts));
        assert!(is_quiet(&mut lists).await);
        assert_eq!(one.next().await, Some(Change::Resource(uri("a.md"))));
        assert!(is_quiet(&mut one).await);
    }

    #[tokio::test(start_paused = true)]
    async fn equal_changes_become_one_and_none_is_lost() {
        let hub = ChangeHub::new();
        let mut channel = hub.subscribe(Interest::lists());
        for _ in 0..1000 {
            hub.publish(&Change::Tools);
            hub.publish(&Change::Resources);
        }
        assert_eq!(channel.next().await, Some(Change::Tools));
        // Entregue o primeiro, uma mudança nova conta de novo.
        hub.publish(&Change::Tools);
        assert_eq!(channel.next().await, Some(Change::Resources));
        assert_eq!(channel.next().await, Some(Change::Tools));
        assert!(is_quiet(&mut channel).await);
    }

    #[tokio::test]
    async fn waiting_channel_wakes_up() {
        let hub = ChangeHub::new();
        let mut channel = hub.subscribe(Interest::lists());
        let waiting = tokio::spawn(async move { channel.next().await });
        tokio::task::yield_now().await;
        hub.publish(&Change::Tools);
        assert_eq!(waiting.await.unwrap(), Some(Change::Tools));
    }

    #[tokio::test]
    async fn close_delivers_what_was_pending_and_ends_every_channel() {
        let hub = ChangeHub::new();
        let mut channel = hub.subscribe(Interest::lists());
        hub.publish(&Change::Tools);
        hub.close();
        assert_eq!(channel.next().await, Some(Change::Tools));
        assert_eq!(channel.next().await, None);
        assert_eq!(hub.subscribe(Interest::lists()).next().await, None);
    }

    #[test]
    fn guard_is_dropped_after_the_channel_closes() {
        struct Check(ChangeHub, std::sync::mpsc::Sender<bool>);
        impl Drop for Check {
            fn drop(&mut self) {
                self.1.send(self.0.has_subscribers()).unwrap();
            }
        }
        let hub = ChangeHub::new();
        let (sender, receiver) = std::sync::mpsc::channel();
        let channel = hub.subscribe(Interest::lists());
        let channel = channel.on_close(Check(hub.clone(), sender));
        assert!(hub.wanted().prompts && receiver.try_recv().is_err());
        drop(channel);
        assert!(!receiver.recv().unwrap());
        assert!(!hub.wanted().prompts);
    }

    #[test]
    fn open_channels_are_registered_until_dropped() {
        let hub = ChangeHub::new();
        assert!(!hub.has_subscribers());
        let first = hub.subscribe(Interest::lists());
        let second = hub.subscribe(Interest::default());
        assert!(hub.wanted().tools);
        drop(first);
        assert!(hub.has_subscribers() && !hub.wanted().tools);
        drop(second);
        assert!(!hub.has_subscribers());
    }
}
