//! Low-overhead memory observation and unload policy for a web-view player.
//!
//! * [`snapshot`] measures a process tree once, in bytes. It is a blocking call
//!   that starts no threads and no commands and only reads other processes.
//! * [`Watchdog`] is a pure state machine: feed it an [`Observation`] about every
//!   30 seconds and act on the returned [`Action`]. It never kills anything.
//!
//! ```no_run
//! use player_memory::{snapshot, Action, Observation, Playback, SnapshotOptions, Watchdog};
//!
//! let clock = std::time::Instant::now();
//! let mut watchdog = Watchdog::default();
//! // Every 30 s, from a timer the application already owns:
//! let memory = snapshot(std::process::id(), &SnapshotOptions::default()).ok();
//! let action = watchdog.tick(&Observation {
//!     now: clock.elapsed(),
//!     visible: false,
//!     playback: Playback::Paused,
//!     sign_in_active: false,
//!     memory_bytes: memory.map(|m| m.footprint_bytes),
//! });
//! if let Action::AllowUnload(reason) = action {
//!     println!("the web view may be destroyed now: {reason:?}");
//! }
//! ```
//!
//! # What `footprint_bytes` means
//!
//! | OS | Per-process source | Shared pages |
//! |---|---|---|
//! | Linux | `Pss + SwapPss` (`smaps_rollup`) | split between all their users |
//! | Linux fallback | `RssAnon + VmSwap` (`status`) | file/shmem pages omitted |
//! | Windows | private commit (`PrivateUsage`) | omitted |
//! | macOS | `ri_phys_footprint` | mostly omitted, see [`Method`] |
//!
//! Values are comparable over time on one OS, not between operating systems.

#![warn(missing_docs)]
#![cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    allow(dead_code)
)]

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod platform {
    use crate::{SnapshotError, SnapshotOptions, TreeSnapshot};
    pub(crate) fn snapshot(_: u32, _: &SnapshotOptions) -> Result<TreeSnapshot, SnapshotError> {
        Err(SnapshotError::Unsupported)
    }
}

mod watchdog;

use std::{collections::HashSet, fmt, io};

pub use watchdog::{Action, Observation, Playback, UnloadReason, Watchdog, WatchdogConfig};

/// What to include in a [`snapshot`] besides the descendants of the root.
#[derive(Debug, Clone, Copy)]
pub struct SnapshotOptions<'a> {
    /// Extra roots that belong to the player but are not its descendants, such as
    /// a web process started by a system service. Missing PIDs are ignored and
    /// overlaps are counted once. Pass fresh PIDs: the OS may reuse old ones.
    pub related_pids: &'a [u32],
    /// Also estimate GPU memory (Linux only; costs one `readlink` per open file).
    pub gpu: bool,
}

impl Default for SnapshotOptions<'_> {
    fn default() -> Self {
        Self {
            related_pids: &[],
            gpu: true,
        }
    }
}

/// How [`ProcessMemory::footprint_bytes`] was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Method {
    /// Linux `Pss + SwapPss`. Summing over processes does not double count.
    Proportional,
    /// Linux `RssAnon + VmSwap`, used when `smaps_rollup` is unreadable. Omits file
    /// and shared memory; copy-on-write pages still shared after `fork` are counted
    /// in every process that maps them.
    Anonymous,
    /// Windows private commit, including pages that are paged out. Shared sections
    /// are omitted; committed but never touched memory is included.
    PrivateCommit,
    /// macOS physical footprint, the "Memory" column of Activity Monitor, including
    /// compressed pages. Clean file pages are omitted; anonymous memory explicitly
    /// shared between processes may be charged to more than one of them.
    PhysicalFootprint,
}

/// Memory of one live process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessMemory {
    /// Process ID.
    pub pid: u32,
    /// Parent process ID as reported by the OS.
    pub parent_pid: u32,
    /// Short executable name (the kernel truncates it on Linux and macOS).
    pub name: String,
    /// Memory attributed to this process; see [`Method`].
    pub footprint_bytes: u64,
    /// Resident memory mapped by no other process (USS), if the OS reports it.
    /// Swapped-out pages are not included.
    pub unique_bytes: Option<u64>,
    /// Source of `footprint_bytes`.
    pub method: Method,
}

