//! One artwork worker, one waiting request, no in-memory history.
//! Only the approved image hosts are contacted and redirects are disabled.
use crate::{Message, Sender, settings::atomic_write};
use anyhow::{Context, Result, ensure};
use image::{ImageFormat, ImageReader, Limits};
use riff_protocol::{Playback, is_cover_url};
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};
use unicode_segmentation::UnicodeSegmentation;

const MAX_FILES: usize = 32;
const MAX_CACHE: u64 = 20 * 1024 * 1024;
const MAX_IMAGE: u64 = 2 * 1024 * 1024;
const SIDE: u32 = 384;

struct Request {
    id: u64,
    url: Option<String>,
    local: Option<PathBuf>,
    notification: Option<(Weak<()>, String, String)>,
}

pub struct Artwork {
    send: async_channel::Sender<Request>,
    pending: Option<Arc<()>>,
}

/// Keep system banners on one line per field without splitting a grapheme.
pub fn caption(raw: &str) -> String {
    const LIMIT: usize = 54;
    let line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut pieces = line.grapheme_indices(true).skip(LIMIT - 1);
    if let Some((end, _)) = pieces.next()
        && pieces.next().is_some()
    {
        return format!("{}…", line[..end].trim_end());
    }
    line
}

impl Artwork {
    pub fn new(tx: Sender) -> Result<Self> {
        let (send, receive) = async_channel::bounded::<Request>(1);
        std::thread::Builder::new()
            .name("cover-art".into())
            .spawn(move || {
                let mut replace = None;
                while let Ok(item) = receive.recv_blocking() {
                    let cover = match item.local {
                        Some(path) => local_cover(&path).ok(),
                        None => item.url.as_deref().and_then(|url| cached(url).ok()),
                    };
                    if !receive.is_empty() {
                        continue;
                    }
                    if let Some((token, title, artist)) = item.notification
                        && token.upgrade().is_some()
                    {
                        replace = notify(&title, &artist, cover.as_deref(), replace);
                    }
                    if let Some(path) = cover
                        && tx.send_blocking(Message::Cover(item.id, path)).is_err()
                    {
                        break;
                    }
                }
            })?;
        Ok(Self {
            send,
            pending: None,
        })
    }

    // The window may reopen, the track may change or playback may be paused
    // while the worker is downloading a cover. Do not send an obsolete banner.
    pub fn cancel_notification(&mut self) {
        self.pending = None;
    }

