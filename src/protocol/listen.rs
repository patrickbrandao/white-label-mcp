//! Canais de avisos: `subscriptions/listen`, na versão 2026-07-28, e o canal das
//! versões com `initialize` (004 RF-11, RF-16 e RF-19).

use super::{id::RequestId, json::Json, methods};
use crate::content::{
    changes::{Change, Interest, Subscription},
    model::Identity,
};

/// Pedido de assinatura aceito. Falta abrir o canal, o que só o transporte pode
/// fazer, com [`ServerHandle::subscribe`](crate::content::source::ServerHandle::subscribe).
#[derive(Debug)]
pub struct Listen {
    interest: Interest,
    tag: Box<str>,
    closing: Box<[u8]>,
}

impl Listen {
    pub(super) fn new(id: &RequestId, interest: Interest, identity: &Identity) -> Self {
        let mut tag = Json::default();
        tag.field("io.modelcontextprotocol/subscriptionId", id);
        let tag = String::from_utf8(tag.into_bytes()).unwrap_or_default();

        let mut closing = methods::open_message(id);
        closing.field("resultType", "complete");
        closing.key("_meta").raw("{").raw(&tag);
        methods::server_info(&mut closing, identity);
        closing.raw("}}}");
        Self {
            interest,
            tag: tag.into(),
            closing: closing.into_bytes().into(),
        }
    }

    /// Abre o canal. `subscribe` recebe o que o cliente quer acompanhar. O canal
    /// existe antes da confirmação, então nenhuma mudança posterior a ela se
    /// perde.
    pub fn open(self, subscribe: impl FnOnce(Interest) -> Subscription) -> Feed {
        let mut out = open_notice("notifications/subscriptions/acknowledged");
        out.key("_meta").raw("{").raw(&self.tag).raw("}");
        out.key("notifications").raw("{");
        for (name, wanted) in [
            ("toolsListChanged", self.interest.tools),
            ("promptsListChanged", self.interest.prompts),
            ("resourcesListChanged", self.interest.resources),
        ] {
            if wanted {
                out.field(name, &true);
            }
        }
        if !self.interest.uris.is_empty() {
            out.key("resourceSubscriptions").raw("[");
            for uri in &self.interest.uris {
                out.item().value(&format_args!("{uri}"));
            }
            out.raw("]");
        }
        out.raw("}}}");
        Feed {
            subscription: subscribe(self.interest),
            first: Some(out.into_bytes().into()),
            tag: Some(self.tag),
            closing: Some(self.closing),
        }
    }
}

/// Mensagens de um canal aberto. Cada uma é um JSON completo, sem quebras de
/// linha. A linha de comentário que mantém a conexão é do transporte.
///
/// Segura só a [`Subscription`]: um canal aberto não conta como uso.
pub struct Feed {
    subscription: Subscription,
    /// Confirmação, até ser entregue.
    first: Option<Box<[u8]>>,
    /// Campo que identifica a assinatura, só em 2026-07-28.
    tag: Option<Box<str>>,
    /// Resposta final, só em 2026-07-28, até ser entregue.
    closing: Option<Box<[u8]>>,
}

impl Feed {
    /// Canal das versões com `initialize`: avisos das três listas. Assine com
    /// [`Interest::lists`].
    pub fn lists(subscription: Subscription) -> Self {
        Self {
            subscription,
            first: None,
            tag: None,
            closing: None,
        }
    }

    /// Próxima mensagem. `None`: feche a conexão. Pode ser cancelada sem perder
    /// avisos.
    pub async fn next(&mut self) -> Option<Vec<u8>> {
        if let Some(first) = self.first.take() {
            return Some(first.into());
        }
        while let Some(change) = self.subscription.next().await {
            if let Some(notice) = self.notice(&change) {
                return Some(notice);
            }
        }
        self.finish()
    }

    /// Resposta final, para quando o próprio servidor encerra o canal, como ao
    /// desligar. Depois dela, feche a conexão. `None` nas versões com
    /// `initialize`, que não a têm, e se já foi entregue.
    pub fn finish(&mut self) -> Option<Vec<u8>> {
        self.closing.take().map(Into::into)
    }

    fn notice(&self, change: &Change) -> Option<Vec<u8>> {
        let method = match change {
            Change::Tools => "notifications/tools/list_changed",
            Change::Prompts => "notifications/prompts/list_changed",
            Change::Resources => "notifications/resources/list_changed",
            // Só existe para quem assinou, em 2026-07-28 (004 RF-19).
            Change::Resource(_) => {
                self.tag.as_ref()?;
                "notifications/resources/updated"
            }
        };
        let Some(tag) = &self.tag else {
            let mut out = Json::with_capacity(80);
            out.raw(r#"{"jsonrpc":"2.0""#)
                .field("method", method)
                .raw("}");
            return Some(out.into_bytes());
        };
        let mut out = open_notice(method);
        out.key("_meta").raw("{").raw(tag).raw("}");
        if let Change::Resource(uri) = change {
            out.field("uri", &format_args!("{uri}"));
        }
        out.raw("}}");
        Some(out.into_bytes())
    }
}

/// Notificação aberta até dentro de `params`.
fn open_notice(method: &str) -> Json {
    let mut out = Json::with_capacity(192);
    out.raw(r#"{"jsonrpc":"2.0""#).field("method", method);
    out.key("params").raw("{");
    out
}
