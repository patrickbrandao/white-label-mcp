//! Descoberta de servidores, leitura e validação de arquivos. Dono do modelo do
//! conteúdo. Não conhece o protocolo.
//!
//! - [`model`]: os dados, sem arquivos nem tipos do MCP;
//! - [`uri`]: URIs dos resources e dos arquivos de skill;
//! - [`source`]: a interface que `protocol` e `transport` consomem e `cache`
//!   implementa. Comece por ela;
//! - [`changes`]: canal de avisos de mudança;
//! - [`memory`]: implementação em memória, só para testes e fuzzing.

pub mod changes;
pub mod memory;
pub mod model;
pub mod source;
pub mod uri;
