//! Avisos e erros de conteúdo no log, uma vez por versão do arquivo.
//!
//! O motivo de uma recusa nunca traz conteúdo do arquivo, que pode ter um token
//! no lugar errado: só nomes de campos e de itens e a posição. Os motivos de
//! `server.json/yaml` nem isso: um campo desconhecido vem só com a posição (003
//! RF-18).

use std::{
    collections::{BTreeSet, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    sync::{Mutex, MutexGuard, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

use super::disk::{DiskError, Stamp};
use crate::observability::log::{self, Level};

/// Avisos lembrados no processo, e o mesmo tanto de erros. Ao passar disto a
/// memória recomeça, o que os repete, mas não cresce: são cerca de 200 KiB no pior
/// caso.
const SEEN_MAX: usize = 4096;

/// O que já foi registrado, de todos os servidores MCP. Sobrevive à liberação do
/// cache, para que um arquivo quebrado não gere um erro a cada retomada.
#[derive(Default)]
pub struct Reports {
    warnings: Mutex<HashSet<u64>>,
    /// Arquivo e erro, para esquecer os de um arquivo corrigido (005 RF-15).
    faults: Mutex<BTreeSet<(u64, u64)>>,
    /// O que foi para o log, para os testes.
    #[cfg(test)]
    pub(crate) emitted: Mutex<Vec<String>>,
}

impl Reports {
    fn is_new(&self, key: impl Hash) -> bool {
        let mut seen = lock(&self.warnings);
        if seen.len() == SEEN_MAX {
            seen.clear();
        }
        seen.insert(digest(key))
    }

    fn is_new_fault(&self, file: impl Hash, fault: impl Hash) -> bool {
        let mut faults = lock(&self.faults);
        if faults.len() == SEEN_MAX {
            faults.clear();
        }
        faults.insert((digest(file), digest(fault)))
    }

    /// Esquece os erros de um arquivo.
    fn forget(&self, file: impl Hash) {
        let mut faults = lock(&self.faults);
        // O caso comum, em toda leitura.
        if faults.is_empty() {
            return;
        }
        let file = digest(file);
        let known: Vec<_> = faults
            .range((file, 0)..=(file, u64::MAX))
            .copied()
            .collect();
        for fault in known {
            faults.remove(&fault);
        }
    }

    fn is_faulty(&self, file: impl Hash) -> bool {
        let faults = lock(&self.faults);
        if faults.is_empty() {
            return false;
        }
        let file = digest(file);
        faults.range((file, 0)..=(file, u64::MAX)).next().is_some()
    }
}

fn digest(key: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn minute() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |now| now.as_secs() / 60)
}

/// Registra os avisos de um servidor MCP.
#[derive(Clone, Copy)]
pub struct Journal<'a> {
    reports: &'a Reports,
    /// Pasta do servidor MCP, que o identifica. Vazia no modo único e nos avisos
    /// da pasta montada.
    server: &'a str,
    /// Campo `server` do log. Vazio nos avisos da pasta montada.
    label: &'a str,
}

impl<'a> Journal<'a> {
    pub fn new(reports: &'a Reports, server: &'a str, label: &'a str) -> Self {
        Self {
            reports,
            server,
            label,
        }
    }

    fn emit(&self, level: Level, name: &'static str, file: &str, reason: &str) {
        let event = match level {
            Level::Error => log::error(name),
            _ => log::warn(name),
        };
        let event = if self.label.is_empty() {
            event
        } else {
            event.server(self.label)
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
        if self
            .reports
            .is_new_fault((self.server, file), (stamp, reason))
        {
            self.emit(Level::Error, "content_invalid", file, reason);
        }
    }

    /// Não há mais erro no arquivo: se um deles voltar, será registrado de novo.
    pub fn valid(&self, file: &str) {
        self.reports.forget((self.server, file));
    }

    /// Há algum erro registrado, de qualquer servidor MCP?
    pub fn has_faults(&self) -> bool {
        !lock(&self.reports.faults).is_empty()
    }

    /// Há um erro registrado que ninguém disse estar corrigido?
    pub fn is_faulty(&self, file: &str) -> bool {
        self.reports.is_faulty((self.server, file))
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
        assert!(lock(&reports.warnings).len() <= SEEN_MAX);
        for number in 0..SEEN_MAX * 2 {
            reports.is_new_fault("file", number);
        }
        assert!(lock(&reports.faults).len() <= SEEN_MAX);
    }

    #[test]
    fn only_the_errors_of_a_fixed_file_are_forgotten() {
        let reports = Reports::default();
        let journal = Journal::new(&reports, "", "one");
        let count = || std::mem::take(&mut *reports.emitted.lock().unwrap()).len();
        let report = || {
            for file in ["a", "b"] {
                journal.invalid(file, None, "x");
                journal.invalid(file, None, "y");
                journal.warn("event", file, None, "x");
            }
        };
        report();
        assert_eq!(count(), 6);
        report();
        // Outro nome no log não é outro servidor MCP.
        Journal::new(&reports, "", "two").invalid("a", None, "x");
        assert_eq!(count(), 0);
        journal.valid("a");
        assert!(!journal.is_faulty("a") && journal.is_faulty("b"));
        report();
        assert_eq!(count(), 2);
        Journal::new(&reports, "other", "one").invalid("a", None, "x");
        assert_eq!(count(), 1);
    }
}
