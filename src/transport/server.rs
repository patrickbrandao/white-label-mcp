//! Laço de conexões HTTP/1.1: limites por conexão e encerramento com prazo.
//!
//! Tudo aqui vale antes do token, porque qualquer um que alcance a porta pode
//! abrir conexões (`specs/001-arquitetura.md`, "Proteção das conexões").

use std::{
    convert::Infallible,
    future::{Future, poll_fn},
    io::{self, IoSlice, Read as _, Write as _},
    mem::MaybeUninit,
    net::{IpAddr, SocketAddr},
    pin::{Pin, pin},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed},
    },
    task::{Context, Poll, ready},
    time::Duration,
};

use axum::{
    Router,
    extract::{ConnectInfo, Request},
};
use hyper::{
    body::{Body, Frame, Incoming, SizeHint},
    rt::{Read, ReadBufCursor, Write},
    server::conn::http1,
    service::{Service, service_fn},
};
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use rustix::net::sockopt::{set_socket_recv_buffer_size, set_socket_send_buffer_size};
use tokio::{
    io::AsyncRead,
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinSet,
    time::{Instant, error::Elapsed, sleep, timeout},
};

use crate::observability::log::{self, Throttle};

/// Linha de requisição e cabeçalhos, somados. É também o tamanho dos buffers de
/// leitura e de escrita de cada conexão; o corpo passa por eles aos pedaços.
const HEAD_MAX: usize = 16 * 1024;
/// Memória do sistema para a resposta ainda não recebida pelo cliente. Fixo
/// porque, por padrão, ele cresce até megabytes por conexão, e o sistema só
/// avisa de espaço livre quando boa parte dele esvazia: um cliente lento, mas
/// ativo, pareceria parado.
const SEND_BUFFER: usize = 64 * 1024;
/// Conexões de loopback aceitas além do teto, para a verificação de saúde.
const LOOPBACK_RESERVE: usize = 8;
/// Recusas por teto atingido que esperam o cliente fechar, ao mesmo tempo. As
/// demais fecham na hora.
const LINGERING_MAX: usize = 16;
/// Espera para o cliente receber o fim da conexão e fechar o lado dele.
const LINGER_TIME: Duration = Duration::from_secs(1);
/// Bytes descartados nessa espera. Cabe a maior requisição aceita, de 1 MiB, e
/// uma recusada por passar um pouco disso.
const LINGER_BYTES: usize = 2 * 1024 * 1024;
/// Memória do sistema para o que chega a uma recusa, que o Linux dobra. Sem o
/// valor fixo, ela cresceria até megabytes.
const LINGER_BUFFER: usize = 64 * 1024;
/// Arquivos abertos que não são conexões do teto: a reserva e as recusas acima,
/// a entrada e as saídas do processo, os do runtime e os do conteúdo em leitura.
const RESERVED_FILES: u64 = 64;
/// Pausa após uma falha ao aceitar conexões, como falta de descritores.
const ACCEPT_RETRY: Duration = Duration::from_millis(200);
/// Intervalo entre avisos repetidos no log.
const WARNING_INTERVAL: Duration = Duration::from_secs(60);
/// Resposta a uma conexão acima do teto.
const OVERLOADED: &[u8] =
    b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nRetry-After: 5\r\nContent-Length: 0\r\n\r\n";

/// Limites do laço de conexões.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Conexões simultâneas, sem contar a reserva de loopback.
    pub connections: usize,
    /// Tempo para o cliente enviar os cabeçalhos de uma requisição, contado da
    /// abertura da conexão ou do fim da resposta anterior.
    pub head_timeout: Duration,
    /// Tempo que uma escrita pode ficar sem progresso.
    pub write_timeout: Duration,
    /// Espera pelas requisições em andamento no encerramento.
    pub grace: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 1000,
            head_timeout: Duration::from_secs(30),
            write_timeout: Duration::from_secs(30),
            grace: Duration::from_secs(10),
        }
    }
}

