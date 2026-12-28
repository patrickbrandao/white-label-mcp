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
//! conexão usa uma ou nenhuma. O preço são chamadas ao sistema a cada bloco; os
//! pequenos, que são a grande maioria, seguem na musl.
//!
//! Cada requisição troca o buffer de leitura da conexão, de 8 KB. Para que isso
//! não custe criar e desfazer um mapeamento, alguns blocos desse tamanho ficam
//! guardados, sem ocupar RAM, para a próxima.
#![cfg(target_os = "linux")]
#![expect(
    unsafe_code,
    reason = "um alocador só se escreve com `unsafe`; o estado são só os blocos guardados"
)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    ffi::c_ulong,
    ptr::{copy_nonoverlapping, null_mut},
    sync::atomic::{
        AtomicPtr,
        Ordering::{Acquire, Relaxed, Release},
    },
};

use rustix::mm::{
    Advice, MapFlags, MremapFlags, ProtFlags, madvise, mmap_anonymous, mremap, munmap,
};

#[global_allocator]
static ALLOCATOR: Pages = Pages;

/// Duas páginas de 4 KB. Em sistemas com páginas maiores, o mínimo sobe com elas.
const MIN: usize = 8 * 1024;

/// Blocos de [`MIN`] bytes já liberados, à espera de novo uso.
static SPARES: Spares<32> = Spares::new();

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

/// Blocos de [`MIN`] bytes sem uso. Não ocupam RAM.
struct Spares<const COUNT: usize>([AtomicPtr<u8>; COUNT]);

impl<const COUNT: usize> Spares<COUNT> {
    const fn new() -> Self {
        Self([const { AtomicPtr::new(null_mut()) }; COUNT])
    }

    /// Um bloco guardado, que passa a ser só de quem o recebe.
    fn take(&self) -> Option<*mut u8> {
        let mut blocks = self.0.iter().map(|place| {
            // A leitura evita a troca, mais cara, nos lugares vazios.
            if place.load(Relaxed).is_null() {
                return null_mut();
            }
            place.swap(null_mut(), Acquire)
        });
        blocks.find(|block| !block.is_null())
    }

    /// Guarda o bloco, se houver lugar. Se não, ele continua de quem chama.
    ///
    /// # Safety
    /// `block` tem [`MIN`] bytes em páginas próprias, e quem chama não o usa mais.
    unsafe fn keep(&self, block: *mut u8) -> bool {
        // Devolve a RAM; o próximo uso encontra zeros.
        // SAFETY: as páginas são só deste bloco, e o conteúdo não importa mais.
        if unsafe { madvise(block.cast(), MIN, Advice::LinuxDontNeed) }.is_err() {
            return false;
        }
        self.0.iter().any(|place| {
            place.load(Relaxed).is_null()
                && place
                    .compare_exchange(null_mut(), block, Release, Relaxed)
                    .is_ok()
        })
    }
}

/// Devolve a RAM de um trecho cujas páginas não puderam ser desfeitas. Os
/// endereços continuam ocupados, sem outro custo.
///
/// # Safety
/// O trecho começa em uma página e é de um bloco com páginas próprias, e quem
/// chama não o usa mais.
unsafe fn discard(start: *mut u8, size: usize) {
    // SAFETY: ninguém usa o conteúdo, e um uso novo encontraria zeros. Não divide a
    // região, e por isso não esbarra no limite delas.
    let _ = unsafe { madvise(start.cast(), size, Advice::LinuxDontNeed) };
}

/// Um bloco com páginas próprias, sem garantia do conteúdo.
fn obtain(size: usize) -> *mut u8 {
    let spare = if size == MIN { SPARES.take() } else { None };
    spare.unwrap_or_else(|| map(size))
}

