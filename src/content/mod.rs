//! Descoberta de servidores, leitura e validação de arquivos. Dono do modelo do
//! conteúdo. Não conhece o protocolo.
//!
//! - [`model`]: os dados, sem arquivos nem tipos do MCP;
//! - [`uri`]: URIs dos resources e dos arquivos de skill;
//! - [`source`]: a interface que `protocol` e `transport` consomem e `cache`
//!   implementa. Comece por ela;
//! - [`changes`]: canal de avisos de mudança;
//! - [`grant`]: até quando o token de um canal vale;
//! - [`memory`]: implementação em memória, só para testes e fuzzing;
//! - [`site`]: a pasta montada: modo, servidores MCP e arquivos de definição;
//! - [`server`], [`tools`], [`prompts`], [`resources`] e [`skills`]: leitura e
//!   validação de cada tipo de conteúdo;
//! - [`guard`]: o que já se soube do acesso a cada servidor MCP;
//! - [`disk`], [`tree`], [`node`], [`markdown`] e [`report`]: acesso ao disco,
//!   formatos e avisos, comuns a todos;
//! - [`footprint`]: RAM de cada valor, para o teto do cache.
//!
//! # Como `cache` lê o conteúdo
//! Cada `load` recebe a versão anterior, se houver, e devolve outra completa:
//! reaproveita o que não mudou e mantém no ar a versão válida do que quebrou.
//! `is_current` e `signature` conferem o disco sem ler os arquivos. Tudo isso
//! bloqueia a thread.

pub mod changes;
pub mod disk;
pub mod footprint;
pub mod grant;
pub mod guard;
pub mod markdown;
pub mod memory;
pub mod model;
pub mod node;
pub mod prompts;
pub mod report;
pub mod resources;
pub mod server;
pub mod site;
pub mod skills;
pub mod source;
pub mod tools;
pub mod tree;
pub mod uri;
