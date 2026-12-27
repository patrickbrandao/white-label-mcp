//! Laço de conexões HTTP/1.1 e encerramento com prazo.

use std::{convert::Infallible, net::SocketAddr, pin::pin, time::Duration};

use axum::{
    Router,
    extract::{ConnectInfo, Request},
};
use hyper::{
    body::Incoming,
    server::conn::http1,
    service::{Service, service_fn},
};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinSet,
    time::{sleep, timeout},
};

use crate::observability::log;

/// Tempo para o cliente enviar os cabeçalhos de uma requisição.
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);
/// Pausa após uma falha ao aceitar conexões, como falta de descritores.
const ACCEPT_RETRY: Duration = Duration::from_millis(200);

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
/// conexões ociosas e espera até `grace` pelas requisições em andamento.
///
/// Devolve quantas conexões foram interrompidas por passar do prazo. O endereço
/// do par fica na requisição como `ConnectInfo<SocketAddr>`.
pub async fn serve(
    listener: TcpListener,
    app: Router,
    mut shutdown: Shutdown,
    grace: Duration,
) -> usize {
    let mut connections = JoinSet::new();
    let mut stopping = pin!({
        let mut shutdown = shutdown.clone();
        async move { shutdown.started().await }
    });
    loop {
        tokio::select! {
            () = &mut stopping => break,
            // Recolhe as conexões encerradas, para o conjunto não crescer.
            Some(_) = connections.join_next() => {}
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => {
                    connections.spawn(handle(stream, peer, app.clone(), shutdown.clone()));
                }
                Err(error) => {
                    log::warn("accept_failed").field("error", error.to_string()).emit();
                    tokio::select! {
                        () = shutdown.started() => {}
                        () = sleep(ACCEPT_RETRY) => {}
                    }
                }
            },
        }
    }
    drop(listener);

    let drained = timeout(grace, async {
        while connections.join_next().await.is_some() {}
    });
    if drained.await.is_ok() {
        return 0;
    }
    let interrupted = connections.len();
    connections.shutdown().await;
    interrupted
}

async fn handle(stream: TcpStream, peer: SocketAddr, app: Router, mut shutdown: Shutdown) {
    // Só melhora a latência; a conexão funciona sem isso.
    let _ = stream.set_nodelay(true);

    let app = TowerToHyperService::new(app);
    let service = service_fn(move |request: hyper::Request<Incoming>| {
        let mut request: Request<Incoming> = request;
        request.extensions_mut().insert(ConnectInfo(peer));
        let response = app.call(request);
        async move { Ok::<_, Infallible>(response.await.unwrap_or_else(|never| match never {})) }
    });
    let mut connection = pin!(
        http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(HEADER_TIMEOUT)
            .serve_connection(TokioIo::new(stream), service)
    );

    // Erros daqui são do cliente, como conexão interrompida ou HTTP inválido.
    tokio::select! {
        _ = connection.as_mut() => return,
        () = shutdown.started() => connection.as_mut().graceful_shutdown(),
    }
    let _ = connection.await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::mpsc,
        task::JoinHandle,
    };

    const LIMIT: Duration = Duration::from_secs(5);

    async fn start(
        app: Router,
        grace: Duration,
    ) -> (SocketAddr, ShutdownTrigger, JoinHandle<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (trigger, shutdown) = shutdown_channel();
        let server = tokio::spawn(serve(listener, app, shutdown, grace));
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
        let (address, trigger, server) = start(crate::transport::router(), LIMIT).await;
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
        let (address, trigger, server) = start(app, Duration::from_millis(50)).await;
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
        let (address, _trigger, _server) = start(app, LIMIT).await;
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
        let (address, _trigger, _server) = start(app, LIMIT).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        request(&mut stream, "/peer").await;
        let expected = format!("\r\n\r\n{}\n", stream.local_addr().unwrap());
        read_until(&mut stream, &expected).await;
    }

    #[tokio::test]
    async fn dropping_the_trigger_starts_the_shutdown() {
        let (_address, trigger, server) = start(Router::new(), LIMIT).await;
        drop(trigger);
        assert_eq!(timeout(LIMIT, server).await.unwrap().unwrap(), 0);
    }
}
