//! Testes do cache com arquivos de verdade e relógio controlado: as esperas
//! abaixo são instantâneas, menos as do modo `watch`.

use std::{
    io::Write,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::time::{sleep, timeout};

use super::{
    Active, CacheSource, Handle,
    value::{Key, Value},
};
use crate::content::{
    changes::{Change, Interest, Subscription},
    disk::testing::listings,
    grant::Grant,
    model::{List, Listed, SKILL_FILE},
    site::testing::{TestFolder, config},
    source::{
        ActiveServer, Body, ContentSource, ItemError, LoadFailed, OpenError, PART_MAX, Part,
        PartReader, ServerHandle, SkillError, ToolHost,
    },
    uri::ResourceUri,
};

mod vanishing;

const INTERVAL: Duration = Duration::from_secs(30);
const IDLE: Duration = Duration::from_secs(120);
const SINGLE: (&str, &str) = ("WLM_MODE", "single");
const MULTI: (&str, &str) = ("WLM_MODE", "multi");

struct Rig {
    folder: TestFolder,
    source: CacheSource,
}

impl Rig {
    fn new(files: &[(&str, &str)]) -> Self {
        Self::with(files, &[SINGLE])
    }

    fn with(files: &[(&str, &str)], variables: &[(&str, &str)]) -> Self {
        let folder = TestFolder::with(files, variables);
        let config = config(folder.path(), variables);
        let source = CacheSource::with_site(Arc::clone(&folder.site), &config).unwrap();
        Self { folder, source }
    }

    async fn open(&self) -> Handle {
        self.source.open(None).await.unwrap()
    }

    async fn enter(&self) -> Active {
        self.open().await.enter()
    }

    fn write(&self, path: &str, bytes: impl AsRef<[u8]>) {
        self.folder.write(path, bytes);
    }

    fn remove(&self, path: &str) {
        let path = self.folder.path().join(path);
        if path.is_dir() {
            std::fs::remove_dir_all(path).unwrap();
        } else {
            std::fs::remove_file(path).unwrap();
        }
    }

    /// Apaga o link, e não o destino.
    fn remove_link(&self, path: &str) {
        std::fs::remove_file(self.folder.path().join(path)).unwrap();
    }

    fn operations(&self) -> u64 {
        self.source.stats().disk_operations
    }

    fn bytes(&self) -> u64 {
        self.source.0.shelf().assert_consistent();
        self.source.stats().bytes
    }
}

fn uri(path: &str) -> ResourceUri {
    ResourceUri::resource(path).unwrap()
}

fn skill_uri(path: &str) -> ResourceUri {
    ResourceUri::skill("review", path).unwrap()
}

fn skill_text(description: &str) -> String {
    format!("---\nname: review\ndescription: {description}\n---\nbody")
}

fn keys<T: Listed>(list: &List<T>) -> Vec<&str> {
    list.items().iter().map(|it| it.key()).collect()
}

async fn text(active: &Active, uri: &ResourceUri) -> Result<String, ItemError> {
    match active.read(uri).await?.body {
        Body::Text(text) => Ok(text.to_string()),
        _ => panic!("the file must be a whole text"),
    }
}

/// Deixa o tempo passar, e termina o que estava marcado para esse instante. O
/// relógio não anda enquanto uma operação de disco está em andamento.
async fn pass(time: Duration) {
    sleep(time + Duration::from_millis(10)).await;
}

async fn is_quiet(channel: &mut Subscription) -> bool {
    timeout(2 * INTERVAL, channel.next()).await.is_err()
}

/// Adianta a próxima checagem do único servidor em uso.
fn check_at(rig: &Rig, at: tokio::time::Instant) {
    let mut shelf = rig.source.0.shelf();
    shelf.servers.values_mut().next().unwrap().check_by(at);
}

/// Pede tudo o que um servidor publica.
async fn read_everything(active: &Active) {
    active.instructions().await.unwrap();
    active.tools().await.unwrap();
    for skill in active.skills().await.unwrap().items() {
        active.skill(&skill.name).await.unwrap();
    }
    for prompt in active.prompts().await.unwrap().items() {
        active.prompt(&prompt.name).await.unwrap();
    }
    for resource in active.resources().await.unwrap().items() {
        let uri = ResourceUri::parse(&resource.uri).unwrap();
        active.read(&uri).await.unwrap();
    }
}

fn sample() -> Vec<(&'static str, &'static str)> {
    vec![
        ("server.yaml", "name: sample"),
        ("INSTRUCTIONS.md", "Use com calma."),
        ("tools/hello.yaml", "command: [echo, hello]"),
        ("prompts/ask.md", "Ask"),
        ("resources/a.md", "A"),
        ("resources/b.md", "B"),
        ("resources.yaml", "resources: {a.md: {title: First}}"),
        (
            "skills/review/SKILL.md",
            "---\nname: review\ndescription: Reviews\n---\nbody",
        ),
        ("skills/review/extra.md", "extra"),
    ]
}

// --- Leitura -----------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn nothing_is_read_before_it_is_asked_for() {
    let rig = Rig::new(&sample());
    assert_eq!(rig.operations(), 0);
    let handle = rig.open().await;
    assert_eq!((handle.label(), rig.operations()), ("sample", 1));
    let active = handle.enter();
    assert_eq!(active.identity().name, "sample".into());
    assert_eq!(rig.source.stats().items, 1);
    assert_eq!(active.instructions().await.unwrap().unwrap()[..3], *"Use");
    assert_eq!((rig.source.stats().items, rig.operations()), (2, 2));
    let real = rig.folder.path().canonicalize().unwrap();
    assert_eq!(active.working_dir(), real);
}

#[tokio::test(start_paused = true)]
async fn all_kinds_of_content_come_from_the_cache_the_second_time() {
    let rig = Rig::new(&sample());
    let active = rig.enter().await;
    read_everything(&active).await;
    let tools = active.tools().await.unwrap();
    assert_eq!(keys(&tools), ["hello", "list_skills", "read_skill"]);
    assert!(active.tool("hello").await.is_ok());
    let resources = active.resources().await.unwrap();
    assert_eq!(resources.items().len(), 3);
    assert_eq!(resources.items()[1].title.as_deref(), Some("First"));
    assert_eq!(
        text(&active, &skill_uri("extra.md")).await.unwrap(),
        "extra"
    );
    let resource = active.read(&uri("a.md")).await.unwrap();
    assert_eq!((&*resource.mime_type, resource.size), ("text/markdown", 1));

    let before = rig.operations();
    read_everything(&active).await;
    assert_eq!(rig.operations(), before);
    assert!(rig.bytes() > 1024);
}

#[tokio::test(start_paused = true)]
async fn simultaneous_requests_read_once_and_can_be_cancelled() {
    let rig = Rig::new(&sample());
    let handle = rig.open().await;
    let active = Arc::new(handle.enter());
    let before = rig.operations();
    // O primeiro inicia a leitura e desiste logo em seguida.
    assert!(
        timeout(Duration::ZERO, active.prompts()).await.is_err() || rig.operations() == before + 1
    );
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..100 {
        let active = Arc::clone(&active);
        tasks.spawn(async move { active.prompts().await.unwrap() });
    }
    let lists = tasks.join_all().await;
    assert!(lists.iter().all(|it| Arc::ptr_eq(it, &lists[0])));
    assert_eq!(rig.operations(), before + 1);
}

#[tokio::test(start_paused = true)]
async fn missing_items_are_not_kept() {
    let rig = Rig::new(&sample());
    let active = rig.enter().await;
    let items = rig.source.stats().items;
    assert_eq!(
        active.prompt("none").await.unwrap_err(),
        ItemError::NotFound
    );
    assert_eq!(
        active.prompt("../x").await.unwrap_err(),
        ItemError::NotFound
    );
    assert_eq!(active.tool("none").await.unwrap_err(), ItemError::NotFound);
    assert_eq!(
        active.skill("none").await.unwrap_err(),
        SkillError::NotFound
    );
    let missing = [uri("none"), skill_uri("none")];
    for uri in &missing {
        assert_eq!(text(&active, uri).await.unwrap_err(), ItemError::NotFound);
    }
    // Só o que foi preciso ler para responder: tools, skills e descrições.
    assert_eq!(rig.source.stats().items, items + 3);
    assert!(rig.source.0.shelf().flights.is_empty());
}

#[tokio::test(start_paused = true)]
async fn servers_are_found_by_folder_name() {
    let files = [
        ("one/server.yaml", "name: first"),
        ("one/prompts/a.md", "x"),
        ("two/prompts/b.md", "x"),
        ("bad/server.yaml", "token: {}"),
        ("file", "x"),
    ];
    let rig = Rig::with(&files, &[MULTI]);
    let open = async |name| rig.source.open(name).await.map(|it| it.label().to_owned());
    assert_eq!(open(Some("one")).await.unwrap(), "one");
    assert_eq!(open(Some("bad")).await, Err(OpenError::Unavailable));
    for name in [
        None,
        Some("none"),
        Some("file"),
        Some(".."),
        Some("mcp"),
        Some(""),
    ] {
        assert_eq!(open(name).await, Err(OpenError::NotFound), "{name:?}");
    }
    let two = rig.source.open(Some("two")).await.unwrap().enter();
    assert_eq!(two.identity().name, "two".into());
    assert_eq!(keys(&*two.prompts().await.unwrap()), ["b"]);
    assert_eq!(two.working_dir().file_name().unwrap(), "two");

    let single = Rig::new(&sample());
    let error = single.source.open(Some("one")).await.err();
    assert_eq!(error, Some(OpenError::NotFound));
}

/// 003 RF-06, em volumes que diferenciam maiúsculas e nos que não. No macOS e no
/// Docker Desktop, o sistema abriria a pasta certa pelo nome errado.
#[tokio::test(start_paused = true)]
async fn server_name_must_be_the_one_on_the_disk() {
    let files = [
        ("demo/server.yaml", "token: {value: s3cret}"),
        ("Mixed.1/prompts/a.md", "x"),
        ("42/prompts/a.md", "x"),
        // Dobra para `k`, e a pasta é ignorada pelo nome.
        ("\u{212a}/prompts/a.md", "x"),
    ];
    let rig = Rig::with(&files, &[MULTI]);
    let status = async |name: &str| rig.source.open(Some(name)).await.err();
    for _ in 0..2 {
        for name in ["DEMO", "Demo", "demO", "mixed.1", "MIXED.1", "k"] {
            assert_eq!(status(name).await, Some(OpenError::NotFound), "{name}");
        }
        for name in ["demo", "Mixed.1", "42"] {
            assert_eq!(status(name).await, None, "{name}");
        }
    }
    let before = rig.operations();
    assert!(rig.source.open(Some("demo")).await.is_ok());
    assert_eq!(rig.operations(), before);

    // Sem o arquivo, nenhuma grafia abre o servidor protegido (005 RF-17).
    rig.remove("demo/server.yaml");
    pass(IDLE + INTERVAL).await;
    assert_eq!(status("DEMO").await, Some(OpenError::NotFound));
    assert_eq!(status("demo").await, Some(OpenError::Unavailable));

    // Trocar só as maiúsculas é remover um servidor e criar outro.
    let path = |name: &str| rig.folder.path().join(name);
    // Em dois passos: em um só, o Linux não faz nada se o volume vê a mesma pasta.
    std::fs::rename(path("Mixed.1"), path("other")).unwrap();
    std::fs::rename(path("other"), path("mixed.1")).unwrap();
    pass(IDLE + INTERVAL).await;
    assert_eq!(status("Mixed.1").await, Some(OpenError::NotFound));
    assert_eq!(status("mixed.1").await, None);
}

/// O mesmo para os itens pedidos pelo nome: vale só o que as listas publicam.
#[tokio::test(start_paused = true)]
async fn item_names_must_be_the_ones_on_the_disk() {
    let composed = "gui\u{e3}o.md";
    let decomposed = "guia\u{303}o.md";
    let rig = Rig::new(&[
        ("prompts/ask.md", "Ask"),
        ("resources/Manual/a.md", "A"),
        ("resources/guide.md", "G"),
        (&format!("resources/{composed}"), "C"),
        ("skills/review/SKILL.md", &skill_text("Reviews")),
        ("skills/review/refs/extra.md", "extra"),
    ]);
    rig.folder.link("Manual", "resources/link");
    let active = rig.enter().await;
    read_everything(&active).await;

    for path in ["Manual/a.md", "link/a.md", "guide.md", composed] {
        assert!(text(&active, &uri(path)).await.is_ok(), "{path}");
    }
    for path in [
        "manual/a.md",
        "Manual/A.md",
        "link/A.md",
        "Link/a.md",
        "GUIDE.md",
        "guide.MD",
        decomposed,
    ] {
        let found = text(&active, &uri(path)).await;
        assert_eq!(found, Err(ItemError::NotFound), "{path}");
    }
    for path in ["SKILL.md", "refs/extra.md"] {
        assert!(text(&active, &skill_uri(path)).await.is_ok(), "{path}");
    }
    for path in ["skill.md", "Refs/extra.md", "refs/EXTRA.md"] {
        let found = text(&active, &skill_uri(path)).await;
        assert_eq!(found, Err(ItemError::NotFound), "{path}");
    }
    assert!(active.prompt("ask").await.is_ok());
    for name in ["ASK", "Ask"] {
        assert_eq!(active.prompt(name).await.err(), Some(ItemError::NotFound));
    }
    assert!(active.skill("review").await.is_ok());

    // Nada disso vai ao disco para o que está em cache.
    let before = rig.operations();
    read_everything(&active).await;
    assert_eq!(rig.operations(), before);
}

