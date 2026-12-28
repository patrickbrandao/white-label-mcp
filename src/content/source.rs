//! Interface entre quem atende os clientes e quem guarda o conteúdo.
//!
//! `cache` a implementa; `transport` e `protocol` são genéricos sobre
//! [`ContentSource`], sem despacho dinâmico, e testados com
//! [`MemorySource`](super::memory::MemorySource).
//!
//! # Caminho de uma requisição
//! 1. `transport` chama [`ContentSource::open`] com o nome que veio na URL.
//! 2. `access` confere [`ServerHandle::token`] e o token global.
//! 3. Só então `transport` chama [`ServerHandle::enter`], que registra o uso, e
//!    passa o [`ActiveServer`] ao `protocol`. É o único caminho até o conteúdo.
//! 4. O [`ActiveServer`] é descartado quando a requisição termina, inclusive a
//!    tool que ela iniciou. Em uma resposta em partes, o [`PartReader`] mantém o
//!    uso sozinho.
//!
//! Um canal de avisos segura só a [`Subscription`]: nem [`ServerHandle`] nem
//! [`ActiveServer`]. Conexão aberta não é uso (005 RF-13). O mesmo vale para a
//! sessão e para a conexão HTTP+SSE, que guardam o nome do servidor e chamam
//! `open` de novo a cada mensagem.
//!
//! # Garantias de quem implementa
//! - Nada é lido do disco antes de ser pedido, e chamadas simultâneas pelo mesmo
//!   item ausente fazem uma única leitura.
//! - Toda operação pode ser cancelada, descartando a future, sem prejudicar
//!   outra chamada que espere pelo mesmo item.
//! - O disco não bloqueia as threads assíncronas. Com o item em cache, a future
//!   termina na primeira consulta.
//! - O que é devolvido já foi validado e não muda. Item inválido ou removido
//!   simplesmente não existe, e nunca tira os outros do ar.
//! - Os motivos das falhas vão para o log na origem. Por isso os erros não
//!   trazem detalhes, e quem os recebe não os registra de novo.

use std::{error::Error, fmt, path::Path, sync::Arc};

use super::{
    changes::{Interest, Subscription},
    grant::Grant,
    model::{Identity, Limits, List, Prompt, PromptInfo, ResourceInfo, Skill, SkillInfo, Tool},
    uri::ResourceUri,
};
use crate::config::Token;

/// Maior parte entregue por um [`PartReader`]. É a RAM de cada leitura grande em
/// andamento.
pub const PART_MAX: usize = 24 * 1024;

/// Conjunto de servidores MCP do container.
pub trait ContentSource: Send + Sync + 'static {
    type Server: ServerHandle;

    /// Acha um servidor MCP: `None` na rota do modo único (`/mcp`) e o nome da
    /// pasta na do modo vários (`/<pasta>/mcp`). A rota do modo que não está em
    /// uso responde [`OpenError::NotFound`]; quem chama não precisa saber o modo.
    ///
    /// Lê apenas o arquivo do servidor, necessário para conferir o acesso. Não
    /// conta como uso: requisições recusadas não impedem a liberação da RAM.
    fn open(
        &self,
        name: Option<&str>,
    ) -> impl Future<Output = Result<Self::Server, OpenError>> + Send;
}

/// Servidor MCP encontrado, ainda sem acesso conferido. Retrato do momento da
/// abertura; vale para uma requisição e não deve ser guardado.
pub trait ServerHandle: Send + Sync + 'static {
    type Active: ActiveServer;

    /// Campo `server` dos logs: a pasta, no modo vários, ou o nome do servidor.
    fn label(&self) -> &str;

    /// Token deste servidor. `None` significa que ele não declara um; segredo
    /// declarado e ausente já resultou em [`OpenError::Unavailable`].
    fn token(&self) -> Option<&Token>;

    /// Registra o início de um uso, que dura até o valor ser descartado. Chame
    /// só depois de conferir o acesso.
    ///
    /// Retoma o monitoramento de um servidor ocioso; se o conteúdo mudou nesse
    /// tempo, os canais abertos são avisados em seguida (005 RF-14).
    fn enter(&self) -> Self::Active;

    /// Abre um canal de avisos. Chame só depois de conferir o acesso. Não conta
    /// como uso: com o servidor ocioso, o aviso espera a próxima requisição.
    ///
    /// O canal se encerra quando `grant` deixa de valer, até um intervalo de
    /// atualização depois da mudança (008 RF-21). Com o servidor ocioso, isso
    /// também espera a próxima requisição.
    ///
    /// Espera até haver com o que comparar: nenhuma mudança posterior se perde
    /// (004 RF-11). Só então confirme o canal ao cliente.
    ///
    /// Respeite [`Interest::MAX_URIS`].
    fn subscribe_with(
        &self,
        interest: Interest,
        grant: Grant,
    ) -> impl Future<Output = Subscription> + Send;

    /// [`Self::subscribe_with`] de um canal que nunca perde o acesso.
    #[cfg(test)]
    fn subscribe(&self, interest: Interest) -> impl Future<Output = Subscription> + Send {
        self.subscribe_with(interest, Grant::always())
    }
}