/// Quantas conexões, até `wanted`, cabem no limite de arquivos abertos do
/// processo. `None` é sem limite.
///
/// `others` são os arquivos que o resto do processo pode abrir, como os das
/// tools. Se forem demais, ficam com metade: um limite baixo não pode deixar o
/// servidor sem conexões por causa de tools que talvez nem existam.
pub fn connections_for(wanted: usize, open_files: Option<u64>, others: u64) -> usize {
    let available = open_files.map_or(u64::MAX, |files| files.saturating_sub(RESERVED_FILES));
    let available = available - others.min(available / 2);
    wanted.min(usize::try_from(available).unwrap_or(usize::MAX).max(1))
}

/// Arquivos que outro laço de conexões ocupa, com o teto `connections`.
pub const fn files_for(connections: usize) -> u64 {
    (connections + LOOPBACK_RESERVE + LINGERING_MAX + 1) as u64
}

/// Cria o par que inicia e observa o encerramento.
pub fn shutdown_channel() -> (ShutdownTrigger, Shutdown) {
    let (sender, receiver) = watch::channel(false);
    (ShutdownTrigger(sender), Shutdown(receiver))
}

/// Inicia o encerramento. Descartar o gatilho também o inicia.
pub struct ShutdownTrigger(watch::Sender<bool>);

impl ShutdownTrigger {
    pub fn start(&self) {
        self.0.send_replace(true);
    }
}

/// Observa o encerramento. Canais sem chamada em andamento devem se fechar
/// assim que [`Shutdown::started`] retornar.
#[derive(Clone)]
pub struct Shutdown(watch::Receiver<bool>);

impl Shutdown {
    pub async fn started(&mut self) {
        // Erro significa que o gatilho foi descartado, o que também encerra.
        let _ = self.0.wait_for(|started| *started).await;
    }
}

/// Atende conexões até o encerramento começar. Então para de aceitar, fecha as
/// conexões sem requisição em andamento e espera até `limits.grace` pelas demais.
///
/// Devolve quantas conexões foram interrompidas por passar do prazo. O endereço
/// do par fica na requisição como `ConnectInfo<SocketAddr>`.
pub async fn serve(
    listener: TcpListener,
    app: Router,
    shutdown: Shutdown,
    limits: Limits,
) -> usize {
    serve_counted(listener, app, shutdown, limits, &AtomicUsize::new(0)).await
}

/// O mesmo que [`serve`]. Mantém em `open` o número de conexões abertas.
pub async fn serve_counted(
    listener: TcpListener,
    app: Router,
    mut shutdown: Shutdown,
    limits: Limits,
    open: &AtomicUsize,
) -> usize {
    let address = listener.local_addr().ok();
    // As conexões aceitas herdam o valor. Sem ele, só a RAM e os prazos pioram.
    let _ = set_socket_send_buffer_size(&listener, SEND_BUFFER);

    let mut connections = JoinSet::new();
    // Não ocupam o teto nem atrasam o encerramento: são interrompidas no fim.
    let mut refused = JoinSet::new();
    let mut accept_warnings = Throttle::new(WARNING_INTERVAL);
    let mut limit_warnings = Throttle::new(WARNING_INTERVAL);
    let mut stopping = pin!({
        let mut shutdown = shutdown.clone();
        async move { shutdown.started().await }
    });
    loop {
        open.store(connections.len(), Relaxed);
        tokio::select! {
            () = &mut stopping => break,
            // Recolhe as conexões encerradas, para o conjunto não crescer.
            Some(_) = connections.join_next() => {}
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => {
                    // As já encerradas não ocupam lugar.
                    while connections.try_join_next().is_some() {}
                    if has_room(connections.len(), limits.connections, &stream, peer) {
                        connections.spawn(handle(stream, peer, app.clone(), shutdown.clone(), limits));
                    } else {
                        refuse(stream, &mut refused);
                        if let Some(skipped) = limit_warnings.pass(std::time::Instant::now()) {
                            log::warn("connection_limit_reached")
                                .field("address", address)
                                .field("limit", limits.connections)
                                .field("skipped", skipped)
                                .emit();
                        }
                    }
                }
                Err(error) => {
                    if let Some(skipped) = accept_warnings.pass(std::time::Instant::now()) {
                        log::warn("accept_failed")
                            .field("error", error.to_string())
                            .field("skipped", skipped)
                            .emit();
                    }
                    tokio::select! {
                        () = shutdown.started() => {}
                        () = sleep(ACCEPT_RETRY) => {}
                    }
                }
            },
        }
    }
    drop(listener);

    let drained = timeout(limits.grace, async {
        while connections.join_next().await.is_some() {}
    });
    if drained.await.is_ok() {
        return 0;
    }
    let interrupted = connections.len();
    connections.shutdown().await;
    interrupted
}