/// Pastas lidas por uma checagem com `files` itens em cache de cada tipo. O acento
/// obriga a ler a pasta em qualquer volume; os prompts só aceitam ASCII.
async fn check_folders(files: usize) -> usize {
    let mut names = Vec::new();
    for number in 0..files {
        names.push(format!("resources/a\u{e7}\u{e3}o{number}.md"));
        names.push(format!("resources/m\u{ea}s/a\u{e7}\u{e3}o{number}.md"));
        names.push(format!("prompts/ask{number}.md"));
        names.push(format!("skills/review/a\u{e7}\u{e3}o{number}.md"));
    }
    let skill = skill_text("Reviews");
    let mut content = vec![("skills/review/SKILL.md", &*skill)];
    content.extend(names.iter().map(|name| (&**name, "x")));
    let rig = Rig::new(&content);
    let handle = rig.open().await;
    let active = handle.enter();
    read_everything(&active).await;
    let followed = |number| uri(&format!("a\u{e7}\u{e3}o{number}.md"));
    for number in 0..files {
        let path = format!("a\u{e7}\u{e3}o{number}.md");
        active.read(&skill_uri(&path)).await.unwrap();
    }
    let interest = Interest {
        uris: (0..files).map(followed).collect(),
        ..Interest::lists()
    };
    let _channel = handle.subscribe(interest).await;

    let store = &rig.source.0;
    let id = store.shelf().servers[""].id;
    let check = || {
        let plan = store.plan(&"".into(), id).unwrap();
        let folder = rig.folder.open();
        listings(|| plan.run(&folder))
    };
    let (findings, count) = check();
    assert_eq!(findings.stale_items(), 0);

    // Trocada só a grafia, o item em cache não vale mais, mesmo onde o volume o
    // acharia pelo nome antigo.
    let path = |name: &str| rig.folder.path().join("resources").join(name);
    std::fs::rename(path("a\u{e7}\u{e3}o0.md"), path("tmp")).unwrap();
    std::fs::rename(path("tmp"), path("A\u{c7}\u{c3}O0.md")).unwrap();
    // O arquivo, a lista de resources e nada mais.
    assert_eq!(check().0.stale_items(), 2);
    count
}

#[tokio::test(start_paused = true)]
async fn check_reads_each_folder_a_fixed_number_of_times() {
    let few = check_folders(3).await;
    assert_eq!(check_folders(40).await, few);
    // As listas leem uma vez cada pasta, e os nomes, outra.
    assert!(few <= 16, "{few}");
}

/// Um arquivo grande não fica em cache, e a versão é conferida a cada pedido.
#[tokio::test(start_paused = true)]
async fn name_of_a_large_file_must_be_the_one_on_the_disk() {
    let large = "x".repeat(2048);
    let files = [("resources/large.txt", &*large)];
    let rig = Rig::with(&files, &[SINGLE, ("WLM_CACHE_MAX_FILE", "1KiB")]);
    let active = rig.enter().await;
    for _ in 0..2 {
        assert!(active.read(&uri("large.txt")).await.is_ok());
        let found = active.read(&uri("LARGE.txt")).await;
        assert_eq!(found.err(), Some(ItemError::NotFound));
    }
}

#[tokio::test(start_paused = true)]
async fn invalid_server_file_is_not_read_on_every_request() {
    let rig = Rig::new(&[("server.yaml", "token: {value: ''}")]);
    for _ in 0..3 {
        let error = rig.source.open(None).await.err();
        assert_eq!(error, Some(OpenError::Unavailable));
    }
    assert_eq!((rig.operations(), rig.folder.log().len()), (1, 1));
    rig.write("server.yaml", "token: {value: abc}");
    pass(INTERVAL).await;
    assert_eq!(rig.open().await.token().unwrap().expose(), "abc");
}

// --- Limites -----------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn least_used_item_of_any_server_leaves_first() {
    let body = "x".repeat(20_000);
    let mut files = Vec::new();
    for path in [
        "one/resources/a",
        "one/resources/b",
        "two/resources/c",
        "two/resources/d",
    ] {
        files.push((path, body.as_str()));
    }
    let variables = [
        MULTI,
        ("WLM_CACHE_MAX_BYTES", "80KiB"),
        ("WLM_CACHE_MAX_FILE", "50KiB"),
    ];
    let rig = Rig::with(&files, &variables);
    let one = rig.source.open(Some("one")).await.unwrap().enter();
    let two = rig.source.open(Some("two")).await.unwrap().enter();
    text(&one, &uri("a")).await.unwrap();
    text(&one, &uri("b")).await.unwrap();
    text(&two, &uri("c")).await.unwrap();
    // `a` volta a ser o mais recente; com `d`, sai `b`.
    text(&one, &uri("a")).await.unwrap();
    text(&two, &uri("d")).await.unwrap();
    assert!(rig.source.stats().evictions > 0);
    let before = rig.operations();
    text(&one, &uri("a")).await.unwrap();
    assert_eq!(rig.operations(), before);
    text(&one, &uri("b")).await.unwrap();
    assert!(rig.operations() > before);
    rig.bytes();
}

/// 005, critério de aceite: o teto vale sob carga com arquivos variados.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cache_never_exceeds_the_limit_under_load() {
    const MAX: u64 = 64 * 1024;
    let mut files = Vec::new();
    for server in ["one", "two", "three"] {
        for index in 0..40 {
            let body = "x".repeat(1 + index * 700);
            files.push((format!("{server}/resources/{index}.txt"), body.clone()));
            files.push((format!("{server}/prompts/p{index}.md"), body));
        }
        files.push((format!("{server}/skills/review/SKILL.md"), skill_text("x")));
    }
    let files: Vec<_> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let variables = [
        MULTI,
        ("WLM_CACHE_MAX_BYTES", "64KiB"),
        ("WLM_CACHE_MAX_FILE", "16KiB"),
        ("WLM_REFRESH_INTERVAL", "100ms"),
    ];
    let rig = Rig::with(&files, &variables);
    let mut tasks = tokio::task::JoinSet::new();
    for worker in 0..12_usize {
        let source = rig.source.clone();
        tasks.spawn(async move {
            for round in 0..150 {
                let server = ["one", "two", "three"][(worker + round) % 3];
                let active = source.open(Some(server)).await.unwrap().enter();
                let index = (worker * 7 + round * 13) % 40;
                let read = active.read(&uri(&format!("{index}.txt"))).await.unwrap();
                assert_eq!(read.size, 1 + index as u64 * 700);
                let prompt = active.prompt(&format!("p{index}")).await;
                // Um corpo acima do limite por arquivo é inválido (005 RF-07).
                assert_eq!(prompt.is_ok(), index * 700 < 16 * 1024, "{index}");
                if round % 10 == 0 {
                    active.resources().await.unwrap();
                    active.skill("review").await.unwrap();
                }
                assert!(source.stats().bytes <= MAX);
            }
        });
    }
    tasks.join_all().await;
    assert!(rig.source.stats().evictions > 0);
    assert!(rig.bytes() <= MAX);
}

#[tokio::test(start_paused = true)]
async fn large_files_are_read_in_parts_and_never_kept() {
    let variables = [SINGLE, ("WLM_CACHE_MAX_FILE", "1KiB")];
    let rig = Rig::with(&[], &variables);
    let body = "é".repeat(PART_MAX);
    rig.write("resources/big.txt", &body);
    let active = rig.enter().await;
    let before = rig.bytes();
    let resource = active.read(&uri("big.txt")).await.unwrap();
    assert_eq!(
        (&*resource.mime_type, resource.size),
        ("text/plain", body.len() as u64)
    );
    let Body::Parts { mut reader, .. } = resource.body else {
        panic!("the file must come in parts");
    };
    // A leitura em partes mantém o uso sozinha.
    drop(active);
    let mut read = String::new();
    while let Some(Part::Text(part)) = reader.next().await.unwrap() {
        read.push_str(part);
        pass(IDLE).await;
        assert!(rig.bytes() > 0);
    }
    assert_eq!(read, body);
    assert!(rig.bytes() < before + 4096);
    assert_eq!(reader.next().await.unwrap_err(), LoadFailed);

    // Uma versão nova é lida sem esperar pela checagem.
    let changed = "a".repeat(5000);
    rig.write("resources/big.txt", &changed);
    let active = rig.enter().await;
    let resource = active.read(&uri("big.txt")).await.unwrap();
    assert_eq!(resource.size, 5000);
    let Body::Parts { mut reader, .. } = resource.body else {
        panic!("the file must come in parts");
    };
    // Trocada no meio, a leitura para em vez de misturar versões.
    rig.write("resources/big.txt", "b".repeat(5000));
    assert_eq!(reader.next().await.unwrap_err(), LoadFailed);
}

// --- Conteúdo em envio -------------------------------------------------------

const CROWDED: [(&str, &str); 3] = [
    SINGLE,
    ("WLM_CACHE_MAX_BYTES", "256KiB"),
    ("WLM_CACHE_MAX_FILE", "128KiB"),
];

/// Duas pessoas lendo devagar ocupam o cache quase todo.
async fn crowded() -> (Rig, Active, Vec<Body<super::Parts>>) {
    let body = "x".repeat(100_000);
    let files = ["a", "b", "c"].map(|name| (format!("resources/{name}"), body.clone()));
    let mut files: Vec<_> = files.iter().map(|(a, b)| (&**a, &**b)).collect();
    files.push(("prompts/large.md", &body));
    files.push(("prompts/small.md", "small"));
    let rig = Rig::with(&files, &CROWDED);
    let active = rig.enter().await;
    let mut held = Vec::new();
    for name in ["a", "b"] {
        held.push(active.read(&uri(name)).await.unwrap().body);
    }
    (rig, active, held)
}

/// 005 RF-05: sem espaço, o arquivo vai em partes; o que cabe continua em cache.
#[tokio::test(start_paused = true)]
async fn slow_readers_do_not_exceed_the_limit() {
    let (rig, active, held) = crowded().await;
    let limit = 256 * 1024;
    for _ in 0..3 {
        let Body::Parts { mut reader, .. } = active.read(&uri("c")).await.unwrap().body else {
            panic!("there is no room for the file");
        };
        assert!(matches!(reader.next().await, Ok(Some(Part::Text(_)))));
        assert!((200_000..=limit).contains(&rig.bytes()));
        pass(Duration::from_secs(1)).await;
    }
    // Um corpo de prompt não tem como ir em partes.
    let error = active.prompt("large").await.unwrap_err();
    assert_eq!(error, ItemError::Failed);
    assert!(active.prompt("small").await.is_ok());
    // O que está sendo enviado não saiu do cache.
    let before = rig.operations();
    assert_eq!(text(&active, &uri("a")).await.unwrap().len(), 100_000);
    assert_eq!(rig.operations(), before);

    drop(held);
    pass(Duration::from_secs(1)).await;
    assert_eq!(text(&active, &uri("c")).await.unwrap().len(), 100_000);
    assert!(active.prompt("large").await.is_ok());
    assert!(rig.bytes() <= limit);
}

/// O que saiu do cache conta no teto até o fim do envio.
#[tokio::test(start_paused = true)]
async fn replaced_and_released_items_count_while_they_are_sent() {
    let (rig, active, mut held) = crowded().await;
    rig.write("resources/a", "new");
    pass(INTERVAL).await;
    assert_eq!(text(&active, &uri("a")).await.unwrap(), "new");
    assert!(rig.bytes() > 200_000);
    drop(active);
    pass(IDLE).await;
    assert_eq!(rig.source.server_bytes(""), 0);
    assert!(rig.bytes() > 200_000);
    for expected in [100_000..200_000, 0..1] {
        held.pop();
        pass(Duration::from_secs(1)).await;
        assert!(expected.contains(&rig.bytes()), "{}", rig.bytes());
    }
}

