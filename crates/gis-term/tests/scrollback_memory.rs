//! Memory rule 13. libghostty-vt maps its pages itself, not through the
//! allocator it is given, so this reads them where the system keeps them.
//! The file holds one test because cargo runs each test file as its own
//! process: no other terminal is alive while it measures.

use gis_term::Terminal;

const LIMIT: usize = 4_194_304;
const MB: usize = 1_000_000;

fn write_lines(terminal: &mut Terminal, bytes: usize) {
    let chunk = format!("{}\r\n", "x".repeat(78)).repeat(1000);
    for _ in 0..bytes.div_ceil(chunk.len()) {
        terminal.write(chunk.as_bytes());
    }
}

#[test]
fn scrollback_stays_within_its_limit_and_drop_gives_it_back() {
    let before = page_bytes();
    let mut terminal = Terminal::new(80, 24, LIMIT).unwrap();
    write_lines(&mut terminal, 20 * MB);

    let held = terminal.memory_bytes().unwrap() as usize;
    assert!(
        held >= LIMIT / 2,
        "holds {held} bytes, under half the limit"
    );
    assert!(
        held < LIMIT + 8 * MB,
        "holds {held} bytes, over the limit plus 8 MB"
    );
    let mapped = page_bytes() - before;
    assert!(
        mapped >= held,
        "the system shows {mapped} page bytes mapped, fewer than the {held} the terminal holds"
    );

    drop(terminal);
    assert_eq!(page_bytes(), before, "page bytes mapped after drop");
}

/// Bytes of libghostty-vt's terminal pages mapped in this process. Mapped,
/// not resident: the system may compress a resident page, but only `munmap`
/// takes the mapping away. Ghostty tags them VM_MEMORY_APPLICATION_SPECIFIC_1
/// (240) in `src/terminal/PageList.zig` `pageAllocator` and `src/os/mach.zig`.
#[cfg(target_os = "macos")]
fn page_bytes() -> usize {
    #[repr(C, packed(4))]
    #[derive(Default)]
    struct SubmapInfo64 {
        protection: i32,
        max_protection: i32,
        inheritance: u32,
        offset: u64,
        user_tag: u32,
        pages_resident: u32,
        pages_shared_now_private: u32,
        pages_swapped_out: u32,
        pages_dirtied: u32,
        ref_count: u32,
        shadow_depth: u16,
        external_pager: u8,
        share_mode: u8,
        is_submap: i32,
        behavior: i32,
        object_id: u32,
        user_wired_count: u16,
        pages_reusable: u32,
        object_id_full: u64,
    }
    unsafe extern "C" {
        static mach_task_self_: u32;
        fn mach_vm_region_recurse(
            task: u32,
            address: *mut u64,
            size: *mut u64,
            depth: *mut u32,
            info: *mut i32,
            count: *mut u32,
        ) -> i32;
    }
    const GHOSTTY_PAGES: u32 = 240;

    let (mut address, mut depth, mut total) = (0u64, 0u32, 0usize);
    loop {
        let mut size = 0u64;
        let mut info = SubmapInfo64::default();
        let mut count = (size_of::<SubmapInfo64>() / 4) as u32;
        // SAFETY: `info` is a writable VM_REGION_SUBMAP_INFO_64 of `count` ints.
        let kr = unsafe {
            mach_vm_region_recurse(
                mach_task_self_,
                &mut address,
                &mut size,
                &mut depth,
                (&raw mut info).cast(),
                &mut count,
            )
        };
        if kr != 0 {
            return total;
        }
        if info.is_submap != 0 {
            depth += 1;
            continue;
        }
        if info.user_tag == GHOSTTY_PAGES {
            total += size as usize;
        }
        address += size;
    }
}
