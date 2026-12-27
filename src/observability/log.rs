//! Log estruturado: uma linha JSON por evento, na saída padrão.
//!
//! Todo evento tem `ts`, `level`, `event` e `server`; `server` é `null` nos
//! eventos do processo. Tokens, parâmetros, saídas de tools e conteúdo de
//! arquivos nunca são registrados, em nenhum nível.
//!
//! [`Event::emit`] nunca espera pela saída: a linha entra em uma fila, que uma
//! thread própria escreve. Com a fila cheia, o evento é descartado e contado.
//! Por isso o processo chama [`flush`] antes de sair.
//!
//! ```
//! use white_label_mcp::observability::log;
//!
//! log::info("content_loaded").server("suporte").field("items", 12).emit();
//! ```

use std::{
    io::Write,
    mem,
    str::FromStr,
    sync::{
        Condvar, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicU8, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;

/// Maior texto vindo do cliente aceito em um campo, em caracteres.
const CLIENT_TEXT_MAX: usize = 256;
/// Bytes de eventos à espera da escrita, cerca de mil linhas.
const QUEUE_MAX: usize = 256 * 1024;
/// Memória que a fila mantém reservada depois de um pico.
const QUEUE_KEEP: usize = 8 * 1024;
/// Pilha da thread de escrita, que só copia bytes.
const WRITER_STACK: usize = 128 * 1024;

static MAX_LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);
static QUEUE: Queue = Queue::new(QUEUE_MAX);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }
}

impl FromStr for Level {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        [Self::Error, Self::Warn, Self::Info, Self::Debug]
            .into_iter()
            .find(|level| level.as_str() == text)
            .ok_or(())
    }
}

/// Define o nível mais detalhado que será registrado.
pub fn set_max_level(level: Level) {
    MAX_LEVEL.store(level as u8, Ordering::Relaxed);
}

/// Registra panics em JSON, só com o local do código: a mensagem poderia conter
/// dados de uma requisição.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let location = info.location().map(ToString::to_string);
        error("panic").field("location", location).emit();
    }));
}

pub fn error(event: &'static str) -> Event {
    Event::new(Level::Error, event)
}

pub fn warn(event: &'static str) -> Event {
    Event::new(Level::Warn, event)
}

pub fn info(event: &'static str) -> Event {
    Event::new(Level::Info, event)
}

pub fn debug(event: &'static str) -> Event {
    Event::new(Level::Debug, event)
}

/// Evento em montagem. Em nível desligado, os métodos não fazem nada.
#[must_use = "o evento só é registrado por `emit`"]
pub struct Event {
    enabled: bool,
    level: Level,
    event: &'static str,
    server: Option<String>,
    fields: Vec<u8>,
}

impl Event {
    fn new(level: Level, event: &'static str) -> Self {
        Self {
            enabled: level as u8 <= MAX_LEVEL.load(Ordering::Relaxed),
            level,
            event,
            server: None,
            fields: Vec::new(),
        }
    }

    /// Servidor MCP a que o evento se refere.
    pub fn server(mut self, name: &str) -> Self {
        if self.enabled {
            self.server = Some(name.to_owned());
        }
        self
    }

    /// Acrescenta um campo. Texto vindo do cliente usa [`Event::client_text`].
    pub fn field(mut self, name: &'static str, value: impl Serialize) -> Self {
        if self.enabled {
            let start = self.fields.len();
            self.fields.push(b',');
            if serde_json::to_writer(&mut self.fields, name).is_err()
                || self.fields.write_all(b":").is_err()
                || serde_json::to_writer(&mut self.fields, &value).is_err()
            {
                self.fields.truncate(start);
            }
        }
        self
    }

    /// Acrescenta texto vindo do cliente, sem caracteres de controle e com no
    /// máximo 256 caracteres.
    pub fn client_text(self, name: &'static str, text: &str) -> Self {
        if !self.enabled {
            return self;
        }
        let clean: String = text
            .chars()
            .filter(|c| !c.is_control())
            .take(CLIENT_TEXT_MAX)
            .collect();
        self.field(name, clean)
    }

    pub fn emit(self) {
        if self.enabled {
            QUEUE.push(&self.render(SystemTime::now()));
            start_writer();
        }
    }

    pub(super) fn render(&self, now: SystemTime) -> Vec<u8> {
        let mut line = format!(
            r#"{{"ts":"{}","level":"{}","event":{},"server":{}"#,
            timestamp(now),
            self.level.as_str(),
            serde_json::Value::from(self.event),
            serde_json::Value::from(self.server.as_deref()),
        )
        .into_bytes();
        line.extend_from_slice(&self.fields);
        line.extend_from_slice(b"}\n");
        line
    }
}

