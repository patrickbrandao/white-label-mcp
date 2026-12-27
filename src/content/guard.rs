//! O que já se soube do acesso a cada servidor MCP, e as variáveis que guardam
//! tokens.
//!
//! O Git e muitos editores apagam e recriam um arquivo em vez de trocá-lo. Sem
//! esta memória, `server.yaml` ausente por um instante abriria um servidor
//! protegido (005 RF-17). Ela sobrevive à liberação do cache, porque a troca pode
//! ocorrer com o servidor ocioso ou antes do primeiro acesso, e guarda só o fato
//! de que havia um token, nunca o token.
//!
//! Uma variável citada em `token.env` não sai mais do registro: o ambiente do
//! processo não muda, e o valor dela continua sendo um segredo mesmo que o
//! arquivo mude ou suma (006 RF-13).

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime},
};

use tokio::time::Instant;

use super::{disk::Stamp, node::Format};

/// Tempo que o arquivo de um servidor protegido fica ausente até a remoção ser
/// aceita. Qualquer outra mudança na pasta reinicia a contagem: ela pode estar
/// sendo recriada.
pub const ABSENCE: Duration = Duration::from_secs(5);
/// Servidores registrados a partir dos quais se procuram pastas removidas.
const CROWD_MIN: usize = 1024;
/// Pastas removidas que continuam registradas, porque podem voltar.
const GONE_MAX: usize = 512;

#[derive(Default)]
pub struct Guards {
    servers: Mutex<Servers>,
    /// Nomes das variáveis já citadas em `token.env`, em ordem.
    variables: Mutex<Arc<[Box<str>]>>,
    /// Início da leitura inicial, enquanto ela não termina.
    first_read: Mutex<Option<SystemTime>>,
}

/// Um registro por servidor MCP já aberto ou que já pediu um token.
#[derive(Default)]
struct Servers {
    all: HashMap<Box<str>, Entry>,
    /// Número do último registro.
    last: u64,
    /// Tamanho em que vale procurar pastas removidas de novo.
    crowd: usize,
}

struct Entry {
    /// Cresce a cada registro: distingue um novo do anterior.
    order: u64,
    guard: Guard,
}

enum Guard {
    /// O acesso aberto foi confirmado.
    Open,
    Protected {
        /// Formato do arquivo de onde veio a proteção. `None` se ele sumiu antes
        /// de ser lido.
        file: Option<Format>,
        /// Desde quando o arquivo falta, e a versão da pasta nesse momento.
        missing: Option<Box<(Instant, Option<Stamp>)>>,
    },
}

/// O que se sabe de um servidor cujo arquivo não está no disco.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Known {
    /// Nunca foi aberto neste processo, nem teve um token.
    Nothing,
    Open,
    /// Tinha um arquivo com token, ou que não pôde ser lido.
    Protected,
    /// Idem, e a falta dele já foi notada.
    Missing,
}

impl Servers {
    fn insert(&mut self, server: &str, guard: Guard) {
        self.last += 1;
        let order = self.last;
        self.all.insert(server.into(), Entry { order, guard });
    }

    fn get_mut(&mut self, server: &str) -> Option<&mut Guard> {
        self.all.get_mut(server).map(|it| &mut it.guard)
    }
}

impl Guards {
    fn lock(&self) -> MutexGuard<'_, Servers> {
        self.servers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn known(&self, server: &str) -> Known {
        match self.lock().get_mut(server) {
            None => Known::Nothing,
            Some(Guard::Open) => Known::Open,
            Some(Guard::Protected { missing: None, .. }) => Known::Protected,
            Some(Guard::Protected { .. }) => Known::Missing,
        }
    }

    /// `file` declara um token ou não pôde ser interpretado.
    pub fn protect(&self, server: &str, file: Option<Format>) {
        let missing = None;
        self.lock()
            .insert(server, Guard::Protected { file, missing });
    }

    /// `file`, ou a falta de um, não pede token. O acesso pode ser aberto?
    ///
    /// Sim, se foi o próprio arquivo que protegia o servidor que mudou, ou se ele
    /// falta há [`ABSENCE`].
    pub fn may_open(&self, server: &str, file: Option<Format>, folder: Option<Stamp>) -> bool {
        let mut servers = self.lock();
        if let Some(Guard::Protected {
            file: protector,
            missing,
        }) = servers.get_mut(server)
            && (protector.is_none() || file != *protector)
        {
            let now = Instant::now();
            match missing.as_deref() {
                Some((since, seen)) if *seen == folder => {
                    if now - *since < ABSENCE {
                        return false;
                    }
                }
                _ => {
                    *missing = Some(Box::new((now, folder)));
                    return false;
                }
            }
        }
        servers.insert(server, Guard::Open);
        true
    }

