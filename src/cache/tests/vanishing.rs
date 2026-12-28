//! Arquivos e pastas que somem entre a varredura e a leitura, com o cache vazio:
//! não há versão anterior, e a ausência não pode virar erro interno.

use std::{path::PathBuf, time::Instant};

use super::*;
use crate::content::{
    disk::testing::{Step, before},
    site::testing::write,
};

const REVIEW: &str = "---\nname: review\ndescription: Reviews\n---\nbody";
const OTHER: &str = "---\nname: other\ndescription: Other\n---\nbody";
const OTHER_URI: &str = "skill://other/SKILL.md";

fn rig(more: &[(&str, &str)]) -> Rig {
    let mut files = vec![
        ("INSTRUCTIONS.md", "Use com calma."),
        ("prompts/a.md", "A"),
        ("prompts/b.md", "B"),
        ("tools/a.yaml", "command: [echo, a]"),
        ("tools/b.yaml", "command: [echo, b]"),
        ("tools.yaml", "tools: [{name: c, command: [echo, c]}]"),
        ("resources/a.md", "A"),
        ("resources/sub/b.md", "B"),
        ("resources/z.md", "Z"),
        ("resources.yaml", "resources: {a.md: {title: First}}"),
        ("skills/other/SKILL.md", OTHER),
        ("skills/review/SKILL.md", REVIEW),
        ("skills/review/refs/a.md", "a"),
        ("skills/review/x.md", "x"),
    ];
    files.extend(more);
    Rig::new(&files)
}

impl Rig {
    fn path(&self, path: &str) -> PathBuf {
        self.folder.path().join(path)
    }

    /// Apaga `path` depois de achado, logo antes de ser aberto.
    fn vanish(&self, path: &str) {
        let path = self.path(path);
        let file = path.clone();
        before(Step::Open, &path, move || {
            std::fs::remove_file(file).unwrap();
        });
    }

    /// Apaga a pasta `path` depois de aberta, logo antes de ser lida.
    fn vanish_folder(&self, path: &str) {
        let path = self.path(path);
        let folder = path.clone();
        before(Step::List, &path, move || {
            std::fs::remove_dir_all(folder).unwrap();
        });
    }

    /// [`Self::vanish`], e o arquivo volta com `text` antes da varredura seguinte.
    fn swap(&self, path: &str, text: &'static str) {
        self.vanish(path);
        let path = self.path(path);
        before(Step::Rescan, self.folder.path(), move || {
            std::fs::write(path, text).unwrap();
        });
    }

    /// [`Self::vanish_folder`], e a pasta volta com `file` antes da varredura
    /// seguinte.
    fn swap_folder(&self, path: &str, file: &'static str, text: &'static str) {
        self.vanish_folder(path);
        let folder = self.folder.path().to_owned();
        before(Step::Rescan, self.folder.path(), move || {
            write(&folder, file, text);
        });
    }

    fn assert_no_failure(&self) {
        let log = self.folder.log();
        let failed = |it: &String| it.starts_with("content_read_failed");
        assert!(!log.iter().any(failed), "{log:?}");
    }
}

async fn uris(active: &Active) -> Vec<String> {
    let list = active.resources().await.unwrap();
    keys(&list).into_iter().map(str::to_owned).collect()
}

// --- Prompts e instruções ----------------------------------------------------

#[tokio::test(start_paused = true)]
async fn removed_prompt_leaves_only_itself_out() {
    let rig = rig(&[]);
    let active = rig.enter().await;
    rig.vanish("prompts/b.md");
    assert_eq!(keys(&*active.prompts().await.unwrap()), ["a"]);
    rig.vanish("prompts/a.md");
    let error = active.prompt("a").await.unwrap_err();
    assert_eq!(error, ItemError::NotFound);
    rig.assert_no_failure();
}

