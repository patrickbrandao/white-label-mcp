//! Espaço dividido entre os clientes, com uma parte máxima para cada um (004
//! RF-11). O cliente é o mesmo do limite de tools: ver [`super::slots`].

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use super::slots::client_of;

/// Bytes para uso dos clientes. Clonar é barato e aponta para o mesmo espaço.
#[derive(Clone)]
pub struct Budget(Arc<Shared>);

struct Shared {
    per_client: usize,
    total: usize,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    used: usize,
    /// Bytes de cada cliente. Sem nenhum, ele não está aqui.
    clients: HashMap<IpAddr, usize>,
}

/// Espaço ocupado, até ser descartado.
#[must_use = "descartar libera o espaço"]
pub struct Share {
    shared: Arc<Shared>,
    client: IpAddr,
    bytes: usize,
}

impl Budget {
    pub fn new(per_client: usize, total: usize) -> Self {
        Self(Arc::new(Shared {
            per_client,
            total,
            state: Mutex::default(),
        }))
    }

    /// Ocupa `bytes`, ou nada se não couberem na parte do cliente ou no total.
    /// Zero sempre cabe. `ip` é o do cliente, já resolvido.
    pub fn take(&self, ip: IpAddr, bytes: usize) -> Option<Share> {
        let client = client_of(ip);
        if bytes > 0 {
            let mut state = self.0.lock();
            let of_client = state.clients.get(&client).copied().unwrap_or_default();
            // Subtrações, para que nenhum pedido estoure a soma.
            if bytes > self.0.per_client.saturating_sub(of_client)
                || bytes > self.0.total.saturating_sub(state.used)
            {
                return None;
            }
            state.used += bytes;
            state.clients.insert(client, of_client + bytes);
        }
        Some(Share {
            shared: Arc::clone(&self.0),
            client,
            bytes,
        })
    }

    /// Bytes ocupados e clientes que os ocupam.
    #[cfg(test)]
    pub(crate) fn usage(&self) -> (usize, usize) {
        let state = self.0.lock();
        (state.used, state.clients.len())
    }
}

impl Shared {
    /// As seções protegidas não deixam estado pela metade em um panic.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        if self.bytes == 0 {
            return;
        }
        let mut state = self.shared.lock();
        state.used -= self.bytes;
        if let Some(of_client) = state.clients.get_mut(&self.client) {
            *of_client -= self.bytes;
            if *of_client == 0 {
                state.clients.remove(&self.client);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn a_client_stops_at_its_part_and_the_others_at_the_total() {
        let budget = Budget::new(50, 100);
        let (a, b, c) = (ip("45.80.10.1"), ip("45.80.10.2"), ip("45.80.10.3"));
        assert!(budget.take(a, 51).is_none() && budget.take(a, usize::MAX).is_none());
        let first = budget.take(a, 30).unwrap();
        let second = budget.take(a, 20).unwrap();
        assert!(budget.take(a, 1).is_none());
        let other = budget.take(b, 40).unwrap();
        // Cabe na parte de cada um, mas não no total.
        assert!(budget.take(b, 11).is_none() && budget.take(c, 11).is_none());
        let last = budget.take(c, 10).unwrap();
        // A recusa não deixa registro.
        assert!(budget.take(ip("45.80.10.4"), 1).is_none());
        assert_eq!(budget.usage(), (100, 3));

        drop(first);
        assert_eq!(budget.usage(), (70, 3));
        assert!(budget.take(a, 31).is_none());
        drop(budget.take(a, 30).unwrap());
        drop((second, last));
        assert_eq!(budget.usage(), (40, 1));
        drop(other);
        assert_eq!(budget.usage(), (0, 0));
    }

    #[test]
    fn nothing_always_fits_and_leaves_no_record() {
        let budget = Budget::new(1, 1);
        let _full = budget.take(ip("45.80.10.1"), 1).unwrap();
        for client in ["45.80.10.1", "45.80.10.2"] {
            let _nothing = budget.take(ip(client), 0).unwrap();
            assert_eq!(budget.usage(), (1, 1));
        }
        assert_eq!(budget.usage(), (1, 1));
    }

    #[test]
    fn an_ipv6_block_has_a_single_part() {
        let budget = Budget::new(1, 2);
        let _first = budget.take(ip("2804:1:2:3::1"), 1).unwrap();
        assert!(budget.take(ip("2804:1:2:3:ffff::9"), 1).is_none());
        assert!(budget.take(ip("2804:1:2:4::1"), 1).is_some());
    }

    #[test]
    fn clients_that_left_are_forgotten() {
        let budget = Budget::new(1, 1);
        for client in 0..10_000_u32 {
            let share = budget.take(IpAddr::V4(client.into()), 1).unwrap();
            assert_eq!(budget.usage(), (1, 1));
            drop(share);
        }
        assert_eq!(budget.usage(), (0, 0));
        assert!(budget.0.lock().clients.capacity() < 100);
    }
}
