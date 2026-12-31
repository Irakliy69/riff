//! Trusted local browser discovery for Chrome, Edge, and Chromium.
//!
//! Standard OS installation roots are probed first in strict browser priority
//! order (Chrome, Edge, Chromium), preferring system-wide installations over
//! per-user ones. `PATH` is consulted only if no standard installation is
//! usable, and only across bounded, non-empty, local absolute directories.
//! Returned paths point directly to an executable file without shell wrappers
//! or command-line arguments.

#![forbid(unsafe_code)]
#![cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    allow(dead_code)
)]

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Maximum encoded byte length accepted for any directory or executable path.
const MAX_PATH_BYTES: usize = 4096;
/// Maximum raw `PATH` segments inspected before stopping.
const MAX_PATH_SEGMENTS: usize = 512;
/// Maximum distinct validated `PATH` directories probed on disk.
const MAX_PATH_DIRS: usize = 128;

#[cfg(target_os = "linux")]
const STANDARD_FAMILIES: &[&[&str]] = &[
    &[
        "usr/bin/google-chrome-stable",
        "usr/bin/google-chrome",
        "opt/google/chrome/google-chrome",
        "opt/google/chrome/chrome",
    ],
    &[
        "usr/bin/microsoft-edge-stable",
        "usr/bin/microsoft-edge",
        "opt/microsoft/msedge/microsoft-edge",
        "opt/microsoft/msedge/msedge",
    ],
    &["usr/bin/chromium", "usr/bin/chromium-browser"],
];

#[cfg(target_os = "macos")]
const STANDARD_FAMILIES: &[&[&str]] = &[
    &["Google Chrome.app/Contents/MacOS/Google Chrome"],
    &["Microsoft Edge.app/Contents/MacOS/Microsoft Edge"],
    &["Chromium.app/Contents/MacOS/Chromium"],
];

#[cfg(windows)]
const STANDARD_FAMILIES: &[&[&str]] = &[
    &[r"Google\Chrome\Application\chrome.exe"],
    &[r"Microsoft\Edge\Application\msedge.exe"],
    &[
        r"Chromium\Application\chrome.exe",
        r"Chromium\Application\chromium.exe",
    ],
];

#[cfg(any(target_os = "linux", target_os = "macos"))]
const PATH_FAMILIES: &[&[&str]] = &[
    &["google-chrome-stable", "google-chrome"],
    &["microsoft-edge-stable", "microsoft-edge"],
    &["chromium", "chromium-browser"],
];

#[cfg(windows)]
const PATH_FAMILIES: &[&[&str]] = &[&["chrome.exe"], &["msedge.exe"], &["chromium.exe"]];

/// Locates a trusted Chrome, Edge, or Chromium executable for the current OS.
pub(crate) fn find() -> Option<PathBuf> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        discover(
            raw_standard_roots(),
            STANDARD_FAMILIES,
            || std::env::var_os("PATH"),
            PATH_FAMILIES,
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
fn raw_standard_roots() -> Vec<PathBuf> {
    vec![PathBuf::from("/")]
}

#[cfg(target_os = "macos")]
fn raw_standard_roots() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("/Applications")];
    if let Some(home) = dirs::home_dir()
        && is_valid_abs_path(&home)
    {
        roots.push(home.join("Applications"));
    }
    roots
}

#[cfg(windows)]
fn raw_standard_roots() -> Vec<PathBuf> {
    let mut roots = Vec::with_capacity(3);
    for key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(dir) = std::env::var_os(key) {
            roots.push(PathBuf::from(dir));
        }
    }
    if let Some(local) =
        dirs::data_local_dir().or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
    {
        roots.push(local);
    }
    roots
}

fn discover(
    raw_standard_roots: impl IntoIterator<Item = PathBuf>,
    standard_families: &[&[&str]],
    path_source: impl FnOnce() -> Option<OsString>,
    path_families: &[&[&str]],
) -> Option<PathBuf> {
    let roots = sanitize_roots(raw_standard_roots, MAX_PATH_DIRS);
    if let Some(found) = find_in_valid_roots(&roots, standard_families) {
        return Some(found);
    }
    let path_var = path_source()?;
    let path_dirs = collect_path_dirs(&path_var);
    find_in_valid_roots(&path_dirs, path_families)
}

fn collect_path_dirs(path_var: &OsStr) -> Vec<PathBuf> {
    sanitize_roots(
        std::env::split_paths(path_var).take(MAX_PATH_SEGMENTS),
        MAX_PATH_DIRS,
    )
}

fn sanitize_roots(raw_roots: impl IntoIterator<Item = PathBuf>, limit: usize) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for candidate in raw_roots {
        if dirs.len() >= limit {
            break;
        }
        push_unique_valid_dir(&mut dirs, candidate, limit);
    }
    dirs
}

