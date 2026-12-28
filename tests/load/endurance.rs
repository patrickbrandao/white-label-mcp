//! Teste de resistência (specs/010-qualidade-e-observabilidade.md, RF-24). Quem
//! o roda é run.sh, com `--endurance`; quem julga os números é endurance.jq.
//!
//! Os três tipos de cliente trabalham ao mesmo tempo, em ciclos iguais: carga e,
//! no fim, uma pausa em que o servidor precisa liberar o cache. Durante a carga:
//! - os clientes nascem e morrem o tempo todo, e dois em cada três somem sem se
//!   despedir, metade deles com uma requisição em andamento;
//! - o conteúdo é maior que o cache, e parte dele nunca entra nele;
//! - três roteiros mudam, quebram e apagam arquivos, um para resources, um para
//!   prompts e um para tools, e conferem quando o servidor nota.
//!
//! Toda resposta é conferida. A de um arquivo que muda precisa ser de um estado
//! que valia em até um intervalo de atualização, mais a folga, antes do pedido.
//! Um arquivo quebrado não é um estado novo: vale a versão anterior.
//!
//! A saída é uma linha JSON por evento: `plan`, `rest` (servidor em repouso,
//! antes e depois da carga), `tick` (a cada 2 s), `window` (latência em trechos
//! de até 30 s) e `total`. Os instantes são os de `/proc/uptime`, iguais em todos
//! os containers da máquina.

use std::{
    collections::BTreeMap,
    net::Shutdown,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
};

use super::*;

/// Requisições por segundo durante a carga, das quais 98% são de conteúdo.
const RATE: f64 = 345.0;
/// Clientes de cada tipo; somam [`CLIENTS`].
const KINDS: [(Kind, usize); 3] = [
    (Kind::Stateless, 80),
    (Kind::Session, 70),
    (Kind::HttpSse, 50),
];

/// Configuração do servidor. Prazos curtos fazem cada mecanismo agir muitas
/// vezes em uma hora.
const REFRESH: Duration = Duration::from_secs(2);
const IDLE: Duration = Duration::from_secs(4);
const SESSION: Duration = Duration::from_secs(15);

/// Quanto uma mudança pode demorar a aparecer: um intervalo e a mesma folga dos
/// testes de integração, para uma máquina ocupada.
const LAG: Duration = REFRESH.saturating_add(Duration::from_secs(1));
/// Vida de um cliente, sorteada entre os dois valores.
const LIFE: (Duration, Duration) = (Duration::from_secs(5), Duration::from_secs(15));
/// Fim de cada ciclo, sem requisição alguma. Mais que o dobro de [`IDLE`].
const PAUSE: u64 = 9;
/// Tempo que o passo mais longo de um roteiro pode levar.
const STEP: Duration = Duration::from_secs(8);
const WINDOW: u64 = 30;
const TICK: u64 = 2;
/// Com tantos erros, o resultado já é conhecido.
const ERRORS_MAX: usize = 200;

/// O que o servidor recebe, no formato de um arquivo `.env`.
pub fn settings() -> String {
    format!(
        "WLM_REFRESH_INTERVAL={}s\nWLM_IDLE_TIMEOUT={}s\nWLM_SESSION_TIMEOUT={}s",
        REFRESH.as_secs(),
        IDLE.as_secs(),
        SESSION.as_secs()
    )
}

/// Divisão do tempo, em segundos. Só depende da duração pedida.
///
/// O aquecimento termina quando tudo o que se acumula já se renovou ao menos uma
/// vez: um ciclo, que nunca é menor que a vida mais longa de um cliente somada à
/// validade da sessão que ele abandona (30 s) e inclui uma liberação do cache.
/// Vale também um doze avos da duração, para o alocador se acomodar.
struct Plan {
    cycle: u64,
    warm_cycles: u64,
    cycles: u64,
}

impl Plan {
    fn new(seconds: u64) -> Self {
        let cycle = (seconds / 30).clamp(30, 120);
        Self {
            cycle,
            warm_cycles: (seconds / 12).max(cycle).div_ceil(cycle),
            cycles: (seconds / cycle).max(2),
        }
    }

    fn total(&self) -> u64 {
        self.cycle * (self.warm_cycles + self.cycles)
    }

    fn load(&self) -> u64 {
        self.cycle - PAUSE
    }
}

// --- Conteúdo --------------------------------------------------------------------

/// Com [`RESOURCES`], passam dos 16 MB do cache: os do primeiro grupo entram e
/// saem dele, e os do segundo são maiores que o limite por arquivo, de 512 KB.
const EXTRA: [Group; 2] = [
    Group {
        prefix: "arquivo",
        extension: "md",
        size: 128 << 10,
        files: 100,
        weight: 4,
    },
    Group {
        prefix: "acervo",
        extension: "md",
        size: 768 << 10,
        files: 3,
        weight: 1,
    },
];
const SKILLS: usize = 2;

/// Início do nome dos arquivos que mudam. São os últimos de cada lista: a falta
/// de um deles não muda as páginas anteriores.
const CHANGING: &str = "zz-muda-";

pub fn write_content(root: &Path) -> Result<()> {
    let write = || {
        super::write_content(root)?;
        EXTRA.iter().try_for_each(|group| group.write(root))?;
        for index in 0..SKILLS {
            let folder = root.join(format!("skills/ajuda-{index:02}"));
            fs::create_dir_all(&folder)?;
            let text = format!(
                "---\nname: ajuda-{index:02}\ndescription: Ajuda número {index}\n---\n{}Fim da ajuda {index:02}.\n",
                "Siga os passos na ordem.\n".repeat(200)
            );
            fs::write(folder.join("SKILL.md"), text)?;
        }
        // Os arquivos novos são escritos aqui e só então movidos.
        fs::create_dir_all(root.join(".novo"))?;
        for file in changing() {
            fs::write(root.join(file.path()), file.content(1))?;
        }
        Ok(())
    };
    write().map_err(|e: std::io::Error| e.to_string())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Type {
    Resource,
    Prompt,
    Tool,
}

impl Type {
    const fn list(self) -> &'static str {
        match self {
            Self::Resource => "resources/list",
            Self::Prompt => "prompts/list",
            Self::Tool => "tools/list",
        }
    }

    const fn list_notice(self) -> &'static str {
        match self {
            Self::Resource => "notifications/resources/list_changed",
            Self::Prompt => "notifications/prompts/list_changed",
            Self::Tool => "notifications/tools/list_changed",
        }
    }
}

