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
    error::Result, log::{
        Level,
        info,
    }, memory::{
        Block,
        Page,
        PageFaultInfo,
        Virt,
        mmu::{
            PAGE_OFFSET_BITS,
            PAGE_TABLE_INDEX_BITS,
            PAGE_TABLE_LEAF_LEVEL,
            PAGE_TABLE_ROOT_LEVEL,
            PageTableFlags,
            SYSCALL_ALLOWED_FLAGS,
            USER_RW,
        },
    }, process::{
        ExitCode,
        Pid,
        ResultCode,
        State,
    }, process_info, trap::{
        Info::{self, PageFault}, TrapInfo,
    },
};

use lib::{
    entry, memory::{self, copy_page, page_table, temp_page}, syscall::{self, copy_mapping, exit, exofork, set_state, set_trap_handler, unmap},
};

entry!(main);

fn main() {
    let mut pedigree = Vec::<Pid, DEPTH>::new();

    let mut name = String::<MAX_NAME>::new();
    name.push_str("cow_fork ").unwrap();

    let trap_handler_stack = syscall::map(
        Pid::Current,
        Block::<Page>::from_index(0, 4).unwrap(),
        USER_RW,
    ).unwrap();

    set_trap_handler(Pid::Current, trap_handler, trap_handler_stack).unwrap();

    fork_tree(&mut pedigree, &mut name, '*', trap_handler_stack);
}

fn fork_tree(
    pedigree: &mut Vec<Pid, DEPTH>,
    name: &mut String<MAX_NAME>,
    suffix: char,
    trap_handler_stack: Block<Page>,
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
            is_child = cow_fork(trap_handler_stack).expect("failed to cow_fork()")
        }
        if is_child {
            suffix = child;
            break;
        }
    }

    if is_child {
        fork_tree(pedigree, name, suffix, trap_handler_stack);
    }
}

fn cow_fork(trap_handler_stack: Block<Page>) -> Result<bool> {
    let pid = exofork()?;
    if pid == Pid::Current {
        return Ok(true)
    }

    copy_address_space(pid, trap_handler_stack)?;

    syscall::map(pid, trap_handler_stack, USER_RW)?;
    set_trap_handler(pid, trap_handler, trap_handler_stack)?;

    set_state(pid, State::Runnable)?;
    return Ok(false);
}

fn copy_address_space(
    child: Pid,
    trap_handler_stack: Block<Page>,
) -> Result<()> {
    copy_page_table(
        child,
        PAGE_TABLE_ROOT_LEVEL,
        trap_handler_stack,
        Virt::default(),
    )
}

fn copy_page_table(
    child: Pid,
    level: u32,
    trap_handler_stack: Block<Page>,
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
            copy_page_table(child, level - 1, trap_handler_stack, virt)?;
            continue;
        }

        if process_info.contains_address(virt) {
            continue;
        }

        if trap_handler_stack.contains_address(virt) {
            continue;
        }

        let src_page = Page::containing(virt);    
        let src_block = Block::<Page>::from_element(src_page)?;
        
        let mut flags = pte.flags();
        if flags.contains(PageTableFlags::WRITABLE) {
            flags.remove(PageTableFlags::WRITABLE);
            flags.insert(PageTableFlags::COPY_ON_WRITE);

            copy_mapping(
                child,
                src_block,
                src_block,
                Some(flags)
            )?;

            copy_mapping(
                Pid::Current,
                src_block,
                src_block,
                Some(flags)
            )?;
        } else {
            copy_mapping(
                child,
                src_block,
                src_block,
                Some(flags)
            )?;
        }
    }

    Ok(())
}

fn trap_handler(info: &TrapInfo) {
    match info.info() {
        PageFault { address, code } => {
            if !code.contains(PageFaultInfo::WRITE) {
                exit(1)
            }

            let Ok(temp_page) = temp_page() else {
                exit(1)
            };

            let original_page = Page::containing(address);
            unsafe { copy_page(original_page, temp_page) };

            let Ok(temp_block) = Block::<Page>::from_element(temp_page) else {
                exit(1)
            };

            let Ok(dst_block) = Block::<Page>::from_element(original_page) else {
                exit(1)
            };

            let result = copy_mapping(
                Pid::Current,
                temp_block,
                dst_block,
                Some(USER_RW)
            );

            if let Err(err) = unmap(Pid::Current, temp_block) {
                exit(1)
            }

            if result.is_err() {
                exit(1)
            }
        },
        _ => exit(1)
    }
}

const DEPTH: usize = 3;
const MAX_NAME: usize = 64;

// TODO: your code here.
