//! `libproc` implementation.

use std::{
    ffi::{c_char, c_int, c_void},
    io,
    mem::{size_of, transmute, zeroed},
    ptr::null_mut,
};

use crate::{
    measure_tree, select_tree, Entry, Measured, Method, ProcessMemory, SnapshotError,
    SnapshotOptions, TreeSnapshot,
};

pub(crate) fn snapshot(
    root: u32,
    options: &SnapshotOptions<'_>,
) -> Result<TreeSnapshot, SnapshotError> {
    let table: Vec<Entry> = all_pids()?
        .into_iter()
        .filter_map(|pid| Some(process_info(pid)?.0))
        .collect();

    // WKWebView content processes are XPC services started by launchd, not children.
    let mut related = options.related_pids.to_vec();
    if let Some(responsible_pid) = responsibility_lookup() {
        related.extend(
            table
                .iter()
                .filter(|e| e.parent == 1 && e.pid != root)
                // SAFETY: the function takes and returns a plain PID.
                .filter(|e| unsafe { responsible_pid(e.pid as c_int) } == root as c_int)
                .map(|e| e.pid),
        );
    }

    let tree = select_tree(&table, root, &related);
    measure_tree(root, &tree, |entry| {
        let footprint = physical_footprint(entry.pid);
        // Look again: the PID may have been reused since the table was built.
        let name = match process_info(entry.pid) {
            Some((now, name)) if now.started == entry.started && !now.zombie => name,
            _ => return Measured::Gone,
        };
        match footprint {
            Some(footprint_bytes) => Measured::Memory(ProcessMemory {
                pid: entry.pid,
                parent_pid: entry.parent,
                name,
                footprint_bytes,
                unique_bytes: None,
                method: Method::PhysicalFootprint,
            }),
            None => Measured::Unreadable,
        }
    })
}

fn all_pids() -> io::Result<Vec<u32>> {
    // SAFETY: a null buffer asks for the number of processes.
    let count = unsafe { libc::proc_listallpids(null_mut(), 0) };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    // Leave room for processes started between the two calls.
    let mut pids = vec![0u32; count as usize + 64];
    let bytes = (pids.len() * size_of::<u32>()) as c_int;
    // SAFETY: the buffer is writable for `bytes` bytes.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast::<c_void>(), bytes) };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    pids.truncate(count as usize);
    Ok(pids)
}

fn process_info(pid: u32) -> Option<(Entry, String)> {
    let size = size_of::<libc::proc_bsdinfo>() as c_int;
    // SAFETY: `proc_bsdinfo` is plain data, valid when zeroed, and the kernel writes
    // at most `size` bytes into it.
    let (info, written) = unsafe {
        let mut info: libc::proc_bsdinfo = zeroed();
        let buffer = raw_mut(&mut info).cast::<c_void>();
        let written = libc::proc_pidinfo(pid as c_int, libc::PROC_PIDTBSDINFO, 0, buffer, size);
        (info, written)
    };
    if written != size {
        return None;
    }
    let entry = Entry {
        pid,
        parent: info.pbi_ppid,
        started: info
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec),
        zombie: info.pbi_status == libc::SZOMB,
    };
    let mut name = text(&info.pbi_name);
    if name.is_empty() {
        name = text(&info.pbi_comm);
    }
    Some((entry, name))
}

fn physical_footprint(pid: u32) -> Option<u64> {
    // SAFETY: `RUSAGE_INFO_V0` fills exactly one `rusage_info_v0`, which is plain data.
    unsafe {
        let mut usage: libc::rusage_info_v0 = zeroed();
        let buffer = raw_mut(&mut usage).cast::<libc::rusage_info_t>();
        (libc::proc_pid_rusage(pid as c_int, libc::RUSAGE_INFO_V0, buffer) == 0)
            .then_some(usage.ri_phys_footprint)
    }
}

fn raw_mut<T>(value: &mut T) -> *mut T {
    value
}

fn text(chars: &[c_char]) -> String {
    let bytes: Vec<u8> = chars
        .iter()
        .map(|c| *c as u8)
        .take_while(|b| *b != 0)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

type ResponsiblePid = unsafe extern "C" fn(c_int) -> c_int;

/// The mapping used by Activity Monitor. It is undocumented, hence looked up at run
/// time; without it only real descendants and `related_pids` are measured.
fn responsibility_lookup() -> Option<ResponsiblePid> {
    // SAFETY: the name is NUL-terminated, and the symbol, if present, has this type.
    unsafe {
        let symbol = libc::dlsym(
            libc::RTLD_DEFAULT,
            c"responsibility_get_pid_responsible_for_pid".as_ptr(),
        );
        (!symbol.is_null()).then(|| transmute::<*mut c_void, ResponsiblePid>(symbol))
    }
}
