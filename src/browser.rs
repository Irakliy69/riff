//! System-browser authentication via Deezer's official desktop callback (`deezer://autolog/…`).
//! No browser extension is ever required, and the browser tab can be closed right after login.
use anyhow::Result;

#[cfg(target_os = "linux")]
fn escape_desktop_exec(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 8);
    for ch in path.chars() {
        if matches!(ch, '"' | '`' | '$' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[cfg(target_os = "linux")]
pub fn register_url_handler() {
    use crate::settings::atomic_write;
    use std::path::Path;
    use std::process::{Command, Stdio};

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(exe_str) = exe
        .to_str()
        .filter(|s| exe.is_absolute() && exe.is_file() && !s.chars().any(char::is_control))
    else {
        return;
    };
    if let Some(apps_dir) = dirs::data_local_dir().map(|d| d.join("applications")) {
        // Remove any legacy NoDisplay handler so xdg-desktop-portal (Snap/Flatpak browsers)
        // never hides Riff from custom URI scheme dispatch.
        let _ = std::fs::remove_file(apps_dir.join("riff-deezer-handler.desktop"));
        let system_packaged = exe == Path::new("/usr/lib/riff/riff")
            && Path::new("/usr/share/applications/riff.desktop").is_file();
        if !system_packaged && std::fs::create_dir_all(&apps_dir).is_ok() {
            let desktop_path = apps_dir.join("riff.desktop");
            let content = format!(
                "[Desktop Entry]\n\
                 Type=Application\n\
                 Name=Riff\n\
                 GenericName=Deezer desktop player\n\
                 GenericName[ru]=Плеер для Deezer\n\
                 Icon=riff\n\
                 Terminal=false\n\
                 StartupWMClass=riff\n\
                 Categories=AudioVideo;Audio;Player;\n\
                 Exec=\"{}\" %u\n\
                 MimeType=x-scheme-handler/deezer;\n",
                escape_desktop_exec(exe_str)
            );
            let unchanged = std::fs::read(&desktop_path)
                .ok()
                .is_some_and(|existing| existing == content.as_bytes());
            if !unchanged {
                let _ = atomic_write(&desktop_path, content.as_bytes());
            }
        }
        let _ = Command::new("update-desktop-database")
            .arg(&apps_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let status = Command::new("xdg-mime")
        .args(["default", "riff.desktop", "x-scheme-handler/deezer"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    riff_protocol::diag_log(
        "browser",
        &format!(
            "register_url_handler exe={exe_str} xdg_mime_ok={}",
            status.is_ok_and(|s| s.success())
        ),
    );
}

#[cfg(windows)]
pub fn register_url_handler() {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(exe_str) = exe.to_str().filter(|s| {
        exe.is_absolute() && exe.is_file() && !s.contains('"') && !s.chars().any(char::is_control)
    }) else {
        return;
    };
    let command_value = format!("\"{exe_str}\" \"%1\"");
    let entries: [&[&str]; 3] = [
        &[
            "add",
            r"HKCU\Software\Classes\deezer",
            "/ve",
            "/d",
            "URL:Deezer Protocol",
            "/f",
        ],
        &[
            "add",
            r"HKCU\Software\Classes\deezer",
            "/v",
            "URL Protocol",
            "/d",
            "",
            "/f",
        ],
        &[
            "add",
            r"HKCU\Software\Classes\deezer\shell\open\command",
            "/ve",
            "/d",
            &command_value,
            "/f",
        ],
    ];
    for args in entries {
        let _ = Command::new("reg")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
}

#[cfg(target_os = "macos")]
pub fn register_url_handler() {}

#[cfg(target_os = "macos")]
pub fn install_apple_url_handler(tx: crate::Sender) {
    use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send, rc::Retained, sel};
    use objc2_foundation::{
        MainThreadMarker, NSAppleEventDescriptor, NSAppleEventManager, NSObject, NSObjectProtocol,
        NSString,
    };

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "RiffAppleUrlHandler"]
        #[ivars = crate::Sender]
        struct UrlHandler;

        unsafe impl NSObjectProtocol for UrlHandler {}

        impl UrlHandler {
            #[unsafe(method(handleGetURLEvent:withReplyEvent:))]
            fn handle_url(
                &self,
                event: &NSAppleEventDescriptor,
                _reply: &NSAppleEventDescriptor,
            ) {
                const DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
                unsafe {
                    let param: Option<Retained<NSAppleEventDescriptor>> =
                        msg_send![event, paramDescriptorForKeyword: DIRECT_OBJECT];
                    if let Some(desc) = param {
                        let value: Option<Retained<NSString>> = msg_send![&desc, stringValue];
                        if let Some(raw) = value {
                            let _ = self.ivars().try_send(crate::Message::Auth(raw.to_string()));
                        }
                    }
                }
            }
        }
    );

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let handler: Retained<UrlHandler> =
        unsafe { msg_send![super(mtm.alloc::<UrlHandler>().set_ivars(tx)), init] };
    const INTERNET_EVENT: u32 = u32::from_be_bytes(*b"GURL");
    unsafe {
        let manager = NSAppleEventManager::sharedAppleEventManager();
        let _: () = msg_send![
            &manager,
            setEventHandler: &*handler,
            andSelector: sel!(handleGetURLEvent:withReplyEvent:),
            forEventClass: INTERNET_EVENT,
            andEventID: INTERNET_EVENT,
        ];
    }
    // `NSAppleEventManager` keeps an unretained reference to its event handler.
    std::mem::forget(handler);
}

pub fn open_login() -> Result<()> {
    register_url_handler();
    let res = open::that_detached(riff_protocol::DESKTOP_LOGIN)
        .map_err(|_| anyhow::anyhow!("could not open default browser"));
    riff_protocol::diag_log("browser", &format!("open_login ok={}", res.is_ok()));
    res
}

pub fn clear_web_profile() {
    if let Some(data) = dirs::data_local_dir() {
        let _ = std::fs::remove_dir_all(data.join("riff/web"));
        let _ = std::fs::remove_dir_all(data.join("riff/Riff Link"));
    }
    if let Some(cache) = dirs::cache_dir() {
        let _ = std::fs::remove_dir_all(cache.join("riff/web"));
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_exec_escapes_special_characters() {
        assert_eq!(
            super::escape_desktop_exec(r#"/opt/my "riff"/$bin`1`"#),
            r#"/opt/my \"riff\"/\$bin\`1\`"#
        );
    }
}