/// GPU buffers of the tree according to Linux DRM `fdinfo`.
///
/// Kept apart from [`TreeSnapshot::footprint_bytes`] on purpose: on integrated GPUs
/// these buffers may be the same RAM that the footprint already covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GpuMemory {
    /// Buffers used by a single DRM client only, summed over distinct clients.
    pub exclusive_bytes: u64,
    /// Lower bound for buffers shared between clients: the largest amount reported
    /// by one client. A sum would count the same buffer repeatedly.
    pub shared_bytes: u64,
    /// Number of distinct DRM clients; duplicated file descriptors count once.
    pub clients: u32,
    /// Some process did not let us look at its file descriptors.
    pub partial: bool,
}

/// Memory of a process tree at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeSnapshot {
    /// The root that was asked for.
    pub root_pid: u32,
    /// Measured processes without duplicates, root first.
    pub processes: Vec<ProcessMemory>,
    /// Sum of all `footprint_bytes`; the number to show and to feed the watchdog.
    pub footprint_bytes: u64,
    /// Sum of all `unique_bytes`, or `None` if any process did not report it.
    pub unique_bytes: Option<u64>,
    /// GPU estimate, or `None` if unavailable. Never part of `footprint_bytes`.
    pub gpu: Option<GpuMemory>,
    /// Exited processes in the tree that were not reaped yet. They hold no memory.
    pub zombies: u32,
    /// Live processes in the tree whose memory could not be read.
    pub unmeasured: u32,
}

impl TreeSnapshot {
    /// True if the total omits something: a process was unreadable or measured by
    /// the [`Method::Anonymous`] fallback.
    pub fn is_partial(&self) -> bool {
        self.unmeasured > 0 || self.processes.iter().any(|p| p.method == Method::Anonymous)
    }
}

/// Why a [`snapshot`] could not be taken.
#[derive(Debug)]
#[non_exhaustive]
pub enum SnapshotError {
    /// The root process does not exist, has exited, or is not accessible.
    RootNotFound(u32),
    /// The process list could not be read.
    Io(io::Error),
    /// No implementation for this operating system.
    Unsupported,
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootNotFound(pid) => write!(f, "process {pid} is not running or not accessible"),
            Self::Io(error) => write!(f, "cannot list processes: {error}"),
            Self::Unsupported => f.write_str("memory snapshots are not supported on this OS"),
        }
    }
}

impl std::error::Error for SnapshotError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for SnapshotError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Measures `root_pid`, its descendants and [`SnapshotOptions::related_pids`].
///
/// The result is not atomic: processes are read one after another. Those that exit
/// meanwhile are left out. Creation times guard against reused PIDs, except on Windows
/// for the instant between listing the processes and opening them.
///
/// The call blocks for a few milliseconds and walks page tables of large processes,
/// so prefer calling it only while memory is displayed and for watchdog ticks.
pub fn snapshot(
    root_pid: u32,
    options: &SnapshotOptions<'_>,
) -> Result<TreeSnapshot, SnapshotError> {
    platform::snapshot(root_pid, options)
}

/// One row of the OS process table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    pid: u32,
    parent: u32,
    /// Creation time in OS units, comparable within one table.
    started: u64,
    zombie: bool,
}

/// Outcome of measuring one process.
enum Measured {
    Memory(ProcessMemory),
    Gone,
    Unreadable,
}

/// Selects the roots and their descendants, each once, breadth first.
///
/// A child must not be older than its parent: Windows keeps the PID of a dead parent,
/// which may since have been given to an unrelated process.
fn select_tree(table: &[Entry], root: u32, related: &[u32]) -> Vec<Entry> {
    let mut seen = HashSet::new();
    let mut tree: Vec<Entry> = std::iter::once(&root)
        .chain(related)
        .filter_map(|pid| table.iter().find(|e| e.pid == *pid))
        .filter(|e| seen.insert(e.pid))
        .copied()
        .collect();
    let mut next = 0;
    while let Some(&parent) = tree.get(next) {
        next += 1;
        tree.extend(table.iter().filter(|e| {
            e.parent == parent.pid && e.started >= parent.started && seen.insert(e.pid)
        }));
    }
    tree
}

