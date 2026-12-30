//! One artwork worker, one waiting request, no in-memory history.
//! Only the approved image hosts are contacted and redirects are disabled.
use crate::{Message, Sender, settings::atomic_write};
use anyhow::{Context, Result, ensure};
use image::{ImageFormat, ImageReader, Limits};
use riff_protocol::{Playback, is_cover_url};
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const MAX_FILES: usize = 32;
const MAX_CACHE: u64 = 20 * 1024 * 1024;
const MAX_IMAGE: u64 = 2 * 1024 * 1024;
const SIDE: u32 = 384;

struct Request {
    id: u64,
    url: Option<String>,
    notification: Option<(String, String)>,
}

pub struct Artwork(async_channel::Sender<Request>);

impl Artwork {
    pub fn new(tx: Sender) -> Result<Self> {
        let (send, receive) = async_channel::bounded::<Request>(1);
        std::thread::Builder::new()
            .name("cover-art".into())
            .spawn(move || {
                let mut replace = None;
                while let Ok(item) = receive.recv_blocking() {
                    let cover = item.url.as_deref().and_then(|url| cached(url).ok());
                    if !receive.is_empty() {
                        continue;
                    }
                    if let Some((title, artist)) = item.notification {
                        replace = notify(&title, &artist, cover.as_deref(), replace);
                    }
                    if let Some(path) = cover
                        && tx.send_blocking(Message::Cover(item.id, path)).is_err()
                    {
                        break;
                    }
                }
            })?;
        Ok(Self(send))
    }

    pub fn update(&self, id: u64, info: &Playback, show: bool) {
        let notification =
            (show && !info.title.is_empty()).then(|| (info.title.clone(), info.artist.clone()));
        let _ = self.0.force_send(Request {
            id,
            url: info.cover.clone(),
            notification,
        });
    }
}

#[cfg(target_os = "macos")]
fn notify(title: &str, artist: &str, _path: Option<&Path>, _previous: Option<u32>) -> Option<u32> {
    let _ = mac_usernotifications::Notification::new()
        .id("io.riffdesktop.nowplaying")
        .title(title)
        .message(artist)
        .send_blocking();
    None
}

#[cfg(not(target_os = "macos"))]
fn notify(title: &str, artist: &str, path: Option<&Path>, previous: Option<u32>) -> Option<u32> {
    let mut n = notify_rust::Notification::new();
    n.appname("Riff").summary(title);
    #[cfg(target_os = "linux")]
    {
        // XDG notification bodies can contain markup.
        let escaped = artist
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        n.body(&escaped).timeout(3500);
        if let Some(id) = previous {
            n.id(id);
        }
        if let Some(path) = path.and_then(Path::to_str) {
            n.icon(path);
        }
        n.show().ok().map(|handle| handle.id())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, previous);
        n.body(artist);
        let _ = n.show();
        None
    }
}

pub(crate) fn cached(url: &str) -> Result<PathBuf> {
    ensure!(is_cover_url(url), "disallowed artwork origin");
    let dir = dirs::cache_dir()
        .context("missing user cache directory")?
        .join("riff/covers");
    fs::create_dir_all(&dir)?;
    // This hash only names disposable local cover files. It is not a signature.
    let mut key = DefaultHasher::new();
    url.hash(&mut key);
    let path = dir.join(format!("{:016x}.png", key.finish()));
    if let Ok(metadata) = path.symlink_metadata()
        && metadata.is_file()
        && metadata.len() < MAX_IMAGE
    {
        fs::File::open(&path)?.set_modified(SystemTime::now())?;
        return Ok(path);
    }
    let agent = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(7)))
        .max_idle_connections(0)
        .build()
        .new_agent();
    let mut response = agent.get(url).call()?;
    ensure!(response.status() == 200, "unexpected image response");
    let data = response
        .body_mut()
        .with_config()
        .limit(MAX_IMAGE)
        .read_to_vec()?;
    let thumbnail = resize(&data)?;
    static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    atomic_write(&path, &thumbnail)?;
    trim(&dir)?;
    Ok(path)
}

fn resize(bytes: &[u8]) -> Result<Vec<u8>> {
    ensure!(bytes.len() as u64 <= MAX_IMAGE, "cover too large");
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    ensure!(
        matches!(
            reader.format(),
            Some(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP)
        ),
        "unsupported image"
    );
    let mut limits = Limits::default();
    limits.max_image_width = Some(1600);
    limits.max_image_height = Some(1600);
    limits.max_alloc = Some(16 << 20);
    reader.limits(limits);
    let image = reader.decode()?.thumbnail(SIDE, SIDE);
    let mut output = Cursor::new(Vec::new());
    image.write_to(&mut output, ImageFormat::Png)?;
    Ok(output.into_inner())
}

fn trim(dir: &Path) -> Result<()> {
    let mut files = vec![];
    let mut total = 0u64;
    for entry in fs::read_dir(dir)?.flatten() {
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".png")) else {
            continue;
        };
        if id.len() != 16 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        total = total.saturating_add(meta.len());
        files.push((meta.modified()?, entry.path(), meta.len()));
    }
    let mut count = files.len();
    files.sort_unstable_by_key(|row| row.0);
    for (_, path, len) in files {
        if count <= MAX_FILES && total <= MAX_CACHE {
            break;
        }
        fs::remove_file(path)?;
        total = total.saturating_sub(len);
        count -= 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restricted_inputs_and_dimensions() {
        assert!(cached("file:///tmp/cover.png").is_err());
        assert!(cached("https://example.com/image.jpg").is_err());
        assert!(resize(b"not an image").is_err());
        let icon = resize(include_bytes!("../packaging/linux/riff.png")).unwrap();
        let image = image::load_from_memory(&icon).unwrap();
        assert!(image.width() <= SIDE && image.height() <= SIDE);
    }

    #[test]
    fn bounds_both_file_count_and_bytes_without_touching_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let sentinel = dir.path().join("unrelated.png");
        fs::write(&sentinel, b"keep").unwrap();
        for n in 0..50 {
            fs::File::create(dir.path().join(format!("{n:016x}.png")))
                .unwrap()
                .set_len(1024)
                .unwrap();
        }
        trim(dir.path()).unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), MAX_FILES + 1);
        for n in 50..90 {
            fs::File::create(dir.path().join(format!("{n:016x}.png")))
                .unwrap()
                .set_len(1 << 20)
                .unwrap();
        }
        trim(dir.path()).unwrap();
        let bytes = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.metadata().unwrap().len())
            .sum::<u64>();
        assert!(bytes <= MAX_CACHE + 4);
        assert_eq!(fs::read(sentinel).unwrap(), b"keep");
    }
}