/// Se cabe mais uma conexão além das `open` abertas. Só a própria máquina usa a
/// reserva.
fn has_room(open: usize, limit: usize, stream: &TcpStream, peer: SocketAddr) -> bool {
    open < limit
        || (open < limit.saturating_add(LOOPBACK_RESERVE)
            && is_same_host(peer.ip(), stream.local_addr().ok().map(|local| local.ip())))
}

/// Loopback ou, quando o servidor escuta em um endereço específico, o próprio
/// endereço: é assim que a verificação de saúde chega nesse caso.
fn is_same_host(peer: IpAddr, local: Option<IpAddr>) -> bool {
    peer.to_canonical().is_loopback() || Some(peer) == local
}

/// Responde 503 sem esperar pela requisição.
///
/// Se ela chegar depois de a conexão fechar, e pela rede é o comum, o sistema
/// responde com um erro, que pode esconder o 503 do cliente. Por isso a recusa
/// espera em `lingering` que ele feche. Sem lugar ali, fecha na hora.
fn refuse(stream: TcpStream, lingering: &mut JoinSet<Result<(), Elapsed>>) {
    // Continua sem bloqueio. Falhas daqui são do cliente, que já saiu.
    let Ok(mut stream) = stream.into_std() else {
        return;
    };
    if stream.write_all(OVERLOADED).is_err() || stream.shutdown(std::net::Shutdown::Write).is_err()
    {
        return;
    }
    while lingering.try_join_next().is_some() {}
    if lingering.len() < LINGERING_MAX {
        let _ = set_socket_recv_buffer_size(&stream, LINGER_BUFFER);
        if let Ok(mut stream) = TcpStream::from_std(stream) {
            lingering.spawn(timeout(LINGER_TIME, async move {
                let mut left = LINGER_BYTES;
                poll_fn(|cx| poll_discard(&mut stream, cx, &mut left)).await;
            }));
        }
    } else {
        // Ao menos o que já chegou não causa o erro.
        let _ = stream.read(&mut [0; 4096]);
    }
}

/// Descarta o que chega, até o cliente fechar ou `left` bytes.
fn poll_discard(stream: &mut TcpStream, cx: &mut Context<'_>, left: &mut usize) -> Poll<()> {
    let mut discarded = [MaybeUninit::uninit(); 4096];
    while *left > 0 {
        let mut buffer = tokio::io::ReadBuf::uninit(&mut discarded);
        let result = ready!(Pin::new(&mut *stream).poll_read(cx, &mut buffer));
        if result.is_err() || buffer.filled().is_empty() {
            break;
        }
        *left = left.saturating_sub(buffer.filled().len());
    }
    Poll::Ready(())
}

async fn handle(
    stream: TcpStream,
    peer: SocketAddr,
    app: Router,
    mut shutdown: Shutdown,
    limits: Limits,
) {
    // Só melhora a latência; a conexão funciona sem isso.
    let _ = stream.set_nodelay(true);

    let activity = Arc::new(Activity::default());
    let app = TowerToHyperService::new(app);
    let service = service_fn(|request: hyper::Request<Incoming>| {
        let in_progress = InProgress::start(activity.clone());
        let mut request: Request<Incoming> = request;
        request.extensions_mut().insert(ConnectInfo(peer));
        let response = app.call(request);
        async move {
            let response = response.await.unwrap_or_else(|never| match never {});
            Ok::<_, Infallible>(response.map(|body| TrackedBody {
                body,
                _in_progress: in_progress,
            }))
        }
    });
    let io = MonitoredIo {
        io: TokioIo::new(stream),
        activity: activity.clone(),
        left: LINGER_BYTES,
    };
    let mut connection = pin!(
        http1::Builder::new()
            .max_header_size(HEAD_MAX)
            .max_buf_size(HEAD_MAX)
            // O prazo é contado abaixo: o do hyper também corre enquanto o fim
            // de uma resposta longa ainda está sendo enviado.
            .header_read_timeout(None)
            .serve_connection(io, service)
    );

    let mut started = pin!(shutdown.started());
    let mut stopping = false;
    let mut waiting = activity.waiting();
    let mut deadline = pin!(sleep(limits.head_timeout));
    poll_fn(|cx| {
        if !stopping && started.as_mut().poll(cx).is_ready() {
            stopping = true;
            connection.as_mut().graceful_shutdown();
        }
        // Erros daqui são do cliente, como conexão interrompida ou HTTP inválido.
        if connection.as_mut().poll(cx).is_ready() {
            return Poll::Ready(());
        }
        let current = activity.waiting();
        let limit = match current {
            Waiting::Service => return Poll::Pending,
            // Sem os cabeçalhos completos, não há requisição a esperar.
            Waiting::Head { .. } | Waiting::Close if stopping => return Poll::Ready(()),
            Waiting::Close => LINGER_TIME,
            Waiting::Head { .. } => limits.head_timeout,
            Waiting::Write { .. } => limits.write_timeout,
        };
        if waiting != current {
            waiting = current;
            deadline.as_mut().reset(Instant::now() + limit);
        }
        deadline.as_mut().poll(cx)
    })
    .await;
}

