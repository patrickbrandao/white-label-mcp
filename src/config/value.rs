//! Leitura de valores em texto: durações, tamanhos, contagens e opções.
//!
//! As funções devolvem o motivo da recusa, que cita o valor. Servem também aos
//! limites de `server.json` e das tools; tokens usam [`super::Token`].

use std::time::Duration;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

const DURATION_MIN: Duration = Duration::from_millis(100);
const DURATION_MAX: Duration = Duration::from_secs(168 * 3600);

/// Maior valor aceito para a saída de uma tool, que fica na RAM.
pub const TOOL_OUTPUT_MAX: u64 = 64 * MIB;
/// Maior valor aceito para o cache.
pub const CACHE_MAX: u64 = 16 * 1024 * MIB;

/// Duração de 100ms a 168h, como `500ms`, `30s`, `2m` ou `1h`.
pub fn duration(text: &str) -> Result<Duration, String> {
    let units = [("ms", 1), ("s", 1000), ("m", 60_000), ("h", 3_600_000)];
    quantity(text, &units)
        .map(Duration::from_millis)
        .filter(|value| (DURATION_MIN..=DURATION_MAX).contains(value))
        .ok_or_else(|| {
            format!("{text:?} is not a duration from 100ms to 168h, such as 500ms, 30s, 2m or 1h")
        })
}

/// Tamanho em bytes, de 1KiB a `max`, como `512KiB` ou `16MiB`.
pub fn size(text: &str, max: u64) -> Result<u64, String> {
    quantity(text, &[("KiB", KIB), ("MiB", MIB)])
        .filter(|value| (KIB..=max).contains(value))
        .ok_or_else(|| {
            format!(
                "{text:?} is not a size from 1KiB to {}MiB, such as 512KiB or 16MiB",
                max / MIB
            )
        })
}

/// Número inteiro de 1 a `max`.
pub fn count(text: &str, max: usize) -> Result<usize, String> {
    // `parse` aceitaria um sinal de mais.
    text.parse()
        .ok()
        .filter(|value| text.starts_with(|c: char| c.is_ascii_digit()) && (1..=max).contains(value))
        .ok_or_else(|| format!("{text:?} is not a whole number from 1 to {max}"))
}

/// Uma das opções, pelo nome exato.
pub fn choice<T: Copy>(text: &str, options: &[(&str, T)]) -> Result<T, String> {
    options
        .iter()
        .find(|(name, _)| *name == text)
        .map(|(_, value)| *value)
        .ok_or_else(|| {
            let names: Vec<_> = options.iter().map(|(name, _)| *name).collect();
            format!("{text:?} is not one of: {}", names.join(", "))
        })
}

/// Número inteiro seguido da unidade, sem espaço. `None` também no estouro.
fn quantity(text: &str, units: &[(&str, u64)]) -> Option<u64> {
    let (number, unit) = text.split_at(text.find(|c: char| !c.is_ascii_digit())?);
    let (_, factor) = units.iter().find(|(name, _)| *name == unit)?;
    number.parse::<u64>().ok()?.checked_mul(*factor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_accepts_the_four_units() {
        for (text, millis) in [
            ("100ms", 100),
            ("30s", 30_000),
            ("2m", 120_000),
            ("168h", 604_800_000),
        ] {
            assert_eq!(duration(text), Ok(Duration::from_millis(millis)));
        }
    }

    #[test]
    fn duration_refuses_other_formats_and_values_out_of_range() {
        for text in [
            "30",
            "s",
            "30 s",
            " 30s",
            "30S",
            "1.5s",
            "1m30s",
            "1d",
            "-1s",
            "+1s",
            "0s",
            "99ms",
            "169h",
            "18446744073709551615h",
            "99999999999999999999s",
        ] {
            assert!(duration(text).unwrap_err().contains(text));
        }
    }

    #[test]
    fn size_accepts_kib_and_mib_up_to_the_maximum() {
        assert_eq!(size("1KiB", MIB), Ok(1024));
        assert_eq!(size("1MiB", MIB), Ok(1_048_576));
        for text in [
            "1024",
            "1KB",
            "1kib",
            "1GiB",
            "1.5MiB",
            "-1KiB",
            "0KiB",
            "1025KiB",
            "18446744073709551615MiB",
        ] {
            assert!(size(text, MIB).unwrap_err().contains(text));
        }
    }

    #[test]
    fn count_accepts_from_one_to_the_maximum() {
        assert_eq!(count("1", 10), Ok(1));
        assert_eq!(count("10", 10), Ok(10));
        for text in ["0", "11", "-1", "+1", "1.0", "x", "99999999999999999999"] {
            assert!(count(text, 10).unwrap_err().contains(text));
        }
    }

    #[test]
    fn choice_lists_the_options_when_it_fails() {
        let options = [("on", 1), ("off", 0)];
        assert_eq!(choice("off", &options), Ok(0));
        let error = choice("On", &options).unwrap_err();
        assert!(error.contains("\"On\"") && error.contains("on, off"));
    }
}
