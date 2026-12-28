//! `server.json` ou `server.yaml`: identidade, acesso e limites.

use std::{io, path::Path, sync::Arc, thread, time::Duration};

use tokio::time::Instant;

use super::{
    disk::{DiskError, NO_TARGET, Stamp},
    guard::Known,
    model::{Identity, Limits},
    node::{self, Fields, Node},
    site::{Folder, Item, items_signature, signature},
};
use crate::config::{Token, value};

const FILE: &str = "server";
/// Campos aceitos, na ordem da spec, para as mensagens de erro.
const FIELDS: [&str; 6] = ["name", "title", "version", "token", "limits", "skillTools"];
const LIMIT_FIELDS: [&str; 2] = ["toolTimeout", "toolMaxOutput"];
/// Um arquivo alterado há menos que isto pode estar sendo escrito sem troca
/// atômica. Lido pela metade, ele poderia ficar sem o token e abrir o acesso.
///
/// No Docker Desktop, o container só vê uma mudança feita no macOS depois de
/// alguns milissegundos: até 48 em 450 medidas. A espera precisa passar disso.
const SETTLE: Duration = Duration::from_millis(100);
const SETTLE_TRIES: usize = 20;
/// Consultas durante [`SETTLE`].
const SETTLE_LOOKS: u32 = 5;
/// Intervalo entre as consultas a um arquivo que sumiu.
const RECHECK: Duration = Duration::from_millis(500);

/// O que o arquivo do servidor define, já com os valores padrão.
#[derive(Clone, Debug)]
pub struct Server {
    pub identity: Identity,
    pub limits: Limits,
    pub token: Option<Token>,
    pub skill_tools: bool,
}

/// Resultado de uma carga. O que falhou também fica guardado, para não reler o
/// arquivo a cada requisição recusada.
#[derive(Debug)]
pub struct Loaded {
    /// `None`: servidor MCP indisponível (003 RF-17 e 008 RF-05).
    pub server: Option<Arc<Server>>,
    /// Arquivo do segredo, que também é acompanhado.
    pub token_file: Option<Box<Path>>,
    /// `server` veio de um arquivo, e não da falta dele.
    is_declared: bool,
    /// O arquivo sumiu ou não para de mudar: enquanto isso não se confirma, vale
    /// a versão anterior, e o disco é consultado de novo neste momento.
    recheck_at: Option<Instant>,
    signature: u64,
}

/// De onde vem o token.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Secret {
    File(Box<Path>),
    Variable(Box<str>),
    Value(String),
}

struct Declaration {
    identity: Identity,
    limits: Limits,
    secret: Option<Secret>,
    skill_tools: bool,
}

/// Lê o arquivo do servidor. `previous` continua valendo se o novo for
/// inválido (005 RF-16), mas não se o segredo faltar (008 RF-05).
pub fn load(folder: &Folder, previous: Option<&Loaded>) -> Result<Loaded, DiskError> {
    let guards = &folder.site.guards;
    forget_removed(folder);
    folder.warn_ignored();
    let (item, is_settled) = settled(folder)?;
    let file = item.as_ref().map_or(FILE, |it| &it.file);
    let format = item.as_ref().map(|it| it.format);
    // Servidor sem arquivo não é uma versão válida (005 RF-17).
    let previous = previous.filter(|it| it.is_declared);
    let keep_previous = |recheck_at| {
        let token_file = previous.and_then(|it| it.token_file.clone());
        Loaded {
            server: previous.and_then(|it| it.server.clone()),
            is_declared: true,
            recheck_at,
            signature: file_signature(item.as_ref(), token_file.as_deref()),
            token_file,
        }
    };
    let (declaration, stamp) = match read(folder, item.as_ref()) {
        Ok(Ok(read)) => read,
        // Sumiu ou mudou depois de achado, ou falhou, já com o registro no log. A
        // versão anterior sem arquivo não serve: este pode pedir um token.
        Err(_) => {
            guards.protect(folder.name(), format);
            return Ok(keep_previous(Some(Instant::now() + RECHECK)));
        }
        Ok(Err((stamp, reason))) => {
            folder.journal().invalid(file, stamp, &reason);
            // Ele pode ter sido escrito para proteger o servidor.
            guards.protect(folder.name(), format);
            return Ok(keep_previous(None));
        }
    };
    let token_file = match &declaration.secret {
        Some(Secret::File(path)) => Some(path.clone()),
        _ => None,
    };
    if declaration.secret.is_some() {
        guards.protect(folder.name(), format);
    } else {
        let stamp = folder.stamp().ok();
        guards.suspect(folder.name(), stamp);
        if !is_settled || !guards.may_open(folder.name(), format, stamp) {
            return Ok(keep_previous(Some(Instant::now() + RECHECK)));
        }
    }
    let secret_stamp = token_file.as_deref().map(settle_secret);
    let signature = signature((items_signature(item.as_ref()), secret_stamp));
    let token = declaration.secret.as_ref().map(|it| resolve(it, folder));
    if file_signature(item.as_ref(), token_file.as_deref()) != signature {
        // O segredo mudou depois de conferido: o que foi lido pode ser só o começo.
        return Ok(keep_previous(Some(Instant::now() + RECHECK)));
    }
    let server = match token {
        Some(Err(reason)) => {
            folder.journal().invalid(file, stamp, &reason);
            None
        }
        token => Some(Arc::new(Server {
            identity: declaration.identity,
            limits: declaration.limits,
            token: token.and_then(Result::ok),
            skill_tools: declaration.skill_tools,
        })),
    };
    if server.is_some() {
        folder.journal().valid(file);
    }
    if server.is_some() && matches!(declaration.secret, Some(Secret::Value(_))) {
        let reason = "token.value keeps the token in the content folder; prefer file or env";
        folder.journal().warn("token_in_file", file, stamp, reason);
    }
    if server.as_ref().is_some_and(|it| it.token.is_none()) && !folder.site.global_token {
        let reason = "there is no global token and no server token: anyone can use this server";
        folder.journal().warn("access_open", file, stamp, reason);
    }
    Ok(Loaded {
        server,
        is_declared: item.is_some(),
        recheck_at: None,
        token_file,
        signature,
    })
}

