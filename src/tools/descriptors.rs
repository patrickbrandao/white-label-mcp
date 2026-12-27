//! Descritores que o servidor recebeu, abertos, de quem o iniciou.
//!
//! Os que o servidor abre já nascem com `CLOEXEC`. Os recebidos não têm, e
//! passariam a cada tool.

use std::{
    fs, io,
    os::fd::{BorrowedFd, RawFd},
};

use rustix::io::{Errno, FdFlags, fcntl_getfd, fcntl_setfd};

/// Descritores abertos deste processo.
const OPEN: &str = if cfg!(target_os = "linux") {
    "/proc/self/fd"
} else {
    "/dev/fd"
};

/// Marca com `CLOEXEC` tudo o que está aberto, menos a entrada e as duas saídas
/// padrão. Basta uma vez, antes da primeira tool.
pub fn seal() -> io::Result<()> {
    for entry in fs::read_dir(OPEN)? {
        let name = entry?.file_name();
        let number = name.to_str().and_then(|it| it.parse::<RawFd>().ok());
        let Some(number) = number.filter(|it| *it > 2) else {
            continue;
        };
        match close_on_exec(number) {
            // Outra thread o fechou depois da listagem.
            Ok(()) | Err(Errno::BADF) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

#[expect(
    unsafe_code,
    reason = "não há outra forma de alcançar um descritor que ninguém neste processo abriu"
)]
fn close_on_exec(number: RawFd) -> rustix::io::Result<()> {
    // SAFETY: `number` não é -1. O empréstimo não sai desta função, que só lê e
    // marca o descritor, sem fechá-lo nem usar o conteúdo. Se outra thread o
    // fechar, a resposta é `BADF`; se o número já for de outro arquivo, ele
    // ganha a marca que todos os do servidor têm.
    let descriptor = unsafe { BorrowedFd::borrow_raw(number) };
    let flags = fcntl_getfd(descriptor)?;
    if flags.contains(FdFlags::CLOEXEC) {
        return Ok(());
    }
    fcntl_setfd(descriptor, flags | FdFlags::CLOEXEC)
}
