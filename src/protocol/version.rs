//! Versões do MCP atendidas (004).

/// Versão do protocolo, da mais antiga para a mais nova.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Version {
    V2024_11_05,
    V2025_03_26,
    V2025_06_18,
    V2025_11_25,
    V2026_07_28,
}

impl Version {
    /// Todas, da mais nova para a mais antiga.
    pub const ALL: [Self; 5] = [
        Self::V2026_07_28,
        Self::V2025_11_25,
        Self::V2025_06_18,
        Self::V2025_03_26,
        Self::V2024_11_05,
    ];

    /// As que `server/discover` e o erro de versão anunciam (004 RF-06).
    pub const STREAMABLE: &[Self] = Self::ALL.split_at(4).0;

    /// Vale quando nem a requisição nem a sessão dizem a versão (004 RF-13).
    pub const ASSUMED: Self = Self::V2025_03_26;

    pub fn as_str(self) -> &'static str {
        match self {
            Self::V2024_11_05 => "2024-11-05",
            Self::V2025_03_26 => "2025-03-26",
            Self::V2025_06_18 => "2025-06-18",
            Self::V2025_11_25 => "2025-11-25",
            Self::V2026_07_28 => "2026-07-28",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|it| it.as_str() == text)
    }

    /// Resposta ao pedido de `initialize`: a mesma versão, se ela tiver
    /// `initialize`, ou a mais nova que o tenha.
    pub fn negotiate(requested: &str) -> Self {
        Self::parse(requested)
            .filter(|version| !version.is_stateless())
            .unwrap_or(Self::V2025_11_25)
    }

    /// Sem `initialize` nem sessão: cada requisição se descreve em `_meta`.
    pub fn is_stateless(self) -> bool {
        self >= Self::V2026_07_28
    }

    /// Lotes JSON-RPC existiram em uma única versão (004 RF-20).
    pub fn has_batches(self) -> bool {
        self == Self::V2025_03_26
    }

    /// O campo `title` surgiu em 2025-06-18.
    pub fn has_titles(self) -> bool {
        self >= Self::V2025_06_18
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_versions_are_negotiated_as_requested() {
        for version in Version::ALL {
            assert_eq!(Version::parse(version.as_str()), Some(version));
        }
        for version in ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"] {
            assert_eq!(Version::negotiate(version).as_str(), version);
        }
    }

    #[test]
    fn other_requests_get_the_newest_version_with_initialize() {
        for text in ["2026-07-28", "2099-01-01", "1.0.0", ""] {
            assert_eq!(Version::negotiate(text), Version::V2025_11_25);
        }
    }

    #[test]
    fn the_old_transport_is_not_advertised() {
        let names = Vec::from_iter(Version::STREAMABLE.iter().map(|it| it.as_str()));
        assert_eq!(
            names,
            ["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"]
        );
    }
}
