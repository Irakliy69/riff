use crate::discovery;
use riff_protocol::{BrowserFailure, HOME, LOGIN};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Our standard streams are the private channel to the desktop UI. Do not
/// let any browser inherit those handles when it is started on Windows.
#[cfg(windows)]
pub(crate) fn isolate_control_pipes() -> std::io::Result<()> {
    use std::{io, os::windows::io::AsRawHandle};
    use windows_sys::Win32::Foundation::{
        HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
    };
    for handle in [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ] {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            continue;
        }
        // SAFETY: the helper owns these streams throughout its lifetime.
        // This only clears the inheritance bit, leaving the stream usable.
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// This is the only browser profile the player may open. The browser manages
/// the session. Riff never imports credentials, reads the profile or attaches
/// to an existing browser. A lock spans the transition between the two runs.
pub(crate) struct Profile {
    program: PathBuf,
    directory: PathBuf,
    _lock: File,
    #[cfg(unix)]
    short_temp: Option<tempfile::TempDir>,
    #[cfg(feature = "ui-test")]
    fixture_port: Option<u16>,
}

// Chromium creates a Unix socket under TMPDIR. Long user or sandbox paths
// can exhaust sockaddr_un before the browser even shows its first window.
#[cfg(unix)]
pub(crate) fn socket_directory(temp: &Path) -> std::io::Result<Option<tempfile::TempDir>> {
    // macOS may expand /var to /private/var before adding the browser's
    // own per-instance directory and socket name.
    if temp.as_os_str().len() <= 36 {
        return Ok(None);
    }
    tempfile::Builder::new()
        .prefix("riff-")
        .tempdir_in("/tmp")
        .map(Some)
}

fn private_directory(path: &Path) -> std::io::Result<()> {
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    match builder.create(path) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    let metadata = path.symlink_metadata()?;
    if !metadata.file_type().is_dir() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

fn acquire(root: &Path) -> std::io::Result<(PathBuf, File)> {
    if !root.is_absolute() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    fs::create_dir_all(root)?;
    let parent = root.join("riff");
    private_directory(&parent)?;
    let folder = parent.join("browser");
    private_directory(&folder)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(folder.join("instance.lock"))?;
    lock.try_lock()?;
    let directory = folder.join("Deezer");
    private_directory(&directory)?;
    Ok((directory, lock))
}

impl Profile {
    pub(crate) fn open() -> Result<Self, BrowserFailure> {
        #[cfg(feature = "ui-test")]
        let test_browser = std::env::var_os("RIFF_TEST_BROWSER")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && p.is_file());
        #[cfg(not(feature = "ui-test"))]
        let test_browser: Option<PathBuf> = None;
        let program = test_browser
            .or_else(discovery::find)
            .ok_or(BrowserFailure::Missing)?;
        let root = dirs::data_local_dir().ok_or(BrowserFailure::Unavailable)?;
        let (directory, lock) = acquire(&root).map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                BrowserFailure::Busy
            } else {
                BrowserFailure::Unavailable
            }
        })?;
        Ok(Self {
            program,
            directory,
            _lock: lock,
            #[cfg(unix)]
            short_temp: socket_directory(&std::env::temp_dir())
                .map_err(|_| BrowserFailure::Unavailable)?,
            #[cfg(feature = "ui-test")]
            fixture_port: std::env::var("RIFF_TEST_PORT")
                .ok()
                .and_then(|v| v.parse::<u16>().ok())
                .filter(|p| *p >= 1024),
        })
    }

    fn base(&self) -> Command {
        let mut command = Command::new(&self.program);
        let mut profile = std::ffi::OsString::from("--user-data-dir=");
        profile.push(&self.directory);
        command
            .arg(profile)
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-mode",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        if let Some(temp) = &self.short_temp {
            command.env("TMPDIR", temp.path());
        }
        #[cfg(feature = "ui-test")]
        if self.fixture_port.is_some() {
            command.args(["--disable-background-networking", "--mute-audio"]);
        }
        command
    }

    /// The sign-in window is an ordinary browser. In particular it has no
    /// developer connection, code injection, login automation or extension.
    pub(crate) fn sign_in(&self) -> Command {
        let mut command = self.base();
        let address = self.address(LOGIN);
        command.arg("--new-window").arg(address);
        command
    }

    pub(crate) fn player(&self) -> Command {
        let mut command = self.base();
        // Keep the music window responsive when the native UI is visible.
        command.args([
            "--disable-background-timer-throttling",
            "--autoplay-policy=no-user-gesture-required",
        ]);
        command
    }

    pub(crate) fn home(&self) -> String {
        self.address(HOME)
    }

    pub(crate) fn is_player(&self, url: &str) -> bool {
        #[cfg(feature = "ui-test")]
        if let Some(port) = self.fixture_port {
            return url.starts_with(&format!("http://127.0.0.1:{port}/en/"));
        }
        riff_protocol::is_player_url(url)
    }

    pub(crate) fn address(&self, canonical: &str) -> String {
        #[cfg(feature = "ui-test")]
        if let Some(port) = self.fixture_port {
            if canonical == LOGIN {
                return format!("http://127.0.0.1:{port}/sign-in");
            }
            if let Some(path) = canonical.strip_prefix("https://www.deezer.com/") {
                return format!("http://127.0.0.1:{port}/{path}");
            }
        }
        canonical.to_owned()
    }

    pub(crate) fn script(&self, source: String) -> String {
        #[cfg(feature = "ui-test")]
        if let Some(port) = self.fixture_port {
            return source
                .replace(
                    "https://www.deezer.com",
                    &format!("http://127.0.0.1:{port}"),
                )
                .replace("https://deezer.com", &format!("http://127.0.0.1:{port}"));
        }
        source
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn separate_directory_and_exclusive_handoff() {
        let temp = tempfile::tempdir().unwrap();
        let (dir, first) = acquire(temp.path()).unwrap();
        assert_eq!(dir, temp.path().join("riff/browser/Deezer"));
        assert_eq!(
            acquire(temp.path()).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(first);
        let (directory, lock) = acquire(temp.path()).unwrap();
        let profile = Profile {
            directory,
            _lock: lock,
            #[cfg(unix)]
            short_temp: None,
            program: temp.path().join("browser"),
            #[cfg(feature = "ui-test")]
            fixture_port: None,
        };
        let login = profile.sign_in();
        assert_eq!(login.get_args().last(), Some(std::ffi::OsStr::new(LOGIN)));
        assert!(login.get_args().all(|arg| {
            let value = arg.to_string_lossy();
            !["debugging", "extension", "automation", "sandbox", "app="]
                .iter()
                .any(|k| value.contains(k))
        }));
        assert!(
            login
                .get_args()
                .next()
                .unwrap()
                .to_string_lossy()
                .starts_with("--user-data-dir=")
        );
        assert!(acquire(Path::new(".")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn long_temporary_paths_get_an_isolated_socket_directory() {
        assert!(socket_directory(Path::new("/tmp")).unwrap().is_none());
        let folders = Path::new("/var/folders/ab/123456789012345678901234/T");
        assert!(socket_directory(folders).unwrap().is_some());
        let short = socket_directory(&Path::new("/tmp").join("ю".repeat(50)))
            .unwrap()
            .unwrap();
        let dir = short.path().to_owned();
        assert!(dir.as_os_str().len() < 48);
        assert!(dir.is_dir());
        drop(short);
        assert!(!dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_profiles_are_never_used() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("riff/browser")).unwrap();
        std::os::unix::fs::symlink(other.path(), root.path().join("riff/browser/Deezer")).unwrap();
        assert!(acquire(root.path()).is_err());
        assert_eq!(fs::read_dir(other.path()).unwrap().count(), 0);
    }
}
