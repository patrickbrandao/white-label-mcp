//! Leitura e apresentação da saída de uma tool (006 RF-16 e RF-19 a RF-21).

use std::{io, os::fd::OwnedFd, time::Duration};

use tokio::{net::unix::pipe::Receiver, task::yield_now, time::sleep};

/// Bytes por leitura, em memória da pilha: uma tool calada não ocupa nada.
const CHUNK: usize = 16 * 1024;
/// Um pipe costuma guardar 64 KiB.
const CHUNKS_PER_PIPE: u32 = 4;
/// Pausa ao descartar o excedente. Uma tool que escreve sem parar fica limitada a
/// dezenas de MiB por segundo, em vez de ocupar um núcleo dela e um do servidor.
const DISCARD_PAUSE: Duration = Duration::from_millis(1);

/// Saída guardada, com no máximo `limit` bytes somados.
pub struct Capture {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    limit: usize,
    /// Quais das duas passaram do limite.
    is_cut: [bool; 2],
    /// Tudo o que a tool escreveu, com o que foi descartado.
    pub total: u64,
}

impl Capture {
    pub fn new(limit: u64) -> Self {
        Self {
            stdout: Vec::new(),
            stderr: Vec::new(),
            limit: usize::try_from(limit).unwrap_or(usize::MAX),
            is_cut: [false; 2],
            total: 0,
        }
    }