/// Pelo que uma conexão espera. Um valor diferente do anterior é progresso, e o
/// prazo recomeça.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Waiting {
    /// Pelo servidor ou pelo corpo da requisição. Inclui um canal de avisos sem
    /// nada a enviar.
    Service,
    /// Pelos cabeçalhos da próxima requisição.
    Head { requests: u32 },
    /// Pelo cliente, que não lê o que já foi enviado.
    Write { writes: u32 },
    /// Pelo cliente, que ainda não fechou o lado dele.
    Close,
}

/// O que acontece em uma conexão. Só a tarefa dela lê e escreve; os atômicos
/// existem porque o hyper fica com a posse do socket e do serviço.
#[derive(Default)]
struct Activity {
    in_progress: AtomicBool,
    requests: AtomicU32,
    write_blocked: AtomicBool,
    writes: AtomicU32,
    closing: AtomicBool,
}

impl Activity {
    fn waiting(&self) -> Waiting {
        if self.closing.load(Relaxed) {
            Waiting::Close
        } else if self.write_blocked.load(Relaxed) {
            Waiting::Write {
                writes: self.writes.load(Relaxed),
            }
        } else if self.in_progress.load(Relaxed) {
            Waiting::Service
        } else {
            Waiting::Head {
                requests: self.requests.load(Relaxed),
            }
        }
    }

    /// Anota o resultado de uma escrita e o devolve.
    fn record_write(&self, result: Poll<io::Result<usize>>) -> Poll<io::Result<usize>> {
        self.write_blocked.store(result.is_pending(), Relaxed);
        if result.is_ready() {
            self.writes.fetch_add(1, Relaxed);
        }
        result
    }
}

/// Requisição em andamento: dos cabeçalhos completos até o fim da resposta.
struct InProgress(Arc<Activity>);

impl InProgress {
    fn start(activity: Arc<Activity>) -> Self {
        activity.in_progress.store(true, Relaxed);
        activity.requests.fetch_add(1, Relaxed);
        Self(activity)
    }
}

impl Drop for InProgress {
    fn drop(&mut self) {
        self.0.in_progress.store(false, Relaxed);
    }
}

/// Corpo da resposta. O hyper o descarta assim que o entrega por inteiro.
struct TrackedBody {
    body: axum::body::Body,
    _in_progress: InProgress,
}

impl Body for TrackedBody {
    type Data = <axum::body::Body as Body>::Data;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// Socket que anota o andamento das escritas e do fechamento.
struct MonitoredIo {
    io: TokioIo<TcpStream>,
    activity: Arc<Activity>,
    /// Bytes que ainda pode descartar ao fechar.
    left: usize,
}

impl Read for MonitoredIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buffer)
    }
}