/// Arquivo que muda durante a carga.
struct Changing {
    kind: Type,
    name: String,
    /// Os últimos estados, do mais antigo ao atual.
    history: Mutex<Vec<State>>,
}

/// `version` é `None` enquanto o arquivo não existe. A troca do arquivo ocorreu
/// entre `begin` e `end`.
#[derive(Clone, Copy)]
struct State {
    version: Option<u32>,
    begin: Instant,
    end: Instant,
}

fn changing() -> Vec<Changing> {
    let now = Instant::now();
    let kinds = [(Type::Resource, 4), (Type::Prompt, 3), (Type::Tool, 2)];
    let files = kinds
        .into_iter()
        .flat_map(|(kind, files)| (0..files).map(move |index| (kind, index)));
    files
        .map(|(kind, index)| Changing {
            kind,
            name: format!("{CHANGING}{index:02}"),
            history: Mutex::new(vec![State {
                version: Some(1),
                begin: now,
                end: now,
            }]),
        })
        .collect()
}

impl Changing {
    fn path(&self) -> String {
        let name = &self.name;
        match self.kind {
            Type::Resource => format!("resources/{name}.md"),
            Type::Prompt => format!("prompts/{name}.md"),
            Type::Tool => format!("tools/{name}.yaml"),
        }
    }

    /// Sempre do mesmo tamanho: só a data mostra que o arquivo mudou.
    fn content(&self, version: u32) -> String {
        let name = &self.name;
        let text = format!(
            "{name}, versão {version:06}\n{}Fim da versão {version:06}.",
            "Uma linha que não muda.\n".repeat(150)
        );
        match self.kind {
            Type::Resource => text + "\n",
            Type::Prompt => format!(
                "---\ndescription: Muda durante a carga\narguments:\n  - name: texto\n    required: true\n---\n\
                 {text} {{{{texto}}}}\n"
            ),
            Type::Tool => format!(
                "description: Muda durante a carga\n\
                 command: [\"echo\", \"versão {version:06}\", \"Fim da versão {version:06}.\", \"{{{{text}}}}\"]\n\
                 params:\n  text:\n    type: string\n    required: true\n"
            ),
        }
    }

