//! Cache em RAM, atualização e liberação. Dono do conteúdo em memória.
//!
//! - [`CacheSource`]: a fonte de conteúdo do servidor, criada pelo `main`;
//! - `source`: a interface de `content::source` sobre o cache;
//! - `store`: leitura única de cada item, com o disco fora das threads
//!   assíncronas;
//! - `shelf`: itens, teto global e estado de cada servidor MCP;
//! - `monitor`: checagem de mudanças e liberação por ociosidade;
//! - `watch`: avisos do sistema operacional, no Linux.
//!
//! Há uma só trava, a do `shelf`. Ela nunca é mantida durante uma leitura, uma
//! espera ou o descarte de conteúdo.

mod monitor;
mod shelf;
mod source;
mod store;
mod value;
mod watch;

#[cfg(test)]
mod tests;

use std::{io, sync::Arc};

pub use source::{Active, Handle, Parts};
use store::Store;
use tokio::sync;

use crate::{config::Config, content::site::Site};

/// Conteúdo da pasta montada, lido sob demanda. Clonar aponta para o mesmo
/// cache.
///
/// Use dentro de um runtime do Tokio com o tempo ligado.
#[derive(Clone)]
pub struct CacheSource(Arc<Store>);

/// Situação do cache, para as métricas.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Bytes em cache, com as estruturas auxiliares. Nunca passam de
    /// `WLM_CACHE_MAX_BYTES`.
    pub bytes: u64,
    /// Itens em cache.
    pub items: usize,
    /// Liberações por ociosidade desde o início.
    pub releases: u64,
    /// Itens descartados para respeitar o teto desde o início.
    pub evictions: u64,
    /// Operações de disco desde o início, sem a leitura inicial.
    pub disk_operations: u64,
}

impl CacheSource {
    /// Escolhe o modo da pasta montada, pelos nomes que existem nela, e lê só o
    /// arquivo de cada servidor MCP, para conhecer as variáveis que guardam
    /// tokens. Pode ser chamada fora do runtime.
    pub fn new(config: &Config) -> io::Result<Self> {
        let site = Arc::new(Site::new(config)?);
        Self::with_site(site, config)
    }

    fn with_site(site: Arc<Site>, config: &Config) -> io::Result<Self> {
        let (over, first_read) = sync::watch::channel(false);
        let store = Arc::new(Store::new(site, config, first_read));
        store.read_servers(over)?;
        Ok(Self(store))
    }

    pub fn stats(&self) -> Stats {
        self.0.stats()
    }

    /// Bytes em cache de um servidor MCP: o nome da pasta, ou vazio no modo
    /// único.
    pub fn server_bytes(&self, name: &str) -> u64 {
        self.0.server_bytes(name)
    }
}
