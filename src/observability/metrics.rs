//! Métricas em formato Prometheus, em um endereço próprio (RF-18 e RF-19).
//!
//! Cada requisição custa a procura do método em uma lista curta e três somas
//! atômicas. O resto é lido dos donos só quando `/metrics` é consultado.
//!
//! Nenhum rótulo tem texto do cliente: cada valor novo criaria uma série, na RAM
//! daqui e na do Prometheus.

use std::{
    fmt::Write as _,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

use axum::{Router, http::header, routing::get};

use crate::{
    protocol::Outcome,
    transport::observer::{Ending, Record},
};

/// Métodos com série própria. O último valor reúne o resto: notificações,
/// canais, recusas e rotas que não existem.
const METHODS: [&str; 14] = [
    "initialize",
    "ping",
    "server/discover",
    "tools/list",
    "tools/call",
    "prompts/list",
    "prompts/get",
    "resources/list",
    "resources/read",
    "resources/templates/list",
    "skills/list",
    "skills/get",
    "subscriptions/listen",
    OTHER,
];
const OTHER: &str = "other";

/// Os mesmos valores do campo `result` do log, na ordem de [`result_index`].
const RESULTS: [&str; 6] = [
    "success",
    "tool_error",
    "error",
    "accepted",
    "refused",
    "cancelled",
];

/// Limites das faixas de duração, em microssegundos e como aparecem no rótulo.
/// 20 ms é a meta de latência; as últimas separam as tools.
const BUCKETS: [(u64, &str); 6] = [
    (1_000, "0.001"),
    (5_000, "0.005"),
    (20_000, "0.02"),
    (100_000, "0.1"),
    (1_000_000, "1"),
    (10_000_000, "10"),
];

/// Contadores das requisições, desde o início do processo.
#[derive(Debug, Default)]
pub struct Metrics {
    methods: [MethodCounters; METHODS.len()],
}

#[derive(Debug, Default)]
struct MethodCounters {
    results: [AtomicU64; RESULTS.len()],
    /// Cada duração conta em uma só faixa; a última é a das que passam de todas.
    buckets: [AtomicU64; BUCKETS.len() + 1],
    micros: AtomicU64,
}

/// O que os outros módulos informam a cada consulta.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub tools: ToolStats,
    pub cache_bytes: u64,
    pub cache_items: usize,
    pub cache_idle_releases: u64,
    /// Sessões do Streamable HTTP, das versões com `initialize`.
    pub streamable_sessions: usize,
    /// Conexões do HTTP+SSE, em que a sessão é a própria conexão.
    pub sse_sessions: usize,
    /// Conexões TCP da porta principal, de qualquer tipo.
    pub connections: usize,
}

/// Situação das tools.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToolStats {
    pub running: usize,
    pub queued: usize,
    /// Tempos esgotados desde o início.
    pub timeouts: u64,
}

impl Metrics {
    /// Conta uma requisição terminada.
    pub fn count(&self, record: &Record<'_>) {
        // `method` já vem de um conjunto fixo; a lista daqui é a garantia.
        let known = |method| METHODS.iter().position(|known| *known == method);
        let index = record.method.and_then(known).unwrap_or(METHODS.len() - 1);
        self.methods[index].count(record.result, record.elapsed);
    }

    /// O texto de `/metrics`.
    fn render(&self, now: &Snapshot) -> String {
        let mut page = Page(String::with_capacity(16 * 1024));
        page.describe(
            "wlm_requests_total",
            "counter",
            "Finished requests by MCP method and result.",
        );
        for (method, counters) in METHODS.iter().zip(&self.methods) {
            for (result, count) in RESULTS.iter().zip(&counters.results) {
                let labels = format!("{{method=\"{method}\",result=\"{result}\"}}");
                page.sample("wlm_requests_total", &labels, count.load(Relaxed));
            }
        }
        page.describe(
            "wlm_request_duration_seconds",
            "histogram",
            "Time from the request headers until the response is ready.",
        );
        for (method, counters) in METHODS.iter().zip(&self.methods) {
            counters.render_duration(&mut page, method);
        }

        page.single(
            "wlm_tools_running",
            "gauge",
            "Tool processes running now.",
            now.tools.running as u64,
        );
        page.single(
            "wlm_tools_queued",
            "gauge",
            "Tool calls waiting for a slot.",
            now.tools.queued as u64,
        );
        page.single(
            "wlm_tool_timeouts_total",
            "counter",
            "Tool calls stopped by their time limit.",
            now.tools.timeouts,
        );
        page.single(
            "wlm_cache_bytes",
            "gauge",
            "Bytes of content held in the cache.",
            now.cache_bytes,
        );
        page.single(
            "wlm_cache_items",
            "gauge",
            "Items held in the cache.",
            now.cache_items as u64,
        );
        page.single(
            "wlm_cache_idle_releases_total",
            "counter",
            "Times the content of an idle MCP server was released.",
            now.cache_idle_releases,
        );
        page.describe("wlm_sessions", "gauge", "Open sessions by transport.");
        for (transport, count) in [
            ("streamable-http", now.streamable_sessions),
            ("http+sse", now.sse_sessions),
        ] {
            let labels = format!("{{transport=\"{transport}\"}}");
            page.sample("wlm_sessions", &labels, count as u64);
        }
        page.single(
            "wlm_connections",
            "gauge",
            "Open TCP connections on the main port.",
            now.connections as u64,
        );
        page.0
    }
}