fn file_key(path: &str) -> Key {
    Key::File(Arc::new(uri(path)))
}

/// Quem recebeu um item ainda vai pegar o conteúdo, sem a trava. Se ele fosse
/// dado como livre antes disso, o cache passaria do teto.
#[tokio::test(start_paused = true)]
async fn items_already_delivered_are_not_free() {
    let (rig, active, held) = crowded().await;
    let name = "".into();
    let cached = |path| {
        let mut shelf = rig.source.0.shelf();
        shelf.get(&name, &file_key(path)).unwrap().0.clone()
    };
    let delivered = ["a", "b"].map(cached);
    // Os envios terminam; resta quem tem só o item.
    drop(held);
    let resource = active.read(&uri("c")).await.unwrap();
    assert!(matches!(resource.body, Body::Parts { .. }));
    assert!(rig.bytes() > 200_000);
    let contents = delivered.each_ref().map(Value::content);
    drop(delivered);
    assert!(rig.bytes() > 200_000);
    drop(contents);
    pass(Duration::from_secs(1)).await;
    assert_eq!(text(&active, &uri("c")).await.unwrap().len(), 100_000);
    rig.bytes();
}

/// A checagem de mudanças não prende o conteúdo do que confere.
#[tokio::test(start_paused = true)]
async fn items_being_checked_can_leave() {
    let (rig, active, held) = crowded().await;
    drop(held);
    let checked = rig.source.0.shelf().servers[""].fresh();
    assert_eq!(text(&active, &uri("c")).await.unwrap().len(), 100_000);
    let mut shelf = rig.source.0.shelf();
    let state = shelf.servers.get_mut("").unwrap();
    assert!(state.peek(&file_key("a")).is_none());
    // Um item novo com a mesma chave não é o que foi conferido.
    for (key, id, _) in &checked {
        state.mark_same_stale(key, id + 1000);
    }
    let fresh = state.fresh().len();
    assert!(fresh > 0);
    for (key, id, _) in &checked {
        state.mark_same_stale(key, *id);
    }
    assert!(state.fresh().len() < fresh);
}

/// Um conteúdo que saiu do cache durante a releitura e volta com ela conta uma
/// só vez, e é devolvido no fim.
#[tokio::test(start_paused = true)]
async fn content_that_returns_to_the_cache_counts_once() {
    let (rig, active, held) = crowded().await;
    let name = "".into();
    let key = file_key("a");
    let before = rig.bytes();
    let again = {
        let mut shelf = rig.source.0.shelf();
        assert!(shelf.remove("", &key).is_none(), "it is being sent");
        let Some((Value::File(old), _)) = shelf.get(&name, &file_key("b")) else {
            panic!("the file must be in the cache");
        };
        // A releitura de um arquivo que não mudou devolve o mesmo conteúdo.
        let again = Value::File(Arc::new((**old).clone()));
        assert!(shelf.remove("", &file_key("b")).is_none());
        again
    };
    assert_eq!(rig.bytes(), before);
    {
        let mut shelf = rig.source.0.shelf();
        let (garbage, is_kept) = shelf.insert(&name, file_key("b"), again);
        assert!(is_kept && garbage.len() == 1);
    }
    assert_eq!(rig.bytes(), before);
    drop((active, held));
    pass(IDLE + Duration::from_secs(1)).await;
    assert_eq!(rig.bytes(), 0);
    assert!(!rig.source.0.shelf().has_leaving());
}

/// 005 RF-16 e RF-18: acima do limite de itens, vale a lista anterior.
#[tokio::test(start_paused = true)]
async fn folder_above_the_limit_keeps_the_previous_list() {
    let variables = [
        SINGLE,
        ("WLM_CACHE_MAX_BYTES", "512KiB"),
        ("WLM_CACHE_MAX_FILE", "1KiB"),
    ];
    let rig = Rig::with(&[("prompts/a.md", "x")], &variables);
    let active = rig.enter().await;
    assert_eq!(keys(&active.prompts().await.unwrap()), ["a"]);
    for index in 0..1024 {
        let path = rig.folder.path().join(format!("prompts/p{index}.md"));
        std::fs::write(path, "x").unwrap();
    }
    pass(INTERVAL).await;
    assert_eq!(keys(&active.prompts().await.unwrap()), ["a"]);
    drop(active);
    pass(IDLE).await;
    let active = rig.enter().await;
    assert_eq!(active.prompts().await.unwrap_err(), LoadFailed);
}

// --- Atualização -------------------------------------------------------------

/// 005, critério de aceite: a mudança aparece em até um intervalo.
#[tokio::test(start_paused = true)]
async fn change_appears_within_one_interval() {
    let rig = Rig::new(&sample());
    let active = rig.enter().await;
    read_everything(&active).await;
    let untouched = active.prompt("ask").await.unwrap();
    rig.write("resources/a.md", "changed");
    rig.write("tools/hello.yaml", "description: New\ncommand: [echo]");
    rig.write("INSTRUCTIONS.md", "New");
    rig.write("server.yaml", "name: renamed");
    rig.remove("resources/b.md");
    pass(INTERVAL).await;

    assert_eq!(text(&active, &uri("a.md")).await.unwrap(), "changed");
    assert_eq!(
        text(&active, &uri("b.md")).await.unwrap_err(),
        ItemError::NotFound
    );
    let tool = active.tool("hello").await.unwrap();
    assert_eq!(tool.description(), Some("New"));
    assert_eq!(active.instructions().await.unwrap().as_deref(), Some("New"));
    assert_eq!(rig.open().await.label(), "renamed");
    // Só o que mudou foi relido.
    assert!(Arc::ptr_eq(
        &untouched,
        &active.prompt("ask").await.unwrap()
    ));
}

/// Quem monta um ConfigMap no Kubernetes troca tudo por um link só.
#[tokio::test(start_paused = true)]
async fn config_map_swap_is_followed() {
    let rig = Rig::new(&[
        ("..v1/ask.md", "one"),
        ("..v1/server.yaml", "name: one"),
        ("..v2/ask.md", "two"),
        ("..v2/server.yaml", "name: two"),
    ]);
    rig.folder.link("..v1", "..data");
    rig.folder.link("..data/server.yaml", "server.yaml");
    rig.folder.link("../..data/ask.md", "prompts/ask.md");
    let active = rig.enter().await;
    let body = async || {
        active
            .prompt("ask")
            .await
            .unwrap()
            .body()
            .as_str()
            .to_owned()
    };
    assert_eq!(
        (rig.open().await.label(), body().await),
        ("one", "one".to_owned())
    );
    rig.folder.link("..v2", "..data_tmp");
    let path = |name: &str| rig.folder.path().join(name);
    std::fs::rename(path("..data_tmp"), path("..data")).unwrap();
    rig.remove("..v1");
    pass(INTERVAL).await;
    assert_eq!(
        (rig.open().await.label(), body().await),
        ("two", "two".to_owned())
    );
    assert!(
        rig.folder
            .log()
            .iter()
            .all(|it| it.starts_with("access_open"))
    );
}

#[tokio::test(start_paused = true)]
async fn off_mode_reads_again_only_after_the_release() {
    let rig = Rig::with(&sample(), &[SINGLE, ("WLM_REFRESH_MODE", "off")]);
    let active = rig.enter().await;
    text(&active, &uri("a.md")).await.unwrap();
    rig.write("resources/a.md", "changed");
    let before = rig.operations();
    pass(10 * IDLE).await;
    assert_eq!(text(&active, &uri("a.md")).await.unwrap(), "A");
    assert_eq!(rig.operations(), before);
    drop(active);
    pass(IDLE).await;
    assert_eq!(rig.bytes(), 0);
    let active = rig.enter().await;
    assert_eq!(text(&active, &uri("a.md")).await.unwrap(), "changed");
}

#[tokio::test(start_paused = true)]
async fn channels_are_told_only_about_real_changes() {
    let rig = Rig::new(&sample());
    let handle = rig.open().await;
    let active = handle.enter();
    read_everything(&active).await;
    let mut lists = handle.subscribe(Interest::lists()).await;
    let mut files = handle
        .subscribe(Interest {
            uris: vec![uri("a.md"), uri("new.md")],
            ..Interest::default()
        })
        .await;
    assert!(is_quiet(&mut lists).await);

    // O conteúdo muda, a lista não.
    rig.write("resources/a.md", "changed");
    // O comando não aparece na lista.
    rig.write("tools/hello.yaml", "command: [echo, other]");
    assert_eq!(files.next().await, Some(Change::Resource(uri("a.md"))));
    assert_eq!(text(&active, &uri("a.md")).await.unwrap(), "changed");
    assert!(is_quiet(&mut lists).await);

    rig.write("resources/new.md", "x");
    assert_eq!(lists.next().await, Some(Change::Resources));
    assert_eq!(files.next().await, Some(Change::Resource(uri("new.md"))));
    rig.remove("prompts/ask.md");
    assert_eq!(lists.next().await, Some(Change::Prompts));
    // Sem skills, as tools automáticas também saem.
    rig.remove("skills");
    let changes = [lists.next().await, lists.next().await];
    assert_eq!(changes, [Some(Change::Tools), Some(Change::Resources)]);
    assert_eq!(keys(&*active.tools().await.unwrap()), ["hello"]);
    assert!(is_quiet(&mut lists).await && is_quiet(&mut files).await);
}

/// Canais que se abrem e se fecham entre duas checagens não acumulam RAM.
#[tokio::test(start_paused = true)]
async fn closed_channels_leave_no_followed_resources() {
    let rig = Rig::new(&sample());
    let handle = rig.open().await;
    let subscribe = async |uris: &[ResourceUri]| {
        handle
            .subscribe(Interest {
                uris: uris.to_vec(),
                ..Interest::default()
            })
            .await
    };
    let followed = || {
        let mut shelf = rig.source.0.shelf();
        let state = shelf.servers.values_mut().next();
        state.map_or(0, |state| state.followed.len())
    };
    let mut kept = subscribe(&[uri("a.md")]).await;
    let other = subscribe(&[uri("a.md"), uri("b.md")]).await;
    assert_eq!(followed(), 2);
    drop(other);
    assert_eq!(followed(), 1);
    // O que ainda é assinado continua sendo acompanhado.
    assert!(is_quiet(&mut kept).await);
    rig.write("resources/a.md", "changed");
    assert_eq!(kept.next().await, Some(Change::Resource(uri("a.md"))));
    drop(kept);
    assert_eq!(followed(), 0);
}

/// O cliente pediu a lista, ela mudou e só depois ele abriu o canal.
#[tokio::test(start_paused = true)]
async fn change_between_the_list_and_the_channel_is_not_lost() {
    let rig = Rig::new(&sample());
    let handle = rig.open().await;
    let active = handle.enter();
    read_everything(&active).await;
    rig.write("prompts/new.md", "x");
    rig.write("resources/a.md", "changed");
    let mut channel = handle
        .subscribe(Interest {
            uris: vec![uri("a.md")],
            ..Interest::lists()
        })
        .await;
    assert_eq!(channel.next().await, Some(Change::Resource(uri("a.md"))));
    assert_eq!(channel.next().await, Some(Change::Prompts));
    assert!(is_quiet(&mut channel).await);
}

/// Canal aberto sem a lista ter sido pedida: vale o que estava no disco.
#[tokio::test(start_paused = true)]
async fn channel_without_a_previous_list_still_hears_changes() {
    let rig = Rig::new(&sample());
    let handle = rig.open().await;
    let _active = handle.enter();
    let mut channel = handle.subscribe(Interest::lists()).await;
    assert!(is_quiet(&mut channel).await);
    // Assinar não faz ler as listas.
    assert_eq!(rig.source.stats().items, 1);
    rig.write("prompts/new.md", "x");
    assert_eq!(channel.next().await, Some(Change::Prompts));
    assert!(is_quiet(&mut channel).await);
}

/// 004 RF-11: nenhuma mudança posterior à abertura do canal se perde, mesmo que
/// nada do que ele acompanha tenha sido pedido antes.
#[tokio::test(start_paused = true)]
async fn change_right_after_the_channel_opens_is_not_lost() {
    for mode in ["poll", "off"] {
        let rig = Rig::with(&sample(), &[SINGLE, ("WLM_REFRESH_MODE", mode)]);
        let handle = rig.open().await;
        let _active = handle.enter();
        let mut channel = handle
            .subscribe(Interest {
                uris: vec![uri("a.md"), uri("new.md")],
                ..Interest::lists()
            })
            .await;
        rig.write("resources/a.md", "changed");
        rig.write("resources/new.md", "x");
        rig.write("prompts/new.md", "x");
        rig.write("tools/new.yaml", "command: [echo]");
        // Em `off`, só outra checagem percebe.
        check_at(&rig, tokio::time::Instant::now() + INTERVAL);
        let mut found = Vec::new();
        while let Ok(change) = timeout(2 * INTERVAL, channel.next()).await {
            found.push(change.unwrap());
        }
        let expected = [
            Change::Resource(uri("a.md")),
            Change::Resource(uri("new.md")),
            Change::Tools,
            Change::Prompts,
            Change::Resources,
        ];
        assert_eq!(found, expected, "{mode}");
    }
}

