//! `/proc` implementation. No dependencies, no writes.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read},
    os::unix::ffi::OsStrExt,
    path::Path,
};

use crate::{
    measure_tree, select_tree, Entry, GpuMemory, Measured, Method, ProcessMemory, SnapshotError,
    SnapshotOptions, TreeSnapshot,
};

pub(crate) fn snapshot(
    root: u32,
    options: &SnapshotOptions<'_>,
) -> Result<TreeSnapshot, SnapshotError> {
    snapshot_at(Path::new("/proc"), root, options)
}

fn snapshot_at(
    proc_dir: &Path,
    root: u32,
    options: &SnapshotOptions<'_>,
) -> Result<TreeSnapshot, SnapshotError> {
    let mut buffer = Vec::with_capacity(4096);
    let mut table = Vec::with_capacity(512);
    for item in fs::read_dir(proc_dir)? {
        let name = item?.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        // A failure means that the process has just exited.
        if let Some((entry, _)) = read_stat(proc_dir, pid, &mut buffer) {
            table.push(entry);
        }
    }

    let tree = select_tree(&table, root, options.related_pids);
    let mut gpu = GpuTotals::default();
    let mut result = measure_tree(root, &tree, |entry| {
        let dir = proc_dir.join(entry.pid.to_string());
        let memory = read_memory(&dir, &mut buffer);
        // Read `stat` again: the PID may have been reused since the table was built.
        let name = match read_stat(proc_dir, entry.pid, &mut buffer) {
            Some((now, name)) if now.started == entry.started && !now.zombie => name,
            _ => return Measured::Gone,
        };
        let Some((footprint_bytes, unique_bytes, method)) = memory else {
            return Measured::Unreadable;
        };
        if options.gpu {
            gpu.add_process(&dir, &mut buffer);
        }
        Measured::Memory(ProcessMemory {
            pid: entry.pid,
            parent_pid: entry.parent,
            name,
            footprint_bytes,
            unique_bytes,
            method,
        })
    })?;
    result.gpu = gpu.finish();
    Ok(result)
}

/// Replaces `buffer` with the file contents and returns them.
fn read<'a>(path: &Path, buffer: &'a mut Vec<u8>) -> io::Result<&'a [u8]> {
    buffer.clear();
    File::open(path)?.read_to_end(buffer)?;
    Ok(buffer)
}

fn read_stat(proc_dir: &Path, pid: u32, buffer: &mut Vec<u8>) -> Option<(Entry, String)> {
    parse_stat(
        pid,
        read(&proc_dir.join(format!("{pid}/stat")), buffer).ok()?,
    )
}

/// The name may contain spaces, parentheses and arbitrary bytes, so split at the
/// last `)`.
fn parse_stat(pid: u32, stat: &[u8]) -> Option<(Entry, String)> {
    let open = stat.iter().position(|b| *b == b'(')?;
    let close = stat.iter().rposition(|b| *b == b')')?;
    let name = String::from_utf8_lossy(stat.get(open + 1..close)?).into_owned();
    let mut fields = std::str::from_utf8(&stat[close + 1..])
        .ok()?
        .split_ascii_whitespace();
    let state = fields.next()?;
    let parent = fields.next()?.parse().ok()?;
    // `starttime` is field 22; the state was field 3 and the parent field 4.
    let started = fields.nth(17)?.parse().ok()?;
    let entry = Entry {
        pid,
        parent,
        started,
        zombie: matches!(state, "Z" | "X" | "x"),
    };
    Some((entry, name))
}

/// Yields `key: value [unit]` lines with the value in bytes.
fn sizes(text: &[u8]) -> impl Iterator<Item = (&str, u64)> {
    text.split(|b| *b == b'\n').filter_map(|line| {
        let (key, value) = std::str::from_utf8(line).ok()?.split_once(':')?;
        let mut parts = value.split_ascii_whitespace();
        let number: u64 = parts.next()?.parse().ok()?;
        let scale = match parts.next() {
            None => 1,
            Some("kB" | "KiB") => 1 << 10,
            Some("MiB") => 1 << 20,
            Some("GiB") => 1 << 30,
            Some(_) => return None,
        };
        Some((key, number.saturating_mul(scale)))
    })
}

