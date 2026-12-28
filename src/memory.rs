//! Alocador do processo: devolve ao sistema a RAM dos blocos grandes assim que
//! são liberados. Só no Linux; nos demais sistemas, vale o da biblioteca padrão.
//!
//! O alocador da musl divide regiões entre blocos de tamanho parecido e só as
//! devolve quando todos são liberados. Cada conexão tem dois buffers de 8 KB, e
//! os de um canal de avisos duram horas: bastava uma rajada de requisições para
//! que eles prendessem a RAM de todos os outros. Com 200 clientes, eram cerca de
//! 5 MB sem uso, e o servidor não cabia em 32 MB junto com a verificação de saúde
//! do Docker (`specs/000-visao-geral.md`, RNF-01).
//!
//! Aqui, um bloco de duas páginas ou mais tem as próprias páginas. Além de saírem
//! na hora, só contam na RAM as que chegam a ser usadas, e quase todo buffer de
//! conexão usa uma. O preço é uma chamada ao sistema por bloco; os pequenos, que
//! são a grande maioria, seguem na musl.
#![cfg(target_os = "linux")]
#![expect(
    unsafe_code,
    reason = "um alocador só se escreve com `unsafe`; o estado todo é do sistema"
)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    ffi::c_ulong,
    ptr::{copy_nonoverlapping, null_mut},
};

use rustix::mm::{MapFlags, MremapFlags, ProtFlags, mmap_anonymous, mremap, munmap};

#[global_allocator]
static ALLOCATOR: Pages = Pages;

/// Duas páginas de 4 KB. Em sistemas com páginas maiores, o mínimo sobe com elas.
const MIN: usize = 8 * 1024;

struct Pages;

unsafe extern "C" {
    /// Da biblioteca C. Não aloca nem depende de `/proc`, que este processo não
    /// pode ler sobre si mesmo.
    safe fn getauxval(kind: c_ulong) -> c_ulong;
}

fn page_size() -> usize {
    const AT_PAGESZ: c_ulong = 6;
    getauxval(AT_PAGESZ) as usize
}

/// Se o bloco tem páginas próprias. Depende só de `layout`, que é o mesmo ao
/// alocar e ao liberar.
fn is_mapped(layout: Layout) -> bool {
    layout.size() >= MIN && {
        let page = page_size();
        layout.size() >= 2 * page && layout.align() <= page
    }
}

/// Páginas novas, com zeros. O sistema arredonda o tamanho para cima.
fn map(size: usize) -> *mut u8 {
    let access = ProtFlags::READ | ProtFlags::WRITE;
    // SAFETY: sem endereço pedido, nada que já exista é alterado.
    let pages = unsafe { mmap_anonymous(null_mut(), size, access, MapFlags::PRIVATE) };
    pages.map_or(null_mut(), |it| it.cast())
}