impl Loaded {
    /// Vale sem uma nova consulta ao disco?
    pub fn is_final(&self) -> bool {
        self.recheck_at.is_none_or(|at| Instant::now() < at)
    }

    /// O que o disco tem já se confirmou? Se não, uma leitura futura pode mudar o
    /// resultado sem que o arquivo mude.
    pub fn is_settled(&self) -> bool {
        self.recheck_at.is_none()
    }

    pub fn is_current(&self, folder: &Folder) -> Result<bool, DiskError> {
        folder.warn_ignored();
        let item = folder.definition(FILE)?;
        let signature = file_signature(item.as_ref(), self.token_file.as_deref());
        Ok(signature == self.signature)
    }
}

/// Resumo do arquivo do servidor como está no disco.
pub fn disk_signature(folder: &Folder) -> Result<u64, DiskError> {
    Ok(items_signature(&folder.definition(FILE)?))
}

fn file_signature(item: Option<&Item>, token_file: Option<&Path>) -> u64 {
    signature((items_signature(item), token_file.map(Stamp::of_path)))
}

/// Acha o arquivo para abrir o servidor. Veja [`settle`].
fn settled(folder: &Folder) -> Result<(Option<Item>, bool), DiskError> {
    // Só espera por um arquivo ausente se ele puder ter acabado de sumir.
    let may_be_back = match folder.site.guards.known(folder.name()) {
        Known::Protected => true,
        Known::Nothing => folder.stamp()?.is_newer_than(SETTLE),
        Known::Open | Known::Missing => false,
    };
    settle(folder, may_be_back)
}

/// Acha o arquivo e espera um pouco se ele acabou de mudar, se o destino do link
/// falta ou, com `may_be_back`, se ele falta. `false` se ele não parou de mudar: o
/// que foi achado não basta para abrir o acesso.
///
/// A data pode vir de outro relógio, como o do macOS no Docker Desktop, e estar
/// no futuro. Por isso também serve ver a mesma versão durante [`SETTLE`].
fn settle(folder: &Folder, mut may_be_back: bool) -> Result<(Option<Item>, bool), DiskError> {
    let mut item = folder.definition(FILE)?;
    let mut absences = 1;
    let mut repeats = 0;
    for _ in 0..SETTLE_TRIES {
        let is_absent = item.as_ref().is_none_or(|it| it.stamp == Err(NO_TARGET));
        may_be_back |= item.is_some();
        let is_waiting = if is_absent {
            may_be_back && absences < SETTLE_LOOKS
        } else {
            let version = item.as_ref().and_then(Item::version);
            repeats < SETTLE_LOOKS && version.is_some_and(|it| it.is_newer_than(SETTLE))
        };
        if !is_waiting {
            return Ok((item, true));
        }
        thread::sleep(SETTLE / SETTLE_LOOKS);
        let next = folder.definition(FILE)?;
        let is_same = items_signature(&next) == items_signature(&item);
        repeats = if is_same { repeats + 1 } else { 0 };
        item = next;
        absences = if is_absent { absences + 1 } else { 1 };
    }
    Ok((item, false))
}

/// O mesmo para o arquivo de um segredo, que também pode estar sendo trocado.
/// Devolve a última versão vista.
fn settle_secret(path: &Path) -> Option<Stamp> {
    let mut stamp = Stamp::of_path(path);
    for _ in 0..2 * SETTLE_LOOKS {
        if stamp.is_some_and(|it| !it.is_newer_than(SETTLE)) {
            break;
        }
        thread::sleep(SETTLE / SETTLE_LOOKS);
        stamp = Stamp::of_path(path);
    }
    stamp
}

type ReadResult = Result<(Declaration, Option<Stamp>), (Option<Stamp>, String)>;

/// Sem o arquivo, valem os padrões.
fn read(folder: &Folder, item: Option<&Item>) -> Result<ReadResult, DiskError> {
    let Some(item) = item else {
        let empty = Node::Map(Vec::new());
        let declaration = parse(empty, folder, |_| String::new());
        let declaration = declaration.map_err(|reason| (None, reason));
        return Ok(declaration.map(|it| (it, None)));
    };
    // Só a versão que `settle` confirmou: outra pode ser o começo de uma gravação,
    // ainda sem o token.
    let read = folder.read_version(item).map_err(|error| match error {
        // Apagado ou em troca depois de achado. Não é o mesmo que não haver um: este
        // podia pedir um token.
        DiskError::Missing => {
            let error = io::Error::new(io::ErrorKind::NotFound, "the file is being replaced");
            folder.failed(&item.file, DiskError::Failed(error))
        }
        error => error,
    })?;
    Ok(read.and_then(|(text, stamp)| {
        let position = |path: &[&str]| node::position(item.format, &text, path);
        let declaration = node::parse(item.format, &text);
        match declaration.and_then(|node| parse(node, folder, position)) {
            Ok(declaration) => Ok((declaration, Some(stamp))),
            Err(reason) => Err((Some(stamp), reason)),
        }
    }))
}

/// `position` acha no arquivo o campo com este caminho. Os motivos não citam
/// nenhum texto do arquivo: o token pode estar no lugar errado, até como nome de
/// campo (003 RF-18).
fn parse(
    node: Node,
    folder: &Folder,
    position: impl Fn(&[&str]) -> String,
) -> Result<Declaration, String> {
    let mut fields = Fields::new(node, "")?;
    let secret = fields.take("token").map(parse_secret);
    // Antes do resto: a variável guarda um token mesmo que o arquivo tenha outro
    // erro.
    if let Some(Ok(Secret::Variable(name))) = &secret
        && (folder.site.variable)(name).is_some()
    {
        folder.site.guards.bar(name);
    }
    let not_empty = |text: &str| {
        if text.trim().is_empty() || text.contains(char::is_control) {
            Err("must have visible text in one line".to_owned())
        } else {
            Ok(text.into())
        }
    };
    let name: Option<Box<str>> = fields.parsed("name", not_empty)?;
    let name = name.unwrap_or_else(|| folder.default_name().into());
    let identity = Identity {
        title: fields
            .parsed("title", not_empty)?
            .unwrap_or_else(|| name.clone()),
        version: fields
            .parsed("version", not_empty)?
            .unwrap_or_else(|| "0.0.0".into()),
        name,
    };
    let secret = secret.transpose()?;
    let mut limits = folder.site.limits;
    if let Some(node) = fields.take("limits") {
        let mut fields = Fields::new(node, "limits")?;
        if let Some(timeout) = fields.parsed("toolTimeout", unquoted(value::duration))? {
            limits.tool_timeout = timeout;
        }
        let size = |text: &str| value::size(text, value::TOOL_OUTPUT_MAX);
        if let Some(output) = fields.parsed("toolMaxOutput", unquoted(size))? {
            limits.tool_max_output = output;
        }
        fields.finish_unnamed(&LIMIT_FIELDS, |name| position(&["limits", name]))?;
    }
    let skill_tools = fields
        .boolean("skillTools")?
        .unwrap_or(folder.site.skill_tools);
    fields.finish_unnamed(&FIELDS, |name| position(&[name]))?;
    Ok(Declaration {
        identity,
        limits,
        secret,
        skill_tools,
    })
}

