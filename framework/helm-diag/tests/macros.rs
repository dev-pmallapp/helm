// Integration test: sim_stub!, sim_warn!, sim_info! macro call sites.

#![allow(missing_docs)]

use helm_diag::{install_monitor, uninstall_monitor, DiagSink};

/// Serialises the tests that install, use or uninstall a monitor.
///
/// `install_monitor` also sets a process-wide fallback monitor, which an
/// `emit` on any thread with no monitor of its own writes to. Without this
/// lock, `macros_without_monitor_do_not_panic` could emit into another test's
/// capture file and add a line it did not expect. Issues #65 and #71.
static MONITOR_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn monitor_test_guard() -> std::sync::MutexGuard<'static, ()> {
    MONITOR_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Pick a fresh temp-file path for one capture.
///
/// Issue #71: the name used to come from the clock's sub-second nanos alone.
/// The clock is coarse, so tests running in parallel were handed the same
/// file, and one test's `cleanup` deleted the file another was still using.
/// The process ID separates concurrent test binaries, and the counter makes
/// every call within this process unique.
fn capture_path() -> std::path::PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "helm-diag-macro-test-{}-{}.log",
        std::process::id(),
        n
    ))
}

fn open_capture() -> (DiagSink, std::path::PathBuf) {
    let path = capture_path();
    // Clean up any leftover from prior runs.
    std::fs::remove_file(&path).ok();
    let uri = format!("file:{}", path.display());
    let (sink, monitor) = DiagSink::open(&uri).unwrap();
    install_monitor(monitor);
    (sink, path)
}

fn read_lines(path: &std::path::Path) -> Vec<String> {
    use std::io::BufRead;
    let f = std::fs::File::open(path).unwrap();
    std::io::BufReader::new(f)
        .lines()
        .map(|l| l.unwrap())
        .collect()
}

fn cleanup(path: &std::path::Path) {
    std::fs::remove_file(path).ok();
}

// T-MACRO-01
#[test]
fn sim_stub_with_pc() {
    let _guard = monitor_test_guard();
    let (sink, path) = open_capture();
    helm_diag::sim_stub!(
        component = "test-crate",
        pc = 0x4000_0000_u64,
        "stub message {}",
        42
    );
    uninstall_monitor();
    drop(sink);
    let lines = read_lines(&path);
    assert!(!lines.is_empty());
    assert!(lines[0].contains("[STUB]"), "expected STUB: {:?}", lines[0]);
    assert!(
        lines[0].contains("test-crate"),
        "expected component: {:?}",
        lines[0]
    );
    assert!(
        lines[0].contains("stub message 42"),
        "expected message: {:?}",
        lines[0]
    );
    assert!(
        lines[0].contains("0x0000000040000000"),
        "expected PC in line: {:?}",
        lines[0]
    );
    cleanup(&path);
}

// T-MACRO-02
#[test]
fn sim_stub_without_pc() {
    let _guard = monitor_test_guard();
    let (sink, path) = open_capture();
    helm_diag::sim_stub!(component = "test-crate", "no pc stub");
    uninstall_monitor();
    drop(sink);
    let lines = read_lines(&path);
    assert!(!lines.is_empty());
    assert!(lines[0].contains("[STUB]"), "expected STUB: {:?}", lines[0]);
    assert!(
        lines[0].contains("pc=?"),
        "expected pc=? when no pc given: {:?}",
        lines[0]
    );
    assert!(
        lines[0].contains("no pc stub"),
        "expected message: {:?}",
        lines[0]
    );
    cleanup(&path);
}

// T-MACRO-03
#[test]
fn sim_warn_with_pc() {
    let _guard = monitor_test_guard();
    let (sink, path) = open_capture();
    helm_diag::sim_warn!(
        component = "pl011",
        pc = 0x0900_0018_u64,
        "write to read-only reg {:#x}",
        0x18_u32
    );
    uninstall_monitor();
    drop(sink);
    let lines = read_lines(&path);
    assert!(!lines.is_empty());
    assert!(lines[0].contains("[WARN]"), "expected WARN: {:?}", lines[0]);
    assert!(
        lines[0].contains("pl011"),
        "expected component: {:?}",
        lines[0]
    );
    cleanup(&path);
}

// T-MACRO-04
#[test]
fn sim_warn_without_pc() {
    let _guard = monitor_test_guard();
    let (sink, path) = open_capture();
    helm_diag::sim_warn!(
        component = "helm-loader",
        "ELF has PT_LOAD with zero filesz"
    );
    uninstall_monitor();
    drop(sink);
    let lines = read_lines(&path);
    assert!(!lines.is_empty());
    assert!(lines[0].contains("[WARN]"), "expected WARN: {:?}", lines[0]);
    assert!(
        lines[0].contains("pc=?"),
        "expected pc=? when no pc given: {:?}",
        lines[0]
    );
    cleanup(&path);
}

// T-MACRO-05
#[test]
fn sim_info_emits_info_level() {
    let _guard = monitor_test_guard();
    let (sink, path) = open_capture();
    helm_diag::sim_info!(
        component = "helm-loader",
        "ELF loaded: entry={:#018x}",
        0x4000_0000_u64
    );
    uninstall_monitor();
    drop(sink);
    let lines = read_lines(&path);
    assert!(!lines.is_empty());
    assert!(lines[0].contains("[INFO]"), "expected INFO: {:?}", lines[0]);
    assert!(
        lines[0].contains("helm-loader"),
        "expected component: {:?}",
        lines[0]
    );
    assert!(
        lines[0].contains("ELF loaded"),
        "expected message: {:?}",
        lines[0]
    );
    cleanup(&path);
}

// T-MACRO-06
#[test]
fn macros_accept_format_args() {
    let _guard = monitor_test_guard();
    let (sink, path) = open_capture();
    let x: u32 = 0xABCD;
    let y: u64 = 0x1234_5678;
    helm_diag::sim_stub!(component = "test", "x={x:#x} y={y:#018x}");
    helm_diag::sim_warn!(component = "test", pc = y, "x={x:#x}");
    helm_diag::sim_info!(component = "test", "y={y:#018x}");
    uninstall_monitor();
    drop(sink);
    let lines = read_lines(&path);
    assert_eq!(lines.len(), 3, "expected 3 lines: {lines:?}");
    cleanup(&path);
}

// T-MACRO-07
#[test]
fn macros_without_monitor_do_not_panic() {
    let _guard = monitor_test_guard();
    uninstall_monitor();
    helm_diag::sim_stub!(component = "test", "no monitor stub");
    helm_diag::sim_warn!(component = "test", "no monitor warn");
    helm_diag::sim_info!(component = "test", "no monitor info");
}

// Issue #71: `capture_path` was derived from the clock's sub-second nanos
// alone, so tests running in parallel could be handed the same file, and one
// test's `cleanup` then deleted the file another was still writing. Every name
// handed out must be distinct, however many threads ask at once.
#[test]
fn captures_opened_at_the_same_time_use_different_files() {
    const THREADS: usize = 16;
    const NAMES_PER_THREAD: usize = 2000;

    let barrier = std::sync::Barrier::new(THREADS);
    let names: Vec<std::path::PathBuf> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..THREADS)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    (0..NAMES_PER_THREAD)
                        .map(|_| capture_path())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect()
    });

    let distinct: std::collections::HashSet<_> = names.iter().collect();
    assert_eq!(
        distinct.len(),
        names.len(),
        "capture_path handed the same file name to more than one caller"
    );
}