/// Footprint, USS and method; `None` if unreadable or the process has no memory map.
fn read_memory(dir: &Path, buffer: &mut Vec<u8>) -> Option<(u64, Option<u64>, Method)> {
    if let Ok(text) = read(&dir.join("smaps_rollup"), buffer) {
        let (mut footprint, mut unique, mut found) = (0u64, 0u64, false);
        for (key, bytes) in sizes(text) {
            match key {
                "Pss" => {
                    footprint += bytes;
                    found = true;
                }
                "SwapPss" => footprint += bytes,
                "Private_Clean" | "Private_Dirty" => unique += bytes,
                // The kernel leaves huge TLB pages out of Pss.
                "Private_Hugetlb" => {
                    footprint += bytes;
                    unique += bytes;
                }
                _ => {}
            }
        }
        if found {
            return Some((footprint, Some(unique), Method::Proportional));
        }
    }
    // Sandboxed (non-dumpable) processes hide `smaps_rollup`, but not `status`.
    let text = read(&dir.join("status"), buffer).ok()?;
    let (mut anonymous, mut swap) = (None, 0);
    for (key, bytes) in sizes(text) {
        match key {
            "RssAnon" => anonymous = Some(bytes),
            "VmSwap" => swap = bytes,
            _ => {}
        }
    }
    Some((anonymous? + swap, None, Method::Anonymous))
}

#[derive(Default)]
struct GpuTotals {
    /// `(device, client id)` to `(exclusive, shared)` bytes.
    clients: BTreeMap<(String, u64), (u64, u64)>,
    partial: bool,
}

impl GpuTotals {
    fn add_process(&mut self, dir: &Path, buffer: &mut Vec<u8>) {
        let Ok(files) = fs::read_dir(dir.join("fd")) else {
            self.partial = true;
            return;
        };
        for file in files.flatten() {
            let is_drm = fs::read_link(file.path())
                .is_ok_and(|t| t.as_os_str().as_bytes().windows(5).any(|w| w == b"/dri/"));
            if !is_drm {
                continue;
            }
            let Ok(text) = read(&dir.join("fdinfo").join(file.file_name()), buffer) else {
                continue;
            };
            if let Some((client, usage)) = parse_fdinfo(text) {
                self.clients.insert(client, usage);
            }
        }
    }

    fn finish(self) -> Option<GpuMemory> {
        if self.clients.is_empty() {
            return None;
        }
        let mut gpu = GpuMemory {
            clients: self.clients.len() as u32,
            partial: self.partial,
            ..GpuMemory::default()
        };
        for (exclusive, shared) in self.clients.into_values() {
            gpu.exclusive_bytes = gpu.exclusive_bytes.saturating_add(exclusive);
            gpu.shared_bytes = gpu.shared_bytes.max(shared);
        }
        Some(gpu)
    }
}

