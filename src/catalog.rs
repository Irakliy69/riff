//! Fetch public metadata and artwork off the UI thread, discarding stale work.
use crate::{Message, Sender, artwork};
use anyhow::Result;
use riff_protocol::catalog::{Page, Request};
use slint::{Color, Image, Rgb8Pixel, SharedPixelBuffer};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

pub enum ResultEvent {
    Tracks(u64, Box<Page>),
    Page(u64, Box<Result<Page, riff_catalog::Error>>),
    Image(Picture),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Slot {
    Feature,
    Card(usize),
    Row(usize),
}

struct Job {
    revision: u64,
    slot: Slot,
    address: String,
    local: Option<std::path::PathBuf>,
}

pub struct Picture {
    pub revision: u64,
    pub slot: Slot,
    pub address: String,
    pixels: image::RgbImage,
}

impl Picture {
    pub fn image(&self) -> Image {
        Image::from_rgb8(SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(
            self.pixels.as_raw(),
            self.pixels.width(),
            self.pixels.height(),
        ))
    }

    /// The hero background uses a muted colour sampled from the actual cover.
    pub fn tint(&self) -> Color {
        let mut sums = [0u64; 3];
        let mut count = 0u64;
        for px in self.pixels.pixels().step_by(53) {
            let [r, g, b] = px.0;
            let saturation = r.max(g).max(b) - r.min(g).min(b);
            let weight = 1 + u64::from(saturation / 12);
            for (sum, channel) in sums.iter_mut().zip(px.0) {
                *sum += weight * u64::from(channel);
            }
            count += weight;
        }
        let [r, g, b] = sums.map(|v| (v / count.max(1) * 55 / 100 + 22) as u8);
        Color::from_rgb_u8(r, g, b)
    }
}

pub struct Catalog {
    pages: async_channel::Sender<(u64, Request)>,
    images: async_channel::Sender<Job>,
    revision: Arc<AtomicU64>,
}

impl Catalog {
    pub fn new(tx: &Sender) -> Result<Self> {
        let (pages, receiver) = async_channel::bounded::<(u64, Request)>(1);
        let revision = Arc::new(AtomicU64::new(0));
        let current = revision.clone();
        let send = tx.clone();
        std::thread::Builder::new()
            .name("catalog".into())
            .spawn(move || {
                // Keep a small, short-lived, metadata-only in-memory cache for Back/Forward.
                let mut recent = std::collections::VecDeque::<(Request, Instant, Page)>::new();
                while let Ok((id, request)) = receiver.recv_blocking() {
                    let hit = recent.iter().find(|(q, at, _)| {
                        q == &request && at.elapsed() < Duration::from_secs(180)
                    });
                    let result = if let Some((_, _, page)) = hit {
                        Ok(page.clone())
                    } else {
                        let Some(result) = riff_catalog::load_progressive(
                            &request,
                            || current.load(Ordering::Relaxed) == id,
                            |page| {
                                let event = ResultEvent::Tracks(id, Box::new(page.clone()));
                                let _ = send.send_blocking(Message::Catalog(event));
                            },
                        ) else {
                            continue;
                        };
                        if let Ok(ref page) = result
                            && !matches!(request, Request::Profile(_))
                        {
                            if recent.len() >= 4 {
                                recent.pop_front();
                            }
                            recent.push_back((request, Instant::now(), page.clone()));
                        }
                        result
                    };
                    if send
                        .send_blocking(Message::Catalog(ResultEvent::Page(id, Box::new(result))))
                        .is_err()
                    {
                        break;
                    }
                }
            })?;
        let (images, jobs) = async_channel::bounded::<Job>(40);
        for n in 0..3 {
            let work = jobs.clone();
            let send = tx.clone();
            let current = revision.clone();
            std::thread::Builder::new()
                .name(format!("cover-{n}"))
                .spawn(move || {
                    while let Ok(job) = work.recv_blocking() {
                        if current.load(Ordering::Relaxed) != job.revision {
                            continue;
                        }
                        let source = match job.local {
                            Some(path) => artwork::local_cover(&path),
                            None => artwork::cached(&job.address),
                        };
                        let Ok(path) = source else {
                            continue;
                        };
                        if current.load(Ordering::Relaxed) != job.revision {
                            continue;
                        }
                        let Ok(reader) = image::ImageReader::open(path) else {
                            continue;
                        };
                        let mut limits = image::Limits::default();
                        limits.max_image_width = Some(512);
                        limits.max_image_height = Some(512);
                        limits.max_alloc = Some(4 << 20);
                        let mut reader = reader;
                        reader.limits(limits);
                        let Ok(decoded) = reader.decode() else {
                            continue;
                        };
                        let max = match job.slot {
                            Slot::Row(_) => 64,
                            _ => 324,
                        };
                        let pixels = if decoded.width() > max || decoded.height() > max {
                            decoded.thumbnail(max, max).to_rgb8()
                        } else {
                            decoded.to_rgb8()
                        };
                        let picture = Picture {
                            revision: job.revision,
                            slot: job.slot,
                            address: job.address,
                            pixels,
                        };
                        if current.load(Ordering::Relaxed) == job.revision
                            && send
                                .send_blocking(Message::Catalog(ResultEvent::Image(picture)))
                                .is_err()
                        {
                            break;
                        }
                    }
                })?;
        }
        Ok(Self {
            pages,
            images,
            revision,
        })
    }

    pub fn load(&self, revision: u64, request: Request) {
        let _ = self.pages.force_send((revision, request));
    }

    pub fn reset(&self, revision: u64) {
        self.revision.store(revision, Ordering::Relaxed);
    }

    pub fn picture(&self, slot: Slot, source: &str) {
        if source.is_empty() {
            return;
        }
        let _ = self.images.force_send(Job {
            revision: self.revision.load(Ordering::Relaxed),
            slot,
            address: source.to_string(),
            local: None,
        });
    }

    pub fn local_picture(&self, index: usize, key: String, path: &std::path::Path) {
        let _ = self.images.force_send(Job {
            revision: self.revision.load(Ordering::Relaxed),
            slot: Slot::Row(index),
            address: key,
            local: Some(path.into()),
        });
    }
}