/// Tira o valor recusado do motivo, que o traz no começo.
fn unquoted<T>(parse: impl Fn(&str) -> Result<T, String>) -> impl Fn(&str) -> Result<T, String> {
    move |text| {
        parse(text).map_err(|reason| {
            let reason = reason.strip_prefix(&format!("{text:?} "));
            reason.unwrap_or("is not valid").to_owned()
        })
    }
}

/// Como em [`parse`], sem nenhum texto do arquivo.
fn parse_secret(node: Node) -> Result<Secret, String> {
    const SHAPE: &str = "token must have exactly one of: file, env, value";
    let Node::Map(fields) = node else {
        return Err(SHAPE.to_owned());
    };
    let [(kind, Node::Text(text))] = fields.as_slice() else {
        return Err(format!("{SHAPE}, with a text"));
    };
    match kind.as_str() {
        "file" if Path::new(text).is_absolute() => Ok(Secret::File(Path::new(text).into())),
        "file" => Err("token.file must be an absolute path".to_owned()),
        "env" if is_variable_name(text) => Ok(Secret::Variable(text.as_str().into())),
        "env" => Err("token.env must be the name of an environment variable".to_owned()),
        "value" => Ok(Secret::Value(text.clone())),
        _ => Err(SHAPE.to_owned()),
    }
}

/// Nome de variável de ambiente, em `token.env` e em `env` de uma tool.
pub fn is_variable_name(text: &str) -> bool {
    !text.is_empty() && !text.contains(['=', '\0'])
}

fn resolve(secret: &Secret, folder: &Folder) -> Result<Token, String> {
    let (field, token) = match secret {
        Secret::File(path) => {
            #[cfg(test)]
            super::disk::testing::reach(super::disk::testing::Step::Open, path);
            ("token.file", Token::from_file(path))
        }
        Secret::Value(text) => ("token.value", Token::new(text)),
        Secret::Variable(name) => {
            let value = (folder.site.variable)(name).filter(|value| !value.is_empty());
            let token = match value.as_ref().map(|it| it.to_str()) {
                None => Err("the variable is missing or empty".to_owned()),
                Some(None) => Err("the variable is not UTF-8 text".to_owned()),
                Some(Some(text)) => Token::new(text),
            };
            ("token.env", token)
        }
    };
    token.map_err(|reason| format!("{field}: {reason}"))
}

/// Variáveis citadas em `token.env` por todos os servidores MCP do container, em
/// uma consulta ao disco. As de antes dela estão em
/// [`Guards`](super::guard::Guards) (006 RF-13).
#[derive(Clone, Debug)]
pub struct Secrets {
    pub variables: Arc<[Box<str>]>,
    signature: u64,
    /// Momento anterior à consulta ao disco.
    checked_at: std::time::Instant,
}

/// Lê o arquivo de todos os servidores. `None` se algum não pôde ser lido: a
/// variável que ele cita é desconhecida. As dos demais ficam registradas, e
/// também os servidores que pedem um token (005 RF-17).
pub fn load_secrets(folder: &Folder) -> Option<Secrets> {
    let checked_at = std::time::Instant::now();
    let mut variables = Vec::new();
    let mut seen = Vec::new();
    let mut is_complete = true;
    let guards = &folder.site.guards;
    forget_removed(folder);
    let all_visited = for_each_server(folder, |server| {
        // O arquivo ignorado pode ter um token, e ninguém saberia até o acesso.
        server.warn_ignored();
        // Um arquivo ainda em escrita pode não ter chegado ao token.
        let (item, is_settled) = settle(server, server.stamp()?.is_newer_than(SETTLE))?;
        is_complete &= is_settled;
        let format = item.as_ref().map(|it| it.format);
        let read = read(server, item.as_ref());
        // O que não pôde ser lido, ou ainda está sendo escrito, pode pedir um.
        let has_no_token = matches!(&read, Ok(Ok((it, _))) if it.secret.is_none());
        if has_no_token && is_settled {
            guards.suspect(server.name(), server.stamp().ok());
        } else {
            guards.protect(server.name(), format);
        }
        match read? {
            Ok((declaration, _)) => {
                if let Some(Secret::Variable(name)) = declaration.secret {
                    variables.push(name);
                }
            }
            Err((stamp, reason)) => {
                let file = item.as_ref().map_or(FILE, |it| &it.file);
                server.journal().invalid(file, stamp, &reason);
                is_complete = false;
            }
        }
        seen.push(server_signature(server, item.as_ref()));
        Ok(())
    });
    (is_complete && all_visited).then(|| Secrets {
        variables: variables.into(),
        signature: signature(seen),
        checked_at,
    })
}

impl Secrets {
    /// A consulta ao disco começou depois de `moment`?
    pub fn is_since(&self, moment: std::time::Instant) -> bool {
        self.checked_at >= moment
    }

    /// Confere o disco de novo. `None` se algum arquivo mudou.
    pub fn renewed(&self, folder: &Folder) -> Option<Self> {
        let checked_at = std::time::Instant::now();
        let mut seen = Vec::new();
        let all_visited = for_each_server(folder, |server| {
            let item = server.definition(FILE)?;
            seen.push(server_signature(server, item.as_ref()));
            Ok(())
        });
        (all_visited && signature(seen) == self.signature).then(|| Self {
            checked_at,
            ..self.clone()
        })
    }
}