    /// Lê até o fim das duas saídas, isto é, até que nenhum processo as tenha
    /// abertas. O que passa do limite é lido e descartado, para a tool não parar.
    pub async fn read(&mut self, stdout: OwnedFd, stderr: OwnedFd) -> io::Result<()> {
        let stdout = Receiver::from_owned_fd(stdout)?;
        let stderr = Receiver::from_owned_fd(stderr)?;
        let mut is_open = [true; 2];
        let mut discarded = 0;
        while is_open != [false; 2] {
            let (index, pipe) = tokio::select! {
                ready = stdout.readable(), if is_open[0] => ready.map(|()| (0, &stdout))?,
                ready = stderr.readable(), if is_open[1] => ready.map(|()| (1, &stderr))?,
            };
            match self.pull(pipe, index) {
                Ok(0) => is_open[index] = false,
                Ok(_) if self.is_cut[index] => {
                    discarded += 1;
                    if discarded % CHUNKS_PER_PIPE == 0 {
                        sleep(DISCARD_PAUSE).await;
                    }
                }
                // Há mais: as conexões têm a vez antes.
                Ok(CHUNK) => yield_now().await,
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn pull(&mut self, pipe: &Receiver, index: usize) -> io::Result<usize> {
        let mut chunk = [0; CHUNK];
        let size = pipe.try_read(&mut chunk)?;
        self.keep(&chunk[..size], index);
        Ok(size)
    }

    fn keep(&mut self, bytes: &[u8], index: usize) {
        self.total += bytes.len() as u64;
        let left = self.limit - self.stdout.len() - self.stderr.len();
        self.is_cut[index] |= bytes.len() > left;
        let bytes = &bytes[..bytes.len().min(left)];
        let kept = if index == 0 {
            &mut self.stdout
        } else {
            &mut self.stderr
        };
        let size = kept.len() + bytes.len();
        if size > kept.capacity() {
            // Dobra, mas nunca além do que ainda pode chegar.
            let wanted = (2 * kept.capacity()).clamp(size, kept.len() + left);
            kept.reserve_exact(wanted - kept.len());
        }
        kept.extend_from_slice(bytes);
    }

    /// Só a saída padrão, para uma tool que terminou bem.
    pub fn into_success(self) -> String {
        let (limit, mut is_cut) = (self.limit, self.is_cut[0]);
        let mut text = into_text(self.stdout, limit, &mut is_cut);
        push_notice(&mut text, limit, is_cut);
        text
    }

    /// As duas saídas, depois do motivo da falha.
    pub fn into_failure(self, reason: &str) -> String {
        let (mut left, mut is_cut) = (self.limit, self.is_cut != [false; 2]);
        let mut text = reason.to_owned();
        for (title, bytes) in [("stdout", self.stdout), ("stderr", self.stderr)] {
            if bytes.is_empty() {
                continue;
            }
            let part = into_text(bytes, left, &mut is_cut);
            left -= part.len();
            text.reserve_exact(title.len() + part.len() + 64);
            text.extend(["\n\n", title, ":\n", part.trim_end_matches('\n')]);
        }
        push_notice(&mut text, self.limit, is_cut);
        text
    }
}

/// O mesmo aviso das tools automáticas de skills.
fn push_notice(text: &mut String, limit: usize, is_cut: bool) {
    if is_cut {
        text.push_str(&format!("\n[output truncated at {limit} bytes]"));
    }
}

/// Troca o que não é UTF-8 por `U+FFFD`, em até `limit` bytes: a troca pode
/// triplicar o tamanho.
fn into_text(mut bytes: Vec<u8>, limit: usize, is_cut: &mut bool) -> String {
    if *is_cut {
        drop_partial_character(&mut bytes);
    }
    let bytes = match String::from_utf8(bytes) {
        Ok(text) if text.len() <= limit => return text,
        Ok(text) => text.into_bytes(),
        Err(error) => error.into_bytes(),
    };
    let mut text = String::new();
    for chunk in bytes.utf8_chunks() {
        let invalid = if chunk.invalid().is_empty() {
            ""
        } else {
            "\u{FFFD}"
        };
        for part in [chunk.valid(), invalid] {
            let end = part.floor_char_boundary(limit - text.len());
            text.push_str(&part[..end]);
            if end < part.len() {
                *is_cut = true;
                return text;
            }
        }
    }
    text
}

/// Retira do fim um caractere que o corte dividiu.
fn drop_partial_character(bytes: &mut Vec<u8>) {
    let tail = bytes.len().saturating_sub(3);
    let start = bytes[tail..].iter().rposition(|byte| *byte >= 0xC0);
    if let Some(start) = start.map(|it| tail + it)
        && let Err(error) = str::from_utf8(&bytes[start..])
        && error.error_len().is_none()
    {
        bytes.truncate(start);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(limit: u64, stdout: &[u8], stderr: &[u8]) -> Capture {
        let mut capture = Capture::new(limit);
        capture.keep(stdout, 0);
        capture.keep(stderr, 1);
        capture
    }

    #[test]
    fn success_shows_only_the_standard_output() {
        assert_eq!(capture(10, b"abc\n", b"warn").into_success(), "abc\n");
        assert_eq!(capture(10, b"", b"warn").into_success(), "");
        // Só o que se perdeu da saída mostrada é avisado.
        assert_eq!(capture(3, b"abc", b"warn").into_success(), "abc");
        assert_eq!(capture(10, b"a\xffb", b"").into_success(), "a\u{FFFD}b");
    }

    #[test]
    fn failure_shows_the_reason_and_what_there_is() {
        let text = capture(100, b"out\n", b"err\n").into_failure("Exit code: 3");
        assert_eq!(text, "Exit code: 3\n\nstdout:\nout\n\nstderr:\nerr");
        assert_eq!(capture(100, b"", b"").into_failure("Why"), "Why");
    }

    #[test]
    fn the_limit_is_for_both_outputs() {
        let notice = "\n[output truncated at 6 bytes]";
        assert_eq!(capture(6, b"abcdef", b"").into_success(), "abcdef");
        let text = capture(6, b"abcdefg", b"").into_success();
        assert_eq!(text, format!("abcdef{notice}"));
        let text = capture(6, b"abcd", b"efgh").into_failure("Why");
        assert_eq!(text, format!("Why\n\nstdout:\nabcd\n\nstderr:\nef{notice}"));
    }

    #[test]
    fn a_cut_never_divides_a_character() {
        let notice = |limit: u64| format!("\n[output truncated at {limit} bytes]");
        for (limit, expected) in [
            (1, ""),
            (2, "é"),
            (3, "é"),
            (5, "é"),
            (6, "é🦀"),
            (7, "é🦀"),
        ] {
            let text = capture(limit, "é🦀é".as_bytes(), b"").into_success();
            assert_eq!(text, format!("{expected}{}", notice(limit)));
        }
        // Os bytes inválidos crescem, e o texto continua no limite.
        let text = capture(8, &[0xFF; 8], b"").into_success();
        assert_eq!(text, format!("\u{FFFD}\u{FFFD}{}", notice(8)));
        // O caractere incompleto que a própria tool escreveu continua visível.
        assert_eq!(capture(8, b"a\xF0\x9F", b"").into_success(), "a\u{FFFD}");
    }

    #[test]
    fn memory_follows_the_output() {
        let mut capture = Capture::new(100_000);
        assert_eq!(capture.stdout.capacity(), 0);
        capture.keep(&[b'a'; 100], 0);
        assert!(capture.stdout.capacity() < 200);
        for _ in 0..100 {
            capture.keep(&[b'a'; 5000], 0);
        }
        assert_eq!(capture.stdout.len(), 100_000);
        assert!(capture.stdout.capacity() <= 100_000);
        assert_eq!(capture.total, 500_100);
    }
}
