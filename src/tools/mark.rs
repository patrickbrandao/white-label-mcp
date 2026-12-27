//! Marca que liga cada processo à tool que o criou, mesmo depois de ele deixar o
//! grupo, a sessão e o pai. Só no Linux.
//!
//! A marca é o limite flexível `RLIMIT_RTTIME`, que só tem efeito em processos de
//! tempo real. O servidor o troca no próprio processo antes de criar cada tool.
//! Os descendentes o herdam desde o primeiro instante, e ele sobrevive a
//! `setsid`, a `env -i` e a programas que reescrevem o próprio ambiente. Uma
//! variável não teria essas garantias e apareceria para a tool.

use rustix::process::Pid;
#[cfg(target_os = "linux")]
use rustix::process::{Resource, Rlimit, getpid, getrlimit, setrlimit};

/// Bits do número da tool. Antes deles vem o número do servidor, para que os
/// processos de um servidor iniciado por uma tool não se confundam com os deste.
const ID_BITS: u32 = 36;
/// Mantém o valor alto, sem efeito prático, e abaixo de "sem limite".
const BASE: u64 = 1 << 61;

fn encode(server: Pid, id: u64) -> u64 {
    let server = u64::from(server.as_raw_pid().unsigned_abs());
    BASE | (server << ID_BITS) | (id & ((1 << ID_BITS) - 1))
}

/// Marca os próximos processos criados por este. Se o sistema recusar, eles ficam
/// sem marca, e os que se soltarem são encerrados pela varredura.
#[cfg(target_os = "linux")]
pub fn put(id: u64) {
    let new = Rlimit {
        current: Some(encode(getpid(), id)),
        maximum: getrlimit(Resource::Rttime).maximum,
    };
    let _ = setrlimit(Resource::Rttime, new);
}

#[cfg(not(target_os = "linux"))]
pub fn put(_: u64) {}

/// Número da tool que criou o processo, pelo conteúdo do `limits` dele em
/// `/proc`.
pub fn parse(limits: &str, server: Pid) -> Option<u64> {
    let line = (limits.lines()).find_map(|it| it.strip_prefix("Max realtime timeout"))?;
    let value: u64 = line.split_ascii_whitespace().next()?.parse().ok()?;
    let id = value & ((1 << ID_BITS) - 1);
    (value == encode(server, id)).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_marks_of_this_server_are_read() {
        let [own, other] = [1, 4_194_304].map(|it| Pid::from_raw(it).unwrap());
        let limits = |value: &str| {
            format!(
                "Limit                     Soft Limit           Hard Limit           Units     \n\
                 Max open files            1024                 4096                 files     \n\
                 Max realtime timeout      {value:<20} unlimited            us        \n"
            )
        };
        for server in [own, other] {
            for id in [0, 7, (1 << ID_BITS) - 1] {
                let limits = limits(&encode(server, id).to_string());
                assert_eq!(parse(&limits, server), Some(id));
            }
        }
        assert_eq!(parse(&limits(&encode(other, 7).to_string()), own), None);
        for value in ["unlimited", "0", "200000", ""] {
            assert_eq!(parse(&limits(value), own), None, "{value}");
        }
        assert_eq!(parse("", own), None);
    }
}