// SAFETY: cada bloco é sempre do mesmo dono, `System` ou o próprio sistema, porque
// `is_mapped` decide só pelo `layout`. Páginas novas não se sobrepõem a nenhum
// outro bloco e atendem ao alinhamento, que não passa de uma página. Nada aqui
// entra em pânico.
unsafe impl GlobalAlloc for Pages {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if is_mapped(layout) {
            return map(layout.size());
        }
        // SAFETY: as mesmas exigências, garantidas por quem chama.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if is_mapped(layout) {
            return map(layout.size());
        }
        // SAFETY: as mesmas exigências, garantidas por quem chama.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        if is_mapped(layout) {
            // Só falharia por falta de memória do sistema, ao dividir uma região;
            // o bloco ficaria ocupado, sem outro efeito.
            // SAFETY: o bloco veio de `map` ou de `mremap` com este tamanho, e
            // quem chama não o usa mais.
            let _ = unsafe { munmap(block.cast(), layout.size()) };
            return;
        }
        // SAFETY: as mesmas exigências, garantidas por quem chama.
        unsafe { System.dealloc(block, layout) }
    }

    unsafe fn realloc(&self, block: *mut u8, old: Layout, size: usize) -> *mut u8 {
        // SAFETY: quem chama garante que `size` não é zero e cabe em um `Layout`.
        let new = unsafe { Layout::from_size_align_unchecked(size, old.align()) };
        match (is_mapped(old), is_mapped(new)) {
            // SAFETY: as mesmas exigências, garantidas por quem chama.
            (false, false) => unsafe { System.realloc(block, old, size) },
            (true, true) => {
                // SAFETY: o bloco veio de `map` ou de `mremap` com o tamanho
                // antigo. Em uma falha, continua como estava.
                let moved = unsafe { mremap(block.cast(), old.size(), size, MremapFlags::MAYMOVE) };
                moved.map_or(null_mut(), |it| it.cast())
            }
            _ => {
                // SAFETY: `new` é válido, e o bloco novo não se sobrepõe ao
                // antigo, que só é liberado depois da cópia.
                unsafe {
                    let moved = self.alloc(new);
                    if !moved.is_null() {
                        copy_nonoverlapping(block, moved, old.size().min(size));
                        self.dealloc(block, old);
                    }
                    moved
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, hint::black_box};

    /// RAM do processo sem os arquivos, em bytes.
    fn in_use() -> usize {
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find_map(|it| it.strip_prefix("RssAnon:"));
        let kilobytes = line.unwrap().trim().trim_end_matches(" kB");
        kilobytes.parse::<usize>().unwrap() * 1024
    }

    /// O caso dos buffers de conexão: um bloco em cada oito continua em uso.
    #[test]
    fn freed_blocks_leave_the_memory_despite_their_neighbors() {
        const BLOCK: usize = 8 * 1024;
        const TOTAL: usize = 128 << 20;
        let before = in_use();
        let mut blocks: Vec<_> = (0..TOTAL / BLOCK)
            .map(|_| Some(vec![1_u8; BLOCK]))
            .collect();
        black_box(&mut blocks);
        assert!(in_use() - before > TOTAL / 2);
        for (index, block) in blocks.iter_mut().enumerate() {
            if index % 8 != 0 {
                *block = None;
            }
        }
        black_box(&mut blocks);
        // Restam 16 MB. A folga é para os testes que rodam ao mesmo tempo.
        let left = in_use().saturating_sub(before);
        assert!(left < TOTAL / 2, "{left} bytes");
    }

    #[test]
    fn content_survives_every_change_of_size() {
        let sizes = [
            1,
            MIN - 1,
            MIN,
            MIN + 1,
            100_000,
            2_000_000,
            40_000,
            2 * MIN,
            MIN - 1,
            10,
            300_000,
        ];
        let byte = |index: usize| (index % 251) as u8;
        let mut block: Vec<u8> = Vec::new();
        for size in sizes {
            block.truncate(size);
            block.shrink_to_fit();
            assert!(
                block
                    .iter()
                    .enumerate()
                    .all(|(index, it)| *it == byte(index))
            );
            block.reserve_exact(size - block.len());
            block.extend((block.len()..size).map(byte));
            assert!(
                block
                    .iter()
                    .enumerate()
                    .all(|(index, it)| *it == byte(index))
            );
        }
        for size in sizes {
            assert!(vec![0_u8; size].iter().all(|it| *it == 0), "{size}");
        }
    }

    #[test]
    fn large_alignments_are_respected() {
        for align in [16, 4096, 1 << 16, 1 << 21] {
            let layout = Layout::from_size_align(3 * MIN, align).unwrap();
            // SAFETY: o tamanho não é zero, e o bloco é liberado como foi pedido.
            unsafe {
                let block = std::alloc::alloc(layout);
                assert!(
                    !block.is_null() && block.addr().is_multiple_of(align),
                    "{align}"
                );
                block.write_bytes(1, layout.size());
                std::alloc::dealloc(block, layout);
            }
        }
    }
}