/// Servidor MCP em uso, com acesso ao conteúdo.
///
/// As listas vêm prontas, em ordem e sem repetição, e podem estar vazias. Em
/// qualquer método, [`LoadFailed`] é uma falha passageira de leitura, sem versão
/// anterior em cache. Não a trate como lista vazia: o cliente descartaria o que
/// já conhece. Um arquivo apagado durante a leitura não é uma falha: ele fica fora
/// da lista. Se a própria pasta do servidor foi removida, as listas vêm vazias.
pub trait ActiveServer: Send + Sync + 'static {
    type Parts: PartReader;

    fn identity(&self) -> &Identity;

    fn limits(&self) -> Limits;

    /// Texto de `INSTRUCTIONS.md`. `None` se não existir ou for inválido.
    fn instructions(&self) -> impl Future<Output = Result<Option<Arc<str>>, LoadFailed>> + Send;

    /// Tools do usuário e, quando houver skills e a opção estiver ligada, as
    /// automáticas. Conflitos de nome já estão resolvidos.
    fn tools(&self) -> impl Future<Output = Result<Arc<List<Tool>>, LoadFailed>> + Send;

    fn tool(&self, name: &str) -> impl Future<Output = Result<Arc<Tool>, ItemError>> + Send {
        async move {
            let tools = self.tools().await?;
            tools.get(name).cloned().ok_or(ItemError::NotFound)
        }
    }

    /// Lista de prompts, sem os corpos.
    fn prompts(&self) -> impl Future<Output = Result<Arc<List<PromptInfo>>, LoadFailed>> + Send;

    fn prompt(&self, name: &str) -> impl Future<Output = Result<Arc<Prompt>, ItemError>> + Send;

    /// Arquivos de `resources/` e o `SKILL.md` de cada skill. Não lê o conteúdo
    /// dos primeiros.
    fn resources(&self)
    -> impl Future<Output = Result<Arc<List<ResourceInfo>>, LoadFailed>> + Send;

    /// Lê um resource ou qualquer arquivo de uma skill, listado ou não.
    ///
    /// Os bytes de um arquivo de skill conferem com o digest de uma chamada
    /// seguinte a [`Self::skill`], enquanto o arquivo não mudar (007 RF-14).
    fn read(
        &self,
        uri: &ResourceUri,
    ) -> impl Future<Output = Result<Resource<Self::Parts>, ItemError>> + Send;

    /// Cabeçalhos das skills, sem calcular digests.
    fn skills(&self) -> impl Future<Output = Result<Arc<List<SkillInfo>>, LoadFailed>> + Send;

    /// Skill com os digests dos arquivos. A primeira chamada lê todos eles, em
    /// partes; peça só as skills da página que será respondida.
    ///
    /// Uma skill removida depois da listagem dá [`SkillError::NotFound`], e uma
    /// que não para de mudar, [`SkillError::Changing`]: em uma lista, pule-as.
    fn skill(&self, name: &str) -> impl Future<Output = Result<Arc<Skill>, SkillError>> + Send;
}

/// O que só `tools` precisa saber para criar um processo. Fica fora de
/// [`ActiveServer`] para que `protocol` não veja caminhos.
pub trait ToolHost: ActiveServer {
    /// Campo `server` dos logs, como em [`ServerHandle::label`].
    fn label(&self) -> &str;

    /// Raiz do servidor MCP, absoluta e com os links simbólicos resolvidos.
    fn working_dir(&self) -> &Path;

    /// Pasta montada, da qual nenhum programa relativo pode sair (006 RF-09).
    fn mounted_dir(&self) -> &Path;

    /// Variáveis citadas em `token.env` por qualquer servidor MCP do container,
    /// desde o início do processo, mesmo que o arquivo tenha mudado ou sumido,
    /// para retirá-las do ambiente da tool (006 RF-13). No modo vários, exige
    /// ler o arquivo de todos os servidores; chame só quando a tool herdar
    /// variáveis. `WLM_TOKEN` e `WLM_TOKEN_FILE` não vêm aqui.
    ///
    /// Se o arquivo de algum servidor não puder ser interpretado, falha, e a
    /// tool não deve ser executada: o nome da variável seria desconhecido.
    fn secret_variables(&self) -> impl Future<Output = Result<Arc<[Box<str>]>, LoadFailed>> + Send;
}

/// Conteúdo de um resource.
#[derive(Debug)]
pub struct Resource<R> {
    pub mime_type: Arc<str>,
    /// Tamanho do arquivo, em bytes.
    pub size: u64,
    pub body: Body<R>,
}