/// Sem conseguir ver o que havia, não há como saber se mudou: na dúvida, avisa.
/// O canal não espera o disco voltar para se abrir.
#[tokio::test(start_paused = true)]
async fn channel_opened_while_the_disk_fails_is_told_when_it_returns() {
    let rig = Rig::with(&[("one/prompts/a.md", "x")], &[MULTI]);
    let handle = rig.source.open(Some("one")).await.unwrap();
    let _active = handle.enter();
    let root = rig.folder.path().to_owned();
    let away = root.with_extension("away");
    std::fs::rename(&root, &away).unwrap();
    let mut channel = handle
        .subscribe(Interest {
            uris: vec![uri("a.md")],
            prompts: true,
            ..Interest::default()
        })
        .await;
    assert!(is_quiet(&mut channel).await);
    std::fs::rename(&away, &root).unwrap();
    for expected in [Change::Resource(uri("a.md")), Change::Prompts] {
        let change = timeout(2 * INTERVAL, channel.next()).await;
        assert_eq!(change, Ok(Some(expected)));
    }
    assert!(is_quiet(&mut channel).await);
}

/// O aviso só serve se a leitura seguinte já traz a versão nova. A gravação e
/// outra leitura caem em qualquer ponto da checagem.
#[tokio::test(start_paused = true)]
async fn reads_after_a_notice_are_never_older_than_it() {
    let rig = Rig::new(&sample());
    let handle = rig.open().await;
    let active = Arc::new(handle.enter());
    read_everything(&active).await;
    let mut channel = handle
        .subscribe(Interest {
            uris: vec![uri("a.md")],
            ..Interest::lists()
        })
        .await;
    let store = &rig.source.0;
    for round in 0..200_u32 {
        // Em sistemas com relógio de baixa resolução, outra versão.
        std::thread::sleep(Duration::from_millis(5));
        let is_file = round % 2 == 0;
        let (path, key) = match is_file {
            true => ("resources/a.md", file_key("a.md")),
            false => ("prompts/ask.md", Key::Prompts),
        };
        if round % 4 > 1 {
            // Fora do cache, a leitura e a checagem ocorrem ao mesmo tempo.
            drop(store.shelf().remove("", &key));
        }
        check_at(&rig, tokio::time::Instant::now());
        let root = rig.folder.path().to_owned();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_micros(u64::from(round / 4) * 10));
            let text = format!("---\ndescription: v{round}\n---\nv{round}");
            crate::content::site::testing::write(&root, path, text);
        });
        let reader = tokio::spawn({
            let active = Arc::clone(&active);
            async move {
                match is_file {
                    true => drop(text(&active, &uri("a.md")).await),
                    false => drop(active.prompts().await),
                }
            }
        });
        let change = timeout(10 * INTERVAL, channel.next()).await;
        let change = change.unwrap_or_else(|_| panic!("{round}: a mudança se perdeu"));
        let expected = format!("v{round}");
        if is_file {
            assert_eq!(change, Some(Change::Resource(uri("a.md"))));
            let text = text(&active, &uri("a.md")).await.unwrap();
            assert!(text.ends_with(&expected), "{round}: {text}");
        } else {
            assert_eq!(change, Some(Change::Prompts));
            let prompts = active.prompts().await.unwrap();
            let description = prompts.items()[0].description.as_deref();
            assert_eq!(description, Some(&*expected), "{round}");
            let prompt = active.prompt("ask").await.unwrap();
            assert_eq!(prompt.body().as_str(), expected, "{round}");
        }
        reader.await.unwrap();
        writer.join().unwrap();
        // Uma troca pode ser vista em dois passos, porque o sistema acerta a data
        // logo depois dela, e o segundo aviso não pode passar pelo da próxima.
        while timeout(2 * INTERVAL, channel.next()).await.is_ok() {}
    }
    rig.bytes();
}

#[tokio::test(start_paused = true)]
async fn removed_server_closes_its_channels() {
    let rig = Rig::with(&[("one/prompts/a.md", "x")], &[MULTI]);
    let handle = rig.source.open(Some("one")).await.unwrap();
    let active = handle.enter();
    active.prompts().await.unwrap();
    let mut channel = handle.subscribe(Interest::lists()).await;
    rig.remove("one");
    assert_eq!(channel.next().await, None);
    let error = rig.source.open(Some("one")).await.err();
    assert_eq!(error, Some(OpenError::NotFound));
    drop((active, channel));
    assert_eq!((rig.bytes(), rig.source.0.shelf().servers.len()), (0, 0));
}

// --- Fim do acesso (008 RF-21) -----------------------------------------------

const OLD: &str = "token: {value: old}";
const NEW: &str = "token: {value: new}";

/// Canal aberto com `token`, sem token global.
async fn channel(handle: &Handle, token: &str) -> Subscription {
    let grant = Grant::new(Some(token.as_bytes()), false);
    handle.subscribe_with(Interest::lists(), grant).await
}

/// O canal se encerrou agora?
async fn is_over(channel: &mut Subscription) -> bool {
    timeout(Duration::from_millis(1), channel.next()).await == Ok(None)
}

#[tokio::test(start_paused = true)]
async fn channel_ends_one_interval_after_its_token_changes() {
    let rig = Rig::new(&[("server.yaml", OLD), ("prompts/ask.md", "Ask")]);
    let handle = rig.open().await;
    let _active = handle.enter();
    let mut old = channel(&handle, "old").await;
    let mut kept = handle.subscribe(Interest::lists()).await;
    pass(INTERVAL).await;
    let before = rig.operations();
    pass(10 * INTERVAL).await;
    // Só as checagens: com o arquivo igual, conferir o canal não lê nada.
    assert_eq!(rig.operations(), before + 10);

    // Uma mudança sem relação com o acesso não encerra nada.
    rig.write("server.yaml", format!("{OLD}\nname: other"));
    assert_eq!(old.next().await, Some(Change::Tools));
    assert_eq!(kept.next().await, Some(Change::Tools));

    rig.write("server.yaml", NEW);
    rig.write("prompts/new.md", "x");
    assert!(!is_over(&mut old).await);
    pass(INTERVAL).await;
    // Sem os avisos da mesma checagem.
    assert!(is_over(&mut old).await);
    assert!(!is_over(&mut kept).await);
}

/// Trocado entre a conferência do acesso e a abertura do canal.
#[tokio::test(start_paused = true)]
async fn channel_opened_with_a_token_already_changed_ends_at_once() {
    for mode in ["poll", "off"] {
        let variables = [SINGLE, ("WLM_REFRESH_MODE", mode)];
        let rig = Rig::with(&[("server.yaml", OLD)], &variables);
        let stale = rig.open().await;
        rig.write("server.yaml", NEW);
        // Relido por outra requisição.
        rig.source.0.mark_stale("", &Key::Server);
        let fresh = rig.open().await;
        assert!(is_over(&mut channel(&stale, "old").await).await, "{mode}");
        assert!(!is_over(&mut channel(&fresh, "new").await).await);

        // Fora do cache, a checagem que o canal provoca o lê.
        let mut late = channel(&stale, "old").await;
        drop(rig.source.0.shelf().remove("", &Key::Server));
        assert_eq!(late.next().await, None, "{mode}");
    }
}

/// O teto do cache pode expulsar o arquivo do servidor, e a troca do token não
/// pode passar despercebida por isso.
#[tokio::test(start_paused = true)]
async fn evicted_server_file_still_ends_the_channel() {
    let rig = Rig::new(&[("server.yaml", OLD)]);
    let handle = rig.open().await;
    let _active = handle.enter();
    let mut old = channel(&handle, "old").await;
    assert!(is_quiet(&mut old).await);
    drop(rig.source.0.shelf().remove("", &Key::Server));
    rig.write("server.yaml", NEW);
    pass(INTERVAL).await;
    assert!(is_over(&mut old).await);
}

/// O canal não faz um servidor ocioso ler o disco: a troca é percebida na
/// requisição seguinte, mesmo que ela seja recusada.
#[tokio::test(start_paused = true)]
async fn idle_server_ends_the_channel_only_when_it_resumes() {
    for mode in ["poll", "off"] {
        let variables = [SINGLE, ("WLM_REFRESH_MODE", mode)];
        let rig = Rig::with(&[("server.yaml", OLD)], &variables);
        let handle = rig.open().await;
        drop(handle.enter());
        let mut old = channel(&handle, "old").await;
        let mut new = channel(&handle, "new").await;
        assert!(is_over(&mut new).await);
        let mut same = channel(&handle, "old").await;
        pass(IDLE).await;
        assert_eq!(rig.bytes(), 0);
        let before = rig.operations();
        rig.write("server.yaml", NEW);
        pass(10 * IDLE).await;
        assert_eq!(rig.operations(), before, "{mode}");
        assert!(!is_over(&mut old).await);

        rig.open().await;
        assert!(is_over(&mut old).await && is_over(&mut same).await);
    }
}

/// 005 RF-16 e RF-17: a versão anterior vale enquanto estiver em cache. Depois,
/// ninguém sabe o que o servidor exige.
#[tokio::test(start_paused = true)]
async fn broken_server_file_ends_the_channel_only_without_a_previous_version() {
    let rig = Rig::new(&[("server.yaml", OLD)]);
    let handle = rig.open().await;
    let active = handle.enter();
    let mut old = channel(&handle, "old").await;
    let mut global = handle.subscribe(Interest::lists()).await;
    rig.write("server.yaml", "token: [");
    for _ in 0..5 {
        pass(INTERVAL).await;
        assert!(!is_over(&mut old).await);
    }
    let log = rig.folder.log();
    let errors = log.iter().filter(|it| it.starts_with("content_invalid"));
    assert_eq!(errors.count(), 1, "{log:?}");

    drop(active);
    pass(IDLE).await;
    assert!(!is_over(&mut old).await);
    let error = rig.source.open(None).await.err();
    assert_eq!(error, Some(OpenError::Unavailable));
    assert!(is_over(&mut old).await);
    assert!(!is_over(&mut global).await);
}

/// 005 RF-17: a falta do arquivo leva 5 s para se confirmar. Com um token
/// global, o servidor não abre, mas o token dele deixa de valer.
#[tokio::test(start_paused = true)]
async fn removed_server_file_ends_the_channel_when_it_is_confirmed() {
    for mode in ["poll", "off"] {
        let variables = [SINGLE, ("WLM_REFRESH_MODE", mode), ("WLM_TOKEN", "global")];
        let rig = Rig::with(&[("server.yaml", OLD)], &variables);
        let handle = rig.open().await;
        let _active = handle.enter();
        let grant = Grant::new(Some(b"old"), true);
        let mut old = handle.subscribe_with(Interest::lists(), grant).await;
        assert!(is_quiet(&mut old).await);
        rig.remove("server.yaml");
        // Em `off`, nada é conferido até outra requisição.
        rig.source.0.mark_stale("", &Key::Server);
        rig.open().await;
        assert!(!is_over(&mut old).await, "{mode}");
        pass(3 * INTERVAL).await;
        assert_eq!(is_over(&mut old).await, mode == "poll", "{mode}");
        rig.open().await;
        assert!(is_over(&mut old).await, "{mode}");
    }
}

// --- Ociosidade --------------------------------------------------------------

/// 005, critérios de aceite: a RAM volta a zero, e nada mais é lido.
#[tokio::test(start_paused = true)]
async fn idle_server_is_released_and_the_disk_is_left_alone() {
    let rig = Rig::new(&sample());
    let active = rig.enter().await;
    read_everything(&active).await;
    // Uma tool em execução conta como uso (005 RF-13).
    pass(10 * IDLE).await;
    assert!(rig.source.server_bytes("") > 0);
    drop(active);
    sleep(IDLE - Duration::from_secs(1)).await;
    assert!(rig.source.server_bytes("") > 0);
    pass(Duration::from_secs(1)).await;
    let stats = rig.source.stats();
    assert_eq!((rig.bytes(), stats.items, stats.releases), (0, 0, 1));
    assert_eq!(rig.source.server_bytes(""), 0);
    assert!(rig.source.0.shelf().servers.is_empty());

    pass(100 * IDLE).await;
    assert_eq!(rig.operations(), stats.disk_operations);
    // A requisição seguinte recarrega e retoma o monitoramento.
    let active = rig.enter().await;
    assert_eq!(text(&active, &uri("a.md")).await.unwrap(), "A");
    rig.write("resources/a.md", "changed");
    pass(INTERVAL).await;
    assert_eq!(text(&active, &uri("a.md")).await.unwrap(), "changed");
}