// SAFETY: cada bloco é sempre do mesmo dono, `System` ou este módulo, porque
// `is_mapped` decide só pelo `layout`. Páginas novas não se sobrepõem a nenhum
// outro bloco e atendem ao alinhamento, que não passa de uma página; um bloco
// guardado sai da lista antes de ser entregue. Nada aqui entra em pânico.
unsafe impl GlobalAlloc for Pages {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if is_mapped(layout) {
            return obtain(layout.size());
        }
        // SAFETY: as mesmas exigências, garantidas por quem chama.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if is_mapped(layout) {
            // Nunca um guardado: os zeros não dependem de `madvise` ter funcionado.
            return map(layout.size());
        }
        // SAFETY: as mesmas exigências, garantidas por quem chama.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        if is_mapped(layout) {
            // SAFETY: o bloco tem páginas próprias e este tamanho, e quem chama não
            // o usa mais. Se `keep` devolve `false`, ele não foi guardado.
            unsafe {
                let is_gone = (layout.size() == MIN && SPARES.keep(block))
                    || munmap(block.cast(), layout.size()).is_ok();
                // Desfazer o meio de uma região a divide, e o sistema limita
                // quantas há (`vm.max_map_count`).
                if !is_gone {
                    discard(block, layout.size());
                }
            }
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
                // SAFETY: o bloco tem páginas próprias e o tamanho antigo. Em uma
                // falha, continua como estava.
                let moved = unsafe { mremap(block.cast(), old.size(), size, MremapFlags::MAYMOVE) };
                match moved {
                    Ok(moved) => moved.cast(),
                    // Diminuir também divide a região. O bloco já serve: uma falha
                    // aqui encerraria o processo.
                    Err(_) if size <= old.size() => {
                        let end = size.next_multiple_of(page_size());
                        if end < old.size() {
                            // SAFETY: o trecho é do bloco, depois da última página
                            // que o tamanho novo usa.
                            unsafe { discard(block.add(end), old.size() - end) };
                        }
                        block
                    }
                    Err(_) => null_mut(),
                }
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
    use std::{fs, hint::black_box, sync::atomic::Ordering::AcqRel};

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
    fn spares_are_few_and_come_back_with_zeros() {
        let spares = Spares::<2>::new();
        assert_eq!(spares.take(), None);
        let blocks = [(); 3].map(|()| map(MIN));
        // SAFETY: os blocos são só deste teste, têm `MIN` bytes e, depois de
        // guardados, só voltam a ser usados quando `take` os devolve.
        unsafe {
            for block in blocks {
                assert!(!block.is_null());
                block.write_bytes(7, MIN);
            }
            assert!(spares.keep(blocks[0]) && spares.keep(blocks[1]));
            assert!(!spares.keep(blocks[2]), "só há dois lugares");
            for expected in &blocks[..2] {
                let block = spares.take().unwrap();
                assert_eq!(block, *expected);
                let bytes = std::slice::from_raw_parts(block, MIN);
                assert!(bytes.iter().all(|it| *it == 0));
            }
            assert_eq!(spares.take(), None);
            for block in blocks {
                munmap(block.cast(), MIN).unwrap();
            }
        }
    }

    /// Nem que um guardado não tenha zeros, por falha do sistema.
    #[test]
    fn zeroed_blocks_are_always_new() {
        for place in &SPARES.0 {
            let block = map(MIN);
            // SAFETY: cada bloco tem `MIN` bytes, e o que sai da lista é só deste
            // teste.
            unsafe {
                block.write_bytes(7, MIN);
                let old = place.swap(block, AcqRel);
                if !old.is_null() {
                    munmap(old.cast(), MIN).unwrap();
                }
            }
        }
        let blocks = [(); 64].map(|()| vec![0_u8; MIN]);
        assert!(blocks.iter().flatten().all(|it| *it == 0));
    }

    /// Desfazer o meio de uma região a divide em duas, e o sistema limita quantas
    /// há (`vm.max_map_count`). Ocupa só endereços e cerca de 50 MB de RAM.
    #[test]
    #[ignore = "esgota os mapeamentos do processo: só sozinho, em container com limites"]
    fn memory_leaves_even_at_the_limit_of_mappings() {
        const COUNT: usize = 2_000;
        let page = page_size();
        let size = 3 * page;
        let layout = Layout::from_size_align(size, 1).unwrap();
        let limit = fs::read_to_string("/proc/sys/vm/max_map_count").unwrap();
        let limit: usize = limit.trim().parse().unwrap();
        assert!(limit <= 1 << 20, "{limit}: o teste demoraria demais");
        // Páginas para atingir o limite e, depois delas, os blocos.
        let pages = 2 * limit * page;
        let total = pages + (2 * COUNT + 3) * size;
        let region = map(total);
        assert!(!region.is_null());
        // SAFETY: tudo fica dentro de `region`, que é só deste teste. Cada bloco
        // tem páginas próprias e é liberado uma vez.
        unsafe {
            // Como no servidor: com páginas de 2 MB, os vizinhos também a ocupariam.
            madvise(region.cast(), total, Advice::LinuxNoHugepage).unwrap();
            let unmap = |index: usize| munmap(region.add(index * page).cast(), page);
            let is_full = (1..2 * limit).step_by(2).any(|it| unmap(it).is_err());
            assert!(is_full, "o limite não foi atingido");
            // Folga para o resto do processo: páginas já isoladas saem inteiras.
            for index in (0..100).step_by(2) {
                unmap(index).unwrap();
            }
            let block = |index: usize| region.add(pages + index * size);
            let before = in_use();
            let used = (0..COUNT).map(|it| block(2 * it + 1));
            for block in used.clone() {
                block.write_bytes(1, size);
            }
            let full = in_use() - before;
            assert!(full > COUNT * size / 2, "{full} bytes");
            for block in used {
                Pages.dealloc(block, layout);
            }
            let left = in_use().saturating_sub(before);
            assert!(left < full / 4, "{left} de {full} bytes");

            // Diminuir também divide a região.
            let shrunk = block(2 * COUNT + 1);
            shrunk.write_bytes(1, size);
            assert_eq!(Pages.realloc(shrunk, layout, 2 * page), shrunk);
            let bytes = std::slice::from_raw_parts(shrunk, size);
            assert!(bytes[..2 * page].iter().all(|it| *it == 1));
            assert!(bytes[2 * page..].iter().all(|it| *it == 0));
            munmap(region.cast(), total).unwrap();
        }
    }

    /// Um bloco guardado nunca é entregue a dois donos.
    #[test]
    fn threads_never_share_a_block() {
        std::thread::scope(|scope| {
            for thread in 0..4_u8 {
                scope.spawn(move || {
                    for round in 0..5_000_usize {
                        let mark = 1 + thread * 60 + (round % 60) as u8;
                        // Só os que não pedem zeros vêm dos guardados.
                        let mut blocks = [true, false, false].map(|is_zeroed| {
                            if is_zeroed {
                                let block = vec![0_u8; MIN];
                                assert!(block.iter().all(|it| *it == 0));
                                return block;
                            }
                            Vec::with_capacity(MIN)
                        });
                        for block in &mut blocks {
                            block.clear();
                            block.resize(MIN, mark);
                        }
                        black_box(&mut blocks);
                        let mut bytes = blocks.iter().flatten();
                        assert!(bytes.all(|it| *it == mark));
                    }
                });
            }
        });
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
