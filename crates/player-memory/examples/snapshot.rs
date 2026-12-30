//! Prints the memory of a process tree: `snapshot [PID [RELATED_PID...]]`.

use std::time::Instant;

use player_memory::{snapshot, SnapshotOptions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pids = std::env::args()
        .skip(1)
        .map(|arg| arg.parse())
        .collect::<Result<Vec<u32>, _>>()?;
    let root = pids.first().copied().unwrap_or_else(std::process::id);
    let options = SnapshotOptions {
        related_pids: pids.get(1..).unwrap_or_default(),
        ..Default::default()
    };

    let started = Instant::now();
    let tree = snapshot(root, &options)?;
    let elapsed = started.elapsed();
    for p in &tree.processes {
        println!(
            "{:>8} {:>8} {:>12} {:>12} {:?} {}",
            p.pid,
            p.parent_pid,
            p.footprint_bytes,
            p.unique_bytes.map_or("-".into(), |b| b.to_string()),
            p.method,
            p.name
        );
    }
    println!(
        "footprint={} unique={:?} gpu={:?} zombies={} unmeasured={} partial={} in {elapsed:?}",
        tree.footprint_bytes,
        tree.unique_bytes,
        tree.gpu,
        tree.zombies,
        tree.unmeasured,
        tree.is_partial()
    );
    Ok(())
}