#[tokio::test(start_paused = true)]
async fn requests_postpone_the_release_and_refused_ones_do_not() {
    let rig = Rig::new(&sample());
    drop(rig.enter().await);
    for _ in 0..5 {
        sleep(IDLE * 3 / 4).await;
        drop(rig.enter().await);
    }
    assert_eq!(rig.source.stats().releases, 0);
    for _ in 0..3 {
        sleep(IDLE / 2).await;
        // Só abre: o acesso foi recusado.
        rig.open().await;
    }
    assert_eq!(rig.source.stats().releases, 1);
}

#[tokio::test(start_paused = true)]
async fn open_channel_does_not_prevent_the_release_and_hears_on_return() {
    for mode in ["poll", "off"] {
        let rig = Rig::with(&sample(), &[SINGLE, ("WLM_REFRESH_MODE", mode)]);
        let handle = rig.open().await;
        let active = handle.enter();
        read_everything(&active).await;
        let mut channel = handle
            .subscribe(Interest {
                uris: vec![uri("b.md")],
                ..Interest::lists()
            })
            .await;
        drop(active);
        assert!(is_quiet(&mut channel).await);
        pass(IDLE).await;
        assert_eq!(rig.bytes(), 0, "{mode}");
        let before = rig.operations();
        rig.write("prompts/new.md", "x");
        rig.write("resources/b.md", "changed");
        assert!(is_quiet(&mut channel).await);
        assert_eq!(rig.operations(), before);

        // Na retomada, sai o aviso do que mudou, e só dele.
        let active = rig.enter().await;
        assert_eq!(channel.next().await, Some(Change::Resource(uri("b.md"))));
        assert_eq!(channel.next().await, Some(Change::Prompts), "{mode}");
        assert!(is_quiet(&mut channel).await);

        // Fechado o último canal, nada resta do servidor ocioso.
        drop(active);
        pass(IDLE).await;
        assert_eq!(rig.source.0.shelf().servers.len(), 1);
        drop(channel);
        assert_eq!(rig.source.0.shelf().servers.len(), 0);
    }
}

// --- Conteúdo inválido -------------------------------------------------------

/// 005, critério de aceite: a versão anterior continua, com um só erro no log.
#[tokio::test(start_paused = true)]
async fn broken_files_keep_the_previous_version_with_one_error_each() {
    let rig = Rig::new(&sample());
    let active = rig.enter().await;
    read_everything(&active).await;
    let digests = active.skill("review").await.unwrap();
    let main = text(&active, &skill_uri(SKILL_FILE)).await.unwrap();
    rig.folder.log();
    for path in ["server.yaml", "tools/hello.yaml", "resources.yaml"] {
        rig.write(path, "[broken");
    }
    rig.write("prompts/ask.md", "{{undeclared}}");
    rig.write("INSTRUCTIONS.md", [0xff]);
    rig.write("skills/review/SKILL.md", "broken");
    for _ in 0..3 {
        pass(INTERVAL).await;
        assert_eq!(rig.open().await.label(), "sample");
        read_everything(&active).await;
        assert!(active.tool("hello").await.is_ok());
        assert_eq!(active.prompt("ask").await.unwrap().body().as_str(), "Ask");
        assert!(active.instructions().await.unwrap().is_some());
        let resources = active.resources().await.unwrap();
        assert_eq!(resources.items()[1].title.as_deref(), Some("First"));
        // O digest publicado é o do conteúdo entregue.
        assert_eq!(active.skill("review").await.unwrap().files, digests.files);
        assert_eq!(text(&active, &skill_uri(SKILL_FILE)).await.unwrap(), main);
    }
    let log = rig.folder.log();
    assert_eq!(log.len(), 6, "{log:?}");

    // Depois da liberação não há mais versão anterior, nem erro repetido.
    drop(active);
    pass(IDLE).await;
    let error = rig.source.open(None).await.err();
    assert_eq!(error, Some(OpenError::Unavailable));
    rig.write("server.yaml", "name: sample");
    pass(INTERVAL).await;
    let active = rig.enter().await;
    read_everything(&active).await;
    assert!(active.tool("hello").await.is_err());
    assert_eq!(
        active.skill("review").await.unwrap_err(),
        SkillError::NotFound
    );
    let log = rig.folder.log();
    assert!(
        log.iter().all(|it| it.starts_with("access_open")),
        "{log:?}"
    );
}

/// Publica `sample` como um volume do Kubernetes: cada arquivo é um link para
/// `..data`, que é um link para a pasta da versão.
fn linked_sample(variables: &[(&str, &str)]) -> Rig {
    let rig = Rig::with(&[], variables);
    for (index, (path, text)) in sample().into_iter().enumerate() {
        // Um link não sai de `resources/` nem da pasta da skill.
        let inner = ["resources/", "skills/review/"]
            .into_iter()
            .find(|base| path.starts_with(base))
            .unwrap_or_default();
        rig.write(&format!("{inner}..v1/{index}"), text);
        let up = "../".repeat(path[inner.len()..].matches('/').count());
        rig.folder.link(format!("{up}..data/{index}"), path);
    }
    for base in ["", "resources/", "skills/review/"] {
        rig.folder.link("..v1", &format!("{base}..data"));
    }
    rig
}

/// Registrado desde a última chamada, sem o aviso de acesso aberto, que se repete
/// quando o nome do servidor fica conhecido.
fn problems(rig: &Rig) -> Vec<String> {
    let mut log = rig.folder.log();
    log.retain(|it| !it.starts_with("access_open"));
    log
}

const DATA: [&str; 3] = ["..data", "resources/..data", "skills/review/..data"];

/// 003 RF-04 e 005 RF-16: o destino dos links some com o servidor em uso.
#[tokio::test(start_paused = true)]
async fn lost_link_targets_keep_the_previous_version_with_one_error_each() {
    let rig = linked_sample(&[SINGLE]);
    let handle = rig.open().await;
    let active = handle.enter();
    read_everything(&active).await;
    let resources = active.resources().await.unwrap();
    assert_eq!(resources.items().len(), 3);
    let mut channel = handle.subscribe(Interest::lists()).await;
    assert!(is_quiet(&mut channel).await);
    rig.folder.log();
    for data in DATA {
        rig.remove_link(data);
    }
    for _ in 0..3 {
        pass(INTERVAL).await;
        assert_eq!(rig.open().await.label(), "sample");
        read_everything(&active).await;
        assert!(active.tool("hello").await.is_ok());
        assert_eq!(active.prompt("ask").await.unwrap().body().as_str(), "Ask");
        assert!(active.instructions().await.unwrap().is_some());
        assert_eq!(active.resources().await.unwrap().items().len(), 3);
        assert_eq!(text(&active, &uri("a.md")).await.unwrap(), "A");
    }
    // Um por item, com `extra.md`, que saiu da skill.
    let log = rig.folder.log();
    assert_eq!(log.len(), sample().len(), "{log:?}");
    let is_broken = |it: &String| it.ends_with("the link target does not exist");
    assert!(log.iter().all(is_broken), "{log:?}");
    assert!(is_quiet(&mut channel).await);

    for data in DATA {
        rig.folder.link("..v1", data);
    }
    pass(INTERVAL).await;
    read_everything(&active).await;
    assert!(text(&active, &skill_uri("extra.md")).await.is_ok());
    assert!(problems(&rig).is_empty());

    // O link apagado, ao contrário do quebrado, tira o item do ar.
    rig.remove_link("resources/a.md");
    pass(INTERVAL).await;
    assert_eq!(active.resources().await.unwrap().items().len(), 2);
    let error = text(&active, &uri("a.md")).await.unwrap_err();
    assert_eq!(error, ItemError::NotFound);
}

/// Sem versão anterior, nada é publicado, e o log diz por quê.
#[tokio::test(start_paused = true)]
async fn broken_links_are_invalid_items_and_not_missing_ones() {
    let rig = linked_sample(&[SINGLE]);
    for data in DATA {
        rig.remove_link(data);
    }
    // Um JSON quebrado não deixa valer o YAML ao lado.
    rig.write("tools/both.yaml", "command: [echo]");
    rig.folder.link("none", "tools/both.json");
    let error = rig.source.open(None).await.err();
    assert_eq!(error, Some(OpenError::Unavailable));
    let log = rig.folder.log();
    assert_eq!(
        log,
        ["content_invalid server.yaml: the link target does not exist"]
    );
    rig.remove_link("server.yaml");
    rig.write("server.yaml", "token: {value: abc}");
    pass(INTERVAL).await;
    let active = rig.enter().await;
    read_everything(&active).await;
    assert!(active.tools().await.unwrap().items().is_empty());
    assert!(active.prompts().await.unwrap().items().is_empty());
    assert!(active.resources().await.unwrap().items().is_empty());
    assert!(active.instructions().await.unwrap().is_none());
    let error = active.prompt("ask").await.unwrap_err();
    assert_eq!(error, ItemError::NotFound);
    let log = rig.folder.log().join("\n");
    for file in [
        "INSTRUCTIONS.md",
        "tools/hello.yaml",
        "tools/both.json",
        "prompts/ask.md",
        "resources/a.md",
        "resources.yaml",
        "skills/review/SKILL.md",
        "skills/review/extra.md",
    ] {
        let line = format!("content_invalid {file}: the link target does not exist");
        assert_eq!(log.matches(&line).count(), 1, "{file}: {log}");
    }
}

/// A pasta de um servidor também pode ser um link quebrado.
#[tokio::test(start_paused = true)]
async fn broken_link_to_a_server_folder_makes_it_unavailable() {
    let rig = Rig::with(&[("..v1/prompts/a.md", "x")], &[MULTI]);
    rig.folder.link("..v1", "one");
    rig.folder.link("none", "two");
    let one = rig.source.open(Some("one")).await.unwrap().enter();
    assert_eq!(keys(&one.prompts().await.unwrap()), ["a"]);
    let error = rig.source.open(Some("two")).await.err();
    assert_eq!(error, Some(OpenError::Unavailable));
    rig.folder.log();
    let path = |name: &str| rig.folder.path().join(name);
    std::fs::rename(path("..v1"), path("..v2")).unwrap();
    for _ in 0..3 {
        pass(INTERVAL).await;
        assert!(rig.source.open(Some("one")).await.is_ok());
        assert_eq!(keys(&one.prompts().await.unwrap()), ["a"]);
    }
    assert_eq!(rig.folder.log().len(), 1);
}

/// 005 RF-16: uma pasta de itens que não pode ser lida não esvazia a lista.
#[tokio::test(start_paused = true)]
async fn unreadable_folder_keeps_the_previous_list_with_one_error() {
    use std::{fs, os::unix::fs::PermissionsExt};

    // Sem permissão alguma, e só com a de listar os nomes.
    for closed in [0o000, 0o600] {
        let rig = Rig::new(&sample());
        let folders = ["tools", "prompts", "resources", "skills"];
        let set_mode = |mode| {
            for folder in folders {
                let path = rig.folder.path().join(folder);
                fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            }
        };
        let handle = rig.open().await;
        let active = handle.enter();
        read_everything(&active).await;
        text(&active, &skill_uri("extra.md")).await.unwrap();
        let mut channel = handle.subscribe(Interest::lists()).await;
        assert!(is_quiet(&mut channel).await);
        rig.folder.log();
        set_mode(closed);
        if fs::metadata(rig.folder.path().join("tools/hello.yaml")).is_ok() {
            // O root lê tudo, e o teste não teria o que conferir.
            set_mode(0o755);
            return;
        }
        for _ in 0..3 {
            pass(INTERVAL).await;
            read_everything(&active).await;
            assert!(active.tool("hello").await.is_ok());
            assert_eq!(keys(&active.prompts().await.unwrap()), ["ask"]);
            assert_eq!(active.resources().await.unwrap().items().len(), 3);
            assert_eq!(active.skill("review").await.unwrap().files.len(), 2);
            for uri in [uri("a.md"), skill_uri("extra.md")] {
                assert!(text(&active, &uri).await.is_ok());
            }
        }
        let quiet = is_quiet(&mut channel).await;
        let mut log = rig.folder.log();
        // Sem versão anterior, é uma falha, e não uma lista vazia.
        drop((channel, active, handle));
        pass(IDLE).await;
        let active = rig.enter().await;
        let result = active.prompts().await;
        set_mode(0o755);
        log.sort();
        let expected = ["prompts", "resources", "skills", "tools"]
            .map(|it| format!("content_invalid {it}: permission denied"));
        assert_eq!(log, expected);
        assert!(quiet);
        assert_eq!(result.unwrap_err(), LoadFailed);
        assert!(problems(&rig).is_empty());

        pass(INTERVAL).await;
        read_everything(&active).await;
        assert!(active.tool("hello").await.is_ok());
    }
}

