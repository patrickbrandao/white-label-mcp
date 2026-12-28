//! A documentação de uso não pode se afastar do projeto: os links relativos
//! existem, as variáveis são as mesmas no código, no compose, no `.env.example`
//! e nos guias, com os mesmos valores padrão, os eventos do log são os que o
//! código emite, e os comandos podem ser colados em bash e em zsh. O compose de
//! referência mantém os limites da spec 009, e a busca semanal usa as ferramentas
//! do CI.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use regex_lite::Regex;
use serde_json::{Map, Value, json};

const GUIDE: &str = "docs/implantacao.md";

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn read(path: impl AsRef<Path>) -> String {
    let path = root().join(path);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// O README e os guias, relativos à raiz do projeto.
fn pages() -> Vec<PathBuf> {
    let guides = fs::read_dir(root().join("docs")).unwrap();
    let guides = guides.map(|entry| Path::new("docs").join(entry.unwrap().file_name()));
    let mut pages: Vec<_> = guides
        .filter(|path| path.extension().is_some_and(|it| it == "md"))
        .collect();
    pages.push("README.md".into());
    pages
}

/// Texto sem os blocos de código.
fn prose(text: &str) -> String {
    let mut is_code = false;
    let lines = text.lines().filter(|line| {
        let is_fence = line.starts_with("```");
        is_code ^= is_fence;
        !is_code && !is_fence
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// Âncoras dos títulos, como o GitHub as gera.
fn anchors(text: &str) -> BTreeSet<String> {
    let prose = prose(text);
    let titles = prose.lines().filter(|line| line.starts_with('#'));
    titles
        .map(|line| {
            let title = line.trim_start_matches('#').trim().to_lowercase();
            title
                .chars()
                .filter(|c| c.is_alphanumeric() || " -_".contains(*c))
                .map(|c| if c == ' ' { '-' } else { c })
                .collect()
        })
        .collect()
}

fn matches(pattern: &str, text: &str) -> BTreeSet<String> {
    let regex = Regex::new(pattern).unwrap();
    let found = regex.captures_iter(text).map(|it| it[1].to_owned());
    found.collect()
}

/// Nomes de variáveis citados em um texto.
fn variables(text: &str) -> BTreeSet<String> {
    matches(r"\b(WLM_[A-Z_]*[A-Z]|TRUSTED_PROXIES)\b", text)
}

/// Variáveis lidas pelo servidor: as que `src/config` cita entre aspas.
fn server_variables() -> BTreeSet<String> {
    let source = read("src/config/mod.rs");
    let source = source.split("#[cfg(test)]").next().unwrap();
    matches(r#""(WLM_[A-Z_]+|TRUSTED_PROXIES)""#, source)
}

/// Variáveis e padrões do `.env.example`. As desligadas têm `#` sem espaço, como
/// `#WLM_TOKEN=`.
fn example() -> BTreeMap<String, String> {
    let line = Regex::new(r"(?m)^#?([A-Z_]+)=(.*)$").unwrap();
    line.captures_iter(&read(".env.example"))
        .map(|it| (it[1].to_owned(), it[2].to_owned()))
        .collect()
}

/// Linhas dos blocos `sh`, que o leitor cola no terminal. Os blocos `bash` são
/// arquivos de script.
fn commands(text: &str) -> Vec<&str> {
    let mut language = None;
    let lines = text.lines().filter(|line| {
        let Some(info) = line.trim_start().strip_prefix("```") else {
            return language == Some("sh");
        };
        language = match language {
            None => Some(info.trim()),
            Some(_) => None,
        };
        false
    });
    lines.collect()
}

/// Por que a linha não funciona colada no zsh interativo, o padrão do macOS.
fn zsh_problem(line: &str) -> Option<&'static str> {
    let is_match = |pattern| Regex::new(pattern).unwrap().is_match(line);
    if is_match(r"(^|\s)#") {
        // Sem a opção INTERACTIVE_COMMENTS, o `#` vira argumento do comando.
        Some("comentário: explique fora do bloco")
    } else if is_match(r"\$\{\w+:?[+-][^}]*\s") {
        // O zsh não divide o resultado em vários argumentos.
        Some("expansão com espaço: escreva os argumentos por extenso")
    } else {
        None
    }
}

/// Variáveis e padrões da tabela que segue um título do guia.
fn table(title: &str) -> BTreeMap<String, String> {
    let guide = read(GUIDE);
    let (_, section) = guide.split_once(&format!("\n## {title}\n")).unwrap();
    let section = section.split("\n## ").next().unwrap();
    let row = Regex::new(r"(?m)^\| `([A-Z_]+)` \| (?:`([^`]+)`|vazio) \|").unwrap();
    row.captures_iter(section)
        .map(|it| {
            let default = it.get(2).map_or("", |it| it.as_str());
            (it[1].to_owned(), default.to_owned())
        })
        .collect()
}

/// O serviço do compose de referência, como o Docker o entende. Nada é criado.
fn compose_service(variables: &[(&str, &str)]) -> Map<String, Value> {
    let mut command = Command::new("docker");
    // Variáveis e o .env de quem roda não mudam o que é conferido.
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy();
        if text.starts_with("COMPOSE_") || text.starts_with("WLM_") {
            command.env_remove(&name);
        }
    }
    let output = command
        .current_dir(root())
        .args(["compose", "--env-file", "/dev/null"])
        .args(["-f", "docker-compose.yml", "config", "--format", "json"])
        .envs(variables.iter().copied())
        .output()
        .expect("este teste precisa do Docker com o Compose");
    assert!(output.status.success(), "{output:?}");
    let config: Value = serde_json::from_slice(&output.stdout).unwrap();
    config["services"]["white-label-mcp"]
        .as_object()
        .unwrap()
        .clone()
}

/// Limites e proteções de 009, com os valores padrão. `null` é o que não pode
/// existir. De `ports` e `volumes`, só o que importa aqui; ver `limit`.
fn compose_limits() -> Map<String, Value> {
    let limits = json!({
        "mem_limit": "268435456",
        "memswap_limit": "268435456",
        "cpus": "1",
        "pids_limit": "512",
        "ulimits": {"nofile": "4096"},
        "ports": ["127.0.0.1"],
        "volumes": ["true"],
        "logging": {"driver": "json-file", "options": {"max-size": "10m", "max-file": "3"}},
        "read_only": "true",
        "cap_drop": ["ALL"],
        "security_opt": ["no-new-privileges:true"],
        "tmpfs": [
            "/tmp:size=64m,nr_inodes=16384,mode=1777",
            "/run:size=16m,nr_inodes=4096,mode=1777",
            "/dev/shm:size=16m,nr_inodes=4096,mode=1777",
        ],
        "sysctls": {
            "kernel.shmall": "4096",
            "kernel.msgmni": "16",
            "kernel.sem": "250 32000 32 128",
        },
        "stop_grace_period": "15s",
        "init": null,
        "privileged": null,
        "cap_add": null,
        "devices": null,
        "ipc": null,
        "network_mode": null,
        "pid": null,
        "user": null,
    });
    limits.as_object().unwrap().clone()
}

/// Um campo do serviço, na forma de `compose_limits`. Números e booleanos viram
/// texto: o Compose não os escreve sempre do mesmo jeito.
fn limit(service: &Map<String, Value>, name: &str) -> Value {
    fn text(value: &Value) -> Value {
        match value {
            Value::Bool(_) | Value::Number(_) => value.to_string().into(),
            Value::Array(items) => items.iter().map(text).collect(),
            Value::Object(fields) => fields
                .iter()
                .map(|(name, value)| (name.clone(), text(value)))
                .collect(),
            Value::Null | Value::String(_) => value.clone(),
        }
    }
    let value = text(service.get(name).unwrap_or(&Value::Null));
    let detail = match name {
        "ports" => "host_ip",
        "volumes" => "read_only",
        _ => return value,
    };
    let items = value.as_array().into_iter().flatten();
    items.map(|item| item[detail].clone()).collect()
}

/// Limites que sumiram ou mudaram.
fn changed_limits(service: &Map<String, Value>) -> Vec<String> {
    let limits = compose_limits().into_iter();
    limits
        .filter(|(name, expected)| limit(service, name) != *expected)
        .map(|(name, _)| name)
        .collect()
}

#[test]
fn relative_links_exist() {
    let link = Regex::new(r"\]\(([^)\s]+)\)").unwrap();
    let mut broken = Vec::new();
    let mut checked = 0;
    for page in pages() {
        let text = read(&page);
        for link in link.captures_iter(&prose(&text)) {
            let link = &link[1];
            if link.contains("://") {
                continue;
            }
            checked += 1;
            let (path, anchor) = link.split_once('#').unwrap_or((link, ""));
            let target = if path.is_empty() {
                root().join(&page)
            } else {
                root().join(&page).with_file_name("").join(path)
            };
            let is_found =
                target.exists() && (anchor.is_empty() || anchors(&read(&target)).contains(anchor));
            if !is_found {
                broken.push(format!("{}: {link}", page.display()));
            }
        }
    }
    assert!(checked > 0);
    assert!(broken.is_empty(), "links quebrados: {broken:#?}");
}

#[test]
fn guide_lists_every_variable() {
    let server = server_variables();
    assert!(server.contains("WLM_MODE") && server.contains("TRUSTED_PROXIES"));
    let documented = table("Variáveis do servidor").into_keys().collect();
    assert_eq!(server, documented, "código e {GUIDE}");

    let example: BTreeSet<_> = example().into_keys().collect();
    let container: BTreeSet<_> = example.difference(&server).cloned().collect();
    let documented = table("Variáveis do container").into_keys().collect();
    assert_eq!(container, documented, ".env.example e {GUIDE}");

    let compose = matches(r"\$\{([A-Z_]+)", &read("docker-compose.yml"));
    assert_eq!(compose, example, "docker-compose.yml e .env.example");
}

#[test]
fn defaults_are_the_same() {
    let mut documented = table("Variáveis do servidor");
    documented.extend(table("Variáveis do container"));
    for (name, value) in example() {
        assert_eq!(documented.get(&name), Some(&value), "{name} em {GUIDE}");
    }
}

#[test]
fn pages_cite_only_existing_variables() {
    let mut known = server_variables();
    known.extend(example().into_keys());
    for page in pages() {
        let unknown: Vec<_> = variables(&read(&page))
            .difference(&known)
            .cloned()
            .collect();
        assert!(unknown.is_empty(), "{}: {unknown:?}", page.display());
    }
}

/// Arquivos do produto em `src/`, sem os testes nem os comentários.
fn sources(folder: &Path, texts: &mut Vec<String>) {
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, texts);
        } else if path.extension().is_some_and(|it| it == "rs") && !path.ends_with("tests.rs") {
            let text = read(&path);
            let product = text.split("#[cfg(test)]\nmod tests {").next().unwrap();
            let lines = product.lines();
            let code = lines.filter(|line| !line.trim_start().starts_with("//"));
            texts.push(code.collect::<Vec<_>>().join("\n"));
        }
    }
}