impl MethodCounters {
    fn count(&self, result: Ending, elapsed: Duration) {
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        let bucket = BUCKETS.iter().position(|(limit, _)| micros <= *limit);
        self.results[result_index(result)].fetch_add(1, Relaxed);
        self.buckets[bucket.unwrap_or(BUCKETS.len())].fetch_add(1, Relaxed);
        self.micros.fetch_add(micros, Relaxed);
    }

    /// As faixas do Prometheus são cumulativas, e a última é o total.
    fn render_duration(&self, page: &mut Page, method: &str) {
        let limits = BUCKETS.iter().map(|(_, limit)| *limit).chain(["+Inf"]);
        let mut total = 0;
        for (limit, count) in limits.zip(&self.buckets) {
            total += count.load(Relaxed);
            let labels = format!("{{method=\"{method}\",le=\"{limit}\"}}");
            page.sample("wlm_request_duration_seconds_bucket", &labels, total);
        }
        let labels = format!("{{method=\"{method}\"}}");
        let micros = self.micros.load(Relaxed);
        let seconds = format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000);
        page.sample("wlm_request_duration_seconds_sum", &labels, seconds);
        page.sample("wlm_request_duration_seconds_count", &labels, total);
    }
}

fn result_index(result: Ending) -> usize {
    match result {
        Ending::Answered(Outcome::Success) => 0,
        Ending::Answered(Outcome::ToolError) => 1,
        Ending::Answered(Outcome::Error(_)) => 2,
        Ending::Accepted => 3,
        Ending::Refused(_) => 4,
        Ending::Cancelled => 5,
    }
}

/// Página em construção.
struct Page(String);

impl Page {
    fn describe(&mut self, name: &str, kind: &str, help: &str) {
        // Escrever em uma `String` não falha.
        let _ = write!(self.0, "# HELP {name} {help}\n# TYPE {name} {kind}\n");
    }

    fn sample(&mut self, name: &str, labels: &str, value: impl std::fmt::Display) {
        let _ = writeln!(self.0, "{name}{labels} {value}");
    }

    fn single(&mut self, name: &str, kind: &str, help: &str, value: u64) {
        self.describe(name, kind, help);
        self.sample(name, "", value);
    }
}