/// 003 RF-02.
#[tokio::test(start_paused = true)]
async fn uppercase_extension_is_ignored_with_one_warning() {
    let tool = "command: [echo]";
    let rig = Rig::new(&[
        ("INSTRUCTIONS.md", "x"),
        ("tools/a.YAML", tool),
        ("tools/b.JSON", "{}"),
        ("tools/c.Yml", tool),
        ("tools/d.yaml", tool),
        ("tools/notes.TXT", ""),
        ("resources/x.JSON", "{}"),
    ]);
    let is_insensitive = rig.folder.path().join("instructions.MD").exists();
    let active = rig.enter().await;
    rig.folder.log();
    let warnings = async || {
        for _ in 0..3 {
            pass(INTERVAL).await;
            rig.open().await;
            read_everything(&active).await;
        }
        let mut log = rig.folder.log();
        log.retain(|it| it.starts_with("extension_ignored"));
        log
    };
    let line = |file| format!("extension_ignored {file}: the extension must be in lowercase");
    let expected = ["tools/a.YAML", "tools/b.JSON", "tools/c.Yml"].map(line);
    assert_eq!(warnings().await, expected);
    assert_eq!(keys(&active.tools().await.unwrap()), ["d"]);

    // Os arquivos centrais, inclusive com o servidor já em uso.
    rig.write("server.YAML", "token: {value: abc}");
    rig.write("tools.JSON", "{}");
    let found = warnings().await;
    if is_insensitive {
        // São os mesmos arquivos de nome em minúsculas, e estão em uso.
        assert!(found.is_empty(), "{found:?}");
    } else {
        assert_eq!(found, ["server.YAML", "tools.JSON"].map(line));
        assert!(rig.open().await.token().is_none());
    }
}

/// 005 RF-16: quem está no ar está na lista, mesmo que ela só seja pedida depois
/// de o arquivo quebrar.
#[tokio::test(start_paused = true)]
async fn prompt_served_from_the_previous_version_is_listed() {
    let rig = Rig::new(&[("prompts/a.md", "one"), ("prompts/b.md", "x")]);
    let active = rig.enter().await;
    active.prompt("a").await.unwrap();
    for path in ["prompts/a.md", "prompts/b.md"] {
        rig.write(path, "{{broken}}");
    }
    for _ in 0..2 {
        pass(INTERVAL).await;
        // `b` nunca foi lido: não há versão anterior.
        assert_eq!(keys(&active.prompts().await.unwrap()), ["a"]);
        assert_eq!(active.prompt("a").await.unwrap().body().as_str(), "one");
    }
    rig.remove("prompts/a.md");
    pass(INTERVAL).await;
    assert!(active.prompts().await.unwrap().items().is_empty());
}

/// 005 RF-15: sem versão anterior em cache, o prompt quebrado não poderia ser
/// entregue, e por isso sai da lista, com aviso.
#[tokio::test(start_paused = true)]
async fn prompt_never_read_leaves_the_list_when_it_breaks() {
    let rig = Rig::new(&[("prompts/a.md", "one"), ("prompts/b.md", "x")]);
    let handle = rig.open().await;
    let active = handle.enter();
    assert_eq!(keys(&active.prompts().await.unwrap()), ["a", "b"]);
    active.prompt("a").await.unwrap();
    let mut channel = handle.subscribe(Interest::lists()).await;
    pass(Duration::ZERO).await;
    for path in ["prompts/a.md", "prompts/b.md"] {
        rig.write(path, "{{broken}}");
    }
    assert!(!is_quiet(&mut channel).await);
    assert_eq!(keys(&active.prompts().await.unwrap()), ["a"]);
    assert_eq!(active.prompt("b").await.unwrap_err(), ItemError::NotFound);
    assert_eq!(active.prompt("a").await.unwrap().body().as_str(), "one");
    assert!(is_quiet(&mut channel).await);

    // A versão anterior saiu do cache.
    let key = Key::Prompt("a".into());
    drop(rig.source.0.shelf().remove("", &key));
    assert!(!is_quiet(&mut channel).await);
    assert!(active.prompts().await.unwrap().items().is_empty());
    assert_eq!(active.prompt("a").await.unwrap_err(), ItemError::NotFound);
    rig.write("prompts/a.md", "two");
    assert!(!is_quiet(&mut channel).await);
    assert_eq!(keys(&active.prompts().await.unwrap()), ["a"]);
}

/// 005 RF-15 e RF-16: um resource quebrado só fica na lista enquanto a versão
/// anterior puder ser entregue. Vale para o arquivo, para a subpasta e para o que
/// `resources.yaml` descreve.
#[tokio::test(start_paused = true)]
async fn resource_never_read_leaves_the_list_when_it_breaks() {
    let rig = Rig::new(&[
        ("resources/..v1/a", "one"),
        ("resources/..v1/b", "x"),
        ("resources/..v2/a", "one"),
        ("resources/..v2/deep/b", "x"),
        ("resources/c", "x"),
        (
            "resources.yaml",
            "resources: {a: {title: A}, b: {title: B}}",
        ),
    ]);
    rig.folder.link("..v1/a", "resources/a");
    rig.folder.link("..v1/b", "resources/b");
    rig.folder.link("..v2", "resources/sub");
    let handle = rig.open().await;
    let active = handle.enter();
    let listed = async || {
        let list = active.resources().await.unwrap();
        let names = list.items().iter().map(|it| it.name.to_string());
        names.collect::<Vec<_>>()
    };
    assert_eq!(listed().await, ["a", "b", "c", "sub/a", "sub/deep/b"]);
    for path in ["a", "sub/a"] {
        text(&active, &uri(path)).await.unwrap();
    }
    let mut channel = handle.subscribe(Interest::lists()).await;
    pass(Duration::ZERO).await;
    rig.folder.log();
    let path = |name: &str| rig.folder.path().join("resources").join(name);
    for name in ["..v1", "..v2"] {
        std::fs::rename(path(name), path(&format!("{name}.old"))).unwrap();
    }
    assert!(!is_quiet(&mut channel).await);
    for _ in 0..3 {
        assert_eq!(listed().await, ["a", "c", "sub/a"]);
        for path in ["a", "sub/a"] {
            assert_eq!(text(&active, &uri(path)).await.unwrap(), "one");
        }
        for path in ["b", "sub/deep/b"] {
            let error = text(&active, &uri(path)).await.unwrap_err();
            assert_eq!(error, ItemError::NotFound);
        }
        pass(INTERVAL).await;
    }
    let list = active.resources().await.unwrap();
    assert_eq!(list.items()[0].title.as_deref(), Some("A"));
    assert!(is_quiet(&mut channel).await);
    // O arquivo descrito existe: o erro dele já diz o que houve.
    let log = problems(&rig);
    assert!(!log.iter().any(|it| it.contains("there is no")), "{log:?}");

    // A versão anterior saiu do cache.
    for (name, rest) in [("sub/a", vec!["a", "c"]), ("a", vec!["c"])] {
        let key = Key::File(Arc::new(uri(name)));
        drop(rig.source.0.shelf().remove("", &key));
        assert!(!is_quiet(&mut channel).await);
        assert_eq!(listed().await, rest);
    }
    for name in ["..v1", "..v2"] {
        std::fs::rename(path(&format!("{name}.old")), path(name)).unwrap();
    }
    assert!(!is_quiet(&mut channel).await);
    assert_eq!(listed().await, ["a", "b", "c", "sub/a", "sub/deep/b"]);
}

/// O mesmo sem permissão de leitura, e para um arquivo grande, que nunca fica em
/// cache.
#[tokio::test(start_paused = true)]
async fn unreadable_resource_leaves_the_list_unless_it_is_cached() {
    use std::{fs, os::unix::fs::PermissionsExt};

    let rig = Rig::with(&[], &[SINGLE, ("WLM_CACHE_MAX_FILE", "1KiB")]);
    rig.write("resources/a", "one");
    rig.write("resources/b", "x");
    rig.write("resources/large", "x".repeat(2000));
    let handle = rig.open().await;
    let active = handle.enter();
    let names = ["a", "b", "large"];
    let set_mode = |mode| {
        for name in names {
            let path = rig.folder.path().join("resources").join(name);
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        }
    };
    let listed = async || {
        let list = active.resources().await.unwrap();
        let names = list.items().iter().map(|it| it.name.to_string());
        names.collect::<Vec<_>>()
    };
    set_mode(0o600);
    assert_eq!(listed().await, names);
    for name in ["a", "large"] {
        active.read(&uri(name)).await.unwrap();
    }
    let mut channel = handle.subscribe(Interest::lists()).await;
    pass(Duration::ZERO).await;
    rig.folder.log();
    set_mode(0o000);
    if fs::read(rig.folder.path().join("resources/a")).is_ok() {
        // O root lê tudo, e o teste não teria o que conferir.
        return;
    }
    assert!(!is_quiet(&mut channel).await);
    for _ in 0..3 {
        assert_eq!(listed().await, ["a"]);
        assert_eq!(text(&active, &uri("a")).await.unwrap(), "one");
        pass(INTERVAL).await;
    }
    let mut log = problems(&rig);
    log.sort();
    let expected = names.map(|it| format!("content_invalid resources/{it}: permission denied"));
    assert_eq!(log, expected);
    set_mode(0o600);
    assert!(!is_quiet(&mut channel).await);
    assert_eq!(listed().await, names);
    assert!(problems(&rig).is_empty());
}

/// 005 RF-15: um erro é registrado uma vez e, depois de uma correção, de novo.
#[tokio::test(start_paused = true)]
async fn error_that_comes_back_is_logged_again() {
    let paths = [
        "INSTRUCTIONS.md",
        "prompts/a.md",
        "resources/a.md",
        "resources.yaml",
        "skills/review/SKILL.md",
        "skills/review/extra.md",
        "tools.yaml",
        "tools/t.yaml",
    ];
    let main = skill_text("Reviews");
    let texts = [
        "x",
        "x",
        "x",
        "resources: {}",
        &main,
        "x",
        "tools: []",
        "command: [x]",
    ];
    let files: Vec<_> = paths.into_iter().zip(texts).collect();
    let rig = Rig::new(&files);
    let mut active = rig.enter().await;
    let read = async |active: &Active| {
        let _ = active.instructions().await;
        let _ = active.tools().await;
        let _ = active.prompts().await;
        let _ = active.resources().await;
        let _ = active.skill("review").await;
        let _ = text(active, &uri("a.md")).await;
    };
    read(&active).await;
    let errors = || {
        let log = rig.folder.log().into_iter();
        let mut log: Vec<_> = log.filter(|it| it.starts_with("content_invalid")).collect();
        log.sort_unstable();
        log
    };
    assert!(errors().is_empty());
    for path in paths {
        let place = rig.folder.path().join(path);
        for round in 0..3 {
            // O link quebrado não tem versão que o diferencie do anterior.
            std::fs::remove_file(&place).unwrap();
            rig.folder.link("none", path);
            pass(INTERVAL).await;
            read(&active).await;
            let log = errors();
            let start = format!("content_invalid {path}: ");
            assert_eq!(log.len(), 1, "{path} {round}: {log:?}");
            assert!(log[0].starts_with(&start), "{log:?}");
            // Nem as checagens nem a liberação do cache o repetem.
            pass(INTERVAL).await;
            read(&active).await;
            drop(active);
            pass(2 * IDLE).await;
            assert_eq!(rig.bytes(), 0);
            active = rig.enter().await;
            read(&active).await;
            assert!(errors().is_empty(), "{path} {round}");

            std::fs::remove_file(&place).unwrap();
            let index = paths.iter().position(|it| *it == path).unwrap();
            rig.write(path, texts[index]);
            pass(INTERVAL).await;
            read(&active).await;
            assert!(errors().is_empty(), "{path} {round}");
        }
    }
}

