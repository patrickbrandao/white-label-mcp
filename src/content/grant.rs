//! Com que token um canal de avisos foi aberto, para fechá-lo se ele deixar de
//! valer (008 RF-21).
//!
//! Uma requisição confere o token ao chegar; um canal dura horas. Quem o abre
//! entrega um [`Grant`], e quem guarda o conteúdo o confere com cada versão
//! nova do arquivo do servidor. Nenhum dos dois guarda aqui o texto do token.

use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq;

use super::server::Server;
use crate::config::Token;

/// Digest de um token. Sem `Debug`: um token fraco seria descoberto a partir
/// dele.
struct TokenDigest([u8; 32]);

impl TokenDigest {
    fn new(token: &[u8]) -> Self {
        Self(Sha256::digest(token).into())
    }
}

/// O que um servidor MCP exige agora.
pub struct Requirement(Kind);

enum Kind {
    Nothing,
    Token(TokenDigest),
    /// Indisponível: não se sabe o que ele exige.
    Unknown,
}

impl Requirement {
    /// Sem `server`, o servidor MCP está indisponível.
    pub fn of(server: Option<&Server>) -> Self {
        match server {
            Some(server) => Self::from_token(server.token.as_ref()),
            None => Self::unknown(),
        }
    }

    pub fn from_token(token: Option<&Token>) -> Self {
        Self(match token {
            Some(token) => Kind::Token(TokenDigest::new(token.expose().as_bytes())),
            None => Kind::Nothing,
        })
    }

    pub fn unknown() -> Self {
        Self(Kind::Unknown)
    }
}

/// O que mantém um canal aberto.
pub struct Grant(Option<Presented>);

/// O que veio na requisição que abriu o canal.
struct Presented {
    /// Mesmo sem ser exigido: pode vir a ser o token certo.
    token: Option<TokenDigest>,
    /// Há um token global, e não é o que veio.
    has_global: bool,
}

impl Grant {
    /// Vale sempre: o token global, que só muda com o processo.
    pub fn always() -> Self {
        Self(None)
    }

    /// Depende do servidor MCP. `token` é o que veio na requisição, e
    /// `has_global` diz se há um token global, que não é ele.
    pub fn new(token: Option<&[u8]>, has_global: bool) -> Self {
        Self(Some(Presented {
            token: token.map(TokenDigest::new),
            has_global,
        }))
    }

    /// Pode deixar de valer?
    pub fn is_conditional(&self) -> bool {
        self.0.is_some()
    }

    /// A mesma requisição seria aceita agora? Na dúvida, não: o cliente abre
    /// outro canal quando o servidor MCP voltar.
    pub fn allows(&self, requirement: &Requirement) -> bool {
        let Some(presented) = &self.0 else {
            return true;
        };
        match (&requirement.0, &presented.token) {
            (Kind::Nothing, _) => !presented.has_global,
            (Kind::Token(expected), Some(token)) => token.0.ct_eq(&expected.0).into(),
            (Kind::Token(_), None) | (Kind::Unknown, _) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_follows_the_token_table() {
        let token = |text| Requirement::from_token(Some(&Token::new(text).unwrap()));
        let requirements = [
            Requirement::from_token(None),
            token("server"),
            token("other"),
            Requirement::unknown(),
        ];
        for (grant, expected) in [
            (Grant::always(), [true; 4]),
            // Aberto sem token global: com o token do servidor, com outro que
            // era ignorado e sem nenhum.
            (
                Grant::new(Some(b"server"), false),
                [true, true, false, false],
            ),
            (
                Grant::new(Some(b"wrong"), false),
                [true, false, false, false],
            ),
            (Grant::new(None, false), [true, false, false, false]),
            // Com um token global, um servidor sem token só aceita aquele.
            (
                Grant::new(Some(b"server"), true),
                [false, true, false, false],
            ),
        ] {
            let found = requirements.each_ref().map(|it| grant.allows(it));
            assert_eq!(found, expected);
        }
        assert!(!Grant::always().is_conditional());
        assert!(Grant::new(None, false).is_conditional());
    }
}
