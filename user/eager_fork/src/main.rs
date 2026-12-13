#![allow(dead_code)]
#![allow(unused_features)]
#![allow(unused_imports)]
#![allow(unused_variables)]

#![deny(warnings)]
#![no_main]
#![no_std]

use heapless::{
    String,
    Vec,
};

use ku::{
    error::Result, log::info, memory::{
        Block,
        FULL_ACCESS,
        Page,
        Virt,
        mmu::{
            PAGE_OFFSET_BITS,
            PAGE_TABLE_INDEX_BITS,
            PAGE_TABLE_LEAF_LEVEL,
            PAGE_TABLE_ROOT_LEVEL,
        },
    }, process::{
        Pid,
        State,
    }, process_info,
};

use lib::{
    entry, memory::{self, copy_page, page_table, temp_page}, syscall::{self, copy_mapping, exofork, set_state, unmap},
};

entry!(main);

fn main() {
    let mut pedigree = Vec::<Pid, DEPTH>::new();

    let mut name = String::<MAX_NAME>::new();
    name.push_str("eager_fork ").unwrap();

    fork_tree(&mut pedigree, &mut name, '*');
}

fn fork_tree(
    pedigree: &mut Vec<Pid, DEPTH>,
    name: &mut String<MAX_NAME>,
    suffix: char,
) {
    name.push(suffix).unwrap();
    pedigree.push(ku::process_info().pid()).unwrap();

    info!(
        name = name.as_str(),
        ?pedigree,
        len = pedigree.len(),
        capacity = pedigree.capacity(),
    );

    let mut is_child = false;
    let mut suffix = 'x';

    for child in '0' .. '3' {
        if pedigree.len() < pedigree.capacity() {
            is_child = eager_fork().expect("failed to eager_fork()");
        }
        if is_child {
            suffix = child;
            break;
        }
    }

    if is_child {
        fork_tree(pedigree, name, suffix);
    }
}

fn eager_fork() -> Result<bool> {
    let pid = exofork()?;

    if pid == Pid::Current {
        return Ok(true)
    }

    copy_address_space(pid)?;
    set_state(pid, State::Runnable)?;
    return Ok(false);
}

// ANCHOR: copy_address_space
fn copy_address_space(child: Pid) -> Result<()> {
    copy_page_table(child, PAGE_TABLE_ROOT_LEVEL, Virt::default())
}
// ANCHOR_END: copy_address_space

fn copy_page_table(
    child: Pid,
    level: u32,
    start: Virt,
) -> Result<()> {
    let page_table = unsafe { page_table(start, level) };

    let process_info = process_info();
    let recursive_mapping = process_info.recursive_mapping();
    for (index, pte) in page_table.iter().enumerate() {
        if level == PAGE_TABLE_ROOT_LEVEL && index == recursive_mapping {
            continue;
        }

        if !pte.is_present() || !pte.is_user() {
            continue;
        }

        let shift = PAGE_OFFSET_BITS + level * PAGE_TABLE_INDEX_BITS;
        let virt = Virt::canonize(start.into_usize() | (index << shift));

        if level != PAGE_TABLE_LEAF_LEVEL {
            copy_page_table(child, level - 1, virt)?;
            continue;
        }

        if process_info.contains_address(virt) {
            continue;
        }

        let src_page = Page::containing(virt);
        let temp_page = temp_page()?;
        unsafe { copy_page(src_page, temp_page); }
        
        let src_block = Block::<Page>::from_element(src_page)?;
        let temp_block = Block::<Page>::from_element(temp_page)?;
        let result = copy_mapping(
            child,
            temp_block,
            src_block,
            Some(pte.flags() & FULL_ACCESS)
        );

        unmap(Pid::Current, temp_block)?;
        result?;
    }

    Ok(())
}

const DEPTH: usize = 3;
const MAX_NAME: usize = 64;
