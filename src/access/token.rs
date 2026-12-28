//! Conferência do token de `Authorization: Bearer`.

use axum::http::{HeaderMap, header};
use subtle::{Choice, ConditionallySelectable, ConstantTimeEq, ConstantTimeLess};

use crate::{config::Token, content::grant::Grant};

/// Confere o token da requisição: primeiro o global, depois o do servidor. Sem
/// nenhum dos dois, o acesso é aberto e o cabeçalho nem é lido.
pub(super) fn accepts(global: Option<&Token>, server: Option<&Token>, headers: &HeaderMap) -> bool {
    if global.is_none() && server.is_none() {
        return true;
    }
    let Some(presented) = bearer(headers) else {
        return false;
    };
    let matches = |expected: Option<&Token>| {
        expected.is_some_and(|token| same(presented, token.expose().as_bytes()))
    };
    matches(global) || matches(server)
}

/// O que mantém aberto o canal de uma requisição que [`accepts`] aceitou.
pub(super) fn grant(global: Option<&Token>, headers: &HeaderMap) -> Grant {
    let presented = bearer(headers);
    match (global, presented) {
        (Some(global), Some(token)) if same(token, global.expose().as_bytes()) => Grant::always(),
        _ => Grant::new(presented, global.is_some()),
    }
}

/// Token do cabeçalho. O esquema não diferencia maiúsculas e pode ser seguido de
/// vários espaços, como nas RFCs 9110 e 6750. Cabeçalho repetido é recusado: não
/// há como saber qual deles um proxy conferiu.
fn bearer(headers: &HeaderMap) -> Option<&[u8]> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values.next()?.as_bytes().trim_ascii();
    if values.next().is_some() {
        return None;
    }
    let (scheme, rest) = value.split_at_checked(b"Bearer".len())?;
    let token = rest.trim_ascii_start();
    (scheme.eq_ignore_ascii_case(b"Bearer") && rest.starts_with(b" ") && !token.is_empty())
        .then_some(token)
}

/// Compara em tempo que só depende de `presented`, que o cliente já conhece. A
/// comparação de fatias de `subtle` não serve: ela retorna antes quando os
/// tamanhos diferem, o que revelaria o do segredo.
fn same(presented: &[u8], secret: &[u8]) -> bool {
    if secret.is_empty() {
        return false;
    }
    let length = secret.len() as u64;
    let mut equal: Choice = (presented.len() as u64).ct_eq(&length);
    for (index, byte) in (0u64..).zip(presented) {
        // Depois do fim do segredo, repete o primeiro byte dele; o tamanho
        // diferente já decidiu o resultado.
        let position = u64::conditional_select(&0, &index, index.ct_lt(&length));
        equal &= byte.ct_eq(&secret[position as usize]);
    }
    equal.into()
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn accepted(values: &[&str]) -> bool {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(
                header::AUTHORIZATION,
                HeaderValue::from_bytes(value.as_bytes()).unwrap(),
            );
        }
        accepts(Some(&Token::new("s3cret").unwrap()), None, &headers)
    }

    #[test]
    fn scheme_ignores_case_and_extra_spaces() {
        for value in [
            "Bearer s3cret",
            "bearer s3cret",
            "BEARER s3cret",
            "Bearer   s3cret",
            " Bearer s3cret ",
        ] {
            assert!(accepted(&[value]), "{value:?}");
        }
    }

    #[test]
    fn malformed_header_is_refused() {
        for value in [
            "",
            " ",
            "Bearer",
            "Bearer ",
            "Bearers3cret",
            "Bearer\ts3cret",
            "Bearer s3cret s3cret",
            "Bearer s3cret, Bearer s3cret",
            "Bearer \"s3cret\"",
            "Bearer S3CRET",
            "Basic s3cret",
            "s3cret",
            "Bearé s3cret",
        ] {
            assert!(!accepted(&[value]), "{value:?}");
        }
        assert!(!accepted(&[]));
    }

    #[test]
    fn repeated_header_is_refused() {
        assert!(!accepted(&["Bearer s3cret", "Bearer s3cret"]));
        assert!(!accepted(&["Bearer wrong", "Bearer s3cret"]));
        assert!(!accepted(&["Bearer s3cret", ""]));
    }

    #[test]
    fn open_access_ignores_the_header() {
        let mut headers = HeaderMap::new();
        for _ in 0..2 {
            headers.append(header::AUTHORIZATION, HeaderValue::from_static("Basic x"));
            assert!(accepts(None, None, &headers));
        }
    }

    #[test]
    fn comparison_covers_every_byte_and_the_length() {
        assert!(same(b"abc", b"abc"));
        for (presented, secret) in [
            ("", "abc"),
            ("a", "abc"),
            ("ab", "abc"),
            ("abcd", "abc"),
            ("abca", "abc"),
            ("aaaa", "a"),
            ("xbc", "abc"),
            ("axc", "abc"),
            ("abx", "abc"),
            ("", ""),
            ("a", ""),
        ] {
            let result = same(presented.as_bytes(), secret.as_bytes());
            assert!(!result, "{presented:?} {secret:?}");
        }
        let longest = "x".repeat(4096);
        assert!(same(longest.as_bytes(), longest.as_bytes()));
        assert!(!same(&longest.as_bytes()[1..], longest.as_bytes()));
    }
}