/// Measures the selected processes and sums them up.
fn measure_tree(
    root_pid: u32,
    tree: &[Entry],
    mut measure: impl FnMut(&Entry) -> Measured,
) -> Result<TreeSnapshot, SnapshotError> {
    let mut result = TreeSnapshot {
        root_pid,
        processes: Vec::with_capacity(tree.len()),
        footprint_bytes: 0,
        unique_bytes: Some(0),
        gpu: None,
        zombies: 0,
        unmeasured: 0,
    };
    let mut root_alive = false;
    for entry in tree {
        if entry.zombie {
            result.zombies += 1;
            continue;
        }
        match measure(entry) {
            Measured::Memory(process) => {
                result.footprint_bytes = result
                    .footprint_bytes
                    .saturating_add(process.footprint_bytes);
                result.unique_bytes = result
                    .unique_bytes
                    .zip(process.unique_bytes)
                    .map(|(a, b)| a.saturating_add(b));
                result.processes.push(process);
            }
            Measured::Unreadable => {
                result.unmeasured += 1;
                result.unique_bytes = None;
            }
            Measured::Gone => continue,
        }
        root_alive |= entry.pid == root_pid;
    }
    if root_alive {
        Ok(result)
    } else {
        Err(SnapshotError::RootNotFound(root_pid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(pid: u32, parent: u32, started: u64) -> Entry {
        Entry {
            pid,
            parent,
            started,
            zombie: false,
        }
    }

    fn pids(tree: &[Entry]) -> Vec<u32> {
        tree.iter().map(|e| e.pid).collect()
    }

    #[test]
    fn selects_descendants_once_even_with_overlapping_roots() {
        let table = [
            entry(1, 0, 0),
            entry(40, 30, 9),
            entry(30, 10, 8),
            entry(10, 1, 5),
            entry(20, 1, 5),
            entry(50, 1, 6),
        ];
        assert_eq!(pids(&select_tree(&table, 10, &[])), [10, 30, 40]);
        assert_eq!(
            pids(&select_tree(&table, 10, &[40, 50, 10, 999])),
            [10, 40, 50, 30]
        );
        assert!(select_tree(&table, 999, &[]).is_empty());
    }

    #[test]
    fn rejects_reused_parent_pid_and_survives_cycles() {
        // 11 names a dead process whose PID now belongs to the newer 10.
        let table = [entry(10, 11, 5), entry(11, 10, 3), entry(12, 10, 5)];
        assert_eq!(pids(&select_tree(&table, 10, &[])), [10, 12]);
        let cycle = [entry(1, 2, 0), entry(2, 1, 0), entry(3, 3, 0)];
        assert_eq!(pids(&select_tree(&cycle, 1, &[])), [1, 2]);
        assert_eq!(pids(&select_tree(&cycle, 3, &[])), [3]);
    }

    #[test]
    fn missing_values_make_totals_honest() {
        let memory = |pid, unique| {
            Measured::Memory(ProcessMemory {
                pid,
                parent_pid: 1,
                name: String::new(),
                footprint_bytes: 100,
                unique_bytes: unique,
                method: Method::PrivateCommit,
            })
        };
        let tree = [entry(1, 0, 0), entry(2, 1, 0), entry(3, 1, 0)];
        let total = measure_tree(1, &tree, |e| match e.pid {
            3 => Measured::Gone,
            pid => memory(pid, Some(40)),
        })
        .unwrap();
        assert_eq!((total.footprint_bytes, total.unique_bytes), (200, Some(80)));
        assert!(!total.is_partial());

        let total = measure_tree(1, &tree, |e| match e.pid {
            3 => Measured::Unreadable,
            pid => memory(pid, Some(40)),
        })
        .unwrap();
        assert_eq!((total.unmeasured, total.unique_bytes), (1, None));
        assert!(total.is_partial());

        let gone = measure_tree(1, &tree, |e| match e.pid {
            1 => Measured::Gone,
            pid => memory(pid, None),
        });
        assert!(matches!(gone, Err(SnapshotError::RootNotFound(1))));
    }
}
