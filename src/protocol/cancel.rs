//! Cancelamento de chamadas em andamento por `notifications/cancelled`
//! (004 RF-25). Na versão 2026-07-28 ele não é usado: descartar a future da
//! chamada, quando a conexão fecha, basta.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use tokio::sync::Notify;

use super::id::RequestId;

/// Chamadas em andamento de todas as sessões. Uma sessão sem chamadas não ocupa
/// nada aqui. Clonar aponta para o mesmo conjunto.
#[derive(Clone, Default)]
pub struct Calls(Arc<Mutex<Sessions>>);

/// Chave: o identificador da sessão, como número.
type Sessions = HashMap<u128, Vec<Arc<Entry>>>;

struct Entry {
    /// `None` em um lote inteiro.
    id: Option<RequestId>,
    cancelled: Notify,
}

impl Calls {
    /// Registra uma chamada, até o valor devolvido ser descartado.
    pub fn start(&self, session: u128, id: RequestId) -> Call {
        self.register(session, Some(id))
    }

    /// Registra um lote inteiro, além de cada chamada dele. Só
    /// [`Self::cancel_all`] o cancela, e assim alcança também as chamadas que
    /// ainda não começaram.
    pub(super) fn start_batch(&self, session: u128) -> Call {
        self.register(session, None)
    }

    fn register(&self, session: u128, id: Option<RequestId>) -> Call {
        let entry = Arc::new(Entry {
            id,
            cancelled: Notify::new(),
        });
        let mut sessions = self.lock();
        sessions
            .entry(session)
            .or_default()
            .push(Arc::clone(&entry));
        drop(sessions);
        Call {
            calls: self.clone(),
            session,
            entry,
        }
    }

    /// Cancela uma chamada da sessão. Se ela não existe ou já terminou, nada
    /// acontece.
    pub fn cancel(&self, session: u128, id: &RequestId) {
        for entry in self.lock().get(&session).into_iter().flatten() {
            if entry.id.as_ref() == Some(id) {
                entry.cancelled.notify_one();
            }
        }
    }

    /// Cancela todas as chamadas da sessão, para quando ela é encerrada
    /// (004 RF-16 e RF-24).
    pub fn cancel_all(&self, session: u128) {
        for entry in self.lock().get(&session).into_iter().flatten() {
            entry.cancelled.notify_one();
        }
    }

    /// Há chamada em andamento na sessão?
    pub fn is_active(&self, session: u128) -> bool {
        self.lock().contains_key(&session)
    }

    /// As seções protegidas não deixam estado pela metade em um panic.
    fn lock(&self) -> MutexGuard<'_, Sessions> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Chamada registrada em [`Calls`].
pub struct Call {
    calls: Calls,
    session: u128,
    entry: Arc<Entry>,
}

impl Call {
    /// Espera por `work`. `None` se a chamada for cancelada antes: `work` é
    /// descartado, e o cliente não deve receber resposta. Depois disso, não use
    /// mais a chamada.
    pub async fn run<F: Future>(&self, work: F) -> Option<F::Output> {
        tokio::select! {
            biased;
            () = self.entry.cancelled.notified() => None,
            output = work => Some(output),
        }
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        let mut sessions = self.calls.lock();
        if let Some(entries) = sessions.get_mut(&self.session) {
            entries.retain(|it| !Arc::ptr_eq(it, &self.entry));
            if entries.is_empty() {
                sessions.remove(&self.session);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};

    use super::*;

    fn id(text: &str) -> RequestId {
        RequestId::Text(text.into())
    }

    #[tokio::test]
    async fn only_the_cited_call_of_the_session_is_cancelled() {
        let calls = Calls::default();
        let target = calls.start(1, id("a"));
        let same_session = calls.start(1, id("b"));
        let other_session = calls.start(2, id("a"));
        calls.cancel(1, &id("a"));
        calls.cancel(1, &id("unknown"));
        calls.cancel(3, &id("a"));
        assert_eq!(target.run(pending::<()>()).await, None);
        assert_eq!(same_session.run(ready(1)).await, Some(1));
        assert_eq!(other_session.run(ready(1)).await, Some(1));
    }

    #[tokio::test]
    async fn a_running_call_is_dropped_when_cancelled() {
        struct Flag(Arc<Notify>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }

        let calls = Calls::default();
        let dropped = Arc::new(Notify::new());
        let flag = Flag(Arc::clone(&dropped));
        let call = calls.start(1, id("a"));
        let task = tokio::spawn(async move {
            call.run(async move {
                let _flag = flag;
                pending::<()>().await;
            })
            .await
        });
        tokio::task::yield_now().await;
        calls.cancel_all(1);
        dropped.notified().await;
        assert_eq!(task.await.unwrap(), None);
        assert!(!calls.is_active(1));
    }

    #[tokio::test]
    async fn a_batch_is_cancelled_only_with_the_session() {
        let calls = Calls::default();
        let batch = calls.start_batch(1);
        assert!(calls.is_active(1));
        calls.cancel(1, &id("a"));
        assert_eq!(batch.run(ready(1)).await, Some(1));
        // Vale também se nada estiver em execução no momento.
        calls.cancel_all(1);
        assert_eq!(batch.run(ready(1)).await, None);
        drop(batch);
        assert!(calls.lock().is_empty());
    }

    #[test]
    fn nothing_remains_after_the_last_call() {
        let calls = Calls::default();
        let first = calls.start(1, id("a"));
        let second = calls.start(1, id("a"));
        drop(first);
        assert!(calls.is_active(1));
        drop(second);
        assert!(calls.lock().is_empty());
    }
}
