//! Checks against the real OS, limited to processes started by the test itself.

use player_memory::{snapshot, SnapshotOptions};

#[test]
fn measures_own_allocation() {
    const SIZE: usize = 64 << 20;
    let options = SnapshotOptions {
        gpu: false,
        ..Default::default()
    };
    let own = |tree: &player_memory::TreeSnapshot| tree.processes[0].footprint_bytes;
    let before = snapshot(std::process::id(), &options).unwrap();
    let block = std::hint::black_box(vec![1u8; SIZE]);
    let after = snapshot(std::process::id(), &options).unwrap();
    drop(block);

    assert_eq!(after.processes[0].pid, std::process::id());
    let grown = own(&after).saturating_sub(own(&before));
    assert!(
        (SIZE as u64 * 9 / 10..SIZE as u64 * 5 / 4).contains(&grown),
        "grew by {grown}"
    );
    if let Some(unique) = after.processes[0].unique_bytes {
        assert!(unique <= own(&after));
    }
}

#[cfg(unix)]
#[test]
fn follows_children_and_reports_an_exited_root() {
    use player_memory::SnapshotError;
    use std::process::{Command, Stdio};

    // Closing stdin ends the whole tree, so nothing is left behind.
    let mut shell = Command::new("sh")
        .args(["-c", "echo ready | cat; cat | cat; :"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let pid = shell.id();
    let options = SnapshotOptions::default();
    let mut names = Vec::new();
    for _ in 0..500 {
        let tree = snapshot(pid, &options).unwrap();
        names = tree.processes.into_iter().map(|p| p.name).collect();
        if names.iter().filter(|n| *n == "cat").count() == 2 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(names.len(), 3, "{names:?}");

    drop(shell.stdin.take());
    // Not reaped yet, so the root turns into a zombie before it disappears.
    let gone = (0..500).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(10));
        matches!(snapshot(pid, &options), Err(SnapshotError::RootNotFound(p)) if p == pid)
    });
    shell.wait().unwrap();
    assert!(gone);
}