/// Espera até `limit` pela escrita do que já foi emitido. Devolve se terminou.
pub fn flush(limit: Duration) -> bool {
    QUEUE.flush(limit)
}

/// Inicia a thread de escrita no primeiro evento. Se o sistema a recusar, quem
/// emite escreve, para o log não se perder.
fn start_writer() {
    static STARTED: OnceLock<bool> = OnceLock::new();
    let started = STARTED.get_or_init(|| {
        thread::Builder::new()
            .name("log".to_owned())
            .stack_size(WRITER_STACK)
            .spawn(|| QUEUE.write_forever(std::io::stdout()))
            .is_ok()
    });
    if !started {
        QUEUE.write_pending(&mut std::io::stdout(), &mut Vec::new());
    }
}

/// Linhas à espera da escrita, com tamanho limitado.
struct Queue {
    max: usize,
    state: Mutex<QueueState>,
    added: Condvar,
    written: Condvar,
}

struct QueueState {
    lines: Vec<u8>,
    dropped: u64,
    writing: bool,
}

impl QueueState {
    fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.dropped == 0
    }
}

impl Queue {
    const fn new(max: usize) -> Self {
        Self {
            max,
            state: Mutex::new(QueueState {
                lines: Vec::new(),
                dropped: 0,
                writing: false,
            }),
            added: Condvar::new(),
            written: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn push(&self, line: &[u8]) {
        let mut state = self.lock();
        if state.lines.len() + line.len() > self.max {
            state.dropped += 1;
        } else {
            state.lines.extend_from_slice(line);
        }
        drop(state);
        self.added.notify_one();
    }

    fn write_forever(&self, mut output: impl Write) {
        let mut batch = Vec::new();
        loop {
            let state = self.lock();
            drop(
                self.added
                    .wait_while(state, |state| state.is_empty())
                    .unwrap_or_else(PoisonError::into_inner),
            );
            self.write_pending(&mut output, &mut batch);
        }
    }

    /// Escreve o que houver na fila. `batch` chega e sai vazio: troca de lugar
    /// com a fila, para reaproveitar a memória das duas.
    fn write_pending(&self, output: &mut impl Write, batch: &mut Vec<u8>) {
        let mut state = self.lock();
        mem::swap(&mut state.lines, batch);
        let dropped = mem::take(&mut state.dropped);
        state.writing = true;
        drop(state);

        if dropped > 0 {
            // Vale em qualquer nível: podem ter sido erros.
            let mut notice = Event::new(Level::Warn, "log_dropped");
            notice.enabled = true;
            batch.extend(notice.field("events", dropped).render(SystemTime::now()));
        }
        // Sem saída padrão não há onde relatar a falha.
        let _ = output.write_all(batch).and_then(|()| output.flush());
        batch.clear();
        batch.shrink_to(QUEUE_KEEP);

        self.lock().writing = false;
        self.written.notify_all();
    }

    fn flush(&self, limit: Duration) -> bool {
        let pending = |state: &mut QueueState| state.writing || !state.is_empty();
        let (_state, wait) = self
            .written
            .wait_timeout_while(self.lock(), limit, pending)
            .unwrap_or_else(PoisonError::into_inner);
        !wait.timed_out()
    }
}

/// Limita a frequência de um aviso que pode se repetir sem parar.
pub struct Throttle {
    interval: Duration,
    last: Option<Instant>,
    skipped: u64,
}

impl Throttle {
    pub const fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: None,
            skipped: 0,
        }
    }

    /// Conta uma ocorrência. Devolve `None` se ela deve ficar fora do log ou,
    /// se deve entrar, quantas ficaram de fora desde a anterior.
    pub fn pass(&mut self, now: Instant) -> Option<u64> {
        if let Some(last) = self.last
            && now.duration_since(last) < self.interval
        {
            self.skipped += 1;
            return None;
        }
        self.last = Some(now);
        Some(mem::take(&mut self.skipped))
    }
}

/// Data em UTC no formato RFC 3339, com milissegundos.
fn timestamp(now: SystemTime) -> String {
    let elapsed = now.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let seconds = elapsed.as_secs();
    let (year, month, day) = civil_date(seconds / 86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60,
        elapsed.subsec_millis(),
    )
}