/// 010 RF-13: quem procura um evento do log o acha no guia, e o guia não cita um
/// que não existe mais.
#[test]
fn guide_lists_every_event() {
    let mut texts = Vec::new();
    sources(&root().join("src"), &mut texts);
    let code = texts.join("\n");
    // Direto, como `log::warn("x")`, ou com o nível à parte, como em `report.rs`.
    let emitted = matches(
        r#"\b(?:(?:error|warn|info|debug)\(|(?:emit|new)\(\s*Level::\w+,)\s*"([a-z_]+)""#,
        &code,
    );
    assert!(emitted.contains("request") && emitted.contains("content_invalid"));

    let guide = read("docs/operacao.md");
    let (_, logs) = guide.split_once("\n## Logs\n").unwrap();
    let logs = logs.split("\n## ").next().unwrap();
    let rows = logs.lines().filter(|line| line.starts_with("| `"));
    let names: Vec<_> = rows.map(|row| row.split('|').nth(1).unwrap()).collect();
    let documented = matches("`([a-z_]+)`", &names.join("\n"));
    assert_eq!(emitted, documented, "código e docs/operacao.md");
}

/// Copiar o exemplo por cima de um `.env` não pode desligar o token em silêncio.
#[test]
fn example_does_not_set_an_empty_token() {
    let text = read(".env.example");
    assert!(text.contains("\n#WLM_TOKEN=\n") && !text.contains("\nWLM_TOKEN="));
}