impl Write for MonitoredIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.io).poll_write(cx, bytes);
        self.activity.record_write(result)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffers: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.io).poll_write_vectored(cx, buffers);
        self.activity.record_write(result)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.activity.closing.load(Relaxed) {
            ready!(Pin::new(&mut self.io).poll_shutdown(cx))?;
            self.activity.closing.store(true, Relaxed);
        }
        // Pelo mesmo motivo de `refuse`: o resto de uma requisição recusada pela
        // metade, como a do 401 ou do 413, esconderia a resposta.
        let Self { io, left, .. } = &mut *self;
        poll_discard(io.inner_mut(), cx, left).map(Ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::DefaultBodyLimit,
        routing::{get, post},
    };
    use hyper::body::Bytes;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::mpsc,
        task::JoinHandle,
    };

    const LIMIT: Duration = Duration::from_secs(5);

    async fn start(
        app: Router,
        limits: Limits,
    ) -> (SocketAddr, ShutdownTrigger, JoinHandle<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (trigger, shutdown) = shutdown_channel();
        let server = tokio::spawn(serve(listener, app, shutdown, limits));
        (address, trigger, server)
    }

    async fn request(stream: &mut TcpStream, path: &str) {
        let text = format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n");
        stream.write_all(text.as_bytes()).await.unwrap();
    }

    /// Lê até o fim do texto esperado, sem depender do fim da conexão.
    async fn read_until(stream: &mut TcpStream, end: &str) -> String {
        let mut answer = Vec::new();
        while !answer.ends_with(end.as_bytes()) {
            let read = timeout(LIMIT, stream.read_buf(&mut answer)).await;
            assert!(read.unwrap().unwrap() > 0, "conexão fechada antes do fim");
        }
        String::from_utf8(answer).unwrap()
    }

    #[tokio::test]
    async fn healthz_answers_200_and_idle_connection_closes_on_shutdown() {
        let (address, trigger, server) = start(crate::transport::router(), Limits::default()).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        // Duas vezes na mesma conexão, para cobrir o reaproveitamento.
        for _ in 0..2 {
            request(&mut stream, "/healthz").await;
            let answer = read_until(&mut stream, "ok\n").await;
            assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        }

        trigger.start();
        let closed = timeout(LIMIT, stream.read(&mut [0; 16])).await;
        assert_eq!(closed.unwrap().unwrap(), 0);
        assert_eq!(server.await.unwrap(), 0);
    }

    #[tokio::test]
    async fn request_beyond_the_grace_period_is_interrupted() {
        let (started, mut has_started) = mpsc::channel::<()>(1);
        let app = Router::new().route(
            "/forever",
            get(move || async move {
                started.send(()).await.unwrap();
                std::future::pending::<()>().await;
            }),
        );
        let limits = Limits {
            grace: Duration::from_millis(50),
            ..Limits::default()
        };
        let (address, trigger, server) = start(app, limits).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        request(&mut stream, "/forever").await;
        has_started.recv().await.unwrap();

        trigger.start();
        assert_eq!(timeout(LIMIT, server).await.unwrap().unwrap(), 1);
    }

    #[tokio::test]
    async fn panic_in_a_request_does_not_stop_the_server() {
        async fn fail() {
            panic!("falha proposital do teste");
        }
        let app = crate::transport::router().route("/panic", get(fail));
        let (address, _trigger, _server) = start(app, Limits::default()).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        request(&mut stream, "/panic").await;
        let mut rest = Vec::new();
        let _ = timeout(LIMIT, stream.read_to_end(&mut rest)).await.unwrap();
        assert!(rest.is_empty());

        let mut stream = TcpStream::connect(address).await.unwrap();
        request(&mut stream, "/healthz").await;
        read_until(&mut stream, "ok\n").await;
    }

    #[tokio::test]
    async fn handlers_receive_the_peer_address() {
        let app = Router::new().route(
            "/peer",
            get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { format!("{peer}\n") }),
        );
        let (address, _trigger, _server) = start(app, Limits::default()).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        request(&mut stream, "/peer").await;
        let expected = format!("\r\n\r\n{}\n", stream.local_addr().unwrap());
        read_until(&mut stream, &expected).await;
    }

    /// Lê até a conexão se fechar, com ou sem erro.
    async fn read_to_close(stream: &mut TcpStream) -> String {
        let mut answer = Vec::new();
        let _ = timeout(LIMIT, stream.read_to_end(&mut answer))
            .await
            .expect("a conexão continuou aberta");
        String::from_utf8(answer).unwrap()
    }

    /// Requisição a `/healthz` cuja linha inicial e cabeçalhos somam `size`.
    fn head_of(size: usize) -> String {
        let (start, end) = ("GET /healthz HTTP/1.1\r\nHost: x\r\nX: ", "\r\n\r\n");
        format!("{start}{}{end}", "a".repeat(size - start.len() - end.len()))
    }

    #[tokio::test]
    async fn head_is_limited_to_16_kib() {
        let (address, _trigger, _server) =
            start(crate::transport::router(), Limits::default()).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream
            .write_all(head_of(HEAD_MAX).as_bytes())
            .await
            .unwrap();
        let answer = read_until(&mut stream, "ok\n").await;
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");

        // Completo, um byte acima, e incompleto.
        let complete = head_of(HEAD_MAX + 1);
        for text in [&complete[..], &complete[..HEAD_MAX]] {
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream.write_all(text.as_bytes()).await.unwrap();
            let answer = read_to_close(&mut stream).await;
            assert!(answer.starts_with("HTTP/1.1 431 "), "{answer}");
        }
    }

    #[tokio::test]
    async fn early_answer_reaches_a_client_still_sending() {
        // Responde sem ler o corpo e fecha, como nas recusas 401, 408 e 413.
        let refusal = ([("connection", "close")], "refused\n");
        let app = Router::new().route("/", post(move || async move { refusal }));
        let (address, trigger, server) = start(app, Limits::default()).await;
        let body = format!("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: {HEAD_MAX}\r\n\r\n");
        // O segundo, para o 431.
        for (first, status) in [(body, "200"), (head_of(HEAD_MAX + 1), "431")] {
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream.write_all(first.as_bytes()).await.unwrap();
            for _ in 0..2 {
                sleep(Duration::from_millis(20)).await;
                stream.write_all(&[b'a'; HEAD_MAX / 2]).await.unwrap();
            }
            let mut answer = String::new();
            stream.read_to_string(&mut answer).await.unwrap();
            assert!(
                answer.starts_with(&format!("HTTP/1.1 {status} ")),
                "{answer}"
            );
        }

        // Quem não fecha perde a conexão no prazo, ou já no encerramento.
        for stops in [false, true] {
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream.write_all(b"X\r\n\r\n").await.unwrap();
            assert!(
                read_to_close(&mut stream)
                    .await
                    .starts_with("HTTP/1.1 400 ")
            );
            let started = Instant::now();
            if stops {
                trigger.start();
            }
            while stream.write_all(b"a").await.is_ok() {
                assert!(started.elapsed() < LIMIT, "a conexão continuou aberta");
                sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(started.elapsed() < LINGER_TIME / 2, stops);
        }
        assert_eq!(server.await.unwrap(), 0);
    }

    #[tokio::test]
    async fn body_of_1_mib_is_accepted() {
        const SIZE: usize = 1024 * 1024;
        let app = Router::new().route(
            "/size",
            post(|body: Bytes| async move { format!("{}\n", body.len()) })
                .layer(DefaultBodyLimit::max(SIZE)),
        );
        let (address, _trigger, _server) = start(app, Limits::default()).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        let head = format!("POST /size HTTP/1.1\r\nHost: x\r\nContent-Length: {SIZE}\r\n\r\n");
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&vec![b'a'; SIZE]).await.unwrap();
        read_until(&mut stream, "\r\n\r\n1048576\n").await;
    }

    #[tokio::test]
    async fn incomplete_head_has_a_deadline_that_new_bytes_do_not_extend() {
        let limits = Limits {
            head_timeout: Duration::from_millis(300),
            ..Limits::default()
        };
        let (address, _trigger, _server) = start(crate::transport::router(), limits).await;

        // Sem nenhum byte, e depois de uma requisição atendida.
        let mut silent = TcpStream::connect(address).await.unwrap();
        assert_eq!(read_to_close(&mut silent).await, "");
        let mut idle = TcpStream::connect(address).await.unwrap();
        request(&mut idle, "/healthz").await;
        assert!(read_to_close(&mut idle).await.ends_with("ok\n"));

        let mut slow = TcpStream::connect(address).await.unwrap();
        slow.write_all(b"GET /healthz HTTP/1.1\r\nX: ")
            .await
            .unwrap();
        let started = Instant::now();
        while slow.write_all(b"a").await.is_ok() {
            assert!(started.elapsed() < LIMIT, "a conexão continuou aberta");
            sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn client_that_does_not_read_is_disconnected() {
        let limits = Limits {
            write_timeout: Duration::from_millis(200),
            ..Limits::default()
        };
        let (address, _trigger, _server) = start(crate::transport::router(), limits).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        let flood = async { while request_ok(&mut stream).await {} };
        timeout(LIMIT, flood)
            .await
            .expect("a conexão continuou aberta");
    }

    async fn request_ok(stream: &mut TcpStream) -> bool {
        let text = b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n";
        stream.write_all(text).await.is_ok()
    }

    #[tokio::test]
    async fn slow_reader_that_makes_progress_gets_the_whole_response() {
        const SIZE: usize = 2 * 1024 * 1024;
        // Um único pedaço: o hyper já terminou de produzir a resposta, e ainda
        // falta enviar quase toda ela.
        let app = Router::new().route("/long", get(|| async { vec![b'a'; SIZE] }));
        let limits = Limits {
            head_timeout: Duration::from_millis(500),
            write_timeout: Duration::from_millis(500),
            ..Limits::default()
        };
        let (address, _trigger, _server) = start(app, limits).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        request(&mut stream, "/long").await;

        let started = Instant::now();
        let mut buffer = vec![0; 64 * 1024];
        let mut received = 0;
        while received < SIZE {
            let read = stream.read(&mut buffer).await.unwrap();
            assert!(read > 0, "resposta cortada em {received} bytes");
            received += read;
            sleep(Duration::from_millis(50)).await;
        }
        assert!(started.elapsed() > 2 * limits.write_timeout);
    }

    /// Corpo que envia o que chega pelo canal, como uma conexão SSE.
    struct Channel(mpsc::Receiver<&'static str>);

    impl Body for Channel {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
            let text = ready!(self.0.poll_recv(cx));
            Poll::Ready(text.map(|text| Ok(Frame::data(Bytes::from_static(text.as_bytes())))))
        }
    }

    #[tokio::test]
    async fn stream_without_events_is_not_a_stalled_write() {
        let (events, receiver) = mpsc::channel(1);
        let receiver = Arc::new(std::sync::Mutex::new(Some(receiver)));
        let app = Router::new().route(
            "/events",
            get(|| async move {
                let receiver = receiver.lock().unwrap().take().unwrap();
                axum::body::Body::new(Channel(receiver))
            }),
        );
        let limits = Limits {
            head_timeout: Duration::from_millis(50),
            write_timeout: Duration::from_millis(50),
            ..Limits::default()
        };
        let (address, _trigger, _server) = start(app, limits).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        request(&mut stream, "/events").await;
        for text in ["first", "second"] {
            sleep(4 * limits.write_timeout).await;
            events.send(text).await.unwrap();
            read_until(&mut stream, &format!("{text}\r\n")).await;
        }
    }

    #[tokio::test]
    async fn shutdown_closes_incomplete_heads_at_once() {
        let (address, trigger, server) = start(crate::transport::router(), Limits::default()).await;
        let partial = b"GET /healthz HTTP/1.1\r\nX: ";
        let mut first = TcpStream::connect(address).await.unwrap();
        first.write_all(partial).await.unwrap();
        // O início da segunda requisição chega junto com a primeira.
        let mut second = TcpStream::connect(address).await.unwrap();
        let text = [head_of(100).as_bytes(), partial].concat();
        second.write_all(&text).await.unwrap();
        read_until(&mut second, "ok\n").await;

        let started = Instant::now();
        trigger.start();
        assert_eq!(server.await.unwrap(), 0);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(read_to_close(&mut first).await, "");
        assert_eq!(read_to_close(&mut second).await, "");
    }

    #[tokio::test]
    async fn connection_above_the_limit_gets_503_until_another_one_closes() {
        let limits = Limits {
            connections: 1,
            ..Limits::default()
        };
        let (address, _trigger, _server) = start(crate::transport::router(), limits).await;
        let mut open = Vec::new();
        for _ in 0..1 + LOOPBACK_RESERVE {
            let mut stream = TcpStream::connect(address).await.unwrap();
            request(&mut stream, "/healthz").await;
            read_until(&mut stream, "ok\n").await;
            open.push(stream);
        }
        let mut refused = TcpStream::connect(address).await.unwrap();
        let answer = read_to_close(&mut refused).await;
        assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
        assert!(answer.contains("\r\nRetry-After: 5\r\n"), "{answer}");

        open.pop();
        let started = Instant::now();
        loop {
            let mut stream = TcpStream::connect(address).await.unwrap();
            let _ = request_ok(&mut stream).await;
            let mut status = [0; 12];
            let read = timeout(LIMIT, stream.read_exact(&mut status))
                .await
                .unwrap();
            if read.is_ok() && &status == b"HTTP/1.1 200" {
                break;
            }
            assert!(started.elapsed() < LIMIT, "o lugar não foi liberado");
        }
    }

    /// Recusa `count` conexões. Devolve os clientes, que não enviaram nada.
    async fn refuse_all(
        count: usize,
        lingering: &mut JoinSet<Result<(), Elapsed>>,
    ) -> Vec<TcpStream> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut clients = Vec::new();
        for _ in 0..count {
            clients.push(TcpStream::connect(address).await.unwrap());
            refuse(listener.accept().await.unwrap().0, lingering);
        }
        clients
    }

    #[tokio::test]
    async fn few_refusals_wait_for_the_client_and_not_for_long() {
        let mut lingering = JoinSet::new();
        let started = Instant::now();
        let mut clients = refuse_all(LINGERING_MAX + 5, &mut lingering).await;
        assert_eq!(lingering.len(), LINGERING_MAX);
        for client in &mut clients {
            let answer = read_to_close(client).await;
            assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
        }

        // Um cliente fecha, outro envia sem parar, e os demais não fazem nada.
        drop(clients.remove(0));
        assert_eq!(lingering.join_next().await.unwrap().unwrap(), Ok(()));
        let flood = vec![b'a'; 2 * LINGER_BYTES];
        let _ = clients[0].write_all(&flood).await;
        assert_eq!(lingering.join_next().await.unwrap().unwrap(), Ok(()));
        while let Some(end) = lingering.join_next().await {
            assert!(end.unwrap().is_err());
            assert!(started.elapsed() >= LINGER_TIME);
        }
        assert!(started.elapsed() < LIMIT, "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn refusals_do_not_delay_the_shutdown() {
        let limits = Limits {
            connections: 0,
            ..Limits::default()
        };
        let (address, trigger, server) = start(Router::new(), limits).await;
        let mut clients = Vec::new();
        for _ in 0..LOOPBACK_RESERVE + 1 {
            clients.push(TcpStream::connect(address).await.unwrap());
        }
        let started = Instant::now();
        let answer = read_to_close(clients.last_mut().unwrap()).await;
        assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
        trigger.start();
        assert_eq!(server.await.unwrap(), 0);
        assert!(started.elapsed() < LINGER_TIME, "{:?}", started.elapsed());
    }

    #[test]
    fn only_the_same_host_uses_the_reserve() {
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        for peer in ["127.0.0.1", "127.8.8.8", "::1", "::ffff:127.0.0.1"] {
            assert!(is_same_host(ip(peer), None));
        }
        assert!(is_same_host(ip("10.0.0.5"), Some(ip("10.0.0.5"))));
        assert!(!is_same_host(ip("10.0.0.6"), Some(ip("10.0.0.5"))));
        assert!(!is_same_host(ip("10.0.0.6"), None));
    }

    #[test]
    fn open_files_limit_the_connections() {
        assert_eq!(connections_for(1000, None, 400), 1000);
        assert_eq!(connections_for(1000, Some(4096), 400), 1000);
        assert_eq!(connections_for(1000, Some(1464), 400), 1000);
        assert_eq!(connections_for(1000, Some(1463), 400), 999);
        assert_eq!(connections_for(1000, Some(1063), 0), 999);
        // Os demais ficam, no máximo, com metade.
        assert_eq!(connections_for(1000, Some(264), 400), 100);
        assert_eq!(connections_for(1000, Some(10), 400), 1);
    }

    #[tokio::test]
    async fn dropping_the_trigger_starts_the_shutdown() {
        let (_address, trigger, server) = start(Router::new(), Limits::default()).await;
        drop(trigger);
        assert_eq!(timeout(LIMIT, server).await.unwrap().unwrap(), 0);
    }
}