/// Parses the format of the kernel's `Documentation/gpu/drm-usage-stats.rst`.
/// Returns `None` without a client id (nothing to deduplicate by) or memory data.
fn parse_fdinfo(text: &[u8]) -> Option<((String, u64), (u64, u64))> {
    let value = |wanted: &str| {
        text.split(|b| *b == b'\n').find_map(|line| {
            let (key, value) = std::str::from_utf8(line).ok()?.split_once(':')?;
            (key == wanted).then(|| value.trim())
        })
    };
    let client = value("drm-client-id")?.parse().ok()?;
    let device = value("drm-pdev").or_else(|| value("drm-driver"))?;

    // Region to resident, legacy resident, total and shared sizes.
    let mut regions: BTreeMap<&str, [Option<u64>; 4]> = BTreeMap::new();
    for (key, bytes) in sizes(text) {
        let kinds = ["drm-resident-", "drm-memory-", "drm-total-", "drm-shared-"];
        for (index, prefix) in kinds.into_iter().enumerate() {
            match key.strip_prefix(prefix) {
                // `drm-total-cycles-<engine>` is a busy counter, not memory.
                Some(region) if !region.starts_with("cycles") => {
                    regions.entry(region).or_default()[index] = Some(bytes);
                }
                _ => {}
            }
        }
    }
    if regions.is_empty() {
        return None;
    }
    let (mut exclusive, mut shared_sum) = (0u64, 0u64);
    for [resident, legacy, total, shared] in regions.into_values() {
        let used = resident.or(legacy).or(total).unwrap_or(0);
        // `shared` covers evicted buffers too, so it may exceed what is resident.
        let shared = shared.unwrap_or(0).min(used);
        exclusive = exclusive.saturating_add(used - shared);
        shared_sum = shared_sum.saturating_add(shared);
    }
    Some(((device.to_owned(), client), (exclusive, shared_sum)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::symlink,
        path::PathBuf,
        sync::atomic::{AtomicU32, Ordering},
    };

    /// A synthetic `/proc`, removed on drop.
    struct FakeProc(PathBuf);

    impl FakeProc {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "player-memory-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, pid: u32, file: &str, text: &str) {
            let path = self.0.join(pid.to_string()).join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn process(&self, pid: u32, parent: u32, state: char) {
            let zeros = "0 ".repeat(17);
            self.write(
                pid,
                "stat",
                &format!("{pid} (web) {state} {parent} {zeros}{pid} 0\n"),
            );
        }

        fn rollup(&self, pid: u32, pss: u32, swap: u32, private: u32) {
            self.write(
                pid,
                "smaps_rollup",
                &format!(
                    "1000-2000 ---p 00000000 00:00 0 [rollup]\nRss: 999999 kB\nPss: {pss} kB\n\
                     Pss_Anon: 7 kB\nPrivate_Clean: 1 kB\nPrivate_Dirty: {private} kB\n\
                     Private_Hugetlb: 0 kB\nSwap: 888 kB\nSwapPss: {swap} kB\n"
                ),
            );
        }

        fn drm(&self, pid: u32, fd: u32, text: &str) {
            self.write(pid, &format!("fdinfo/{fd}"), text);
            let dir = self.0.join(format!("{pid}/fd"));
            fs::create_dir_all(&dir).unwrap();
            symlink("/dev/dri/renderD128", dir.join(fd.to_string())).unwrap();
        }

        fn snapshot(&self, root: u32) -> Result<TreeSnapshot, SnapshotError> {
            snapshot_at(&self.0, root, &SnapshotOptions::default())
        }
    }

    impl Drop for FakeProc {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sums_pss_and_swap_pss_and_ignores_zombies_and_strangers() {
        let proc = FakeProc::new();
        for (pid, parent, state) in [
            (10, 1, 'S'),
            (11, 10, 'R'),
            (12, 11, 'Z'),
            (13, 12, 'S'),
            (99, 1, 'S'),
        ] {
            proc.process(pid, parent, state);
        }
        proc.rollup(10, 100, 5, 60);
        proc.rollup(11, 200, 0, 150);
        proc.rollup(13, 50, 0, 20);
        proc.rollup(99, 5000, 0, 5000);
        fs::create_dir(proc.0.join("self")).unwrap();

        let tree = proc.snapshot(10).unwrap();
        let pids: Vec<_> = tree.processes.iter().map(|p| p.pid).collect();
        assert_eq!(pids, [10, 11, 13]);
        assert_eq!(tree.footprint_bytes, 355 * 1024);
        assert_eq!(tree.unique_bytes, Some(233 * 1024));
        assert_eq!((tree.zombies, tree.unmeasured), (1, 0));
        assert_eq!(tree.gpu, None);
        assert!(!tree.is_partial());
        assert!(matches!(
            proc.snapshot(12),
            Err(SnapshotError::RootNotFound(12))
        ));
        assert!(matches!(
            proc.snapshot(77),
            Err(SnapshotError::RootNotFound(77))
        ));
    }

    #[test]
    fn falls_back_to_anonymous_memory_and_reports_unreadable() {
        let proc = FakeProc::new();
        for pid in [10, 11, 12] {
            proc.process(pid, if pid == 10 { 1 } else { 10 }, 'S');
        }
        proc.rollup(10, 100, 0, 50);
        proc.write(
            11,
            "status",
            "Name:\tweb\nVmRSS:\t 900 kB\nRssAnon:\t 300 kB\nRssFile:\t 600 kB\nVmSwap:\t 20 kB\n",
        );
        let tree = proc.snapshot(10).unwrap();
        assert_eq!(tree.footprint_bytes, 420 * 1024);
        assert_eq!(tree.unique_bytes, None);
        assert_eq!(tree.processes[1].method, Method::Anonymous);
        assert_eq!(tree.unmeasured, 1);
        assert!(tree.is_partial());
    }

    #[test]
    fn parses_hostile_process_names() {
        let tail = format!("S 7 {}4242 0", "0 ".repeat(17));
        let mut stat = b"5 (a) R 1 (\xff b)) ".to_vec();
        stat.extend_from_slice(tail.as_bytes());
        let (entry, name) = parse_stat(5, &stat).unwrap();
        assert_eq!(
            (entry.parent, entry.started, entry.zombie),
            (7, 4242, false)
        );
        assert_eq!(name, "a) R 1 (\u{fffd} b)");
        for bad in [&b""[..], b"5 (x", b")(", b"5 (x) S", b"5 (x) S 1 0"] {
            assert!(parse_stat(5, bad).is_none());
        }
    }

    #[test]
    fn gpu_clients_are_counted_once_across_fds_and_processes() {
        let client = |id: u32, vram: u32, shared: u32| {
            format!(
                "pos:\t0\ndrm-driver:\tamdgpu\ndrm-client-id:\t{id}\ndrm-pdev:\t0000:03:00.0\n\
                 drm-memory-vram:\t{vram} KiB\ndrm-shared-vram:\t{shared} KiB\n"
            )
        };
        let proc = FakeProc::new();
        proc.process(10, 1, 'S');
        proc.process(11, 10, 'S');
        proc.rollup(10, 100, 0, 50);
        proc.rollup(11, 100, 0, 50);
        proc.drm(10, 3, &client(1, 1000, 400));
        proc.drm(10, 4, &client(1, 1000, 400));
        proc.drm(11, 9, &client(1, 1000, 400));
        proc.drm(11, 5, &client(2, 500, 300));

        let tree = proc.snapshot(10).unwrap();
        assert_eq!(tree.footprint_bytes, 200 * 1024);
        assert_eq!(
            tree.gpu,
            Some(GpuMemory {
                exclusive_bytes: 800 * 1024,
                shared_bytes: 400 * 1024,
                clients: 2,
                partial: false,
            })
        );
        let options = SnapshotOptions {
            gpu: false,
            ..Default::default()
        };
        assert_eq!(snapshot_at(&proc.0, 10, &options).unwrap().gpu, None);
    }

    #[test]
    fn fdinfo_prefers_resident_and_skips_engine_counters() {
        let text = b"drm-driver: xe\ndrm-client-id: 7\ndrm-total-cycles-rcs: 123456789\n\
            drm-engine-render: 55 ns\ndrm-total-system: 8 MiB\ndrm-resident-system: 2 MiB\n\
            drm-shared-system: 5 MiB\ndrm-total-stolen: 4096\n";
        let (client, usage) = parse_fdinfo(text).unwrap();
        assert_eq!(client, ("xe".to_owned(), 7));
        assert_eq!(usage, (4096, 2 << 20));
        assert!(parse_fdinfo(b"drm-driver: x\ndrm-memory-vram: 1 KiB\n").is_none());
        assert!(parse_fdinfo(b"drm-driver: x\ndrm-client-id: 1\n").is_none());
    }
}
