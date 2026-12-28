//! Apoio comum aos alvos de fuzzing.

pub mod mutate;

use std::{
    ffi::OsString,
    fmt, fs,
    path::{Path, PathBuf},
    pin::pin,
    task::{Context, Poll, Waker},
};

use serde::{
    Deserializer as _,
    de::{MapAccess, Visitor},
};
use serde_json::value::RawValue;
use white_label_mcp::{
    config::{Config, ConfigError},
    observability::log::{self, Level},
};

/// Configuração com as variáveis dadas; as demais ficam no padrão. Também cala o
/// log, que tomaria o tempo do fuzzing.
pub fn config(variables: &[(&str, &str)]) -> Result<Config, ConfigError> {
    log::set_max_level(Level::Error);
    Config::from_lookup(|name| {
        let found = variables.iter().find(|(variable, _)| *variable == name);
        found.map(|(_, value)| OsString::from(value))
    })
}

/// Pasta temporária deste processo, vazia. `scripts/fuzz.sh` a apaga no fim.
pub fn folder(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("wlm-fuzz-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("the temporary folder must be writable");
    path.canonicalize().expect("the folder was just created")
}

pub fn write(root: &Path, file: &str, bytes: impl AsRef<[u8]>) {
    let path = root.join(file);
    let result = fs::write(&path, &bytes).or_else(|_| {
        fs::create_dir_all(path.parent().expect("a file has a folder"))?;
        fs::write(&path, &bytes)
    });
    result.expect("the temporary folder must be writable");
}

/// Resultado de um trabalho que não espera por nada. Se esperar, é uma falha.
pub fn ready<F: Future>(work: F) -> F::Output {
    match pin!(work).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("nothing here should wait"),
    }
}

/// Campos de um objeto JSON, na ordem e com as repetições. `None` se o texto não
/// for um objeto.
pub fn pairs(text: &str) -> Option<Vec<(String, &RawValue)>> {
    struct Pairs;

    impl<'de> Visitor<'de> for Pairs {
        type Value = Vec<(String, &'de RawValue)>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut pairs = Vec::new();
            while let Some(pair) = map.next_entry()? {
                pairs.push(pair);
            }
            Ok(pairs)
        }
    }

    let mut json = serde_json::Deserializer::from_str(text);
    let pairs = json.deserialize_map(Pairs).ok()?;
    json.end().ok().map(|()| pairs)
}