/// O mesmo para o arquivo do servidor, o segredo que ele cita e as pastas.
#[tokio::test(start_paused = true)]
async fn server_error_that_comes_back_is_logged_again() {
    let secret = tempfile::TempDir::new().unwrap();
    let token = secret.path().join("token");
    let file = format!("token: {{file: {}}}", token.display());
    std::fs::write(&token, "one").unwrap();
    let rig = Rig::with(&[("acme/server.yaml", &file)], &[MULTI]);
    let count = || {
        let log = rig.folder.log().into_iter();
        log.filter(|it| it.starts_with("content_invalid")).count()
    };
    let open = async || {
        pass(INTERVAL).await;
        rig.source.open(Some("acme")).await.is_ok()
    };
    assert!(open().await);
    for round in 0..3 {
        std::fs::remove_file(&token).unwrap();
        assert!(!open().await);
        assert!(!open().await);
        assert_eq!(count(), 1, "secret {round}");
        std::fs::write(&token, "one").unwrap();
        assert!(open().await);

        rig.remove("acme/server.yaml");
        rig.folder.link("none", "acme/server.yaml");
        open().await;
        open().await;
        assert_eq!(count(), 1, "file {round}");
        rig.remove_link("acme/server.yaml");
        rig.write("acme/server.yaml", &file);
        std::thread::sleep(Duration::from_millis(150));
        assert!(open().await);
        assert_eq!(count(), 0, "fixed {round}");
    }
}

// --- Skills ------------------------------------------------------------------

/// 007 RF-14: o digest nunca fica atrás do conteúdo entregue, nem o contrário.
#[tokio::test(start_paused = true)]
async fn digest_and_content_are_of_the_same_version() {
    let rig = Rig::new(&sample());
    let active = rig.enter().await;
    let size = async |path: &str| {
        let skill = active.skill("review").await.unwrap();
        skill
            .files
            .iter()
            .find(|it| *it.path == *path)
            .unwrap()
            .size
    };
    assert_eq!(size("extra.md").await, 5);
    // O conteúdo ainda não estava em cache: a leitura vê a versão nova antes da
    // checagem.
    rig.write("skills/review/extra.md", "longer text");
    assert_eq!(
        text(&active, &skill_uri("extra.md")).await.unwrap().len(),
        11
    );
    assert_eq!(size("extra.md").await, 11);

    rig.write("skills/review/SKILL.md", skill_text("Another"));
    let main = text(&active, &skill_uri(SKILL_FILE)).await.unwrap();
    assert!(main.contains("Another"));
    assert_eq!(size(SKILL_FILE).await, main.len() as u64);
    let skill = active.skill("review").await.unwrap();
    assert_eq!(&*skill.info.description, "Another");

    // Agora o digest é refeito primeiro.
    rig.write("skills/review/extra.md", "x");
    rig.source
        .0
        .mark_stale("", &super::value::Key::Skill("review".into()));
    assert_eq!(size("extra.md").await, 1);
    assert_eq!(text(&active, &skill_uri("extra.md")).await.unwrap(), "x");
}

#[tokio::test(start_paused = true)]
async fn invalid_skill_publishes_no_file() {
    let rig = Rig::new(&[("skills/review/SKILL.md", "x"), ("skills/review/a", "x")]);
    let active = rig.enter().await;
    for path in [SKILL_FILE, "a"] {
        let error = text(&active, &skill_uri(path)).await.unwrap_err();
        assert_eq!(error, ItemError::NotFound);
    }
    assert!(active.tools().await.unwrap().items().is_empty());
}

/// Em quais vias a skill `review` está: `skills/list`, `skills/get`,
/// `resources/list`, `resources/read` e as tools automáticas.
async fn ways(active: &Active) -> [bool; 5] {
    let listed = keys(&active.skills().await.unwrap()) == ["review"];
    let got = active.skill("review").await.is_ok();
    let resources = active.resources().await.unwrap();
    let is_resource = keys(&resources).contains(&"skill://review/SKILL.md");
    let read = text(active, &skill_uri(SKILL_FILE)).await.is_ok();
    let tools = keys(&active.tools().await.unwrap()) == ["list_skills", "read_skill"];
    [listed, got, is_resource, read, tools]
}

fn skill_rig(variables: &[(&str, &str)]) -> Rig {
    let main = skill_text("Reviews");
    let files = [
        ("skills/review/SKILL.md", &*main),
        ("skills/review/extra.md", "extra"),
    ];
    Rig::with(&files, variables)
}

/// 007 RF-15: a skill que passa do limite sai de todas as vias, sem uma varredura
/// por pedido, e volta a todas, com aviso.
#[tokio::test(start_paused = true)]
async fn skill_over_the_limit_leaves_every_way_and_comes_back() {
    let rig = skill_rig(&[SINGLE]);
    let handle = rig.open().await;
    let active = handle.enter();
    assert_eq!(ways(&active).await, [true; 5]);
    let mut channel = handle
        .subscribe(Interest {
            resources: true,
            ..Default::default()
        })
        .await;
    pass(Duration::ZERO).await;

    let large = rig.folder.path().join("skills/review/large");
    let file = std::fs::File::create(&large).unwrap();
    file.set_len(16 * 1024 * 1024).unwrap();
    assert_eq!(channel.next().await, Some(Change::Resources));
    assert_eq!(ways(&active).await, [false; 5]);
    let error = text(&active, &skill_uri("extra.md")).await.unwrap_err();
    assert_eq!(error, ItemError::NotFound);
    let before = rig.operations();
    for _ in 0..5 {
        assert_eq!(ways(&active).await, [false; 5]);
    }
    assert_eq!(rig.operations(), before);

    std::fs::remove_file(large).unwrap();
    assert_eq!(channel.next().await, Some(Change::Resources));
    assert_eq!(ways(&active).await, [true; 5]);
}

/// 007 RF-15: sem o texto anterior em cache, a skill quebrada sai de todas as
/// vias, a começar por qualquer uma.
#[tokio::test(start_paused = true)]
async fn skill_broken_before_it_was_read_leaves_every_way() {
    for has_digests in [false, true] {
        let rig = skill_rig(&[SINGLE]);
        let active = rig.enter().await;
        assert_eq!(active.resources().await.unwrap().items().len(), 1);
        if has_digests {
            active.skill("review").await.unwrap();
        }
        rig.write("skills/review/SKILL.md", "broken");
        pass(INTERVAL).await;
        assert_eq!(ways(&active).await, [false; 5]);
        let before = rig.operations();
        assert_eq!(ways(&active).await, [false; 5]);
        assert_eq!(rig.operations(), before);
        rig.write("skills/review/SKILL.md", skill_text("Fixed"));
        pass(INTERVAL).await;
        assert_eq!(ways(&active).await, [true; 5]);
    }
}

/// 005 RF-16 e 007 RF-15: com o texto em cache, a versão anterior fica em todas
/// as vias; quando ele sai, ela sai de todas, com aviso.
#[tokio::test(start_paused = true)]
async fn broken_skill_stays_while_its_text_is_cached() {
    let rig = skill_rig(&[SINGLE]);
    let handle = rig.open().await;
    let active = handle.enter();
    active.resources().await.unwrap();
    let main = text(&active, &skill_uri(SKILL_FILE)).await.unwrap();
    let mut channel = handle
        .subscribe(Interest {
            resources: true,
            ..Default::default()
        })
        .await;
    pass(Duration::ZERO).await;
    rig.write("skills/review/SKILL.md", "broken");
    for _ in 0..3 {
        pass(INTERVAL).await;
        assert_eq!(ways(&active).await, [true; 5]);
        // Calculado sem o arquivo no disco.
        let skill = active.skill("review").await.unwrap();
        assert_eq!(skill.files[0].size, main.len() as u64);
    }
    assert!(is_quiet(&mut channel).await);

    let key = Key::File(Arc::new(skill_uri(SKILL_FILE)));
    drop(rig.source.0.shelf().remove("", &key));
    assert_eq!(channel.next().await, Some(Change::Resources));
    assert_eq!(ways(&active).await, [false; 5]);
}

/// Acrescenta bytes ao arquivo sem parar, até ser descartado.
struct Writer {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Writer {
    fn new(path: std::path::PathBuf) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let is_over = Arc::clone(&stop);
        let mut file = std::fs::File::options().append(true).open(path).unwrap();
        let thread = std::thread::spawn(move || {
            while !is_over.load(Ordering::Relaxed) {
                file.write_all(b"x").unwrap();
                std::thread::sleep(Duration::from_micros(500));
            }
        });
        let thread = Some(thread);
        Self { stop, thread }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().map(std::thread::JoinHandle::join);
    }
}

/// 007 RF-13.
#[tokio::test(start_paused = true)]
async fn file_that_keeps_changing_keeps_its_last_digest() {
    let rig = skill_rig(&[SINGLE]);
    let log = "skills/review/x.log";
    let path = rig.folder.path().join(log);
    let active = rig.enter().await;
    rig.write(log, vec![b'a'; 8 * 1024 * 1024]);
    let writer = Writer::new(path.clone());
    // Sem digest anterior, e uma só tentativa para pedidos seguidos.
    let error = active.skill("review").await.unwrap_err();
    assert_eq!(error, SkillError::Changing);
    let before = rig.operations();
    assert!(active.skill("review").await.is_err());
    assert_eq!(rig.operations(), before);
    drop(writer);
    pass(Duration::from_secs(1)).await;
    let first = active.skill("review").await.unwrap();
    assert_eq!(&*first.files[2].path, "x.log");

    let writer = Writer::new(path);
    rig.write("skills/review/extra.md", "longer text");
    pass(INTERVAL).await;
    let second = active.skill("review").await.unwrap();
    assert_eq!(second.files[2], first.files[2]);
    assert_eq!(second.files[1].size, 11);
    // Um arquivo novo sem digest: valem todos os anteriores.
    let other = "skills/review/y.log";
    rig.write(other, vec![b'a'; 7 * 1024 * 1024]);
    let other = Writer::new(rig.folder.path().join(other));
    pass(INTERVAL).await;
    assert_eq!(active.skill("review").await.unwrap().files, second.files);
    drop((writer, other));
    pass(INTERVAL).await;
    let third = active.skill("review").await.unwrap();
    assert_eq!(third.files.len(), 4);
    assert_ne!(third.files[2], first.files[2]);
    let log = rig.folder.log();
    let warned = |it: &String| it.starts_with("content_changing") && it.contains("x.log");
    assert!(log.iter().any(warned), "{log:?}");
}

// --- Segredos ----------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn secret_variables_cover_every_server_and_every_version() {
    let env = |name: &str| format!("token: {{env: {name}}}");
    // Variáveis que existem em qualquer ambiente de teste.
    let (path, home) = (env("PATH"), env("HOME"));
    let files = [
        ("one/server.yaml", path.as_str()),
        ("two/server.yaml", home.as_str()),
        ("three/prompts/a.md", "x"),
    ];
    let rig = Rig::with(&files, &[MULTI]);
    let active = rig.source.open(Some("three")).await.unwrap().enter();
    let secrets = async || active.secret_variables().await.map(|it| it.join(","));
    // Quem ainda não foi aberto também conta.
    assert_eq!(secrets().await.unwrap(), "HOME,PATH");
    rig.source.open(Some("two")).await.unwrap();
    // Sem esperar pela checagem, e com a variável anterior ainda em uso.
    rig.write("two/server.yaml", env("USER"));
    assert_eq!(secrets().await.unwrap(), "HOME,PATH,USER");
    // Um arquivo ilegível pode citar qualquer variável.
    rig.write("one/server.yaml", "[broken");
    assert_eq!(secrets().await.unwrap_err(), LoadFailed);
}

/// 006 RF-13: o que já foi citado não depende mais do disco nem do cache.
#[tokio::test(start_paused = true)]
async fn secret_variables_are_never_forgotten() {
    let files = [
        ("one/prompts/a.md", "x"),
        ("two/server.yaml", "token: {env: TOKEN_TWO}"),
        ("three/server.yaml", "token: {env: TOKEN_THREE}"),
    ];
    let rig = Rig::with(&files, &[MULTI]);
    // Nada foi pedido ainda.
    assert_eq!(rig.operations(), 0);
    assert_eq!(rig.bytes(), 0);
    rig.remove("two/server.yaml");
    rig.remove("three");
    let secrets = async || {
        let active = rig.source.open(Some("one")).await.unwrap().enter();
        active.secret_variables().await.unwrap().join(",")
    };
    assert_eq!(secrets().await, "TOKEN_THREE,TOKEN_TWO");
    rig.write("four/server.yaml", "token: {env: TOKEN_FOUR}");
    assert_eq!(secrets().await, "TOKEN_FOUR,TOKEN_THREE,TOKEN_TWO");
    rig.write("four/server.yaml", "name: four");
    pass(IDLE).await;
    assert_eq!(rig.bytes(), 0);
    assert_eq!(secrets().await, "TOKEN_FOUR,TOKEN_THREE,TOKEN_TWO");
}