fn push_unique_valid_dir(dirs: &mut Vec<PathBuf>, candidate: PathBuf, limit: usize) {
    if dirs.len() >= limit || !is_valid_abs_path(&candidate) {
        return;
    }
    if dirs.iter().any(|existing| same_dir(existing, &candidate)) {
        return;
    }
    if fs::metadata(&candidate).is_ok_and(|meta| meta.is_dir()) {
        dirs.push(candidate);
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a == b || a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn find_in_valid_roots(roots: &[PathBuf], families: &[&[&str]]) -> Option<PathBuf> {
    for family in families {
        for root in roots {
            for rel in *family {
                let rel_path = Path::new(rel);
                if rel_path.is_absolute() || rel_path.has_root() {
                    continue;
                }
                let candidate = root.join(rel_path);
                if is_valid_executable(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn is_valid_executable(path: &Path) -> bool {
    if !is_valid_abs_path(path) {
        return false;
    }
    #[cfg(windows)]
    if !has_exe_extension(path) {
        return false;
    }
    fs::metadata(path).is_ok_and(|meta| is_executable_file(&meta))
}

fn is_executable_file(meta: &fs::Metadata) -> bool {
    let non_empty_file = meta.is_file() && meta.len() > 0;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        non_empty_file && (meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        non_empty_file
    }
}

#[cfg(any(windows, test))]
fn has_exe_extension(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
}

fn is_valid_abs_path(path: &Path) -> bool {
    let raw = path.as_os_str();
    if raw.is_empty() || raw.len() > MAX_PATH_BYTES || has_forbidden_chars(raw) {
        return false;
    }
    if !path.is_absolute() {
        return false;
    }
    let mut has_root = false;
    #[cfg(windows)]
    let mut has_local_disk = false;
    for component in path.components() {
        match component {
            #[cfg(windows)]
            Component::Prefix(prefix) => {
                if !matches!(
                    prefix.kind(),
                    std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)
                ) {
                    return false;
                }
                has_local_disk = true;
            }
            #[cfg(not(windows))]
            Component::Prefix(_) => return false,
            Component::RootDir => has_root = true,
            Component::Normal(_) => {}
            Component::CurDir | Component::ParentDir => return false,
        }
    }
    #[cfg(windows)]
    if !has_local_disk {
        return false;
    }
    has_root
}

fn has_forbidden_chars(raw: &OsStr) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        raw.as_bytes()
            .iter()
            .any(|&b| b < 0x20 || b == 0x7F || b == b'"')
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        raw.encode_wide()
            .any(|u| u < 0x20 || u == 0x7F || u == u16::from(b'"'))
    }
    #[cfg(not(any(unix, windows)))]
    {
        raw.to_str()
            .is_none_or(|s| s.bytes().any(|b| b < 0x20 || b == 0x7F || b == b'"'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_stub(path: &Path, content: &[u8], executable: bool) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = executable;
    }

    #[test]
    fn validates_input_paths_and_enforces_limits() {
        let temp = tempfile::tempdir().unwrap();
        assert!(is_valid_abs_path(temp.path()));
        for invalid in [
            PathBuf::new(),
            PathBuf::from("."),
            PathBuf::from("./browser"),
            PathBuf::from("relative/chrome"),
            temp.path().join("..").join("escape"),
            temp.path().join("bad\nname"),
            temp.path().join("bad\0name"),
            temp.path().join("quoted\"arg"),
            temp.path().join("a".repeat(MAX_PATH_BYTES + 1)),
        ] {
            assert!(!is_valid_abs_path(&invalid), "accepted {invalid:?}");
        }
        #[cfg(windows)]
        for untrusted in [
            r"\\attacker\share\chrome.exe",
            r"\\?\UNC\attacker\share\chrome.exe",
            r"\\.\PIPE\chrome.exe",
            r"C:chrome.exe",
            r"\chrome.exe",
        ] {
            assert!(!is_valid_abs_path(Path::new(untrusted)));
        }
        assert!(has_exe_extension(Path::new("chrome.EXE")));
        assert!(!has_exe_extension(Path::new("chrome.cmd")));
        assert!(!has_exe_extension(Path::new("chrome")));

        let valid_a = temp.path().join("bin-a");
        let valid_b = temp.path().join("bin b");
        let plain_file = temp.path().join("not-a-dir");
        fs::create_dir_all(&valid_a).unwrap();
        fs::create_dir_all(&valid_b).unwrap();
        fs::write(&plain_file, b"file").unwrap();
        let joined = std::env::join_paths([
            Path::new(""),
            Path::new("."),
            Path::new("relative"),
            &plain_file,
            &temp.path().join("missing"),
            &valid_a,
            &valid_a,
            &valid_b,
        ])
        .unwrap();
        assert_eq!(collect_path_dirs(&joined), vec![valid_a, valid_b]);

        let many: Vec<PathBuf> = (0..MAX_PATH_DIRS + 8)
            .map(|i| {
                let dir = temp.path().join(format!("d-{i}"));
                fs::create_dir(&dir).unwrap();
                dir
            })
            .collect();
        let capped = collect_path_dirs(&std::env::join_paths(&many).unwrap());
        assert_eq!(capped.len(), MAX_PATH_DIRS);
    }

    #[test]
    fn skips_broken_entries_and_accepts_valid_targets() {
        let temp = tempfile::tempdir().unwrap();
        let std_root = temp.path().join("std");
        let path_dir = temp.path().join("path");
        fs::create_dir_all(&std_root).unwrap();
        fs::create_dir_all(&path_dir).unwrap();

        // Directory masquerading as the Chrome executable (e.g. bundle dir or folder).
        fs::create_dir_all(std_root.join(STANDARD_FAMILIES[0][0])).unwrap();
        // Empty 0-byte stub at the Edge slot.
        write_stub(&std_root.join(STANDARD_FAMILIES[1][0]), b"", true);
        // Non-executable file (Unix) or broken slot at Chromium, plus broken entries in PATH.
        #[cfg(unix)]
        {
            write_stub(&std_root.join(STANDARD_FAMILIES[2][0]), b"stub", false);
            std::os::unix::fs::symlink(
                temp.path().join("nowhere"),
                path_dir.join(PATH_FAMILIES[0][0]),
            )
            .unwrap();
            let real_edge = temp.path().join("real-edge");
            write_stub(&real_edge, b"#!/bin/sh\n", true);
            let linked_edge = path_dir.join(PATH_FAMILIES[1][0]);
            std::os::unix::fs::symlink(&real_edge, &linked_edge).unwrap();
            let found = discover(
                [std_root],
                STANDARD_FAMILIES,
                || Some(path_dir.as_os_str().to_owned()),
                PATH_FAMILIES,
            );
            assert_eq!(found, Some(linked_edge));
        }
        #[cfg(windows)]
        {
            write_stub(&path_dir.join("chrome.cmd"), b"@echo off\r\n", true);
            let valid_edge = path_dir.join(PATH_FAMILIES[1][0]);
            write_stub(&valid_edge, b"MZ", true);
            let found = discover(
                [std_root],
                STANDARD_FAMILIES,
                || Some(path_dir.as_os_str().to_owned()),
                PATH_FAMILIES,
            );
            assert_eq!(found, Some(valid_edge));
        }
    }

    #[test]
    fn selects_by_stage_browser_and_root_priority() {
        let temp = tempfile::tempdir().unwrap();
        let system_root = temp.path().join("system");
        let user_root = temp.path().join("user");
        let path_first = temp.path().join("path-1");
        let path_second = temp.path().join("path-2");
        for dir in [&system_root, &user_root, &path_first, &path_second] {
            fs::create_dir_all(dir).unwrap();
        }
        let path_env = std::env::join_paths([&path_first, &path_second]).unwrap();
        let probe = || {
            discover(
                [system_root.clone(), user_root.clone()],
                STANDARD_FAMILIES,
                || Some(path_env.clone()),
                PATH_FAMILIES,
            )
        };

        assert_eq!(probe(), None);

        // PATH directory order within the same browser family.
        let p2_chromium = path_second.join(PATH_FAMILIES[2][0]);
        write_stub(&p2_chromium, b"bin", true);
        assert_eq!(probe(), Some(p2_chromium));

        let p1_chromium = path_first.join(PATH_FAMILIES[2][0]);
        write_stub(&p1_chromium, b"bin", true);
        assert_eq!(probe(), Some(p1_chromium));

        // Browser priority (Chrome > Edge > Chromium) across PATH directories.
        let p2_edge = path_second.join(PATH_FAMILIES[1][0]);
        write_stub(&p2_edge, b"bin", true);
        assert_eq!(probe(), Some(p2_edge));

        let p2_chrome = path_second.join(PATH_FAMILIES[0][0]);
        write_stub(&p2_chrome, b"bin", true);
        assert_eq!(probe(), Some(p2_chrome));

        // Standard OS roots always beat PATH, without even reading PATH.
        let user_chromium = user_root.join(STANDARD_FAMILIES[2][0]);
        write_stub(&user_chromium, b"bin", true);
        let mut path_queried = false;
        let found = discover(
            [system_root.clone(), user_root.clone()],
            STANDARD_FAMILIES,
            || {
                path_queried = true;
                Some(path_env.clone())
            },
            PATH_FAMILIES,
        );
        assert_eq!(found, Some(user_chromium));
        assert!(!path_queried);

        // System-wide root beats user-local root within the same browser family.
        let sys_chromium = system_root.join(STANDARD_FAMILIES[2][0]);
        write_stub(&sys_chromium, b"bin", true);
        assert_eq!(probe(), Some(sys_chromium));

        // Higher-priority browser in user root beats lower-priority browser in system root.
        let sys_edge = system_root.join(STANDARD_FAMILIES[1][0]);
        write_stub(&sys_edge, b"bin", true);
        assert_eq!(probe(), Some(sys_edge));

        let user_chrome = user_root.join(STANDARD_FAMILIES[0][0]);
        write_stub(&user_chrome, b"bin", true);
        assert_eq!(probe(), Some(user_chrome));

        let sys_chrome = system_root.join(STANDARD_FAMILIES[0][0]);
        write_stub(&sys_chrome, b"bin", true);
        assert_eq!(probe(), Some(sys_chrome));
    }
}