#[test]
fn commands_work_in_zsh() {
    let mut checked = 0;
    let mut problems = Vec::new();
    for page in pages() {
        for line in commands(&read(&page)) {
            checked += 1;
            if let Some(problem) = zsh_problem(line) {
                problems.push(format!("{}: {problem}: {line}", page.display()));
            }
        }
    }
    assert!(checked > 0);
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn zsh_problems_are_found() {
    for line in [
        "docker compose up -d --wait    # cria ou atualiza",
        "# chamar <método> [nome]",
        r#"    -H "Mcp-Method: $1" ${2:+-H "Mcp-Name: $2"} \"#,
    ] {
        assert!(zsh_problem(line).is_some(), "{line}");
    }
    for line in [
        r#"  -H "Mcp-Name: ${2:-}" \"#,
        r#"  -d "{${3:+$3,}}" "$#""#,
        "curl https://exemplo.com/guia#titulo",
    ] {
        assert!(zsh_problem(line).is_none(), "{line}");
    }
}

/// 009 RF-06 e Compose: uma tool não pode esgotar a máquina nem ganhar privilégio.
#[test]
fn compose_keeps_every_limit() {
    let service = compose_service(&[]);
    assert_eq!(changed_limits(&service), [""; 0], "{service:#?}");

    // O teto com swap acompanha o de memória quando o usuário o muda.
    let larger = compose_service(&[("WLM_MEMORY", "512m")]);
    for name in ["mem_limit", "memswap_limit"] {
        assert_eq!(limit(&larger, name), "536870912", "{name}");
    }

    // A conferência percebe a falta de cada um.
    for (name, expected) in compose_limits() {
        let mut service = service.clone();
        if expected.is_null() {
            service.insert(name.clone(), true.into());
        } else {
            service.remove(&name);
        }
        assert_eq!(changed_limits(&service), [name]);
    }
}

/// Uma versão trocada só no CI deixaria a busca semanal com a antiga.
#[test]
fn weekly_search_uses_the_versions_of_the_ci() {
    let pins = |workflow: &str| {
        let text = read(Path::new(".github/workflows").join(workflow));
        matches(r"(?m)^\s*(?:- )?((?:uses|VERSION|SHA256): .+)$", &text)
    };
    let weekly = pins("weekly.yml");
    assert!(weekly.len() >= 5, "{weekly:?}");
    let different: Vec<_> = weekly.difference(&pins("ci.yml")).cloned().collect();
    assert!(different.is_empty(), "diferentes de ci.yml: {different:?}");
}