#[tokio::test(start_paused = true)]
async fn prompt_being_replaced_is_read() {
    let rig = rig(&[]);
    let active = rig.enter().await;
    rig.swap("prompts/b.md", "---\ndescription: new\n---\nB2");
    let prompts = active.prompts().await.unwrap();
    assert_eq!(keys(&prompts), ["a", "b"]);
    assert_eq!(prompts.items()[1].description.as_deref(), Some("new"));
    rig.swap("prompts/b.md", "B3");
    let prompt = active.prompt("b").await.unwrap();
    assert_eq!(prompt.body().as_str(), "B3");
    rig.assert_no_failure();
}

/// Uma pasta em que algo some a cada varredura não a repete sem fim, nem falha.
#[tokio::test(start_paused = true)]
async fn list_is_delivered_even_if_every_scan_loses_a_file() {
    let rig = rig(&[
        ("prompts/c.md", "C"),
        ("prompts/d.md", "D"),
        ("prompts/e.md", "E"),
    ]);
    let active = rig.enter().await;
    // Cada varredura já leu os anteriores quando perde o último.
    let paths = ["e", "d", "c"].map(|it| rig.path(&format!("prompts/{it}.md")));
    let [last, middle, first] = paths;
    before(Step::Open, &last.clone(), move || {
        std::fs::remove_file(last).unwrap();
        before(Step::Open, &middle.clone(), move || {
            std::fs::remove_file(middle).unwrap();
            before(Step::Open, &first.clone(), move || {
                std::fs::remove_file(first).unwrap();
            });
        });
    });
    assert_eq!(keys(&*active.prompts().await.unwrap()), ["a", "b"]);
    assert!(!rig.path("prompts/c.md").exists());
    rig.assert_no_failure();
}

/// O que sumiu na última varredura e voltou é lido na checagem seguinte.
#[tokio::test(start_paused = true)]
async fn prompt_that_comes_back_later_returns_to_the_list() {
    let rig = rig(&[]);
    let active = rig.enter().await;
    rig.vanish("prompts/b.md");
    assert_eq!(keys(&*active.prompts().await.unwrap()), ["a"]);
    rig.write("prompts/b.md", "B");
    pass(INTERVAL).await;
    assert_eq!(keys(&*active.prompts().await.unwrap()), ["a", "b"]);
}

#[tokio::test(start_paused = true)]
async fn removed_or_replaced_instructions_are_not_a_failure() {
    let rig = rig(&[]);
    let active = rig.enter().await;
    rig.vanish("INSTRUCTIONS.md");
    assert_eq!(active.instructions().await.unwrap(), None);
    let rig = self::rig(&[]);
    let active = rig.enter().await;
    rig.swap("INSTRUCTIONS.md", "new");
    assert_eq!(active.instructions().await.unwrap().as_deref(), Some("new"));
    rig.assert_no_failure();
}

// --- Tools -------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn removed_tool_files_leave_only_themselves_out() {
    for (file, expected) in [
        ("tools/a.yaml", ["b", "c", "list_skills", "read_skill"]),
        ("tools.yaml", ["a", "b", "list_skills", "read_skill"]),
    ] {
        let rig = rig(&[]);
        let active = rig.enter().await;
        rig.vanish(file);
        assert_eq!(keys(&*active.tools().await.unwrap()), expected);
        rig.assert_no_failure();
    }
    let rig = rig(&[]);
    let active = rig.enter().await;
    rig.vanish("tools/a.yaml");
    assert_eq!(active.tool("a").await.unwrap_err(), ItemError::NotFound);
}

#[tokio::test(start_paused = true)]
async fn tool_files_being_replaced_are_read() {
    let rig = rig(&[]);
    let active = rig.enter().await;
    rig.swap("tools/a.yaml", "description: new\ncommand: [echo, a]");
    let tools = active.tools().await.unwrap();
    assert_eq!(tools.items().len(), 5);
    assert!(format!("{:?}", tools.get("a")).contains("new"));

    let rig = self::rig(&[]);
    let active = rig.enter().await;
    rig.swap("tools.yaml", "tools: [{name: d, command: [echo, d]}]");
    assert!(active.tool("d").await.is_ok());
    rig.assert_no_failure();
}

