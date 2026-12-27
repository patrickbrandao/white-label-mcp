//! Log estruturado: uma linha JSON por evento, na saída padrão.
//!
//! Todo evento tem `ts`, `level`, `event` e `server`; `server` é `null` nos
//! eventos do processo. Tokens, parâmetros, saídas de tools e conteúdo de
//! arquivos nunca são registrados, em nenhum nível.
//!
//! ```
//! use white_label_mcp::observability::log;
//!
//! log::info("content_loaded").server("suporte").field("items", 12).emit();
//! ```

use std::{
    io::Write,
    str::FromStr,
    sync::atomic::{AtomicU8, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;

/// Maior texto vindo do cliente aceito em um campo, em caracteres.
const CLIENT_TEXT_MAX: usize = 256;

static MAX_LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);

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
            // Sem saída padrão não há onde relatar a falha.
            let _ = std::io::stdout().write_all(&self.render(SystemTime::now()));
        }
    }

    fn render(&self, now: SystemTime) -> Vec<u8> {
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