/// Uma conferência que começou antes de o arquivo existir não serve.
#[tokio::test]
async fn secret_variables_are_checked_after_each_request() {
    let rig = Rig::with(&[("one/prompts/a.md", "x")], &[MULTI]);
    let active = rig.source.open(Some("one")).await.unwrap().enter();
    for index in 0..30 {
        let name = format!("TOKEN_{index}");
        let early = active.secret_variables();
        let late = async {
            tokio::task::yield_now().await;
            let file = format!("new{index}/server.yaml");
            rig.write(&file, format!("token: {{env: {name}}}"));
            active.secret_variables().await
        };
        let (early, late) = tokio::join!(early, late);
        early.unwrap();
        assert!(late.unwrap().iter().any(|it| **it == *name), "{name}");
    }
}

// --- Modo `watch` ------------------------------------------------------------

/// Fora do Linux, ou em um volume sem avisos, vale o intervalo.
#[cfg(not(target_os = "linux"))]
#[tokio::test(start_paused = true)]
async fn watch_falls_back_to_poll() {
    let rig = Rig::with(&sample(), &[SINGLE, ("WLM_REFRESH_MODE", "watch")]);
    let active = rig.enter().await;
    text(&active, &uri("a.md")).await.unwrap();
    rig.write("resources/a.md", "changed");
    pass(INTERVAL).await;
    assert_eq!(text(&active, &uri("a.md")).await.unwrap(), "changed");
}

#[cfg(target_os = "linux")]
mod watch {
    //! Com o tempo real: os avisos vêm do sistema. O intervalo de checagem é
    //! longo, para que só um aviso explique a atualização.

    use super::*;

    const LIMIT: Duration = Duration::from_secs(10);

    fn rig(files: &[(&str, &str)], more: &[(&str, &str)]) -> Rig {
        // Vale a primeira de cada nome.
        let mut variables = more.to_vec();
        variables.push(("WLM_REFRESH_MODE", "watch"));
        variables.push(("WLM_REFRESH_INTERVAL", "1h"));
        Rig::with(files, &variables)
    }

    /// Espera a condição, sem depender de prazos exatos.
    async fn until(what: &str, mut is_met: impl AsyncFnMut() -> bool) {
        let waiting = async {
            while !is_met().await {
                sleep(Duration::from_millis(20)).await;
            }
        };
        assert!(timeout(LIMIT, waiting).await.is_ok(), "{what}");
    }

    /// Espera as pastas serem registradas e a checagem que confirma isso.
    async fn settle(rig: &Rig) {
        let watcher = rig.source.0.watcher.clone().unwrap();
        until("folders are watched", async || watcher.count() > 0).await;
        let mut last = rig.operations();
        until("the checks are over", async || {
            sleep(Duration::from_millis(500)).await;
            rig.operations() == std::mem::replace(&mut last, rig.operations())
        })
        .await;
        assert!(!watcher.has_failed(), "inotify is not available here");
    }

    #[tokio::test]
    async fn changes_of_all_kinds_are_noticed() {
        let rig = rig(&sample(), &[SINGLE]);
        let handle = rig.open().await;
        let active = handle.enter();
        read_everything(&active).await;
        settle(&rig).await;
        // Sem mudanças, o disco fica em paz.
        let before = rig.operations();
        sleep(Duration::from_millis(500)).await;
        assert_eq!(rig.operations(), before);

        // Troca atômica, como fazem os editores.
        rig.write("resources/a.md", "atomic");
        until("rename", async || {
            text(&active, &uri("a.md")).await.unwrap() == "atomic"
        })
        .await;
        // Escrita direta.
        let path = rig.folder.path().join("resources/a.md");
        std::fs::write(&path, "direct").unwrap();
        until("write", async || {
            text(&active, &uri("a.md")).await.unwrap() == "direct"
        })
        .await;
        // Pasta nova, com um arquivo criado logo em seguida.
        let has = async |name: &str| {
            let list = active.resources().await.unwrap();
            list.items().iter().any(|it| *it.name == *name)
        };
        rig.write("resources/new/deep/file.md", "x");
        until("new folder", async || has("new/deep/file.md").await).await;
        settle(&rig).await;
        rig.write("resources/new/deep/other.md", "x");
        until("file in the new folder", async || {
            has("new/deep/other.md").await
        })
        .await;
        settle(&rig).await;
        // Pasta trocada por outra de mesmo nome.
        rig.folder.write("staging/x.md", "x");
        rig.remove("resources/new/deep");
        let path = |name: &str| rig.folder.path().join(name);
        std::fs::rename(path("staging"), path("resources/new/deep")).unwrap();
        until("replaced folder", async || has("new/deep/x.md").await).await;
        settle(&rig).await;
        rig.write("resources/new/deep/y.md", "x");
        until("file in the replaced folder", async || {
            has("new/deep/y.md").await
        })
        .await;

        let mut channel = handle.subscribe(Interest::lists()).await;
        settle(&rig).await;
        rig.write("prompts/new.md", "x");
        let change = timeout(LIMIT, channel.next()).await;
        assert_eq!(change, Ok(Some(Change::Prompts)));
    }

    #[tokio::test]
    async fn config_map_and_secret_file_are_followed() {
        let secret = tempfile::TempDir::new().unwrap();
        let token = |text: &str| crate::content::site::testing::write(secret.path(), "token", text);
        token("one");
        let path = secret.path().join("token");
        let server = format!("token: {{file: {}}}", path.display());
        let rig = rig(
            &[
                ("server.yaml", &server),
                ("..v1/a.md", "1"),
                ("..v2/a.md", "2"),
            ],
            &[SINGLE],
        );
        rig.folder.link("..v1", "..data");
        rig.folder.link("../..data/a.md", "prompts/a.md");
        let active = rig.enter().await;
        active.prompt("a").await.unwrap();
        settle(&rig).await;
        rig.folder.link("..v2", "..data_tmp");
        let path = |name: &str| rig.folder.path().join(name);
        std::fs::rename(path("..data_tmp"), path("..data")).unwrap();
        until("config map", async || {
            active.prompt("a").await.unwrap().body().as_str() == "2"
        })
        .await;
        settle(&rig).await;
        token("two");
        until("secret", async || {
            rig.open().await.token().unwrap().expose() == "two"
        })
        .await;
    }

    /// Um arquivo de servidor que não cabe no cache é relido a cada checagem de um
    /// canal, e isso não pode provocar outra.
    #[tokio::test]
    async fn server_file_over_the_limit_does_not_repeat_the_check() {
        let long = |token: &str| format!("{token}\ntitle: {}", "x".repeat(900));
        for limit in ["1KiB", "2KiB"] {
            let variables = [SINGLE, ("WLM_CACHE_MAX_BYTES", limit)];
            let rig = rig(&[("server.yaml", &long(OLD))], &variables);
            let handle = rig.open().await;
            let _active = handle.enter();
            let mut old = channel(&handle, "old").await;
            settle(&rig).await;
            assert_eq!(rig.source.stats().items, 0, "{limit}");
            let before = rig.operations();
            sleep(Duration::from_secs(2)).await;
            assert_eq!(rig.operations(), before, "{limit}");

            rig.write("server.yaml", long(NEW));
            let end = async { while old.next().await.is_some() {} };
            assert!(timeout(LIMIT, end).await.is_ok(), "{limit}");
        }
    }

    /// O mesmo, com o token em uma pasta que só seria acompanhada com o arquivo do
    /// servidor em cache: a troca é notada em um intervalo.
    #[tokio::test]
    async fn secret_of_a_server_file_over_the_limit_is_checked_by_interval() {
        let secret = tempfile::TempDir::new().unwrap();
        let path = secret.path().join("token");
        std::fs::write(&path, "old").unwrap();
        let server = format!("token: {{file: {}}}", path.display());
        let variables = [
            SINGLE,
            ("WLM_CACHE_MAX_BYTES", "1KiB"),
            ("WLM_REFRESH_INTERVAL", "1s"),
        ];
        let rig = rig(&[("server.yaml", &server)], &variables);
        let handle = rig.open().await;
        let _active = handle.enter();
        let mut old = channel(&handle, "old").await;
        sleep(Duration::from_secs(1)).await;
        let before = rig.operations();
        sleep(Duration::from_secs(3)).await;
        // Por intervalo, a checagem e a leitura do arquivo.
        let count = rig.operations() - before;
        assert!((2..=8).contains(&count), "{count}");
        std::fs::write(&path, "new").unwrap();
        let end = async { while old.next().await.is_some() {} };
        assert!(timeout(LIMIT, end).await.is_ok());
    }

    /// 005 RF-09: o arquivo do segredo pode ser lido, mas a pasta não pode ser
    /// observada. A troca só é percebida pela checagem por intervalo.
    #[tokio::test]
    async fn folder_that_cannot_be_watched_falls_back_to_poll() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let secret = tempfile::TempDir::new().unwrap();
        let token = secret.path().join("token");
        fs::write(&token, "one").unwrap();
        let allow = |mode| {
            fs::set_permissions(secret.path(), fs::Permissions::from_mode(mode)).unwrap();
        };
        allow(0o300);
        if fs::read_dir(secret.path()).is_ok() {
            // O root observa tudo.
            return;
        }
        let server = format!("token: {{file: {}}}", token.display());
        let files = [
            ("closed/server.yaml", &*server),
            ("other/tools.yaml", "tools: []"),
            ("other/prompts/a.md", "x"),
        ];
        let rig = rig(&files, &[MULTI, ("WLM_REFRESH_INTERVAL", "1s")]);
        let other = rig.source.open(Some("other")).await.unwrap().enter();
        other.tools().await.unwrap();
        settle(&rig).await;
        let open = async || rig.source.open(Some("closed")).await.unwrap();
        let _active = open().await.enter();
        let watcher = rig.source.0.watcher.clone().unwrap();
        until("poll", async || watcher.has_failed()).await;
        // O outro servidor também passa a `poll`, com o que ler a partir daqui.
        assert_eq!(other.prompts().await.unwrap().items().len(), 1);
        rig.write("other/prompts/b.md", "x");
        until("other server", async || {
            other.prompts().await.unwrap().items().len() == 2
        })
        .await;
        // Uma checagem por segundo de cada um, e não cinco.
        let before = rig.operations();
        sleep(Duration::from_secs(2)).await;
        let checks = rig.operations() - before;
        assert!((2..=6).contains(&checks), "{checks}");
        fs::write(&token, "two").unwrap();
        until("secret", async || {
            open().await.token().unwrap().expose() == "two"
        })
        .await;
        allow(0o700);
    }

    #[tokio::test]
    async fn released_servers_are_no_longer_watched() {
        let files = [("one/prompts/a.md", "x"), ("two/prompts/a.md", "x")];
        let rig = rig(&files, &[MULTI, ("WLM_IDLE_TIMEOUT", "1s")]);
        let watcher = rig.source.0.watcher.clone().unwrap();
        let one = rig.source.open(Some("one")).await.unwrap().enter();
        let two = rig.source.open(Some("two")).await.unwrap().enter();
        one.prompts().await.unwrap();
        two.prompts().await.unwrap();
        // A raiz, comum às duas, e duas pastas de cada servidor.
        until("both are watched", async || watcher.count() == 5).await;
        drop(two);
        until("one is released", async || watcher.count() == 3).await;
        // A raiz continua acompanhada pelo que ficou.
        rig.write("one/prompts/b.md", "x");
        until("the other goes on", async || {
            one.prompts().await.unwrap().items().len() == 2
        })
        .await;
        drop(one);
        until("all are released", async || watcher.count() == 0).await;
        assert_eq!(rig.bytes(), 0);
        let before = rig.operations();
        rig.write("one/prompts/c.md", "x");
        sleep(Duration::from_millis(500)).await;
        assert_eq!(rig.operations(), before);
    }

    #[tokio::test]
    async fn failure_falls_back_to_poll() {
        let rig = rig(&sample(), &[SINGLE, ("WLM_REFRESH_INTERVAL", "100ms")]);
        rig.source.0.watcher.clone().unwrap().fail_for_tests();
        let active = rig.enter().await;
        text(&active, &uri("a.md")).await.unwrap();
        rig.write("resources/a.md", "changed");
        until("poll", async || {
            text(&active, &uri("a.md")).await.unwrap() == "changed"
        })
        .await;
    }
}

#[test]
fn source_is_created_outside_a_runtime() {
    let folder = TestFolder::new(&sample());
    let source = CacheSource::new(&config(folder.path(), &[SINGLE])).unwrap();
    assert_eq!(source.stats(), super::Stats::default());
    let missing = config(Path::new("/nonexistent"), &[SINGLE]);
    assert!(CacheSource::new(&missing).is_err());
}