    pub fn update(&mut self, id: u64, info: &Playback, show: bool, local: Option<PathBuf>) {
        self.pending = (show && !info.title.trim().is_empty()).then(|| Arc::new(()));
        let notification = self.pending.as_ref().map(|token| {
            (
                Arc::downgrade(token),
                caption(&info.title),
                caption(&info.artist),
            )
        });
        let _ = self.send.force_send(Request {
            id,
            url: info.cover.clone(),
            local,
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
    cache_image(url, || {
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
        resize(&data)
    })
}

pub(crate) fn local_cover(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_absolute()
            && path
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("flac")),
        "expected FLAC"
    );
    let meta = path.metadata()?;
    ensure!(meta.is_file(), "not a file");
    cache_image(&(path, meta.len(), meta.modified()?), || {
        let mut input = fs::File::open(path)?;
        let bytes = picture(&mut input).context("no embedded cover")?;
        resize(&bytes)
    })
}

// FLAC metadata type 6, PICTURE. Never follow a link stored in a picture
// (MIME "-->"), and never search other files in the album's directory.
fn picture(input: &mut (impl Read + Seek)) -> Option<Vec<u8>> {
    let mut header = [0; 4];
    input.read_exact(&mut header).ok()?;
    if &header != b"fLaC" {
        return None;
    }
    let mut other = None;
    for _ in 0..64 {
        input.read_exact(&mut header).ok()?;
        let [kind, a, b, c] = header;
        let len = u32::from_be_bytes([0, a, b, c]);
        let end = input.stream_position().ok()?.checked_add(u64::from(len))?;
        if end > 32 << 20 {
            return None;
        }
        if kind & 0x7f == 6 && u64::from(len) <= MAX_IMAGE + 4096 {
            let mut block = vec![0; len as usize];
            input.read_exact(&mut block).ok()?;
            if let Some((front, bytes)) = picture_bytes(&block) {
                if front {
                    return Some(bytes.to_vec());
                }
                other.get_or_insert_with(|| bytes.to_vec());
            }
        } else {
            input.seek(SeekFrom::Start(end)).ok()?;
        }
        if kind & 0x80 != 0 {
            break;
        }
    }
    other
}

fn picture_bytes(mut data: &[u8]) -> Option<(bool, &[u8])> {
    fn number(data: &mut &[u8]) -> Option<u32> {
        let (bytes, rest) = data.split_at_checked(4)?;
        *data = rest;
        Some(u32::from_be_bytes(bytes.try_into().ok()?))
    }
    let kind = number(&mut data)?;
    let mime_len = number(&mut data)? as usize;
    let (mime, rest) = data.split_at_checked(mime_len)?;
    if !matches!(kind, 0 | 3) || mime == b"-->" {
        return None;
    }
    data = rest;
    let description = number(&mut data)? as usize;
    data = data.get(description.checked_add(16)?..)?; // width, height, depth and palette size
    let size = number(&mut data)? as usize;
    (size > 0 && size == data.len() && size as u64 <= MAX_IMAGE).then_some((kind == 3, data))
}

fn cache_image(
    key_data: &(impl Hash + ?Sized),
    create: impl FnOnce() -> Result<Vec<u8>>,
) -> Result<PathBuf> {
    let dir = dirs::cache_dir()
        .context("missing user cache directory")?
        .join("riff/covers");
    fs::create_dir_all(&dir)?;
    // This hash only names disposable local cover files. It is not a signature.
    let mut key = DefaultHasher::new();
    key_data.hash(&mut key);
    let path = dir.join(format!("{:016x}.png", key.finish()));
    if let Ok(metadata) = path.symlink_metadata()
        && metadata.is_file()
        && metadata.len() < MAX_IMAGE
    {
        fs::File::open(&path)?.set_modified(SystemTime::now())?;
        return Ok(path);
    }
    let thumbnail = create()?;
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
    fn single_line_captions_keep_emoji_and_combining_marks() {
        assert_eq!(caption("  Артист\n\tи  гость  "), "Артист и гость");
        let part = "🏳️‍🌈а\u{301}".repeat(27);
        assert_eq!(caption(&part), part);
        let truncated = caption(&format!("{part}д"));
        assert_eq!(truncated.graphemes(true).count(), 54);
        assert!(truncated.ends_with("🏳️‍🌈…"));
    }

    #[test]
    fn returning_to_riff_cancels_pending_notifications() {
        let (send, receive) = async_channel::bounded(1);
        let mut art = Artwork {
            send,
            pending: None,
        };
        let info = Playback {
            title: "Трек".into(),
            ..Playback::default()
        };
        art.update(1, &info, true, None);
        let (first, _, _) = receive.try_recv().unwrap().notification.unwrap();
        assert!(first.upgrade().is_some());
        art.update(2, &info, true, None);
        assert!(first.upgrade().is_none());
        let (second, _, _) = receive.try_recv().unwrap().notification.unwrap();
        art.cancel_notification();
        assert!(second.upgrade().is_none());
        art.update(3, &info, false, None);
        assert!(receive.try_recv().unwrap().notification.is_none());
    }

    #[test]
    fn flac_pictures_prefer_front_covers_and_never_resolve_urls() {
        fn block(kind: u32, mime: &[u8], bytes: &[u8]) -> Vec<u8> {
            let mut data = kind.to_be_bytes().to_vec();
            data.extend((mime.len() as u32).to_be_bytes());
            data.extend(mime);
            data.extend([0; 20]);
            data.extend((bytes.len() as u32).to_be_bytes());
            data.extend(bytes);
            data
        }
        let mut flac = b"fLaC".to_vec();
        for (i, picture) in [
            block(3, b"-->", b"https://example.org/"),
            block(0, b"image/png", b"inside"),
            block(3, b"image/jpeg", b"front"),
        ]
        .into_iter()
        .enumerate()
        {
            flac.extend([if i == 2 { 0x86 } else { 6 }, 0, 0, picture.len() as u8]);
            flac.extend(picture);
        }
        assert_eq!(picture(&mut Cursor::new(&flac)).unwrap(), b"front");
        assert!(picture_bytes(&block(3, b"-->", b"file:///private")).is_none());
        assert!(picture_bytes(&block(3, b"image/png", b"truncated")[..32]).is_none());
        assert!(picture(&mut Cursor::new(b"fLaC\x86\xff\xff\xff")).is_none());
    }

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