#[derive(Debug)]
pub enum Body<R> {
    /// Arquivo UTF-8 inteiro, compartilhado com o cache.
    Text(Arc<str>),
    /// Outro arquivo inteiro, compartilhado com o cache. Vai em Base64.
    Blob(Arc<[u8]>),
    /// Arquivo maior que `WLM_CACHE_MAX_FILE`: nunca está inteiro na RAM, e a
    /// resposta também deve ser escrita em partes. O formato vem antes porque a
    /// resposta já começou quando a primeira parte chega.
    Parts { encoding: Encoding, reader: R },
}

/// Como o conteúdo é publicado (007 RF-08).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Text,
    Blob,
}

/// Leitura em partes de um arquivo grande. Conta como uso do servidor MCP até
/// ser descartada.
pub trait PartReader: Send + 'static {
    /// Próxima parte, com até [`PART_MAX`] bytes e nunca vazia; `None` no fim.
    /// A parte vale até a chamada seguinte, que reaproveita a memória.
    ///
    /// Todas são da variante anunciada em [`Body::Parts`]. Um texto nunca se
    /// divide no meio de um caractere. Toda parte binária, menos a última, tem
    /// tamanho múltiplo de 3: basta codificar cada uma em Base64 e juntá-las.
    ///
    /// O erro indica falha de leitura ou arquivo alterado no meio. Como a
    /// resposta já começou, resta interromper a conexão, sem completar o JSON.
    /// Depois do erro ou de `None`, não chame de novo.
    fn next(&mut self) -> impl Future<Output = Result<Option<Part<'_>>, LoadFailed>> + Send;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part<'a> {
    Text(&'a str),
    Blob(&'a [u8]),
}

/// Por que um servidor MCP não abriu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenError {
    /// Não existe: 404.
    NotFound,
    /// Existe, mas o arquivo do servidor é inválido ou o segredo dele falta:
    /// 503. Nunca atenda como se não houvesse token.
    Unavailable,
}

/// Falha passageira de leitura, já registrada no log. Erro interno (`-32603`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadFailed;

/// Por que um item não foi entregue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemError {
    /// Não existe ou está fora do ar por ser inválido.
    NotFound,
    /// Ver [`LoadFailed`].
    Failed,
}

/// Por que os digests de uma skill não vieram.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillError {
    /// Não existe ou está fora do ar.
    NotFound,
    /// Um arquivo não para de mudar, e não há digests anteriores. O aviso já foi
    /// para o log.
    Changing,
    /// [`LoadFailed`].
    Failed,
}

impl From<LoadFailed> for SkillError {
    fn from(_: LoadFailed) -> Self {
        Self::Failed
    }
}

impl From<LoadFailed> for ItemError {
    fn from(_: LoadFailed) -> Self {
        Self::Failed
    }
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotFound => "server not found",
            Self::Unavailable => "server unavailable",
        })
    }
}

impl fmt::Display for LoadFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the content could not be read")
    }
}

impl fmt::Display for ItemError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("item not found"),
            Self::Failed => LoadFailed.fmt(f),
        }
    }
}

impl Error for OpenError {}
impl Error for LoadFailed {}
impl Error for ItemError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::memory::{MemoryServer, MemorySource};

    /// O que uma rota genérica do axum exige: uma future `Send` e `'static`,
    /// mesmo com uma leitura em partes no meio.
    #[tokio::test]
    async fn generic_consumer_can_run_in_its_own_task() {
        async fn size<S: ContentSource>(source: Arc<S>, uri: ResourceUri) -> usize {
            let active = source.open(None).await.ok().unwrap().enter();
            let Body::Parts { mut reader, .. } = active.read(&uri).await.ok().unwrap().body else {
                panic!("the file must come in parts");
            };
            drop(active);
            let mut size = 0;
            while let Some(part) = reader.next().await.unwrap() {
                size += match part {
                    Part::Text(text) => text.len(),
                    Part::Blob(bytes) => bytes.len(),
                };
            }
            size
        }

        let server = MemoryServer::new("demo");
        server.set_max_file(1);
        server.put_resource("a", None, "x".repeat(PART_MAX + 1));
        let source = Arc::new(MemorySource::single(server));
        let uri = ResourceUri::resource("a").unwrap();
        let task = tokio::spawn(size(source, uri));
        assert_eq!(task.await.unwrap(), PART_MAX + 1);
    }

    #[test]
    fn errors_explain_themselves() {
        assert_eq!(ItemError::from(LoadFailed), ItemError::Failed);
        assert_eq!(ItemError::Failed.to_string(), LoadFailed.to_string());
        assert_ne!(
            OpenError::NotFound.to_string(),
            OpenError::Unavailable.to_string()
        );
        assert_eq!(ItemError::NotFound.to_string(), "item not found");
    }
}
