//! Tool Help and PSAPI implementation.

use std::{
    collections::HashMap,
    io,
    mem::{size_of, zeroed},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
};

use windows_sys::Win32::{
    Foundation::{FILETIME, INVALID_HANDLE_VALUE, STILL_ACTIVE},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
        ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX, PROCESS_MEMORY_COUNTERS_EX2,
        },
        Threading::{
            GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_VM_READ,
        },
    },
};

use crate::{
    measure_tree, select_tree, Entry, Measured, Method, ProcessMemory, SnapshotError,
    SnapshotOptions, TreeSnapshot,
};

pub(crate) fn snapshot(
    root: u32,
    options: &SnapshotOptions<'_>,
) -> Result<TreeSnapshot, SnapshotError> {
    let (table, mut names) = process_table()?;
    // The table has no creation times, so select by PID first, then open the few
    // candidates and select again with real times. The handles pin the PIDs.
    let mut handles = HashMap::new();
    let candidates: Vec<Entry> = select_tree(&table, root, options.related_pids)
        .into_iter()
        .filter_map(|entry| {
            let handle = open(entry.pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
            let started = creation_time(&handle)?;
            handles.insert(entry.pid, handle);
            Some(Entry { started, ..entry })
        })
        .collect();
    let tree = select_tree(&candidates, root, options.related_pids);

    measure_tree(root, &tree, |entry| {
        let Some(handle) = handles.get(&entry.pid) else {
            return Measured::Gone;
        };
        let memory = memory(handle).or_else(|| {
            // Documentation also asks for this right; current systems do not need it.
            let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ;
            open(entry.pid, access).as_ref().and_then(memory)
        });
        // Checked last: an exited process still answers, but with zeros.
        if has_exited(handle) {
            return Measured::Gone;
        }
        match memory {
            Some((footprint_bytes, unique_bytes)) => Measured::Memory(ProcessMemory {
                pid: entry.pid,
                parent_pid: entry.parent,
                name: names.remove(&entry.pid).unwrap_or_default(),
                footprint_bytes,
                unique_bytes,
                method: Method::PrivateCommit,
            }),
            None => Measured::Unreadable,
        }
    })
}

fn process_table() -> io::Result<(Vec<Entry>, HashMap<u32, String>)> {
    // SAFETY: no pointers are passed; the handle is checked and then owned.
    let list = unsafe {
        let handle = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        OwnedHandle::from_raw_handle(handle)
    };
    // SAFETY: `PROCESSENTRY32W` is plain data.
    let mut row: PROCESSENTRY32W = unsafe { zeroed() };
    row.dwSize = size_of::<PROCESSENTRY32W>() as u32;

    let (mut table, mut names) = (Vec::with_capacity(256), HashMap::with_capacity(256));
    // SAFETY: the handle is live and `row` is writable with `dwSize` set.
    let mut more = unsafe { Process32FirstW(list.as_raw_handle(), &mut row) };
    if more == 0 {
        return Err(io::Error::last_os_error());
    }
    while more != 0 {
        table.push(Entry {
            pid: row.th32ProcessID,
            parent: row.th32ParentProcessID,
            started: 0,
            // An exited process stays listed while someone holds a handle to it.
            zombie: row.cntThreads == 0,
        });
        let name = row.szExeFile.split(|c| *c == 0).next().unwrap_or_default();
        names.insert(row.th32ProcessID, String::from_utf16_lossy(name));
        // SAFETY: as above.
        more = unsafe { Process32NextW(list.as_raw_handle(), &mut row) };
    }
    Ok((table, names))
}

fn open(pid: u32, access: u32) -> Option<OwnedHandle> {
    // SAFETY: a non-null result is a new handle that we own.
    unsafe {
        let handle = OpenProcess(access, 0, pid);
        (!handle.is_null()).then(|| OwnedHandle::from_raw_handle(handle))
    }
}

fn creation_time(process: &OwnedHandle) -> Option<u64> {
    // SAFETY: the handle is live and all four outputs are writable plain data.
    unsafe {
        let [mut created, mut exited, mut kernel, mut user]: [FILETIME; 4] = zeroed();
        let ok = GetProcessTimes(
            process.as_raw_handle(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        );
        (ok != 0)
            .then(|| u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
    }
}

fn has_exited(process: &OwnedHandle) -> bool {
    let mut code = 0;
    // SAFETY: the handle is live and `code` is writable.
    let ok = unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) };
    ok != 0 && code != STILL_ACTIVE as u32
}

/// Private commit and, since Windows 10 22H2, private working set.
fn memory(process: &OwnedHandle) -> Option<(u64, Option<u64>)> {
    // SAFETY: the structures are plain data, each passed with its own size; the
    // shorter ones are prefixes of the longer ones by design of the API.
    unsafe {
        let mut info: PROCESS_MEMORY_COUNTERS_EX2 = zeroed();
        // Older systems may accept the larger size but leave the new field alone.
        info.PrivateWorkingSetSize = usize::MAX;
        for size in [
            size_of::<PROCESS_MEMORY_COUNTERS_EX2>(),
            size_of::<PROCESS_MEMORY_COUNTERS_EX>(),
        ] {
            info.cb = size as u32;
            let ok = K32GetProcessMemoryInfo(
                process.as_raw_handle(),
                (&mut info as *mut PROCESS_MEMORY_COUNTERS_EX2).cast(),
                size as u32,
            );
            if ok != 0 {
                let unique = info.PrivateWorkingSetSize;
                return Some((
                    info.PrivateUsage as u64,
                    (unique != usize::MAX).then_some(unique as u64),
                ));
            }
        }
        None
    }
}