/// Converte dias desde 1970-01-01 em ano, mês e dia. O ano é contado a partir
/// de março, para que o dia bissexto seja o último.
fn civil_date(days: u64) -> (u64, u64, u64) {
    let days = days + 719_468; // desde 0000-03-01
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = era * 400 + year_of_era + u64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io, sync::mpsc};

    use serde_json::{Value, json};

    fn event(enabled: bool) -> Event {
        Event {
            enabled,
            level: Level::Info,
            event: "test",
            server: None,
            fields: Vec::new(),
        }
    }

    fn parse(event: &Event) -> Value {
        let line = event.render(UNIX_EPOCH);
        assert_eq!(line.iter().filter(|byte| **byte == b'\n').count(), 1);
        assert_eq!(line.last(), Some(&b'\n'));
        serde_json::from_slice(&line).unwrap()
    }

    #[test]
    fn event_is_one_json_line_with_the_required_fields() {
        assert_eq!(
            parse(&event(true)),
            json!({"ts": "1970-01-01T00:00:00.000Z", "level": "info", "event": "test", "server": null})
        );
        assert_eq!(
            parse(
                &event(true)
                    .server("a\"b")
                    .field("n", 3)
                    .field("text", "x\ny")
            ),
            json!({
                "ts": "1970-01-01T00:00:00.000Z", "level": "info", "event": "test",
                "server": "a\"b", "n": 3, "text": "x\ny"
            })
        );
    }

    #[test]
    fn client_text_is_cleaned_and_truncated() {
        let text = format!("a\u{1b}\r\nb{}", "é".repeat(300));
        let value = parse(&event(true).client_text("item", &text));
        assert_eq!(value["item"], format!("ab{}", "é".repeat(254)));
    }

    #[test]
    fn disabled_event_builds_nothing() {
        let event = event(false).server("s").field("n", 1).client_text("t", "x");
        assert!(event.server.is_none() && event.fields.is_empty());
    }

    /// Saída que só aceita bytes depois de liberada.
    struct Gated {
        open: mpsc::Receiver<()>,
        written: mpsc::Sender<Vec<u8>>,
    }

    impl Write for Gated {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            // Quem libera também pode já ter terminado.
            let _ = self.open.recv();
            self.written.send(bytes.to_vec()).unwrap();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn blocked_output_drops_events_and_reports_how_many() {
        const LIMIT: Duration = Duration::from_secs(5);
        let queue: &Queue = Box::leak(Box::new(Queue::new(8)));
        let (open, gate) = mpsc::channel();
        let (sender, written) = mpsc::channel();
        thread::spawn(move || {
            queue.write_forever(Gated {
                open: gate,
                written: sender,
            });
        });

        assert!(queue.flush(Duration::ZERO));
        queue.push(b"first\n");
        // Espera a escrita começar, e com isso travar.
        while !queue.lock().writing {
            thread::yield_now();
        }
        queue.push(b"second\n");
        queue.push(b"third\n");
        queue.push(b"fourth\n");
        assert!(!queue.flush(Duration::from_millis(10)));

        drop(open);
        assert!(queue.flush(LIMIT));
        assert_eq!(written.recv_timeout(LIMIT).unwrap(), b"first\n");
        let rest = written.recv_timeout(LIMIT).unwrap();
        let notice: Value =
            serde_json::from_slice(rest.strip_prefix(b"second\n").unwrap()).unwrap();
        assert_eq!(notice["event"], "log_dropped");
        assert_eq!(notice["events"], 2);
    }

    #[test]
    fn throttle_lets_one_pass_per_interval_and_counts_the_others() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let mut throttle = Throttle::new(Duration::from_secs(60));
        assert_eq!(throttle.pass(start), Some(0));
        assert_eq!(throttle.pass(after(1)), None);
        assert_eq!(throttle.pass(after(59)), None);
        assert_eq!(throttle.pass(after(60)), Some(2));
        assert_eq!(throttle.pass(after(61)), None);
        assert_eq!(throttle.pass(after(200)), Some(1));
    }

    #[test]
    fn default_level_leaves_out_only_debug() {
        assert!(error("e").enabled && warn("e").enabled && info("e").enabled);
        assert!(!debug("e").enabled);
    }

    #[test]
    fn levels_are_parsed_by_exact_name() {
        assert_eq!("debug".parse(), Ok(Level::Debug));
        assert_eq!("error".parse(), Ok(Level::Error));
        assert_eq!("INFO".parse::<Level>(), Err(()));
        assert_eq!("trace".parse::<Level>(), Err(()));
    }

    #[test]
    fn timestamp_handles_leap_years_and_year_ends() {
        let cases = [
            (951_782_399_999, "2000-02-28T23:59:59.999Z"),
            (951_782_400_000, "2000-02-29T00:00:00.000Z"),
            (1_709_251_199_000, "2024-02-29T23:59:59.000Z"),
            (1_735_689_599_001, "2024-12-31T23:59:59.001Z"),
            (4_107_542_400_000, "2100-03-01T00:00:00.000Z"),
        ];
        for (millis, expected) in cases {
            assert_eq!(
                timestamp(UNIX_EPOCH + Duration::from_millis(millis)),
                expected
            );
        }
    }
}
