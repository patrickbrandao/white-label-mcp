//! Avisos e erros de conteúdo no log, uma vez por versão do arquivo.
//!
//! O motivo de uma recusa nunca traz conteúdo do arquivo, que pode ter um token
//! no lugar errado: só nomes de campos e de itens e a posição. Os motivos de
//! `server.json/yaml` nem isso: um campo desconhecido vem só com a posição (003
//! RF-18).

use std::{
    collections::HashSet,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{Mutex, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

use super::disk::{DiskError, Stamp};
use crate::observability::log::{self, Level};

/// Avisos lembrados no processo. Ao passar disto a memória recomeça, o que
/// repete avisos, mas não cresce: são cerca de 64 KiB no pior caso.
const SEEN_MAX: usize = 4096;

/// Avisos já registrados, de todos os servidores MCP. Sobrevive à liberação do
/// cache, para que um arquivo quebrado não gere um erro a cada retomada.
#[derive(Default)]
pub struct Reports {
    seen: Mutex<HashSet<u64>>,
    /// O que foi para o log, para os testes.
    #[cfg(test)]
    pub(crate) emitted: Mutex<Vec<String>>,
}

impl Reports {
    fn is_new(&self, key: impl Hash) -> bool {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.len() == SEEN_MAX {
            seen.clear();
        }
        seen.insert(hasher.finish())
    }
}

fn minute() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |now| now.as_secs() / 60)
}

/// Registra os avisos de um servidor MCP.
#[derive(Clone, Copy)]
pub struct Journal<'a> {
    reports: &'a Reports,
    /// Campo `server` do log. Vazio nos avisos da pasta montada.
    server: &'a str,
}

impl<'a> Journal<'a> {
    pub fn new(reports: &'a Reports, server: &'a str) -> Self {
        Self { reports, server }
    }

    fn emit(&self, level: Level, name: &'static str, file: &str, reason: &str) {
        let event = match level {
            Level::Error => log::error(name),
            _ => log::warn(name),
        };
        let event = if self.server.is_empty() {
            event
        } else {
            event.server(self.server)
        };
        #[cfg(test)]
        self.reports
            .emitted
            .lock()
            .unwrap()
            .push(format!("{name} {file}: {reason}"));
        event.field("file", file).field("reason", reason).emit();
    }

    /// Item fora do ar por causa do arquivo.
    pub fn invalid(&self, file: &str, stamp: Option<Stamp>, reason: &str) {
        if self.is_new("content_invalid", file, stamp, reason) {
            self.emit(Level::Error, "content_invalid", file, reason);
        }
    }

    /// Algo que o autor do conteúdo deve saber, sem tirar nada do ar.
    pub fn warn(&self, event: &'static str, file: &str, stamp: Option<Stamp>, reason: &str) {
        if self.is_new(event, file, stamp, reason) {
            self.emit(Level::Warn, event, file, reason);
        }
    }

    /// Arquivo que não para de mudar e por isso não tem digest, no máximo uma
    /// vez por minuto para cada um.
    pub fn changing(&self, file: &str) {
        let reason = "the file keeps changing";
        if self.is_new("content_changing", file, minute(), reason) {
            self.emit(Level::Warn, "content_changing", file, reason);
        }
    }

    /// Falha passageira de leitura, no máximo uma vez por minuto para cada
    /// arquivo.
    pub fn failed(&self, file: &str, error: &std::io::Error) {
        let reason = error.to_string();
        if self.is_new("content_read_failed", file, minute(), &reason) {
            self.emit(Level::Error, "content_read_failed", file, &reason);
        }
    }

    /// Esta versão da pasta `name`, de um servidor MCP, ainda não foi listada?
    pub fn is_new_folder(&self, name: &str, stamp: Stamp) -> bool {
        // Sem o campo `server`, que no modo único muda na primeira leitura.
        self.reports.is_new(("folder", name, stamp))
    }

    /// Registra o que a falha exigir. Devolve se vale o que está em cache.
    pub fn disk(&self, file: &str, stamp: Option<Stamp>, error: &DiskError) -> bool {
        match error {
            DiskError::Missing => false,
            DiskError::Closed => true,
            DiskError::Refused(reason) => {
                self.invalid(file, stamp, reason);
                false
            }
            DiskError::Failed(error) => {
                self.failed(file, error);
                true
            }
        }
    }

    fn is_new(&self, event: &str, file: &str, version: impl Hash, reason: &str) -> bool {
        self.reports
            .is_new((event, self.server, file, version, reason))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_report_is_new_once_and_memory_is_limited() {
        let reports = Reports::default();
        assert!(reports.is_new("a"));
        assert!(!reports.is_new("a"));
        for number in 0..SEEN_MAX * 2 {
            reports.is_new(number);
        }
        assert!(reports.seen.lock().unwrap().len() <= SEEN_MAX);
    }
}