    /// A pasta do servidor não existe. Se ela voltar, nada do que se viu na
    /// anterior confirma a falta do arquivo.
    pub fn folder_missing(&self, server: &str) {
        let mut servers = self.lock();
        match servers.get_mut(server) {
            Some(Guard::Open) => drop(servers.all.remove(server)),
            Some(Guard::Protected { missing, .. }) => *missing = None,
            None => {}
        }
    }

    /// Se há registros demais, descarta os de pastas que não existem, menos os
    /// [`GONE_MAX`] mais novos dos protegidos. `is_gone` consulta o disco, sem a
    /// trava. O custo se dilui: a próxima busca espera o registro dobrar.
    pub fn forget_removed(&self, is_gone: impl Fn(&str) -> bool) {
        let mut names: Vec<(Box<str>, u64)> = {
            let mut servers = self.lock();
            if servers.all.len() < servers.crowd.max(CROWD_MIN) {
                return;
            }
            // Até o fim desta busca, ninguém começa outra.
            servers.crowd = usize::MAX;
            let all = servers.all.iter();
            all.map(|(name, it)| (name.clone(), it.order)).collect()
        };
        names.retain(|(name, _)| is_gone(name));
        names.sort_unstable_by_key(|(_, order)| std::cmp::Reverse(*order));
        let mut kept = 0;
        let mut servers = self.lock();
        for (name, order) in names {
            match servers.all.get(&name) {
                // Registrado de novo durante a busca.
                Some(it) if it.order != order => {}
                Some(it) if matches!(it.guard, Guard::Protected { .. }) && kept < GONE_MAX => {
                    kept += 1;
                }
                _ => drop(servers.all.remove(&name)),
            }
        }
        servers.crowd = servers.all.len() * 2;
        servers.all.shrink_to_fit();
    }

    /// Marca o início ou o fim da leitura inicial.
    pub fn set_first_read(&self, since: Option<SystemTime>) {
        *self.first_read() = since;
    }

    /// Durante a leitura inicial, a pasta de um servidor desconhecido, sem
    /// token, mudou depois do início do processo? O arquivo pode ter sumido sem
    /// que ninguém o lesse; na dúvida, o servidor fica protegido.
    pub fn suspect(&self, server: &str, folder: Option<Stamp>) {
        let since = *self.first_read();
        let has_changed = |since| folder.is_none_or(|it| it.is_after(since));
        if since.is_some_and(has_changed) && self.known(server) == Known::Nothing {
            self.protect(server, None);
        }
    }

    fn first_read(&self) -> MutexGuard<'_, Option<SystemTime>> {
        self.first_read
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Barra a variável até o fim do processo. Quem chama confere se ela existe
    /// no ambiente: é o que limita o tamanho do registro.
    pub fn bar(&self, variable: &str) {
        let mut variables = self.barred();
        if let Err(place) = variables.binary_search_by(|it| (**it).cmp(variable)) {
            let mut all = variables.to_vec();
            all.insert(place, variable.into());
            *variables = all.into();
        }
    }

    /// Variáveis que nenhuma tool pode receber.
    pub fn variables(&self) -> Arc<[Box<str>]> {
        Arc::clone(&self.barred())
    }

    fn barred(&self) -> MutexGuard<'_, Arc<[Box<str>]>> {
        self.variables
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removed_folders_do_not_accumulate() {
        let guards = Guards::default();
        let file = Some(Format::Yaml);
        for index in 0..20 * CROWD_MIN {
            // Uma pasta em cada 100 ainda existe.
            guards.forget_removed(|name| !name.ends_with("00"));
            match index % 2 {
                0 => guards.protect(&index.to_string(), file),
                _ => assert!(guards.may_open(&index.to_string(), file, None)),
            }
        }
        let count = guards.lock().all.len();
        assert!(count <= 2 * (GONE_MAX + 20 * CROWD_MIN / 100), "{count}");
        // O que existe e o que acabou de sumir continuam protegidos.
        assert_eq!(guards.known("100"), Known::Protected);
        let last = (20 * CROWD_MIN - 2).to_string();
        assert_eq!(guards.known(&last), Known::Protected);
    }
}