    /// Um conteúdo que o servidor precisa recusar.
    fn broken(&self) -> &'static str {
        match self.kind {
            Type::Tool => "description: Quebrada\ncommand: [\"echo\"\n",
            _ => "---\ndescription: [sem fim\n---\nTexto\n",
        }
    }

    /// Método, `Mcp-Name` e campos de `params`.
    fn request(&self) -> (&'static str, String, String) {
        let name = &self.name;
        match self.kind {
            Type::Resource => {
                let uri = format!("wlm://resources/{name}.md");
                let params = format!("\"uri\":\"{uri}\"");
                ("resources/read", uri, params)
            }
            Type::Prompt => (
                "prompts/get",
                name.clone(),
                format!(r#""name":"{name}","arguments":{{"texto":"olá"}}"#),
            ),
            Type::Tool => (
                "tools/call",
                name.clone(),
                format!(r#""name":"{name}","arguments":{{"text":"olá"}}"#),
            ),
        }
    }

    fn history(&self) -> MutexGuard<'_, Vec<State>> {
        self.history.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Versões que uma resposta a um pedido enviado em `sent` pode trazer.
    fn allowed(&self, sent: Instant) -> Vec<Option<u32>> {
        let history = self.history();
        let replaced = history.iter().skip(1).map(|next| next.end + LAG);
        let ends = replaced.map(Some).chain([None]);
        history
            .iter()
            .zip(ends)
            .filter(|(_, end)| end.is_none_or(|end| end >= sent))
            .map(|(state, _)| state.version)
            .collect()
    }

    /// A versão que a resposta traz; `None` se ela diz que o item não existe.
    fn version_in(&self, body: &str) -> Result<Option<u32>> {
        if ["-32602", "-32002"]
            .iter()
            .any(|code| body.contains(&format!("\"error\":{{\"code\":{code}")))
        {
            return Ok(None);
        }
        let version = body
            .split_once("versão ")
            .and_then(|(_, rest)| rest.get(..6)?.parse().ok())
            .filter(|version| body.contains(&format!("Fim da versão {version:06}.")));
        match version {
            Some(version) if body.contains("\"result\":") => Ok(Some(version)),
            _ => Err(format!("{}: resposta inesperada: {body:.300}", self.path())),
        }
    }
}

/// Resposta de uma lista sem os itens que mudam, e o nome deles. Um item é um
/// objeto dentro do resultado, no terceiro nível.
fn without_changing(body: &[u8]) -> (Vec<u8>, String) {
    let (mut kept, mut removed) = (Vec::with_capacity(body.len()), Vec::new());
    let (mut depth, mut start) = (0, 0);
    let (mut in_text, mut escaped) = (false, false);
    for (index, byte) in body.iter().enumerate() {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if in_text => escaped = true,
            b'"' => in_text = !in_text,
            _ if in_text => {}
            b'{' => {
                depth += 1;
                if depth == 3 {
                    kept.extend_from_slice(&body[start..index]);
                    start = index;
                }
            }
            b'}' => {
                if depth == 3 && find(&body[start..index], CHANGING.as_bytes()).is_some() {
                    removed.extend_from_slice(&body[start..=index]);
                    start = index + 1;
                    if kept.last() == Some(&b',') {
                        kept.pop();
                    }
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    kept.extend_from_slice(&body[start..]);
    (kept, String::from_utf8_lossy(&removed).into_owned())
}

// --- Requisições sorteadas -----------------------------------------------------------

enum Target {
    /// Resposta sempre igual.
    Same(Request),
    /// Página de uma lista; a última é a que tem os itens que mudam.
    Page {
        request: Request,
        kind: Type,
        is_last: bool,
    },
    /// Posição em [`Shared::files`].
    Changing(usize),
}

struct Slot {
    weight: u32,
    /// Como aparece no relatório.
    label: &'static str,
    targets: Vec<Target>,
}

/// As requisições de um tipo de cliente, com as respostas certas já conferidas.
fn build_mix(client: &mut Client, files: &[Changing]) -> Result<Vec<Slot>> {
    let mut mix = Vec::new();
    let mut same = |category: Category, label| {
        mix.push(Slot {
            weight: category.weight,
            label,
            targets: category.requests.into_iter().map(Target::Same).collect(),
        });
    };
    let (lists, items): (Vec<_>, Vec<_>) = content_mix()
        .into_iter()
        .partition(|category| category.requests[0].method.ends_with("/list"));
    for category in items {
        let label = category.requests[0].method;
        same(category, label);
    }
    let [rotating, uncached] = EXTRA.each_ref().map(Group::requests);
    same(rotating, "resources/read, além do teto do cache");
    same(uncached, "resources/read, grande demais para o cache");
    let skills = (0..SKILLS).map(|index| {
        Request::new(
            "tools/call",
            Some("read_skill".into()),
            format!(r#""name":"read_skill","arguments":{{"name":"ajuda-{index:02}"}}"#),
            vec![format!("Fim da ajuda {index:02}.")],
        )
    });
    let skills = Category {
        weight: 1,
        requests: skills.collect(),
    };
    same(skills, "read_skill");
    same(tools_mix().remove(0), TOOL_LABEL);

    for (kind, weight, label) in [
        (Type::Resource, 3, "resources/read, arquivo que muda"),
        (Type::Prompt, 2, "prompts/get, arquivo que muda"),
        (Type::Tool, 1, TOOL_LABEL),
    ] {
        let of_kind = |index: &usize| files[*index].kind == kind;
        mix.push(Slot {
            weight,
            label,
            targets: (0..files.len())
                .filter(of_kind)
                .map(Target::Changing)
                .collect(),
        });
    }
    for target in mix.iter().flat_map(|slot| &slot.targets) {
        if let Target::Same(request) = target {
            client.call(request)?;
        }
    }
    for category in lists {
        let kind = [Type::Resource, Type::Prompt, Type::Tool]
            .into_iter()
            .find(|kind| kind.list() == category.requests[0].method)
            .ok_or("lista desconhecida")?;
        mix.push(Slot {
            weight: category.weight,
            label: kind.list(),
            targets: pages(client, kind)?,
        });
    }
    Ok(mix)
}

/// Percorre uma lista e confere que nenhum item falta.
fn pages(client: &mut Client, kind: Type) -> Result<Vec<Target>> {
    let mut missing: Vec<String> = match kind {
        Type::Resource => RESOURCES
            .iter()
            .chain(&EXTRA)
            .flat_map(|group| (0..group.files).map(move |index| (group, index)))
            .map(|(group, index)| format!("/{}.{}\"", group.name(index), group.extension))
            .collect(),
        Type::Prompt => (0..PROMPTS)
            .map(|index| format!("\"estilo-{index:02}\""))
            .collect(),
        Type::Tool => (0..TOOLS)
            .map(|index| format!("\"eco-{index:02}\""))
            .chain(["\"read_skill\"".into()])
            .collect(),
    };
    let mut pages = Vec::new();
    let mut params = String::new();
    loop {
        let id = client.send(kind.list(), None, &params)?;
        client.receive(200)?;
        let (body, _) = without_changing(&client.body);
        let request = Request::new(kind.list(), None, params, Vec::new());
        request.learn(id, &body)?;
        let text = String::from_utf8_lossy(&body);
        missing.retain(|item| !text.contains(item.as_str()));
        let next = text
            .split_once("\"nextCursor\":\"")
            .and_then(|(_, rest)| rest.split_once('"'));
        params = next.map_or_else(String::new, |(cursor, _)| {
            format!("\"cursor\":\"{cursor}\"")
        });
        let is_last = next.is_none();
        pages.push(Target::Page {
            request,
            kind,
            is_last,
        });
        if is_last {
            break;
        }
    }
    match missing.first() {
        None => Ok(pages),
        Some(item) => Err(format!("{}: falta {item}", kind.list())),
    }
}

// --- Estado comum ------------------------------------------------------------------

/// Chamadas que criam um processo. A latência delas não entra na meta.
const TOOL_LABEL: &str = "tools/call, com processo";
/// As de [`press_tools`].
const BURST_LABEL: &str = "tools/call, da rajada";

struct Shared<'a> {
    address: SocketAddr,
    metrics: SocketAddr,
    folder: &'a Path,
    plan: Plan,
    start: Instant,
    files: Vec<Changing>,
    /// Na ordem de [`KINDS`].
    mixes: Vec<Vec<Slot>>,
    stop: AtomicBool,
    tally: Mutex<Tally>,
    /// Avisos recebidos pelo canal que fica aberto do início ao fim.
    notices: [(&'static str, AtomicU64); 4],
}

const UPDATED: &str = "notifications/resources/updated";

#[derive(Default)]
struct Tally {
    /// Latências de conteúdo, em microssegundos, desde o último `tick` e desde o
    /// começo da janela.
    tick: Vec<u64>,
    window: Vec<u64>,
    /// Latências das tools, em toda a carga.
    tools: Vec<u64>,
    requests: BTreeMap<&'static str, u64>,
    /// Trocas de arquivo conferidas.
    changes: BTreeMap<&'static str, u64>,
    slowest_change: Duration,
    /// Respostas de item inexistente, certas porque o arquivo não existia.
    expected_errors: u64,
    /// Clientes por forma de encerramento.
    clients: BTreeMap<&'static str, u64>,
    errors: Vec<String>,
}

impl Shared<'_> {
    fn tally(&self) -> MutexGuard<'_, Tally> {
        self.tally.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn fail(&self, error: String) {
        let mut tally = self.tally();
        let at = self.start.elapsed().as_secs();
        tally.errors.push(format!("aos {at} s, {error}"));
        if tally.errors.len() >= ERRORS_MAX {
            self.stop.store(true, Relaxed);
        }
    }

    fn end(&self) -> Instant {
        self.start + Duration::from_secs(self.plan.total())
    }

    fn is_over(&self) -> bool {
        self.stop.load(Relaxed) || Instant::now() >= self.end()
    }

    /// Carga que resta no ciclo de `time`; zero na pausa.
    fn load_left(&self, time: Instant) -> Duration {
        let cycle = Duration::from_secs(self.plan.cycle).as_nanos();
        let place = time.saturating_duration_since(self.start).as_nanos() % cycle;
        let place = Duration::from_nanos(place.try_into().unwrap_or(u64::MAX));
        Duration::from_secs(self.plan.load()).saturating_sub(place)
    }

    /// Espera haver `needed` de carga pela frente. `false` se o teste acabou.
    fn wait_for_load(&self, needed: Duration) -> bool {
        while !self.is_over() {
            if self.load_left(Instant::now()) >= needed {
                return true;
            }
            thread::sleep(Duration::from_millis(100));
        }
        false
    }

    fn notices(&self, method: &str) -> u64 {
        let known = self.notices.iter().find(|(name, _)| *name == method);
        known.map_or(0, |(_, count)| count.load(Relaxed))
    }

    /// Envia e confere uma requisição.
    fn call(&self, client: &mut Client, target: &Target) -> Result<()> {
        match target {
            Target::Same(request) => client.call(request).map(drop),
            Target::Changing(index) => self.probe(client, &self.files[*index]).map(drop),
            Target::Page {
                request,
                kind,
                is_last,
            } => {
                let sent = Instant::now();
                let id = client.send(request.method, None, &request.params)?;
                client.receive(200)?;
                let (body, changing) = without_changing(&client.body);
                request.check(id, &body)?;
                let files = self.files.iter().filter(|file| file.kind == *kind);
                for file in files {
                    let is_listed = *is_last && changing.contains(&file.name);
                    let allowed = file.allowed(sent);
                    if *is_last && allowed.iter().all(|state| state.is_some() != is_listed) {
                        let what = if is_listed { "ainda traz" } else { "não traz" };
                        return Err(format!("{}: {what} {}", request.method, file.path()));
                    }
                }
                Ok(())
            }
        }
    }

    /// Lê um arquivo que muda e confere se a versão é aceitável agora.
    fn probe(&self, client: &mut Client, file: &Changing) -> Result<Option<u32>> {
        let sent = Instant::now();
        let (method, name, params) = file.request();
        let id = client.send(method, Some(&name), &params)?;
        if client.kind == Kind::HttpSse {
            client.receive(202)?;
        } else {
            // O código de um item inexistente varia com a versão do protocolo.
            let status = client.posts.response(&mut client.body)?.status;
            if !matches!(status, 200 | 400 | 404) {
                return Err(format!("{}: resposta {status}", file.path()));
            }
        }
        if split_id(id, &client.body).is_none() {
            return Err(format!("{}: resposta de outra requisição", file.path()));
        }
        let version = file.version_in(&String::from_utf8_lossy(&client.body))?;
        let allowed = file.allowed(sent);
        if !allowed.contains(&version) {
            return Err(format!(
                "{}: veio {version:?}, e valia {allowed:?} (versão do arquivo; None é sem arquivo)",
                file.path()
            ));
        }
        if version.is_none() {
            self.tally().expected_errors += 1;
        }
        Ok(version)
    }
}

// --- Clientes ----------------------------------------------------------------------

/// Um cliente depois do outro, no mesmo IP, até o fim do teste.
fn serve_place(shared: &Shared<'_>, number: usize) {
    let mut kind = 0;
    let mut first = 0;
    while number >= first + KINDS[kind].1 {
        first += KINDS[kind].1;
        kind += 1;
    }
    let mix = &shared.mixes[kind];
    let kind = KINDS[kind].0;
    let mut random = Random::new(number as u64 + 1);
    let period = Duration::from_secs_f64(CLIENTS as f64 / RATE);
    let mut client = None;
    // As primeiras vidas acabam em horas diferentes.
    let mut dies = shared.start + LIFE.1.mul_f64(fraction(&mut random));
    let mut round = 0;
    loop {
        let planned = shared.start + period.mul_f64(f64::from(round) + fraction(&mut random));
        round += 1;
        if planned >= shared.end() || shared.stop.load(Relaxed) {
            break;
        }
        if shared.load_left(planned).is_zero() {
            continue;
        }
        if client.is_none() {
            // Um erro já reprova; a carga segue, para mostrar o resto.
            client = open(shared, kind, number);
        }
        let Some(open_client) = &mut client else {
            thread::sleep(Duration::from_secs(1));
            continue;
        };
        sleep_until(planned);
        let slot = pick_slot(mix, &mut random);
        let target = &slot.targets[random.below(slot.targets.len() as u32) as usize];
        let result = shared.call(open_client, target);
        let now = Instant::now();
        if let Err(error) = result {
            shared.fail(error);
            client = None;
            continue;
        }
        let latency = micros(now - planned);
        {
            let mut tally = shared.tally();
            *tally.requests.entry(slot.label).or_default() += 1;
            if slot.label == TOOL_LABEL {
                tally.tools.push(latency);
            } else {
                tally.tick.push(latency);
                tally.window.push(latency);
            }
        }
        // A troca vem logo após uma resposta, e não atrasa a requisição seguinte.
        if now >= dies && shared.load_left(now) > Duration::from_secs(1) {
            if let Some(old) = client.take() {
                end_client(shared, old, target, &mut random);
            }
            client = open(shared, kind, number);
            dies = now + LIFE.0 + (LIFE.1 - LIFE.0).mul_f64(fraction(&mut random));
        }
    }
    if let Some(Err(error)) = client.map(Client::close) {
        shared.fail(error);
    }
}

fn fraction(random: &mut Random) -> f64 {
    f64::from(random.below(u32::MAX)) / f64::from(u32::MAX)
}

fn pick_slot<'a>(mix: &'a [Slot], random: &mut Random) -> &'a Slot {
    let mut point = random.below(mix.iter().map(|slot| slot.weight).sum());
    for slot in mix {
        if point < slot.weight {
            return slot;
        }
        point -= slot.weight;
    }
    unreachable!("o sorteio é menor que a soma dos pesos")
}

/// Abre um cliente. Um em cada quatro sem sessão assina os avisos, e metade dos
/// que têm sessão fecha o canal, como fazem clientes simples.
fn open(shared: &Shared<'_>, kind: Kind, number: usize) -> Option<Client> {
    let connect = || {
        let mut client = Client::connect(kind, shared.address, number)?;
        match kind {
            Kind::Stateless if number.is_multiple_of(4) => {
                client.events = Some(listen(&client, shared)?);
            }
            Kind::Session if number.is_multiple_of(2) => client.events = None,
            _ => {}
        }
        Ok(client)
    };
    connect().map_err(|error| shared.fail(error)).ok()
}

/// Encerra como um cliente real: um em cada três se despede, um some depois de
/// uma resposta e um some sem esperar por ela.
fn end_client(shared: &Shared<'_>, mut client: Client, target: &Target, random: &mut Random) {
    let label = match random.below(3) {
        0 => {
            if let Err(error) = client.close() {
                shared.fail(error);
            }
            "encerrados pelo cliente"
        }
        1 => "abandonados",
        _ => {
            let sent = match target {
                Target::Same(request) | Target::Page { request, .. } => {
                    client.send(request.method, request.name.as_deref(), &request.params)
                }
                Target::Changing(index) => {
                    let (method, name, params) = shared.files[*index].request();
                    client.send(method, Some(&name), &params)
                }
            };
            if let Err(error) = sent {
                shared.fail(error);
            }
            "abandonados com requisição em andamento"
        }
    };
    *shared.tally().clients.entry(label).or_default() += 1;
}

/// `subscriptions/listen` para todas as listas e os resources que mudam.
fn listen(client: &Client, shared: &Shared<'_>) -> Result<Connection> {
    let uris: Vec<String> = shared
        .files
        .iter()
        .filter(|file| file.kind == Type::Resource)
        .map(|file| format!("\"{}\"", file.request().1))
        .collect();
    let params = format!(
        r#""notifications":{{"toolsListChanged":true,"promptsListChanged":true,"resourcesListChanged":true,"resourceSubscriptions":[{}]}}"#,
        uris.join(",")
    );
    let mut channel = Client {
        kind: Kind::Stateless,
        posts: Connection::open(shared.address)?,
        events: None,
        path: client.path.clone(),
        headers: client.headers.clone(),
        next_id: 1,
        body: Vec::new(),
    };
    channel.send("subscriptions/listen", None, &params)?;
    channel.posts.open_events()?;
    channel.posts.event(&mut channel.body)?;
    if find(
        &channel.body,
        b"\"notifications/subscriptions/acknowledged\"",
    )
    .is_none()
    {
        let body = String::from_utf8_lossy(&channel.body);
        return Err(format!("canal de avisos sem confirmação: {body:.300}"));
    }
    Ok(channel.posts)
}

/// Conta os avisos do canal que fica aberto até o fim do teste.
fn count_notices(shared: &Shared<'_>, mut channel: Connection) {
    let mut data = Vec::new();
    loop {
        if let Err(error) = channel.event(&mut data) {
            if !shared.is_over() {
                shared.fail(format!("canal de avisos permanente: {error}"));
            }
            return;
        }
        let text = String::from_utf8_lossy(&data);
        for (method, count) in &shared.notices {
            if text.contains(&format!("\"method\":\"{method}\"")) {
                count.fetch_add(1, Relaxed);
            }
        }
    }
}

// --- Roteiros dos arquivos que mudam -----------------------------------------------------

/// Um arquivo de cada vez: troca o conteúdo; quebra e corrige; apaga e recria.
fn run_script(shared: &Shared<'_>, kind: Type, client_kind: Kind, number: usize) {
    let files: Vec<_> = shared
        .files
        .iter()
        .filter(|file| file.kind == kind)
        .collect();
    let mut client = None;
    let mut version = 1;
    for round in 0.. {
        let file = files[(round / 3) % files.len()];
        // Um resource é qualquer texto: não há como quebrá-lo.
        if (round % 3 == 1 && kind == Type::Resource) || !shared.wait_for_load(STEP) {
            if shared.is_over() {
                break;
            }
            continue;
        }
        if client.is_none() {
            client = open(shared, client_kind, number);
        }
        let Some(open_client) = &mut client else {
            thread::sleep(Duration::from_secs(1));
            continue;
        };
        let mut script = Script {
            shared,
            client: open_client,
            file,
        };
        version += 1;
        let result = match round % 3 {
            0 => script.replace(version, "conteúdo trocado"),
            1 => script.break_and_fix(version),
            _ => script.remove_and_create(version),
        };
        if let Err(error) = result {
            shared.fail(error);
            client = None;
            // O arquivo volta a ser válido, para o erro não se repetir.
            version += 1;
            if let Err(error) = write(shared, file, Some(version)) {
                shared.fail(error);
            }
        }
        thread::sleep(Duration::from_millis(500));
    }
    if let Some(Err(error)) = client.map(Client::close) {
        shared.fail(error);
    }
}

/// Troca ou apaga um arquivo e anota o novo estado. Devolve a hora da troca.
fn write(shared: &Shared<'_>, file: &Changing, version: Option<u32>) -> Result<Instant> {
    let path = shared.folder.join(file.path());
    // Quem confere uma resposta espera a anotação.
    let mut history = file.history();
    let begin = Instant::now();
    match version {
        Some(version) => put(shared, file, &file.content(version))?,
        None => fs::remove_file(path).map_err(|e| e.to_string())?,
    }
    let end = Instant::now();
    history.push(State {
        version,
        begin,
        end,
    });
    // Estados que nenhuma resposta futura pode trazer.
    while history.len() > 1 && begin - history[1].begin > 10 * LAG {
        history.remove(0);
    }
    Ok(end)
}

/// Grava ao lado e move: ninguém lê um arquivo pela metade.
fn put(shared: &Shared<'_>, file: &Changing, content: &str) -> Result<()> {
    let path = file.path();
    let new = shared.folder.join(".novo").join(path.replace('/', "-"));
    fs::write(&new, content)
        .and_then(|()| fs::rename(&new, shared.folder.join(&path)))
        .map_err(|e| format!("{path}: {e}"))
}

struct Script<'a> {
    shared: &'a Shared<'a>,
    client: &'a mut Client,
    file: &'a Changing,
}

impl Script<'_> {
    /// Grava a versão e confere que ela aparece a tempo.
    fn replace(&mut self, version: u32, label: &'static str) -> Result<()> {
        let is_resource = self.file.kind == Type::Resource;
        self.change(Some(version), label, is_resource.then_some(UPDATED))
    }

    fn change(
        &mut self,
        version: Option<u32>,
        label: &'static str,
        notice: Option<&str>,
    ) -> Result<()> {
        let before = notice.map(|method| (method, self.shared.notices(method)));
        let changed = write(self.shared, self.file, version)?;
        while self.shared.probe(self.client, self.file)? != version {
            thread::sleep(self.pause());
        }
        let delay = changed.elapsed();
        if let Some((method, before)) = before {
            while self.shared.notices(method) == before {
                if changed.elapsed() > LAG {
                    return Err(format!("{}: faltou o aviso {method}", self.file.path()));
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
        let mut tally = self.shared.tally();
        *tally.changes.entry(label).or_default() += 1;
        tally.slowest_change = tally.slowest_change.max(delay);
        Ok(())
    }

    /// Quebrar não muda a versão esperada. Passado o prazo em que o servidor
    /// nota, a anterior precisa continuar valendo.
    fn break_and_fix(&mut self, version: u32) -> Result<()> {
        // Só uma versão que está no cache sobrevive à quebra.
        self.shared.probe(self.client, self.file)?;
        put(self.shared, self.file, self.file.broken())?;
        let broken = Instant::now();
        while broken.elapsed() < LAG + Duration::from_millis(500) {
            self.shared.probe(self.client, self.file)?;
            thread::sleep(self.pause());
        }
        *self.shared.tally().changes.entry(BROKEN).or_default() += 1;
        self.replace(version, "arquivo corrigido")
    }

    fn remove_and_create(&mut self, version: u32) -> Result<()> {
        let notice = Some(self.file.kind.list_notice());
        self.change(None, "arquivo apagado", notice)?;
        self.change(Some(version), "arquivo recriado", notice)
    }

    /// Uma tool cria um processo a cada leitura.
    fn pause(&self) -> Duration {
        Duration::from_millis(if self.file.kind == Type::Tool {
            300
        } else {
            100
        })
    }
}

const BROKEN: &str = "arquivo quebrado, com a versão anterior mantida";

// --- Métricas do servidor ------------------------------------------------------------

struct Gauges(BTreeMap<String, f64>);

impl Gauges {
    fn read(address: SocketAddr) -> Result<Self> {
        let mut connection = Connection::open(address)?;
        connection.send(b"GET /metrics HTTP/1.1\r\nHost: metrics\r\nConnection: close\r\n\r\n")?;
        let mut body = Vec::new();
        connection.response(&mut body)?;
        let text = String::from_utf8_lossy(&body);
        let samples = text.lines().filter(|line| !line.starts_with('#'));
        let samples = samples.filter_map(|line| {
            let (name, value) = line.rsplit_once(' ')?;
            Some((name.to_owned(), value.parse().ok()?))
        });
        let gauges = Self(samples.collect());
        match gauges.0.contains_key("wlm_connections") {
            true => Ok(gauges),
            false => Err("/metrics sem wlm_connections".into()),
        }
    }

    fn get(&self, name: &str) -> f64 {
        self.0.get(name).copied().unwrap_or(f64::NAN)
    }

    fn sessions(&self) -> [f64; 2] {
        ["streamable-http", "http+sse"]
            .map(|transport| self.get(&format!("wlm_sessions{{transport=\"{transport}\"}}")))
    }

    fn is_at_rest(&self) -> bool {
        let [streamable, sse] = self.sessions();
        let idle = ["wlm_connections", "wlm_cache_items", "wlm_tools_running"];
        streamable + sse == 0.0 && idle.iter().all(|name| self.get(name) == 0.0)
    }

    fn releases(&self) -> f64 {
        self.get("wlm_cache_idle_releases_total")
    }
}

/// Segundos desde que a máquina ligou.
fn uptime() -> f64 {
    let text = fs::read_to_string("/proc/uptime").unwrap_or_default();
    let first = text.split(' ').next().and_then(|time| time.parse().ok());
    first.unwrap_or(0.0)
}

/// Espera as sessões abandonadas vencerem e o cache ser liberado. Então deixa
/// alguns segundos para as medidas do servidor em repouso.
fn rest(metrics: SocketAddr, when: &str) -> Result<()> {
    let limit = Instant::now() + SESSION + Duration::from_secs(10);
    loop {
        let gauges = Gauges::read(metrics)?;
        if gauges.is_at_rest() {
            break;
        }
        if Instant::now() > limit {
            return Err(format!(
                "sem clientes, o servidor não voltou ao repouso: conexões {}, sessões {:?}, itens em cache {}",
                gauges.get("wlm_connections"),
                gauges.sessions(),
                gauges.get("wlm_cache_items")
            ));
        }
        thread::sleep(Duration::from_millis(500));
    }
    let from = uptime();
    thread::sleep(Duration::from_secs(6));
    println!(
        "{{\"type\":\"rest\",\"when\":\"{when}\",\"from\":{from},\"to\":{}}}",
        uptime()
    );
    Ok(())
}

// --- Roteiro geral ----------------------------------------------------------------------

/// `injection` acrescenta algo à carga: `tools` chama tools sem parar. Para o
/// autoteste, provoca uma falha: `error` tira do ar um arquivo que não deveria
/// mudar, `descriptors` abre canais e nunca os fecha.
pub fn run(
    address: &str,
    metrics: &str,
    folder: &Path,
    seconds: &str,
    injection: &str,
) -> Result<()> {
    let seconds = seconds.parse().map_err(|_| "segundos inválidos")?;
    let resolve = |address: &str| {
        let mut found = address
            .to_socket_addrs()
            .map_err(|e| format!("{address}: {e}"))?;
        found.next().ok_or("endereço vazio".to_owned())
    };
    let (address, metrics) = (resolve(address)?, resolve(metrics)?);
    let files = changing();
    let mixes = KINDS.iter().map(|(kind, _)| {
        let mut client = Client::connect(*kind, address, CLIENTS)?;
        let mix = build_mix(&mut client, &files)?;
        client.close()?;
        Ok(mix)
    });
    let mixes = mixes.collect::<Result<_>>()?;
    rest(metrics, "before")?;

    let shared = Shared {
        address,
        metrics,
        folder,
        plan: Plan::new(seconds),
        start: Instant::now(),
        files,
        mixes,
        stop: AtomicBool::new(false),
        tally: Mutex::default(),
        notices: [
            UPDATED,
            Type::Resource.list_notice(),
            Type::Prompt.list_notice(),
            Type::Tool.list_notice(),
        ]
        .map(|method| (method, AtomicU64::new(0))),
    };
    let plan = &shared.plan;
    println!(
        "{{\"type\":\"plan\",\"start\":{},\"cycle\":{},\"pause\":{PAUSE},\"warm_cycles\":{},\"cycles\":{}}}",
        uptime(),
        plan.cycle,
        plan.warm_cycles,
        plan.cycles
    );

    let watcher = Client::connect(Kind::Stateless, address, CLIENTS + 1)?;
    let channel = listen(&watcher, &shared)?;
    // O servidor escreve no canal a cada 15 s, no máximo.
    let patience = Some(Duration::from_secs(25));
    let socket = channel.stream.try_clone().and_then(|socket| {
        socket.set_read_timeout(patience)?;
        Ok(socket)
    });
    let socket = socket.map_err(|e| e.to_string())?;
    drop(watcher);

    let mut leaked = Vec::new();
    thread::scope(|scope| {
        let shared = &shared;
        for number in 0..CLIENTS {
            spawn(scope, shared, move || serve_place(shared, number));
        }
        let scripts = [
            (Type::Resource, Kind::Stateless),
            (Type::Prompt, Kind::Session),
            (Type::Tool, Kind::HttpSse),
        ];
        for (index, (kind, client)) in scripts.into_iter().enumerate() {
            spawn(scope, shared, move || {
                run_script(shared, kind, client, CLIENTS + 2 + index);
            });
        }
        spawn(scope, shared, move || count_notices(shared, channel));
        match injection {
            "error" => spawn(scope, shared, || hide_a_resource(shared)),
            "tools" => spawn(scope, shared, || press_tools(shared)),
            "descriptors" => {
                let leaked = &mut leaked;
                spawn(scope, shared, move || leak_channels(shared, leaked));
            }
            _ => {}
        }
        watch_the_server(shared);
        let _ = socket.shutdown(Shutdown::Both);
    });
    if let Err(error) = rest(metrics, "after") {
        shared.fail(error);
    }
    drop(leaked);
    print_total(&shared);
    Ok(())
}

fn spawn<'scope>(
    scope: &'scope thread::Scope<'scope, '_>,
    shared: &Shared<'_>,
    body: impl FnOnce() + Send + 'scope,
) {
    let thread = thread::Builder::new().stack_size(STACK);
    if let Err(error) = thread.spawn_scoped(scope, body) {
        shared.fail(format!("falha ao criar um cliente: {error}"));
    }
}

/// Tira do ar, no meio da medição, um arquivo que as respostas supõem fixo.
fn hide_a_resource(shared: &Shared<'_>) {
    let plan = &shared.plan;
    let middle = plan.cycle * plan.warm_cycles + plan.cycle * plan.cycles / 2;
    sleep_until(shared.start + Duration::from_secs(middle));
    let (file, away) = ("resources/nota-00.md", ".novo/nota-00.md");
    let (file, away) = (shared.folder.join(file), shared.folder.join(away));
    let _ = fs::rename(&file, &away);
    thread::sleep(2 * LAG);
    let _ = fs::rename(&away, &file);
}

fn leak_channels(shared: &Shared<'_>, leaked: &mut Vec<Client>) {
    while !shared.is_over() && leaked.len() < 500 {
        leaked.extend(open(shared, Kind::HttpSse, CLIENTS + 10));
        thread::sleep(Duration::from_millis(250));
    }
}

/// Mais de trinta chamadas de tool por segundo, além das dos clientes: cada uma
/// é um processo a mais no container.
fn press_tools(shared: &Shared<'_>) {
    let mix = &shared.mixes[0];
    let kind = KINDS[0].0;
    let tools = mix.iter().find(|slot| slot.label == TOOL_LABEL);
    let Some(tools) = tools else {
        return shared.fail("não há tools para a rajada".to_owned());
    };
    let mut client = None;
    for target in tools.targets.iter().cycle() {
        if shared.is_over() {
            break;
        }
        thread::sleep(Duration::from_millis(25));
        if shared.load_left(Instant::now()).is_zero() {
            continue;
        }
        if client.is_none() {
            client = open(shared, kind, CLIENTS + 11);
        }
        let Some(open_client) = &mut client else {
            continue;
        };
        match shared.call(open_client, target) {
            Ok(()) => *shared.tally().requests.entry(BURST_LABEL).or_default() += 1,
            Err(error) => {
                shared.fail(error);
                client = None;
            }
        }
    }
}

/// Escreve as medidas de cada momento e confere as pausas.
fn watch_the_server(shared: &Shared<'_>) {
    let plan = &shared.plan;
    let mut releases = 0.0;
    let mut opened = 0;
    let mut worst = 0.0;
    for second in 1..=plan.total() {
        sleep_until(shared.start + Duration::from_secs(second));
        if shared.stop.load(Relaxed) {
            return;
        }
        let place = second % plan.cycle;
        let is_load = place > 0 && place <= plan.load();
        if is_load && (place.is_multiple_of(WINDOW) || place == plan.load()) {
            let mut window = std::mem::take(&mut shared.tally().window);
            let size = window.len();
            println!(
                "{{\"type\":\"window\",\"cycle\":{},\"from\":{opened},\"seconds\":{},\"requests\":{size},\"latency_ms\":{}}}",
                second / plan.cycle,
                second - opened,
                percentiles(&mut window)
            );
            opened = second;
            worst = f64::max(worst, percentile(&window, 95));
        }
        if place == 0 {
            // As respostas que chegaram no começo da pausa.
            shared.tally().window.clear();
            opened = second;
            eprintln!(
                "ciclo {} de {}: pior p95 {worst:.2} ms, {} erro(s)",
                second / plan.cycle,
                plan.warm_cycles + plan.cycles,
                shared.tally().errors.len()
            );
            worst = 0.0;
        }
        let is_released = place == plan.cycle - 1;
        if !is_released && !second.is_multiple_of(TICK) {
            continue;
        }
        let gauges = match Gauges::read(shared.metrics) {
            Ok(gauges) => gauges,
            Err(error) => {
                shared.fail(format!("métricas: {error}"));
                continue;
            }
        };
        if is_released {
            // Os canais continuam abertos e não contam como uso (005 RF-13).
            let items = gauges.get("wlm_cache_items");
            if items != 0.0 || gauges.releases() <= releases {
                shared.fail(format!("a pausa não liberou o cache: {items} itens"));
            }
            releases = gauges.releases();
        }
        if second.is_multiple_of(TICK) {
            let (mut tick, errors) = {
                let mut tally = shared.tally();
                (std::mem::take(&mut tally.tick), tally.errors.len())
            };
            let size = tick.len();
            let [streamable, sse] = gauges.sessions();
            println!(
                "{{\"type\":\"tick\",\"t\":{},\"requests_per_second\":{},\"latency_ms\":{},\"errors\":{errors},\
                 \"sessions\":{},\"channels_sse\":{sse},\"connections\":{},\"cache_bytes\":{},\"cache_items\":{},\
                 \"tools_running\":{},\"idle_releases\":{}}}",
                uptime(),
                size as f64 / TICK as f64,
                percentiles(&mut tick),
                streamable + sse,
                gauges.get("wlm_connections"),
                gauges.get("wlm_cache_bytes"),
                gauges.get("wlm_cache_items"),
                gauges.get("wlm_tools_running"),
                gauges.releases(),
            );
        }
    }
}

fn percentile(sorted: &[u64], percent: usize) -> f64 {
    let place = (sorted.len() * percent).div_ceil(100).max(1) - 1;
    sorted
        .get(place)
        .map_or(0.0, |micros| *micros as f64 / 1000.0)
}

fn print_total(shared: &Shared<'_>) {
    let mut tally = shared.tally();
    let object = |counts: &BTreeMap<&str, u64>| {
        let fields = counts
            .iter()
            .map(|(name, count)| format!("\"{name}\":{count}"));
        format!("{{{}}}", fields.collect::<Vec<_>>().join(","))
    };
    let notices = shared.notices.iter().map(|(_, count)| count.load(Relaxed));
    let tools = percentiles(&mut tally.tools);
    println!(
        "{{\"type\":\"total\",\"completed\":{},\"requests\":{},\"changes\":{},\"slowest_change_ms\":{},\
         \"notices\":{},\"expected_errors\":{},\"clients\":{},\"tools_latency_ms\":{tools},\"errors\":{},\"error_samples\":[{}]}}",
        !shared.stop.load(Relaxed),
        object(&tally.requests),
        object(&tally.changes),
        tally.slowest_change.as_millis(),
        notices.sum::<u64>(),
        tally.expected_errors,
        object(&tally.clients),
        tally.errors.len(),
        samples(&tally.errors)
    );
}
