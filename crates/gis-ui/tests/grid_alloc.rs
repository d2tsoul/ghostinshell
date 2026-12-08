//! Memory rule 2: drawing a frame allocates nothing once the grid is warm.
//! A test binary of its own, so its counting allocator counts only this test.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use gis_config::Theme;
use gis_term::Terminal;
use gis_ui::TerminalGrid;

struct Counting;

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Line `n` in the colour `n` picks of the eight.
fn coloured_line(n: usize) -> Vec<u8> {
    format!("\x1b[3{}mline {n} in colour {}\x1b[0m\r\n", n % 8, n % 8).into_bytes()
}

#[test]
fn a_warm_grid_allocates_nothing_while_coloured_lines_scroll() {
    let theme = Theme::twilight();
    let mut mirror = Terminal::new(80, 24, 0).unwrap();
    let mut grid = TerminalGrid::new().unwrap();
    for n in 0..100 {
        mirror.write(&coloured_line(n));
        grid.update(&mirror, &theme).unwrap();
    }

    let mut allocations = 0;
    for n in 100..200 {
        let line = coloured_line(n);
        mirror.write(&line);
        ALLOCATIONS.store(0, Ordering::SeqCst);
        COUNTING.store(true, Ordering::SeqCst);
        let updated = grid.update(&mirror, &theme);
        COUNTING.store(false, Ordering::SeqCst);
        allocations += ALLOCATIONS.load(Ordering::SeqCst);
        updated.unwrap();
    }
    assert_eq!(grid.row_text(22).trim_end(), "line 199 in colour 7");
    assert_eq!(grid.cell(22, 0).fg, theme.ansi[7]);
    assert_eq!(allocations, 0, "allocations during 100 updates");
}