/// Limita o registro de servidores. Quase sempre não consulta o disco.
fn forget_removed(folder: &Folder) {
    let is_gone = |name: &str| matches!(folder.root().find_dir(name), Err(DiskError::Missing));
    folder.site.guards.forget_removed(is_gone);
}

fn server_signature(server: &Folder, item: Option<&Item>) -> u64 {
    signature((server.default_name(), items_signature(item)))
}

/// Uma pasta aberta por vez, para não esgotar os descritores. A falha de uma não
/// impede as outras; `false` se houve alguma, já registrada no log.
fn for_each_server(
    folder: &Folder,
    mut visit: impl FnMut(&Folder) -> Result<(), DiskError>,
) -> bool {
    let site = &folder.site;
    if !site.multi {
        return visit(folder).is_ok();
    }
    let names = match site.server_names(folder.root()) {
        Ok(names) => names,
        Err(error) => {
            site.journal("").disk("", None, &error);
            return false;
        }
    };
    let mut all_visited = true;
    for name in names {
        match site.open_listed(&name) {
            Ok(folder) => all_visited &= visit(&folder).is_ok(),
            // Removida depois da listagem.
            Err(DiskError::Missing) => {}
            Err(error) => {
                site.journal(&name).disk("", None, &error);
                all_visited = false;
            }
        }
    }
    all_visited
}

#[cfg(test)]
mod tests {
    use tokio::time::advance;

    use super::*;
    use crate::content::{
        disk::testing::{Step, before},
        guard::ABSENCE,
        site::testing::{TestFolder, write},
    };

    fn load_one(text: &str) -> (Option<Arc<Server>>, Vec<String>) {
        let folder = TestFolder::new(&[("server.yaml", text)]);
        let loaded = load(&folder.open(), None).unwrap();
        (loaded.server, folder.log())
    }

    #[test]
    fn every_field_replaces_its_default() {
        let folder = TestFolder::new(&[]);
        let server = load(&folder.open(), None).unwrap().server.unwrap();
        assert_eq!(&*server.identity.name, "white-label-mcp");
        assert_eq!(&*server.identity.title, "white-label-mcp");
        assert_eq!(&*server.identity.version, "0.0.0");
        assert_eq!(server.limits, folder.site.limits);
        assert!(server.skill_tools && server.token.is_none());

        let (server, _) = load_one(
            "name: acme\ntitle: Acme\nversion: 1.2.0\nskillTools: false\n\
             limits: {toolTimeout: 5s, toolMaxOutput: 1MiB}\n",
        );
        let server = server.unwrap();
        assert_eq!(&*server.identity.title, "Acme");
        assert_eq!(&*server.identity.version, "1.2.0");
        assert_eq!(server.limits.tool_timeout, Duration::from_secs(5));
        assert_eq!(server.limits.tool_max_output, 1 << 20);
        assert!(!server.skill_tools);

        let folder = TestFolder::with(&[("acme/tools/x", "")], &[]).named("acme");
        let server = load(&folder.open(), None).unwrap().server.unwrap();
        assert_eq!(&*server.identity.name, "acme");
    }

    #[test]
    fn invalid_file_makes_the_server_unavailable_without_leaking() {
        for text in [
            "",
            "# all: commented\n",
            "- a",
            "name: 1",
            "name: ''",
            "tokens: {value: s3cret}",
            "token:",
            "token: s3cret",
            "token: {}",
            "token: {s3cret: }",
            "token: {s3cret: x}",
            "token: {value: }",
            "token: {value: s3cret, env: X}",
            "token: {value: 's3cret with space'}",
            "token: {file: s3cret}",
            "token: {file: /nonexistent/s3cret}",
            "token: {env: WLM_TEST_S3CRET_MISSING}",
            "token: {env: 'a=b'}",
            "limits: {toolTimeout: 1d}",
            "limits: {toolMaxOutput: 65MiB}",
            "limits: {other: 1}",
            "skillTools: yes",
            "other: 1",
        ] {
            let (server, log) = load_one(text);
            assert!(server.is_none(), "{text}");
            assert_eq!(log.len(), 1, "{text}: {log:?}");
            assert!(log[0].starts_with("content_invalid server.yaml"), "{log:?}");
            assert!(!log[0].contains("s3cret"), "{log:?}");
        }
    }

    /// 003 RF-18: um token pode ter sido digitado em qualquer lugar do arquivo.
    #[test]
    fn no_text_of_the_file_goes_to_the_log() {
        const MARK: &str = "s3cret-T0ken";
        let yaml = [
            "name: a\nMARK: x",
            "MARK:",
            "MARK: 1\nMARK: 2",
            "limits: {MARK: 1}",
            "limits: {toolTimeout: MARK}",
            "limits: {toolMaxOutput: MARK}",
            "limits: MARK",
            "limits: [MARK]",
            "skillTools: MARK",
            "title: [MARK]",
            "name: {MARK: MARK}",
            "version: {MARK: 1, MARK: 2}",
            "token: MARK",
            "token: {MARK: MARK}",
            "token: {value: a, MARK: b}",
            "token: {MARK: 1, MARK: 2}",
            "token: {file: MARK}",
            "token: {file: /nonexistent/MARK}",
            "token: {env: MARK}",
            "token: {value: 'MARK x'}",
            "MARK",
            "- MARK",
            "MARK: [",
            "name: 'MARK",
            "name: \"\\qMARK\"",
            "name: a: MARK",
            "name: *MARK",
            "&MARK MARK: x",
            "name: !!int MARK",
            "name: !!binary MARK",
            "%MARK\n---\nname: [",
            "name: a\n--- MARK",
            "name: a\n\tMARK: x",
            "base: &b {MARK: 1}\nlimits: *b",
            "limits: {<<: {MARK: 1}}",
        ];
        let json = [
            r#"{"name": "a", "MARK": 1}"#,
            r#"{"MARK": 1, "MARK": 2}"#,
            r#"{"token": {"value": "MARK", "value": "MARK"}}"#,
            r#"{"token": {"MARK": 1, "MARK": 2}}"#,
            r#"{"limits": {"MARK": 1}}"#,
            r#"{"limits": {"toolTimeout": "MARK"}}"#,
            r#"{"limits": {"toolMaxOutput": "MARK"}}"#,
            r#"{"skillTools": "MARK"}"#,
            r#"{"name": ["MARK"]}"#,
            r#"{"token": "MARK"}"#,
            r#"{"token": MARK}"#,
            r#"{"MARK"}"#,
            r#"{"MARK": "#,
            r#"{MARK: 1}"#,
            r#"{"name": "\qMARK"}"#,
            r#"{"name": "a"} MARK"#,
            r#"["MARK"]"#,
            r#""MARK""#,
            "MARK",
        ];
        let yaml = yaml.iter().map(|text| ("server.yaml", text));
        let json = json.iter().map(|text| ("server.json", text));
        for (file, text) in yaml.chain(json) {
            let text = text.replace("MARK", MARK);
            let folder = TestFolder::new(&[(file, &text)]);
            let server = load(&folder.open(), None).unwrap().server;
            assert!(server.is_none(), "{text}");
            load_secrets(&folder.open());
            let log = folder.log();
            assert!(!log.is_empty(), "{text}");
            for line in &log {
                assert!(line.starts_with("content_invalid"), "{text}: {line}");
                assert!(!line.to_lowercase().contains("s3cret"), "{text}: {line}");
            }
        }
    }

