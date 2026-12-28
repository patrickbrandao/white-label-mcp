//! Proteção das conexões e do log, com o binário real (specs/001 e 010).
//!
//! verify: transport

mod common;

use std::{
    io::{Read, Write, pipe},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

use common::{Content, LIMIT, Pid, Server, Signal};

const BINARY: &str = env!("CARGO_BIN_EXE_white-label-mcp");
const REQUEST: &[u8] = b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n";

fn connect(address: SocketAddr) -> TcpStream {
    let stream = TcpStream::connect_timeout(&address, LIMIT).unwrap();
    stream.set_read_timeout(Some(LIMIT)).unwrap();
    stream.set_write_timeout(Some(LIMIT)).unwrap();
    stream
}

/// Os primeiros bytes da resposta: versão e código.
fn status(stream: &mut TcpStream) -> String {
    let mut status = [0; 12];
    stream.read_exact(&mut status).unwrap();
    String::from_utf8(status.to_vec()).unwrap()
}

fn is_healthy(address: SocketAddr) -> bool {
    let result = Command::new(BINARY)
        .arg("healthcheck")
        .env_clear()
        .env("WLM_LISTEN", address.to_string())
        .output()
        .unwrap();
    result.status.success()
}

/// 001 RF-01: cabeçalhos sem fim são recusados, em vez de ocupar a RAM.
#[tokio::test]
async fn endless_heads_are_refused_without_using_memory() {
    let server = Server::builder(Content::new()).start().await;
    assert!(is_healthy(server.address));
    let before = server.resident_memory();

    let flood = [b"GET / HTTP/1.1\r\nA: ".as_slice(), &[b'a'; 400 * 1024]].concat();
    let mut open = Vec::new();
    for _ in 0..50 {
        let mut stream = connect(server.address);
        // O servidor pode fechar antes de receber tudo.
        let _ = stream.write_all(&flood);
        open.push(stream);
    }
    // Pouco acima do limite, a recusa chega ao cliente.
    let mut stream = connect(server.address);
    stream.write_all(&flood[..17 * 1024]).unwrap();
    assert_eq!(status(&mut stream), "HTTP/1.1 431");

    // Sem o limite, seriam 20 MiB.
    let used = server.resident_memory().saturating_sub(before);
    assert!(used < 5 * 1024, "{used} KiB");
}

/// 001 RF-04 e RF-05: o teto se ajusta aos arquivos abertos, e a verificação de
/// saúde continua funcionando com ele atingido.
#[tokio::test]
async fn connections_stay_below_the_open_files_limit() {
    // 64 do servidor, 4 da única tool e 16 conexões.
    let builder = Server::builder(Content::new()).env("WLM_TOOL_MAX_TOTAL", "1");
    let server = builder.open_files(84).start().await;
    let event = server.wait_event("connection_max_reduced").await;
    assert_eq!(event["level"], "warn");
    assert_eq!(event["configured"], 1000);
    assert_eq!(event["effective"], 16);

    let mut open: Vec<_> = (0..20).map(|_| connect(server.address)).collect();
    assert!(is_healthy(server.address));

    // As 4 que faltam para encher a reserva de loopback. A da verificação de saúde
    // pode ainda ocupar uma vaga por um instante, e por isso cada uma se confirma.
    let started = Instant::now();
    while open.len() < 24 {
        assert!(started.elapsed() < LIMIT, "a vaga não foi liberada");
        let mut stream = connect(server.address);
        stream.write_all(REQUEST).unwrap();
        if status(&mut stream) == "HTTP/1.1 200" {
            open.push(stream);
        }
    }

    // Além dela, 503, sem um aviso para cada recusa. As primeiras 16 esperam o
    // cliente fechar e também cabem no limite.
    open.extend((0..16).map(|_| connect(server.address)));
    for _ in 0..100 {
        assert_eq!(status(&mut connect(server.address)), "HTTP/1.1 503");
    }
    drop(open);
    let started = Instant::now();
    while !is_healthy(server.address) {
        assert!(started.elapsed() < LIMIT, "as conexões não foram liberadas");
    }

    let exit = server.stop().await;
    let count = |name: &str| exit.logs.iter().filter(|e| e["event"] == name).count();
    assert_eq!(exit.event("connection_limit_reached")["limit"], 16);
    assert_eq!(count("connection_limit_reached"), 1);
    assert_eq!(count("accept_failed"), 0);
}

/// 003: `WLM_CONNECTION_MAX` chega ao laço de conexões.
#[tokio::test]
async fn connection_limit_comes_from_the_configuration() {
    let server = Server::builder(Content::new())
        .env("WLM_CONNECTION_MAX", "1")
        .start()
        .await;
    // Uma, mais as 8 da reserva de loopback.
    let mut open = Vec::new();
    for _ in 0..9 {
        let mut stream = connect(server.address);
        stream.write_all(REQUEST).unwrap();
        assert_eq!(status(&mut stream), "HTTP/1.1 200");
        open.push(stream);
    }
    assert_eq!(status(&mut connect(server.address)), "HTTP/1.1 503");
}

/// 001 RF-04: pela rede, a requisição chega depois de o servidor aceitar a
/// conexão. O 503 não pode se perder por isso, em nenhuma das duas portas.
#[tokio::test]
async fn refusal_reaches_a_client_that_sends_late() {
    let server = Server::builder(Content::new())
        .env("WLM_CONNECTION_MAX", "1")
        .env("WLM_METRICS_LISTEN", "127.0.0.1:0")
        .start()
        .await;
    let event = server.wait_event("metrics_listening").await;
    let metrics = event["address"].as_str().unwrap().parse().unwrap();
    // Os tetos, mais as 8 da reserva de loopback.
    for (address, limit) in [(server.address, 1), (metrics, 8)] {
        let _open: Vec<_> = (0..limit + 8).map(|_| connect(address)).collect();
        let started = Instant::now();
        let mut clients: Vec<_> = (0..10).map(|_| connect(address)).collect();
        for delay in [20, 50] {
            sleep(Duration::from_millis(delay).saturating_sub(started.elapsed()));
            // Aos poucos, como um corpo que segue os cabeçalhos.
            for stream in &mut clients {
                stream.write_all(REQUEST).unwrap();
            }
        }
        for mut stream in clients {
            let mut answer = String::new();
            stream.read_to_string(&mut answer).unwrap();
            assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
        }
    }
}

/// Endereço de loopback para um servidor que não pode informar a porta no log.
/// No Linux, só deste processo de testes: é por ele que [`listening`] encontra a
/// porta. O macOS só tem o 127.0.0.1.
fn own_loopback() -> Ipv4Addr {
    if cfg!(target_os = "linux") {
        // Os identificadores de processo têm até 22 bits.
        Ipv4Addr::from(0x7f80_0000 | std::process::id())
    } else {
        Ipv4Addr::LOCALHOST
    }
}

/// Onde o processo escuta, segundo o sistema, ou `None` se ainda não escuta.
/// `ip` é o de [`own_loopback`]. Escolher a porta antes de iniciar o servidor não
/// serve: até ele escutar, outro processo pode tomá-la.
fn listening(process: &Child, ip: Ipv4Addr) -> Option<SocketAddr> {
    if cfg!(target_os = "linux") {
        // O servidor esconde os próprios arquivos, e a tabela não diz de quem é
        // cada linha: endereço local, remoto e estado, em que 0A é a escuta.
        let table = std::fs::read_to_string("/proc/net/tcp").unwrap();
        let own = format!("{:08X}", u32::from_ne_bytes(ip.octets()));
        return table.lines().find_map(|line| {
            let mut fields = line.split_whitespace().skip(1);
            let (address, port) = fields.next()?.split_once(':')?;
            let port = u16::from_str_radix(port, 16).ok()?;
            let found = address == own && fields.nth(1) == Some("0A");
            found.then(|| (ip, port).into())
        });
    }
    let result = Command::new("/usr/sbin/lsof")
        .args(["-nP", "-a", "-iTCP", "-sTCP:LISTEN", "-Fn", "-p"])
        .arg(process.id().to_string())
        .output()
        .unwrap();
    let text = String::from_utf8(result.stdout).unwrap();
    let address = text.lines().find_map(|line| line.strip_prefix('n'))?;
    Some(address.parse().unwrap())
}

/// 001, encerramento, e 010 RF-20: com a saída cheia e sem leitor, o servidor
/// atende e encerra.
#[tokio::test]
async fn unread_log_blocks_neither_the_service_nor_the_exit() {
    let (reader, mut writer) = pipe().unwrap();
    rustix::io::ioctl_fionbio(&writer, true).unwrap();
    // Aos poucos, para não sobrar espaço nem para uma linha.
    for size in [4096, 1] {
        while writer.write(&vec![b' '; size]).is_ok() {}
    }
    rustix::io::ioctl_fionbio(&writer, false).unwrap();

    let content = Content::new();
    let ip = own_loopback();
    let mut process = Command::new(BINARY)
        .env_clear()
        .env("WLM_ROOT", content.path())
        .env("WLM_LISTEN", format!("{ip}:0"))
        .stdout(Stdio::from(writer))
        .spawn()
        .unwrap();

    let started = Instant::now();
    let mut healthy = false;
    while !healthy && started.elapsed() < Duration::from_secs(5) {
        sleep(Duration::from_millis(10));
        healthy = listening(&process, ip).is_some_and(is_healthy);
    }

    let stopping = Instant::now();
    rustix::process::kill_process(Pid::from_child(&process), Signal::TERM).unwrap();
    let mut status = None;
    while status.is_none() && stopping.elapsed() < Duration::from_secs(5) {
        sleep(Duration::from_millis(10));
        status = process.try_wait().unwrap();
    }
    // Antes de conferir, para uma falha não deixar o processo.
    let _ = process.kill();
    let _ = process.wait();
    drop(reader);
    assert!(healthy, "o servidor não atendeu");
    assert_eq!(status.expect("o servidor não encerrou").code(), Some(0));
}
