//! Processos do sistema, para achar os que saíram do grupo da tool. Só no Linux,
//! por `/proc`; nos demais sistemas, a lista não existe.

use std::{collections::HashSet, fs, io::Read};

use rustix::process::{Pid, RawPid, getpid};

use super::mark;

/// Identidade de um processo: o número pode ser reaproveitado, mas não com o
/// mesmo início.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Member {
    pub pid: Pid,
    start: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Process {
    pub member: Member,
    pub parent: RawPid,
    pub group: RawPid,
    /// Falso para o que já terminou e espera ser recolhido.
    pub is_alive: bool,
    /// Tool que o criou. Só para os filhos deste processo, entre os quais estão
    /// os que perderam o pai, mesmo já terminados.
    pub tool: Option<u64>,
}

/// Retrato de todos os processos. Bloqueia a thread: um arquivo por processo e
/// mais um por filho.
pub fn processes() -> Option<Vec<Process>> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let own = getpid();
    let mut stat = Vec::new();
    let mut processes = Vec::new();
    for entry in fs::read_dir("/proc").ok()? {
        let path = entry.ok()?.path();
        let name = path.file_name()?.as_encoded_bytes();
        if !name.iter().all(u8::is_ascii_digit) {
            continue;
        }
        stat.clear();
        // Um processo pode sumir entre a listagem e a leitura.
        let read = fs::File::open(path.join("stat")).and_then(|mut it| it.read_to_end(&mut stat));
        if read.is_ok()
            && let Some(mut process) = parse(&stat)
        {
            if process.parent == own.as_raw_pid() {
                let limits = fs::read_to_string(path.join("limits"));
                process.tool = limits.ok().and_then(|it| mark::parse(&it, own));
            }
            processes.push(process);
        }
    }
    Some(processes)
}

/// `pid (nome) estado pai grupo ...`, com o início no campo 22. O nome é
/// escolhido pelo processo e pode ter espaços e parênteses.
fn parse(stat: &[u8]) -> Option<Process> {
    let open = stat.iter().position(|byte| *byte == b'(')?;
    let close = stat.iter().rposition(|byte| *byte == b')')?;
    let pid = str::from_utf8(&stat[..open]).ok()?.trim().parse().ok()?;
    let rest = str::from_utf8(&stat[close + 1..]).ok()?;
    let mut fields = rest.split_ascii_whitespace();
    let state = fields.next()?;
    let parent = fields.next()?.parse().ok()?;
    let group = fields.next()?.parse().ok()?;
    let start = fields.nth(16)?.parse().ok()?;
    Some(Process {
        member: Member {
            pid: Pid::from_raw(pid)?,
            start,
        },
        parent,
        group,
        is_alive: !matches!(state, "Z" | "X"),
        tool: None,
    })
}

/// Processos vivos do grupo e de `roots`, com todos os descendentes.
pub fn relatives<'a>(
    processes: &'a [Process],
    group: Option<Pid>,
    roots: &HashSet<Member>,
) -> Vec<&'a Process> {
    let group = group.map(Pid::as_raw_pid);
    let mut found = HashSet::new();
    loop {
        let before = found.len();
        for process in processes {
            if Some(process.group) == group
                || roots.contains(&process.member)
                || found.contains(&process.parent)
            {
                found.insert(process.member.pid.as_raw_pid());
            }
        }
        if found.len() == before {
            break;
        }
    }
    let is_found = |it: &&Process| it.is_alive && found.contains(&it.member.pid.as_raw_pid());
    processes.iter().filter(is_found).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(pid: RawPid, parent: RawPid, group: RawPid, state: &str) -> Process {
        let zeros = "0 ".repeat(16);
        let stat = format!(
            "{pid} (a) b) {state} {parent} {group} {zeros}{} 0\n",
            pid * 10
        );
        parse(stat.as_bytes()).unwrap()
    }

    #[test]
    fn stat_is_read_despite_the_name() {
        let process = process(7, 3, 5, "S");
        assert_eq!(process.member.pid.as_raw_pid(), 7);
        assert_eq!((process.parent, process.group), (3, 5));
        assert_eq!(process.member.start, 70);
        assert!(process.is_alive);
        for stat in ["", "7", "7 (a", "7 (a) S 1", "x (a) S 1 1", "0 (a) S 1 1"] {
            assert!(parse(stat.as_bytes()).is_none(), "{stat}");
        }
    }

    #[test]
    fn relatives_include_who_left_the_group() {
        let processes = [
            // Netos antes dos pais: a ordem não importa.
            process(12, 11, 11, "S"),
            process(11, 10, 11, "S"),
            process(10, 1, 10, "Z"),
            process(13, 1, 10, "R"),
            process(20, 1, 20, "S"),
            process(21, 20, 20, "S"),
            process(1, 0, 1, "S"),
        ];
        let pids = |found: Vec<&Process>| -> Vec<_> {
            let pids = found.iter().map(|it| it.member.pid.as_raw_pid());
            pids.collect()
        };
        let group = Pid::from_raw(10);
        let none = HashSet::new();
        assert_eq!(pids(relatives(&processes, group, &none)), [12, 11, 13]);
        let roots = HashSet::from([processes[4].member]);
        assert_eq!(pids(relatives(&processes, None, &roots)), [20, 21]);
        // O mesmo número com outro início é outro processo.
        let reused = Member {
            start: 1,
            ..processes[4].member
        };
        let roots = HashSet::from([reused]);
        assert!(relatives(&processes, None, &roots).is_empty());
    }

    #[test]
    fn this_process_is_listed_on_linux() {
        let own = rustix::process::getpid();
        let found = processes().map(|it| it.iter().any(|it| it.member.pid == own));
        assert_eq!(found, cfg!(target_os = "linux").then_some(true));
    }
}
