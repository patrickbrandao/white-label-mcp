//! Proteção das conexões e do log, com o binário real (specs/001 e 010).
//!
//! verify: transport

mod common;

use std::{
    io::{Read, Write, pipe},
    net::{SocketAddr, TcpListener, TcpStream},
    process::{Command, Stdio},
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

/// RAM do processo, em KiB.
fn resident_memory(pid: Pid) -> u64 {
    let pid = pid.as_raw_nonzero().to_string();
    let result = Command::new("ps").args(["-o", "rss=", "-p", &pid]).output();
    let text = String::from_utf8(result.unwrap().stdout).unwrap();
    text.trim().parse().unwrap()
}

/// 001 RF-01: cabeçalhos sem fim são recusados, em vez de ocupar a RAM.
#[tokio::test]
async fn endless_heads_are_refused_without_using_memory() {
    let server = Server::builder(Content::new()).start().await;
    assert!(is_healthy(server.address));
    let before = resident_memory(server.pid());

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
    let used = resident_memory(server.pid()).saturating_sub(before);
    assert!(used < 5 * 1024, "{used} KiB");
}

/// 001 RF-04 e RF-05: o teto se ajusta aos arquivos abertos, e a verificação de
/// saúde continua funcionando com ele atingido.
#[tokio::test]
async fn connections_stay_below_the_open_files_limit() {
    let server = Server::builder(Content::new()).open_files(80).start().await;
    let event = server.wait_event("connection_max_reduced").await;
    assert_eq!(event["level"], "warn");
    assert_eq!(event["configured"], 1000);
    assert_eq!(event["effective"], 16);

    let mut open: Vec<_> = (0..20).map(|_| connect(server.address)).collect();
    assert!(is_healthy(server.address));

    // Além da reserva de loopback, 503, sem um aviso para cada recusa.
    open.extend((0..4).map(|_| connect(server.address)));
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
    // Sem ler o log, a porta precisa ser conhecida antes.
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    let mut process = Command::new(BINARY)
        .env_clear()
        .env("WLM_ROOT", content.path())
        .env("WLM_LISTEN", address.to_string())
        .stdout(Stdio::from(writer))
        .spawn()
        .unwrap();

    let started = Instant::now();
    let mut healthy = false;
    while !healthy && started.elapsed() < Duration::from_secs(5) {
        sleep(Duration::from_millis(10));
        healthy = is_healthy(address);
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