/// Rotas do endereço das métricas. `snapshot` é chamada a cada consulta.
pub fn router(
    metrics: Arc<Metrics>,
    snapshot: impl Fn() -> Snapshot + Clone + Send + Sync + 'static,
) -> Router {
    let content_type = "text/plain; version=0.0.4; charset=utf-8";
    let page = move || {
        let text = metrics.render(&snapshot());
        std::future::ready(([(header::CONTENT_TYPE, content_type)], text))
    };
    Router::new().route("/metrics", get(page))
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::http::{Method, StatusCode};

    use crate::access::{ClientIp, IpSource};

    fn count(metrics: &Metrics, method: Option<&'static str>, result: Ending, micros: u64) {
        let loopback = "127.0.0.1".parse().unwrap();
        metrics.count(&Record {
            endpoint: None,
            http_method: &Method::POST,
            server: Some("hidden-server"),
            client: ClientIp {
                ip: loopback,
                source: IpSource::Tcp,
                peer: loopback,
            },
            version: None,
            method,
            raw_method: Some("hidden-method"),
            item: Some("hidden-item"),
            result,
            elapsed: Duration::from_micros(micros),
        });
    }

    fn assert_lines(page: &str, expected: &[&str]) {
        for line in expected {
            assert!(
                page.lines().any(|it| it == *line),
                "falta {line:?} em\n{page}"
            );
        }
    }

    #[test]
    fn requests_are_counted_by_method_result_and_duration() {
        let metrics = Metrics::default();
        let success = Ending::Answered(Outcome::Success);
        count(&metrics, Some("prompts/get"), success, 1_000);
        count(&metrics, Some("prompts/get"), success, 1_001);
        count(&metrics, Some("tools/call"), Ending::Cancelled, 12_500_000);
        let page = metrics.render(&Snapshot::default());
        assert_lines(
            &page,
            &[
                r#"wlm_requests_total{method="prompts/get",result="success"} 2"#,
                r#"wlm_requests_total{method="tools/call",result="cancelled"} 1"#,
                r#"wlm_requests_total{method="tools/call",result="success"} 0"#,
                r#"wlm_request_duration_seconds_bucket{method="prompts/get",le="0.001"} 1"#,
                r#"wlm_request_duration_seconds_bucket{method="prompts/get",le="0.005"} 2"#,
                r#"wlm_request_duration_seconds_bucket{method="prompts/get",le="+Inf"} 2"#,
                r#"wlm_request_duration_seconds_sum{method="prompts/get"} 0.002001"#,
                r#"wlm_request_duration_seconds_count{method="prompts/get"} 2"#,
                r#"wlm_request_duration_seconds_bucket{method="tools/call",le="10"} 0"#,
                r#"wlm_request_duration_seconds_bucket{method="tools/call",le="+Inf"} 1"#,
                r#"wlm_request_duration_seconds_sum{method="tools/call"} 12.500000"#,
            ],
        );
    }

    /// Nada do que o cliente escreve cria uma série.
    #[test]
    fn text_from_the_client_is_never_a_label() {
        let metrics = Metrics::default();
        let before = metrics.render(&Snapshot::default()).lines().count();
        let refused = Ending::Refused(StatusCode::NOT_FOUND);
        count(&metrics, None, refused, 10);
        count(&metrics, Some("hidden-method"), refused, 10);
        let page = metrics.render(&Snapshot::default());
        assert_eq!(page.lines().count(), before);
        assert_lines(
            &page,
            &[r#"wlm_requests_total{method="other",result="refused"} 2"#],
        );
        assert!(!page.contains("hidden") && !page.contains("127.0.0.1"));
    }

    #[test]
    fn each_result_has_the_name_used_in_the_log() {
        let cases = [
            (Ending::Answered(Outcome::Success), "success"),
            (Ending::Answered(Outcome::ToolError), "tool_error"),
            (Ending::Answered(Outcome::Error(-32602)), "error"),
            (Ending::Accepted, "accepted"),
            (Ending::Refused(StatusCode::UNAUTHORIZED), "refused"),
            (Ending::Cancelled, "cancelled"),
        ];
        for (ending, name) in cases {
            assert_eq!(RESULTS[result_index(ending)], name);
        }
    }

    /// Um método novo no protocolo precisa entrar na lista, ou some em `other`.
    #[test]
    fn every_method_of_the_protocol_has_its_own_series() {
        let code = include_str!("../protocol/request.rs");
        let start = code.find("pub fn method(&self) -> &'static str").unwrap();
        let body = code[start..].split("\n    }\n").next().unwrap();
        let mut methods: Vec<_> = body
            .lines()
            .filter_map(|line| line.split_once("=> \"")?.1.strip_suffix("\","))
            .chain([OTHER])
            .collect();
        let mut known = METHODS.to_vec();
        methods.sort_unstable();
        known.sort_unstable();
        assert_eq!(methods, known);
    }

    #[test]
    fn values_of_the_other_modules_are_reported() {
        let page = Metrics::default().render(&Snapshot {
            tools: ToolStats {
                running: 1,
                queued: 2,
                timeouts: 3,
            },
            cache_bytes: 4,
            cache_items: 5,
            cache_idle_releases: 6,
            streamable_sessions: 7,
            sse_sessions: 8,
            connections: 9,
        });
        assert_lines(
            &page,
            &[
                "wlm_tools_running 1",
                "wlm_tools_queued 2",
                "wlm_tool_timeouts_total 3",
                "wlm_cache_bytes 4",
                "wlm_cache_items 5",
                "wlm_cache_idle_releases_total 6",
                r#"wlm_sessions{transport="streamable-http"} 7"#,
                r#"wlm_sessions{transport="http+sse"} 8"#,
                "wlm_connections 9",
                "# TYPE wlm_request_duration_seconds histogram",
                "# TYPE wlm_connections gauge",
            ],
        );
    }
}