/// Sem o JSON, vale o YAML que ele escondia.
#[tokio::test(start_paused = true)]
async fn yaml_takes_the_place_of_a_removed_json() {
    let rig = rig(&[(
        "tools/a.json",
        r#"{"command": ["echo"], "description": "j"}"#,
    )]);
    let active = rig.enter().await;
    rig.vanish("tools/a.json");
    let tool = active.tool("a").await.unwrap();
    assert!(!format!("{tool:?}").contains("\"j\""));
}

/// O JSON some por um instante, depois de listado: o YAML que ele esconde não é
/// publicado no lugar.
#[tokio::test(start_paused = true)]
async fn json_being_replaced_does_not_reveal_the_yaml_it_hides() {
    let rig = rig(&[("tools/a.json", r#"{"command": ["echo"]}"#)]);
    let active = rig.enter().await;
    let (folder, path) = (rig.path("tools"), rig.path("tools/a.json"));
    let file = path.clone();
    // A pasta é aberta para ser listada e, depois, para achar cada item.
    before(Step::Open, &folder, || {});
    before(Step::Open, &folder, move || {
        std::fs::remove_file(file).unwrap();
    });
    before(Step::Rescan, rig.folder.path(), move || {
        std::fs::write(path, r#"{"command": ["echo"], "description": "new"}"#).unwrap();
    });
    let tool = active.tool("a").await.unwrap();
    assert!(format!("{tool:?}").contains("new"));
    rig.assert_no_failure();
}

// --- Resources ---------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn removed_resource_does_not_exist() {
    let rig = rig(&[]);
    let active = rig.enter().await;
    rig.vanish("resources/a.md");
    let error = text(&active, &uri("a.md")).await.unwrap_err();
    assert_eq!(error, ItemError::NotFound);
    rig.swap("resources/z.md", "Z2");
    assert_eq!(text(&active, &uri("z.md")).await.unwrap(), "Z2");
    rig.assert_no_failure();
}

#[tokio::test(start_paused = true)]
async fn removed_descriptions_do_not_affect_the_resources() {
    let rig = rig(&[]);
    let active = rig.enter().await;
    rig.vanish("resources.yaml");
    let list = active.resources().await.unwrap();
    let a = list.get("wlm://resources/a.md").unwrap();
    assert_eq!(a.title, None);

    let rig = self::rig(&[]);
    let active = rig.enter().await;
    rig.vanish("resources.yaml");
    assert_eq!(text(&active, &uri("a.md")).await.unwrap(), "A");

    let rig = self::rig(&[]);
    let active = rig.enter().await;
    rig.swap("resources.yaml", "resources: {a.md: {title: New}}");
    let list = active.resources().await.unwrap();
    let a = list.get("wlm://resources/a.md").unwrap();
    assert_eq!(a.title.as_deref(), Some("New"));
    rig.assert_no_failure();
}

/// A falta de uma subpasta não pode cortar a lista no meio: o que vem depois dela
/// continua publicado.
#[tokio::test(start_paused = true)]
async fn removed_subfolder_leaves_only_itself_out() {
    let rig = rig(&[]);
    let active = rig.enter().await;
    rig.vanish_folder("resources/sub");
    let expected = [
        OTHER_URI,
        "skill://review/SKILL.md",
        "wlm://resources/a.md",
        "wlm://resources/z.md",
    ];
    assert_eq!(uris(&active).await, expected);
    rig.assert_no_failure();
}

#[tokio::test(start_paused = true)]
async fn large_file_removed_while_it_is_scanned_does_not_exist() {
    let variables = [SINGLE, ("WLM_CACHE_MAX_FILE", "1KiB")];
    for returns in [false, true] {
        let rig = Rig::with(&[], &variables);
        rig.write("resources/large", vec![b'x'; 4096]);
        let active = rig.enter().await;
        // Primeiro o tamanho é visto; o conteúdo é percorrido em outra etapa.
        let path = rig.path("resources/large");
        let file = path.clone();
        before(Step::Open, &path, || {});
        before(Step::Open, &path, move || {
            std::fs::remove_file(file).unwrap();
        });
        if returns {
            let path = path.clone();
            before(Step::Rescan, rig.folder.path(), move || {
                std::fs::write(path, vec![b'y'; 5000]).unwrap();
            });
        }
        let read = active.read(&uri("large")).await;
        match returns {
            true => assert_eq!(read.unwrap().size, 5000),
            false => assert_eq!(read.err(), Some(ItemError::NotFound)),
        }
        rig.assert_no_failure();
    }
}

// --- Skills ------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn removed_skill_leaves_only_itself_out() {
    let rig = rig(&[]);
    let active = rig.enter().await;
    rig.vanish("skills/review/SKILL.md");
    assert_eq!(keys(&*active.skills().await.unwrap()), ["other"]);
    assert!(uris(&active).await.contains(&OTHER_URI.to_owned()));
    let error = active.skill("review").await.unwrap_err();
    assert_eq!(error, SkillError::NotFound);
    rig.assert_no_failure();
}

#[tokio::test(start_paused = true)]
async fn skill_being_replaced_is_read() {
    let rig = rig(&[]);
    let active = rig.enter().await;
    let new = "---\nname: review\ndescription: New\n---\nbody";
    rig.swap("skills/review/SKILL.md", new);
    let skills = active.skills().await.unwrap();
    assert_eq!(keys(&skills), ["other", "review"]);
    assert_eq!(&*skills.items()[1].description, "New");
    rig.assert_no_failure();
}

/// O `SKILL.md` some depois de o cabeçalho estar em cache.
#[tokio::test(start_paused = true)]
async fn skill_removed_after_it_is_listed_does_not_exist() {
    let rig = rig(&[]);
    let active = rig.enter().await;
    assert_eq!(active.skills().await.unwrap().items().len(), 2);
    rig.vanish("skills/review/SKILL.md");
    let error = active.skill("review").await.unwrap_err();
    assert_eq!(error, SkillError::NotFound);

    let rig = self::rig(&[]);
    let active = rig.enter().await;
    active.skills().await.unwrap();
    rig.vanish("skills/review/SKILL.md");
    let error = text(&active, &skill_uri(SKILL_FILE)).await.unwrap_err();
    assert_eq!(error, ItemError::NotFound);
    rig.vanish("skills/review/x.md");
    let error = text(&active, &skill_uri("x.md")).await.unwrap_err();
    assert_eq!(error, ItemError::NotFound);
    rig.assert_no_failure();
}

#[tokio::test(start_paused = true)]
async fn skill_files_that_vanish_do_not_take_the_skill_with_them() {
    let paths = async |active: &Active| -> Vec<String> {
        let skill = active.skill("review").await.unwrap();
        skill.files.iter().map(|it| it.path.to_string()).collect()
    };
    let rig = rig(&[]);
    let active = rig.enter().await;
    active.skills().await.unwrap();
    rig.vanish("skills/review/x.md");
    assert_eq!(paths(&active).await, [SKILL_FILE, "refs/a.md"]);

    let rig = self::rig(&[]);
    let active = rig.enter().await;
    active.skills().await.unwrap();
    rig.swap("skills/review/x.md", "new");
    assert_eq!(paths(&active).await, [SKILL_FILE, "refs/a.md", "x.md"]);

    // Na varredura dos cabeçalhos e na dos digests.
    let rig = self::rig(&[]);
    let active = rig.enter().await;
    rig.vanish_folder("skills/review/refs");
    assert_eq!(active.skills().await.unwrap().items().len(), 2);
    assert_eq!(paths(&active).await, [SKILL_FILE, "x.md"]);
    let rig = self::rig(&[]);
    let active = rig.enter().await;
    active.skills().await.unwrap();
    rig.vanish_folder("skills/review/refs");
    assert_eq!(paths(&active).await, [SKILL_FILE, "x.md"]);
    rig.assert_no_failure();
}

/// O `SKILL.md` some entre ser achado e a pasta da skill ser listada, ou volta
/// nesse meio tempo.
#[tokio::test(start_paused = true)]
async fn main_file_seen_in_only_one_step_is_looked_for_again() {
    for returns in [false, true] {
        let rig = rig(&[]);
        let active = rig.enter().await;
        let path = rig.path("skills/review/SKILL.md");
        let (file, again) = (path.clone(), path.clone());
        let folder = rig.path("skills/review");
        if returns {
            std::fs::remove_file(&path).unwrap();
            before(Step::List, &folder, move || {
                std::fs::write(file, REVIEW).unwrap();
            });
        } else {
            before(Step::List, &folder, move || {
                std::fs::remove_file(file).unwrap();
            });
            before(Step::Rescan, rig.folder.path(), move || {
                std::fs::write(again, REVIEW).unwrap();
            });
        }
        let skills = active.skills().await.unwrap();
        assert_eq!(keys(&skills), ["other", "review"], "{returns}");
        assert!(rig.folder.log().iter().all(|it| !it.contains("SKILL.md")));
    }
}

/// O mesmo quando os digests são calculados, com o cabeçalho já em cache.
#[tokio::test(start_paused = true)]
async fn skill_being_replaced_after_it_is_listed_has_digests() {
    let rig = rig(&[]);
    let active = rig.enter().await;
    active.skills().await.unwrap();
    let path = rig.path("skills/review/SKILL.md");
    let (away, back) = (rig.path("away"), path.clone());
    std::fs::rename(&path, &away).unwrap();
    before(Step::Rescan, rig.folder.path(), move || {
        std::fs::rename(away, back).unwrap();
    });
    let skill = active.skill("review").await.unwrap();
    assert_eq!(skill.files.len(), 3);
}

/// Uma pasta de itens que some depois de aberta pode estar em troca, e não vale
/// como vazia.
#[tokio::test(start_paused = true)]
async fn item_folders_being_replaced_are_read() {
    let rig = rig(&[]);
    let active = rig.enter().await;
    rig.swap_folder("prompts", "prompts/new.md", "N");
    let prompts = keys(&*active.prompts().await.unwrap()) == ["new"];
    rig.swap_folder("skills", "skills/review/SKILL.md", REVIEW);
    let skills = keys(&*active.skills().await.unwrap()) == ["review"];
    rig.swap_folder("resources", "resources/new.md", "N");
    let new = "wlm://resources/new.md".to_owned();
    let resources = uris(&active).await.contains(&new);
    rig.swap_folder("tools", "tools/new.yaml", "command: [echo]");
    let tools = active.tool("new").await.is_ok();
    assert_eq!([prompts, skills, resources, tools], [true; 4]);
    rig.assert_no_failure();
}

// --- Servidores --------------------------------------------------------------

/// A pasta do servidor MCP some depois de o acesso ser conferido.
#[tokio::test(start_paused = true)]
async fn removed_server_has_nothing_to_publish() {
    let files = [
        ("one/prompts/a.md", "x"),
        ("one/resources/a.md", "x"),
        ("one/tools/a.yaml", "command: [echo]"),
        ("two/prompts/b.md", "x"),
    ];
    let open = async || {
        let rig = Rig::with(&files, &[MULTI]);
        let active = rig.source.open(Some("one")).await.unwrap().enter();
        rig.remove("one");
        (rig, active)
    };
    let (_rig, active) = open().await;
    assert!(active.prompts().await.unwrap().items().is_empty());
    let (_rig, active) = open().await;
    assert!(active.resources().await.unwrap().items().is_empty());
    let (_rig, active) = open().await;
    assert!(active.skills().await.unwrap().items().is_empty());
    let (_rig, active) = open().await;
    assert!(active.tools().await.unwrap().items().is_empty());
    let (_rig, active) = open().await;
    assert_eq!(active.instructions().await.unwrap(), None);
    let (rig, active) = open().await;
    let error = text(&active, &uri("a.md")).await.unwrap_err();
    assert_eq!(error, ItemError::NotFound);
    let error = active.prompt("a").await.unwrap_err();
    assert_eq!(error, ItemError::NotFound);
    assert_eq!(active.tool("a").await.unwrap_err(), ItemError::NotFound);
    let error = active.skill("a").await.unwrap_err();
    assert_eq!(error, SkillError::NotFound);
    let error = rig.source.open(Some("one")).await.err();
    assert_eq!(error, Some(OpenError::NotFound));
    assert!(rig.source.open(Some("two")).await.is_ok());
    rig.assert_no_failure();
}

/// 005 RF-17: a falta do arquivo do servidor nunca é tratada como a dos outros.
#[tokio::test(start_paused = true)]
async fn vanishing_server_file_never_opens_the_server() {
    for file in ["token: {value: s3cret}", "name: open"] {
        let rig = Rig::new(&[("server.yaml", file), ("prompts/a.md", "x")]);
        let error = async || rig.source.open(None).await.err();
        rig.vanish("server.yaml");
        assert_eq!(error().await, Some(OpenError::Unavailable));
        pass(Duration::from_millis(600)).await;
        assert_eq!(error().await, Some(OpenError::Unavailable));
        for _ in 0..4 {
            pass(Duration::from_secs(1)).await;
            assert_eq!(error().await, Some(OpenError::Unavailable));
        }
        pass(Duration::from_secs(2)).await;
        assert_eq!(error().await, None);
    }
}

// --- Repetição ---------------------------------------------------------------

/// Arquivos apagados e recriados sem parar, com o cache vazio a cada volta.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_request_fails_while_files_come_and_go() {
    const TIME: Duration = Duration::from_secs(5);
    let rig = rig(&[]);
    let stop = Arc::new(AtomicBool::new(false));
    let changer = {
        let (root, is_over) = (rig.folder.path().to_owned(), Arc::clone(&stop));
        let files = [
            "INSTRUCTIONS.md",
            "prompts/b.md",
            "tools/a.yaml",
            "tools.yaml",
            "resources/sub/b.md",
            "resources.yaml",
            "skills/review/SKILL.md",
            "skills/review/x.md",
        ];
        let files = files.map(|it| {
            let path = root.join(it);
            let text = std::fs::read(&path).unwrap();
            (path, text)
        });
        std::thread::spawn(move || {
            let mut changes = 0;
            while !is_over.load(Ordering::Relaxed) {
                for (path, text) in &files {
                    std::fs::remove_file(path).unwrap();
                    std::thread::sleep(Duration::from_micros(100));
                    std::fs::write(path, text).unwrap();
                    changes += 1;
                }
            }
            changes
        })
    };
    let started = Instant::now();
    let mut rounds = 0;
    while started.elapsed() < TIME {
        let active = rig.enter().await;
        let prompts = active.prompts().await.unwrap();
        assert!(prompts.get("a").is_some());
        assert!(active.tools().await.unwrap().get("b").is_some());
        let resources = uris(&active).await;
        for uri in [OTHER_URI, "wlm://resources/a.md", "wlm://resources/z.md"] {
            assert!(resources.iter().any(|it| it == uri), "{resources:?}");
        }
        active.instructions().await.unwrap();
        for result in [
            active.prompt("b").await.map(drop),
            active.tool("a").await.map(drop),
            active.read(&uri("sub/b.md")).await.map(drop),
            active.read(&skill_uri(SKILL_FILE)).await.map(drop),
            active.read(&skill_uri("x.md")).await.map(drop),
        ] {
            assert_ne!(result.err(), Some(ItemError::Failed));
        }
        assert!(active.skills().await.unwrap().get("other").is_some());
        assert!(active.skill("other").await.is_ok());
        let skill = active.skill("review").await.err();
        assert_ne!(skill, Some(SkillError::Failed));
        drop(active);
        let garbage = rig.source.0.shelf().clear("");
        drop(garbage);
        rounds += 1;
    }
    stop.store(true, Ordering::Relaxed);
    let changes = changer.join().unwrap();
    rig.assert_no_failure();
    assert!(rounds > 20 && changes > 100, "{rounds} {changes}");
}
