//! Registro das requisições: um evento `request` para cada uma (RF-14) e, se
//! ligadas, as métricas (RF-19).

use std::sync::Arc;

use super::{
    log::{self, Event},
    metrics::Metrics,
};
use crate::{
    protocol::Outcome,
    transport::observer::{Ending, Record, RequestObserver},
};

/// Registra no log cada requisição terminada, e a conta se houver métricas.
#[derive(Clone, Debug, Default)]
pub struct RequestLog {
    pub metrics: Option<Arc<Metrics>>,
}

impl RequestObserver for RequestLog {
    fn request(&self, record: &Record<'_>) {
        if let Some(metrics) = &self.metrics {
            metrics.count(record);
        }
        describe(log::info("request"), record).emit();
    }
}

/// Acrescenta os campos da requisição. O que não se aplica a ela fica de fora.
///
/// Todo texto que o cliente escolhe passa por [`Event::client_text`].
fn describe(mut event: Event, record: &Record<'_>) -> Event {
    if let Some(server) = record.server {
        event = event.server(server);
    }
    if let Some(endpoint) = record.endpoint {
        event = event.field("endpoint", endpoint.as_str());
    }
    // O HTTP aceita qualquer palavra como método.
    event = event.client_text("http_method", record.http_method.as_str());
    if let Some(method) = record.method {
        event = event.field("method", method);
    } else if let Some(method) = record.raw_method {
        event = event.client_text("raw_method", method);
    }
    if let Some(item) = record.item {
        event = event.client_text("item", item);
    }
    if let Some(version) = record.version {
        event = event.field("protocol_version", version.as_str());
    }
    event = match record.result {
        Ending::Answered(Outcome::Success) => event.field("result", "success"),
        Ending::Answered(Outcome::ToolError) => event.field("result", "tool_error"),
        Ending::Answered(Outcome::Error(code)) => {
            event.field("result", "error").field("code", code)
        }
        Ending::Accepted => event.field("result", "accepted"),
        Ending::Refused(status) => event
            .field("result", "refused")
            .field("status", status.as_u16()),
        Ending::Cancelled => event.field("result", "cancelled"),
    };
    let micros = u32::try_from(record.elapsed.as_micros()).unwrap_or(u32::MAX);
    let event = event.field("duration_ms", f64::from(micros) / 1000.0);
    record.client.log(event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    use axum::http::{Method, StatusCode};
    use serde_json::{Value, json};

    use crate::{
        access::{ClientIp, IpSource},
        protocol::Version,
        transport::Endpoint,
    };

    fn record(http_method: &Method) -> Record<'_> {
        Record {
            endpoint: Some(Endpoint::Mcp),
            http_method,
            server: None,
            client: ClientIp {
                ip: "45.80.10.20".parse().unwrap(),
                source: IpSource::XForwardedFor,
                peer: "172.18.0.5".parse().unwrap(),
            },
            version: None,
            method: None,
            raw_method: None,
            item: None,
            result: Ending::Accepted,
            elapsed: Duration::from_micros(1250),
        }
    }

    fn render(record: &Record<'_>) -> Value {
        let line = describe(log::info("request"), record).render(UNIX_EPOCH);
        serde_json::from_slice(&line).unwrap()
    }

    #[test]
    fn answered_request_has_every_field() {
        let event = render(&Record {
            server: Some("suporte"),
            version: Some(Version::V2026_07_28),
            method: Some("prompts/get"),
            item: Some("saudacao"),
            result: Ending::Answered(Outcome::Success),
            ..record(&Method::POST)
        });
        assert_eq!(
            event,
            json!({
                "ts": "1970-01-01T00:00:00.000Z", "level": "info", "event": "request",
                "server": "suporte", "endpoint": "/mcp", "http_method": "POST",
                "method": "prompts/get", "item": "saudacao",
                "protocol_version": "2026-07-28", "result": "success", "duration_ms": 1.25,
                "client_ip": "45.80.10.20", "client_ip_source": "x-forwarded-for",
                "peer_ip": "172.18.0.5",
            })
        );
    }

    #[test]
    fn unknown_fields_are_left_out() {
        let event = render(&Record {
            endpoint: None,
            ..record(&Method::GET)
        });
        assert_eq!(event["server"], Value::Null);
        for name in [
            "endpoint",
            "method",
            "raw_method",
            "item",
            "protocol_version",
            "code",
            "status",
        ] {
            assert!(event.get(name).is_none(), "{event}");
        }
    }

    #[test]
    fn each_ending_has_its_own_result() {
        let cases = [
            (
                Ending::Answered(Outcome::Success),
                json!(["success", null, null]),
            ),
            (
                Ending::Answered(Outcome::ToolError),
                json!(["tool_error", null, null]),
            ),
            (
                Ending::Answered(Outcome::Error(-32602)),
                json!(["error", -32602, null]),
            ),
            (Ending::Accepted, json!(["accepted", null, null])),
            (
                Ending::Refused(StatusCode::UNAUTHORIZED),
                json!(["refused", null, 401]),
            ),
            (Ending::Cancelled, json!(["cancelled", null, null])),
        ];
        for (result, expected) in cases {
            let event = render(&Record {
                result,
                ..record(&Method::POST)
            });
            assert_eq!(
                json!([event["result"], event["code"], event["status"]]),
                expected
            );
        }
    }

    /// RF-16, em todo campo que o cliente preenche.
    #[test]
    fn text_from_the_client_is_cleaned_and_truncated() {
        let long = format!("a\u{1b}[31m\r\n{}", "x".repeat(1000));
        let expected = format!("a[31m{}", "x".repeat(251));
        let method = Method::from_bytes("X".repeat(1000).as_bytes()).unwrap();
        let event = render(&Record {
            raw_method: Some(&long),
            item: Some(&long),
            ..record(&method)
        });
        assert_eq!(event["raw_method"], expected);
        assert_eq!(event["item"], expected);
        assert_eq!(event["http_method"], "X".repeat(256));
    }

    #[test]
    fn very_long_duration_does_not_overflow() {
        let event = render(&Record {
            elapsed: Duration::from_secs(1 << 40),
            ..record(&Method::POST)
        });
        assert!(event["duration_ms"].as_f64().unwrap() > 4_000_000.0);
    }
}