    #[test]
    fn unknown_field_is_shown_by_its_position() {
        for (file, text, expected) in [
            (
                "server.yaml",
                "name: a\nother: 1",
                "unknown field at line 2,",
            ),
            (
                "server.yaml",
                "name: a\nlimits:\n  toolTimeout: 1s\n  other: 1",
                "limits: unknown field at line 4,",
            ),
            (
                "server.json",
                "{\n\"limits\": {\n\"toolTimeout\": \"1s\",\n\"name\": 1}}",
                "limits: unknown field at line 4,",
            ),
            (
                "server.json",
                "{\"name\": \"a\",\n\"other\": {}}",
                "unknown field at line 2,",
            ),
        ] {
            let folder = TestFolder::new(&[(file, text)]);
            load(&folder.open(), None).unwrap();
            let log = folder.log().join("\n");
            let start = format!("content_invalid {file}: {expected}");
            assert!(log.starts_with(&start), "{log}");
            let accepted = match expected.starts_with("limits") {
                true => "toolTimeout, toolMaxOutput",
                false => "name, title, version, token, limits, skillTools",
            };
            assert!(log.ends_with(&format!("accepted: {accepted}")), "{log}");
        }
    }

    #[test]
    fn token_comes_from_file_variable_or_value() {
        let secret = TestFolder::new(&[("token", "from-file\n")]);
        let path = secret.path().canonicalize().unwrap().join("token");
        let (server, log) = load_one(&format!("token: {{file: {}}}", path.display()));
        assert_eq!(
            server.unwrap().token.as_ref().unwrap().expose(),
            "from-file"
        );
        assert!(log.is_empty(), "{log:?}");

        let (server, log) = load_one("token: {env: TOKEN_A}");
        assert_eq!(server.unwrap().token.as_ref().unwrap().expose(), "t0ken");
        assert!(log.is_empty(), "{log:?}");

        let (server, log) = load_one("token: {value: s3cret}");
        assert_eq!(server.unwrap().token.as_ref().unwrap().expose(), "s3cret");
        assert_eq!(log.len(), 1);
        assert!(log[0].starts_with("token_in_file server.yaml"), "{log:?}");
        assert!(!log[0].contains("s3cret"));
    }

