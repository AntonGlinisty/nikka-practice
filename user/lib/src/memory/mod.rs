use core::{
    mem,
    ptr,
};

use ku::{
    error::{
        Error::NoPage,
        Result,
    }, info, memory::{
        Block, FULL_ACCESS, Page, Virt, mmu::{
            PAGE_OFFSET_BITS,
            PAGE_TABLE_INDEX_BITS,
            PAGE_TABLE_LEAF_LEVEL,
            PAGE_TABLE_ROOT_LEVEL,
            PageTable,
            PageTableEntry,
            USER_RW,
        },
    }, process::Pid,
};

use super::syscall;

use crate::syscall::map;
// Used in docs.
#[allow(unused)]
use crate as lib;

/// Заводит в адресном пространстве страницу памяти для временных нужд.
/// Использует системный вызов [`lib::syscall::map()`].
pub fn temp_page() -> Result<Page> {
    let block = map(
        Pid::Current,
        Block::<Page>::from_index(0, 1)?,
        FULL_ACCESS
    )?;
    Ok(block.start_element())
}

/// Копирует содержимое страницы `src` в страницу `dst` с помощью
/// [`core::ptr::copy_nonoverlapping()`].
///
/// # Safety
///
/// Страницы должны быть отображены в память и различны.
pub unsafe fn copy_page(
    src: Page,
    dst: Page,
) {
    assert_ne!(src, dst);

    let src_address = src.address();
    let dst_address = dst.address();
    unsafe {
        core::ptr::copy_nonoverlapping(
            src_address.into_ptr_u8(),
            dst_address.into_mut_ptr_u8(),
            Page::SIZE
        );
    }
}

/// Пользуясь рекурсивной записью таблицы страниц, выдаёт ссылку
/// на таблицу страниц заданного уровня `level` для заданного виртуального адреса `virt`.
///
/// # Safety
///
/// - Уровень `level` должен быть равен [`PAGE_TABLE_ROOT_LEVEL`] или
///   адрес `virt` должен быть отображён и доступен пользователю.
/// - Время жизни возвращаемой ссылки не `'static`.
///   Оно может закончится, если делаются системные вызовы, меняющие адресное пространство.
pub unsafe fn page_table(
    virt: Virt,
    level: u32,
) -> &'static PageTable {
    assert!(PAGE_TABLE_LEAF_LEVEL <= level && level <= PAGE_TABLE_ROOT_LEVEL);

    let process_info = info::process_info();
    let recursive_mapping = process_info.recursive_mapping();
    
    let mut new_address = virt.into_usize();
    for _ in 0..=level {
        new_address >>= PAGE_TABLE_INDEX_BITS;
        new_address &= (1usize << 39) - 1;
        new_address |= recursive_mapping << 39;
    }

    new_address &= !(Page::SIZE - 1);

    let new_address_virt = Virt::canonize(new_address);
    let ptr = new_address_virt.try_into_ptr::<PageTable>().unwrap();

    unsafe { &*ptr }
}

/// Пользуясь рекурсивной записью таблицы страниц, возвращает
/// `PageTableEntry` листьевого уровня для заданного виртуального адреса `virt`.
///
/// # Safety
///
/// Адрес `virt` должен быть отображён и доступен пользователю.
pub unsafe fn pte(virt: Virt) -> PageTableEntry {
    // TODO: your code here.
    unimplemented!();
}