    #[test]
    fn open_access_is_reported_once_per_version() {
        let folder = TestFolder::new(&[("server.yaml", "name: a")]);
        load(&folder.open(), None).unwrap();
        load(&folder.open(), None).unwrap();
        let log = folder.log();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].starts_with("access_open server.yaml"));
        folder.write("server.yaml", "name: b");
        load(&folder.open(), None).unwrap();
        assert_eq!(folder.log().len(), 1);

        let variables = [("WLM_MODE", "single"), ("WLM_TOKEN", "x")];
        let folder = TestFolder::with(&[("server.yaml", "name: a")], &variables);
        load(&folder.open(), None).unwrap();
        assert!(folder.log().is_empty());
    }

    #[test]
    fn previous_version_survives_a_broken_file_but_not_a_missing_secret() {
        let folder = TestFolder::new(&[("server.yaml", "name: a")]);
        let first = load(&folder.open(), None).unwrap();
        assert!(first.is_current(&folder.open()).unwrap());
        folder.write("server.yaml", "name: [");
        assert!(!first.is_current(&folder.open()).unwrap());
        let second = load(&folder.open(), Some(&first)).unwrap();
        assert_eq!(&*second.server.as_ref().unwrap().identity.name, "a");
        assert!(second.is_current(&folder.open()).unwrap());
        assert!(load(&folder.open(), None).unwrap().server.is_none());

        folder.write("server.yaml", "token: {file: /nonexistent/x}");
        assert!(
            load(&folder.open(), Some(&second))
                .unwrap()
                .server
                .is_none()
        );
    }

    #[test]
    fn secret_file_is_followed() {
        let folder = TestFolder::new(&[(".secret", "one")]);
        let path = folder.path().join(".secret");
        let text = format!("token: {{file: {}}}", path.display());
        folder.write("server.yaml", text);
        let loaded = load(&folder.open(), None).unwrap();
        assert!(loaded.is_current(&folder.open()).unwrap());
        folder.write(".secret", "two");
        assert!(!loaded.is_current(&folder.open()).unwrap());
    }

    #[test]
    fn secret_variables_come_from_every_server() {
        let files = [
            ("a/server.yaml", "token: {env: TOKEN_A}"),
            ("b/server.json", r#"{"token": {"env": "TOKEN_B"}}"#),
            ("b/server.yaml", "token: {env: IGNORED}"),
            ("c/tools/x", ""),
        ];
        let folder = TestFolder::with(&files, &[("WLM_MODE", "multi")]).named("c");
        let secrets = load_secrets(&folder.open()).unwrap();
        assert_eq!(barred(&folder), "TOKEN_A,TOKEN_B");
        assert!(secrets.renewed(&folder.open()).is_some());
        folder.write("d/server.yaml", "token: {");
        assert!(secrets.renewed(&folder.open()).is_none());
        assert!(load_secrets(&folder.open()).is_none());

        let folder = TestFolder::new(&[("server.yaml", "token: {env: TOKEN_A}")]);
        load_secrets(&folder.open()).unwrap();
        assert_eq!(barred(&folder), "TOKEN_A");
    }

    /// Nomes das variáveis que nenhuma tool recebe.
    fn barred(folder: &TestFolder) -> String {
        folder.site.guards.variables().join(",")
    }

    /// Um servidor que não pode ser lido não esconde os outros nem o que ele
    /// mesmo já citou.
    #[test]
    fn unreadable_server_does_not_hide_the_other_variables() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let files = [
            ("a/server.yaml", "token: {env: TOKEN_A}\nlimits: 1"),
            ("b/server.yaml", "["),
            ("c/server.yaml", "token: {env: TOKEN_C}"),
        ];
        let folder = TestFolder::with(&files, &[("WLM_MODE", "multi")]).named("c");
        assert!(load_secrets(&folder.open()).is_none());
        assert_eq!(barred(&folder), "TOKEN_A,TOKEN_C");

        folder.write("a/server.yaml", "token: {env: TOKEN_A}");
        folder.write("b/server.yaml", "name: b");
        assert!(load_secrets(&folder.open()).is_some());
        // Uma pasta sem permissão de leitura. O root lê tudo.
        let mode = |mode| {
            let path = folder.path().join("b");
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o000);
        let is_denied = fs::read_dir(folder.path().join("b")).is_err();
        let found = load_secrets(&folder.open());
        mode(0o755);
        assert_eq!(found.is_none(), is_denied);
    }

    /// O registro só tem nomes que existem no ambiente do processo.
    #[test]
    fn variables_outside_the_environment_are_not_kept() {
        let folder = TestFolder::new(&[]);
        for index in 0..20 {
            let text = format!("token: {{env: WLM_TEST_MISSING_{index}}}");
            write(folder.path(), "server.yaml", text);
            load_secrets(&folder.open()).unwrap();
        }
        assert_eq!(barred(&folder), "");
    }

    /// O arquivo em escrita ainda pode ganhar um token. Em uma máquina ocupada,
    /// quem escreve pode demorar mais que a espera; por isso há mais tentativas.
    #[test]
    fn file_being_written_is_read_only_when_it_settles() {
        let is_noticed = |_| {
            let folder = TestFolder::with(&[("a/tools/x", "")], &[("WLM_MODE", "multi")]);
            let folder = folder.named("a");
            let path = folder.path().join("b");
            std::fs::create_dir(&path).unwrap();
            let writer = thread::spawn(move || {
                for text in ["name: b\n", "token: {env: TOKEN_B}"] {
                    thread::sleep(SETTLE / 5);
                    std::fs::write(path.join("server.yaml"), text).unwrap();
                }
            });
            let secrets = load_secrets(&folder.open());
            writer.join().unwrap();
            secrets.is_some() && barred(&folder) == "TOKEN_B"
        };
        assert!((0..10).any(is_noticed));
    }

    /// O mesmo com a data de outro relógio, adiantado, como pode ser o do macOS
    /// para a máquina virtual do Docker Desktop.
    #[test]
    fn date_in_the_future_does_not_hide_a_file_being_written() {
        fn write(path: &Path, text: &str) {
            let later = std::time::SystemTime::now() + Duration::from_secs(3600);
            std::fs::write(path, text).unwrap();
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(later).unwrap();
        }
        let is_noticed = |_| {
            let folder = TestFolder::new(&[]);
            let path = folder.path().join("server.yaml");
            write(&path, "name: a\n");
            let writer = thread::spawn(move || {
                thread::sleep(SETTLE / 5);
                write(&path, "name: a\ntoken: {value: s3cret}");
            });
            let loaded = load(&folder.open(), None).unwrap();
            writer.join().unwrap();
            token(&loaded) == Some("s3cret")
        };
        assert!((0..10).any(is_noticed));

        // Parado, ele vale: a data errada não deixa o servidor fora do ar.
        let folder = TestFolder::new(&[]);
        write(&folder.path().join("server.yaml"), "name: a");
        assert!(load(&folder.open(), None).unwrap().server.is_some());
        assert!(load_secrets(&folder.open()).is_some());
    }

    /// O que uma gravação no lugar, em mais de um `write`, pode deixar por um
    /// instante: YAML válido, ainda sem o token.
    const PARTIAL: &str = "name: a\n";

    /// Muda o disco depois de a versão do arquivo ser confirmada, em cada momento
    /// em que isso pode ocorrer: antes de ele ser aberto e durante a leitura.
    fn change_before_reading(folder: &TestFolder, step: Step, change: fn(&Path)) {
        let path = folder.path().join("server.yaml");
        let file = path.clone();
        before(step, &path, move || change(&file));
    }

    /// 005 RF-17: só vale a versão que foi vista sem mudança.
    #[tokio::test(start_paused = true)]
    async fn file_rewritten_after_it_settled_never_opens_the_server() {
        fn write_part(path: &Path) {
            std::fs::write(path, PARTIAL).unwrap();
        }
        // Um link no lugar do arquivo é seguido na hora, para outro que é antigo.
        fn link(path: &Path) {
            std::fs::remove_file(path).unwrap();
            std::os::unix::fs::symlink("other.yaml", path).unwrap();
        }
        for (step, change) in [
            (Step::Open, write_part as fn(&Path)),
            (Step::Read, write_part),
            (Step::Open, link),
        ] {
            let folder = TestFolder::new(&[("server.yaml", TOKEN), ("other.yaml", PARTIAL)]);
            change_before_reading(&folder, step, change);
            let first = load(&folder.open(), None).unwrap();
            assert!(first.server.is_none());
            assert!(first.is_final() && !first.is_settled());

            // Com uma versão anterior, é ela que vale.
            folder.write("server.yaml", TOKEN);
            let second = load(&folder.open(), Some(&first)).unwrap();
            assert_eq!(token(&second), Some("s3cret"));
            change_before_reading(&folder, step, change);
            let third = load(&folder.open(), Some(&second)).unwrap();
            assert_eq!(token(&third), Some("s3cret"));
            advance(RECHECK).await;
            assert!(!third.is_final());
            folder.write("server.yaml", "token: {value: other}");
            let last = load(&folder.open(), Some(&third)).unwrap();
            assert_eq!(token(&last), Some("other"));
        }
    }

    /// O mesmo na leitura inicial e na das variáveis que guardam tokens.
    #[test]
    fn file_rewritten_after_it_settled_does_not_hide_its_variable() {
        for step in [Step::Open, Step::Read] {
            let folder = TestFolder::new(&[("server.yaml", "token: {env: TOKEN_A}")]);
            change_before_reading(&folder, step, |path| std::fs::write(path, PARTIAL).unwrap());
            assert!(load_secrets(&folder.open()).is_none());
            assert_eq!(folder.site.guards.known(""), Known::Protected);
            folder.write("server.yaml", "token: {env: TOKEN_A}");
            assert!(load_secrets(&folder.open()).is_some());
            assert_eq!(barred(&folder), "TOKEN_A");
        }
    }

    /// Meio segredo não vale como token.
    #[test]
    fn secret_rewritten_after_it_settled_is_not_used() {
        let folder = TestFolder::new(&[(".secret", "s3cret")]);
        let path = folder.path().canonicalize().unwrap().join(".secret");
        folder.write(
            "server.yaml",
            format!("token: {{file: {}}}", path.display()),
        );
        let rewrite = |text: &'static str| {
            let file = path.clone();
            before(Step::Open, &path, move || {
                std::fs::write(file, text).unwrap()
            });
        };
        rewrite("s");
        let first = load(&folder.open(), None).unwrap();
        assert!(first.server.is_none() && !first.is_settled());
        folder.write(".secret", "s3cret");
        let second = load(&folder.open(), Some(&first)).unwrap();
        assert_eq!(token(&second), Some("s3cret"));
        for text in ["o", ""] {
            rewrite(text);
            let third = load(&folder.open(), Some(&second)).unwrap();
            assert_eq!(token(&third), Some("s3cret"));
            assert!(!third.is_settled());
        }
        // Vazio e parado, ele falta (008 RF-05).
        assert!(
            load(&folder.open(), Some(&second))
                .unwrap()
                .server
                .is_none()
        );
    }

    const TOKEN: &str = "token: {value: s3cret}";

    fn token(loaded: &Loaded) -> Option<&str> {
        let token = loaded.server.as_ref()?.token.as_ref()?;
        Some(token.expose())
    }

    fn remove(folder: &TestFolder, path: &str) {
        std::fs::remove_file(folder.path().join(path)).unwrap();
    }

    /// 005 RF-17: apagar e recriar o arquivo nunca abre o servidor.
    #[tokio::test(start_paused = true)]
    async fn missing_file_opens_a_protected_server_only_after_a_while() {
        let folder = TestFolder::new(&[("server.yaml", TOKEN)]);
        let first = load(&folder.open(), None).unwrap();
        assert!(first.is_final());
        remove(&folder, "server.yaml");
        let second = load(&folder.open(), Some(&first)).unwrap();
        assert_eq!(token(&second), Some("s3cret"));
        assert!(second.is_final());
        advance(RECHECK).await;
        assert!(!second.is_final());
        // Fora do cache, não há versão anterior: indisponível, nunca aberto.
        assert!(load(&folder.open(), None).unwrap().server.is_none());

        // A pasta ainda está mudando: a contagem recomeça.
        folder.write("INSTRUCTIONS.md", "x");
        advance(ABSENCE).await;
        assert!(load(&folder.open(), None).unwrap().server.is_none());
        folder.write("server.json", r#"{"token": {"value": "other"}}"#);
        let third = load(&folder.open(), Some(&second)).unwrap();
        assert_eq!(token(&third), Some("other"));

        remove(&folder, "server.json");
        assert!(load(&folder.open(), None).unwrap().server.is_none());
        advance(ABSENCE).await;
        let open = load(&folder.open(), Some(&third)).unwrap();
        assert!(open.is_final() && open.server.unwrap().token.is_none());
    }

    /// 003 RF-04: um link quebrado não abre o servidor, nem depois do prazo de um
    /// arquivo ausente.
    #[tokio::test(start_paused = true)]
    async fn broken_link_never_opens_the_server() {
        let folder = TestFolder::new(&[]);
        folder.link("..data/server.yaml", "server.yaml");
        for _ in 0..2 {
            assert!(load(&folder.open(), None).unwrap().server.is_none());
            assert!(load_secrets(&folder.open()).is_none());
            advance(2 * ABSENCE).await;
        }
        let expected = ["content_invalid server.yaml: the link target does not exist"];
        assert_eq!(folder.log(), expected);
        folder.write("..data/server.yaml", TOKEN);
        let first = load(&folder.open(), None).unwrap();
        assert_eq!(token(&first), Some("s3cret"));

        // O destino some com o servidor em uso.
        remove(&folder, "..data/server.yaml");
        assert!(!first.is_current(&folder.open()).unwrap());
        let second = load(&folder.open(), Some(&first)).unwrap();
        assert_eq!(token(&second), Some("s3cret"));
        assert!(second.is_current(&folder.open()).unwrap());
        advance(2 * ABSENCE).await;
        let third = load(&folder.open(), Some(&second)).unwrap();
        assert_eq!(token(&third), Some("s3cret"));

        // Um JSON quebrado também não deixa valer o YAML aberto ao lado.
        remove(&folder, "server.yaml");
        folder.write("server.yaml", "name: open");
        folder.link("none", "server.json");
        assert!(load(&folder.open(), None).unwrap().server.is_none());
    }

    /// O Git apaga e recria o destino: quem chega no meio espera por ele, sem erro
    /// no log.
    #[test]
    fn link_target_being_recreated_is_waited_for() {
        // Em uma máquina ocupada, quem escreve pode demorar mais que a espera.
        let is_noticed = |_| {
            let folder = TestFolder::new(&[]);
            folder.link("..data/server.yaml", "server.yaml");
            let path = folder.path().to_owned();
            let writer = thread::spawn(move || {
                thread::sleep(SETTLE / 5);
                write(&path, "..data/server.yaml", TOKEN);
            });
            let loaded = load(&folder.open(), None).unwrap();
            writer.join().unwrap();
            let log = folder.log();
            token(&loaded) == Some("s3cret") && !log.iter().any(|it| it.contains("link"))
        };
        assert!((0..10).any(is_noticed));
    }

    /// O arquivo que protegia sumiu, e o outro formato não pede token.
    #[tokio::test(start_paused = true)]
    async fn other_format_does_not_open_a_protected_server_at_once() {
        let json = r#"{"token": {"value": "s3cret"}}"#;
        let folder = TestFolder::new(&[("server.json", json), ("server.yaml", "name: a")]);
        let first = load(&folder.open(), None).unwrap();
        remove(&folder, "server.json");
        let second = load(&folder.open(), Some(&first)).unwrap();
        assert_eq!(token(&second), Some("s3cret"));
        advance(ABSENCE).await;
        let third = load(&folder.open(), Some(&second)).unwrap();
        assert_eq!(&*third.server.as_ref().unwrap().identity.name, "a");
        assert_eq!(token(&third), None);

        // Tirar o token do próprio arquivo vale na hora.
        let folder = TestFolder::new(&[("server.yaml", TOKEN)]);
        load(&folder.open(), None).unwrap();
        folder.write("server.yaml", "name: a");
        let open = load(&folder.open(), None).unwrap().server.unwrap();
        assert!(open.token.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn recreated_folder_is_not_open_while_it_is_copied() {
        let files = [("a/server.yaml", TOKEN)];
        let folder = TestFolder::with(&files, &[("WLM_MODE", "multi")]).named("a");
        load(&folder.open(), None).unwrap();
        remove(&folder, "a/server.yaml");
        assert!(load(&folder.open(), None).unwrap().server.is_none());
        std::fs::remove_dir(folder.path().join("a")).unwrap();
        assert!(folder.site.open("a", &"a".into(), None).is_err());
        advance(ABSENCE).await;
        folder.write("a/prompts/x.md", "x");
        assert!(load(&folder.open(), None).unwrap().server.is_none());
        folder.write("a/server.yaml", TOKEN);
        assert_eq!(token(&load(&folder.open(), None).unwrap()), Some("s3cret"));
    }

    fn opens(folder: &TestFolder, name: &str) -> bool {
        let open = folder.site.open(name, &name.into(), None).ok().unwrap();
        load(&open, None).unwrap().server.is_some()
    }

    /// 005 RF-17, antes do primeiro acesso, seja qual for a forma do token.
    #[tokio::test(start_paused = true)]
    async fn removed_file_protects_a_server_that_was_only_read() {
        let files = [
            ("value/server.yaml", TOKEN),
            ("file/server.yaml", "token: {file: /nonexistent/x}"),
            ("env/server.json", r#"{"token": {"env": "TOKEN_A"}}"#),
            ("broken/server.yaml", "token: ["),
            ("open/server.yaml", "name: a"),
            ("bare/tools/x", ""),
        ];
        let folder = TestFolder::with(&files, &[("WLM_MODE", "multi")]).named("bare");
        load_secrets(&folder.open());
        for (file, _) in &files[..5] {
            remove(&folder, file);
        }
        // Uma pasta criada depois, lida por causa de uma tool de outro servidor.
        folder.write("new/server.yaml", TOKEN);
        load_secrets(&folder.open());
        remove(&folder, "new/server.yaml");
        let protected = ["value", "file", "env", "broken", "new"];
        for name in protected {
            assert!(!opens(&folder, name), "{name}");
        }
        assert!(opens(&folder, "open") && opens(&folder, "bare"));
        advance(ABSENCE - Duration::from_millis(1)).await;
        for name in protected {
            assert!(!opens(&folder, name), "{name}");
        }
        advance(Duration::from_millis(1)).await;
        for name in protected {
            assert!(opens(&folder, name), "{name}");
        }
    }

    /// Enquanto a leitura inicial não chega a um servidor, só abre o que não
    /// mudou desde o início do processo.
    #[tokio::test(start_paused = true)]
    async fn unread_server_does_not_open_if_its_folder_changed() {
        let files = [
            ("still/prompts/a.md", "x"),
            ("late/server.yaml", TOKEN),
            ("read/server.yaml", TOKEN),
            ("after/server.yaml", TOKEN),
        ];
        let folder = TestFolder::with(&files, &[("WLM_MODE", "multi")]).named("still");
        thread::sleep(SETTLE);
        let guards = &folder.site.guards;
        guards.set_first_read(Some(std::time::SystemTime::now()));
        // O relógio dos arquivos pode andar em passos de alguns milissegundos.
        thread::sleep(SETTLE);
        assert!(opens(&folder, "still"));
        remove(&folder, "late/server.yaml");
        assert!(!opens(&folder, "late"));
        // Quem percebe a mudança é a própria leitura inicial.
        remove(&folder, "read/server.yaml");
        load_secrets(&folder.open()).unwrap();
        guards.set_first_read(None);
        assert!(!opens(&folder, "read"));
        advance(ABSENCE).await;
        assert!(opens(&folder, "late") && opens(&folder, "read"));
        // Depois dela, um servidor novo sem token abre na hora.
        folder.write("new/prompts/a.md", "x");
        assert!(opens(&folder, "new"));
    }

    /// 005 RF-17: a falta do arquivo não é uma versão válida.
    #[test]
    fn broken_file_closes_a_server_that_had_none() {
        let folder = TestFolder::new(&[]);
        let first = load(&folder.open(), None).unwrap();
        assert!(first.server.is_some());
        folder.write("server.yaml", "token: {valeu: x}");
        let second = load(&folder.open(), Some(&first)).unwrap();
        assert!(second.server.is_none());
        folder.write("server.yaml", "[");
        let third = load(&folder.open(), Some(&second)).unwrap();
        assert!(third.server.is_none());
        // Nem apagado: podia ser uma proteção mal escrita.
        remove(&folder, "server.yaml");
        assert!(load(&folder.open(), Some(&third)).unwrap().server.is_none());
    }

    #[test]
    fn secret_variable_is_known_while_its_file_is_missing() {
        let folder = TestFolder::new(&[("server.yaml", "token: {env: TOKEN_A}")]);
        load(&folder.open(), None).unwrap();
        remove(&folder, "server.yaml");
        load_secrets(&folder.open()).unwrap();
        assert_eq!(barred(&folder), "TOKEN_A");
    }
}
