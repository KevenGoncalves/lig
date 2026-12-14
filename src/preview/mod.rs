//! Asynchronous file previews. Only the session adapter knows about completion state.
pub(crate) mod config;
mod content;
mod external;
mod graphics;
pub(crate) mod layout;
pub(crate) mod menu;
pub(crate) mod mouse;
mod routing {
    //! Extension routing for external preview providers.
    use std::path::Path;

    use super::config::{Config, Engine};
    use super::{content::Text, graphics::Graphics};

    #[derive(Debug)]
    pub enum Content {
        Text(Text),
        Graphics(Graphics),
    }

    impl Content {
        pub fn weight(&self) -> usize {
            match self {
                Self::Text(text) => text.weight(),
                Self::Graphics(image) => {
                    image.bytes.capacity() + image.kitty_ids.capacity() * std::mem::size_of::<u32>()
                }
            }
        }

        pub fn lines(&self) -> usize {
            match self {
                Self::Text(text) => text.lines.len(),
                Self::Graphics(image) => usize::from(image.height),
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Category {
        Text,
        Image,
        Archive,
        Media,
        Directory,
    }

    pub fn extension(path: &Path) -> String {
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
        const COMPOUND: &[&str] = &[
            "tar.gz", "tar.bz2", "tar.xz", "tar.lzma", "tar.lz", "tar.zst", "tar.lz4", "tar.z", "cpio.gz", "cpio.bz2",
            "cpio.xz", "cpio.zst",
        ];
        COMPOUND
            .iter()
            .find(|ext| name.strip_suffix(**ext).is_some_and(|base| base.ends_with('.')))
            .map(|ext| (*ext).to_owned())
            .unwrap_or_else(|| path.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase())
    }

    pub fn category(ext: &str, directory: bool) -> Category {
        if directory {
            return Category::Directory;
        }
        if matches!(
            ext,
            "png"
                | "jpg"
                | "jpeg"
                | "jpe"
                | "jfif"
                | "gif"
                | "webp"
                | "bmp"
                | "tiff"
                | "svg"
                | "ico"
                | "avif"
                | "heic"
                | "heif"
        ) {
            Category::Image
        } else if matches!(
            ext,
            "zip"
                | "zipx"
                | "tar"
                | "tgz"
                | "tbz"
                | "tbz2"
                | "txz"
                | "tlz"
                | "tzst"
                | "tlz4"
                | "tz"
                | "gz"
                | "7z"
                | "rar"
                | "xz"
                | "bz2"
                | "zst"
                | "zstd"
                | "lz4"
                | "lz"
                | "lzma"
                | "z"
                | "cpio"
                | "cab"
                | "iso"
                | "xar"
                | "pkg"
                | "lha"
                | "lzh"
                | "deb"
                | "ar"
                | "rpm"
                | "dmg"
                | "wim"
                | "tar.gz"
                | "tar.bz2"
                | "tar.xz"
                | "tar.lzma"
                | "tar.lz"
                | "tar.zst"
                | "tar.lz4"
                | "tar.z"
                | "cpio.gz"
                | "cpio.bz2"
                | "cpio.xz"
                | "cpio.zst"
        ) {
            Category::Archive
        } else if matches!(
            ext,
            "mp4"
                | "m4v"
                | "mov"
                | "mkv"
                | "mk3d"
                | "webm"
                | "avi"
                | "mts"
                | "m2ts"
                | "mpg"
                | "mpeg"
                | "3gp"
                | "3g2"
                | "flv"
                | "wmv"
                | "asf"
                | "mp3"
                | "mp2"
                | "m4a"
                | "m4b"
                | "aac"
                | "flac"
                | "wav"
                | "wave"
                | "aiff"
                | "aif"
                | "aifc"
                | "ogg"
                | "oga"
                | "ogv"
                | "opus"
                | "ac3"
                | "eac3"
                | "wma"
                | "alac"
                | "ape"
                | "mka"
        ) {
            Category::Media
        } else {
            Category::Text
        }
    }

    pub fn engine<'a>(config: &'a Config, ext: &str, category: Category) -> &'a Engine {
        config.rules.get(ext).or_else(|| ext.rsplit_once('.').and_then(|(_, ext)| config.rules.get(ext))).unwrap_or(
            match category {
                Category::Text => &config.text,
                Category::Image => &config.image,
                Category::Archive => &config.archive,
                Category::Media => &config.media,
                Category::Directory => &config.directory,
            },
        )
    }
}

pub(crate) mod render;
pub(crate) mod target;

use std::collections::VecDeque;
use std::fs::Metadata;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, Sender};

pub use config::Config;
use config::{Backend, Output};
pub(crate) use routing::Content;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub(crate) path: PathBuf,
    pub(crate) cwd: PathBuf,
    pub(crate) search_path: Option<String>,
    pub(crate) viewport: (u16, u16),
    pub(crate) classify_only: bool,
    pub(crate) git_mode: Option<&'static str>,
}

impl Request {
    pub(crate) fn same_source(&self, other: &Self) -> bool {
        self.path == other.path
            && self.cwd == other.cwd
            && self.search_path == other.search_path
            && self.git_mode == other.git_mode
    }
}

#[derive(Debug)]
pub struct Document {
    pub(crate) content: Content,
    text_width: u16,
    pub(crate) file_text: bool,
    pub(crate) height_zoom: bool,
}

impl Document {
    pub(crate) fn supports_zoom(&self) -> bool {
        self.file_text
    }

    fn new(mut content: Content) -> Self {
        let text_width = match &mut content {
            Content::Text(text) => {
                text.trim_blank_tail();
                render::text_width(text)
            }
            Content::Graphics(_) => 0,
        };
        Self { content, text_width, file_text: false, height_zoom: true }
    }

    pub(crate) fn width(&self, _ui: &crate::config::Ui) -> u16 {
        match &self.content {
            Content::Graphics(image) => image.width,
            _ => self.text_width,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Key {
    path: PathBuf,
    modified: SystemTime,
    len: u64,
    viewport: (u16, u16),
    cwd: PathBuf,
    search_path: Option<String>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl Key {
    fn new(request: &Request, meta: &Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        Some(Self {
            path: request.path.clone(),
            modified: meta.modified().ok()?,
            len: meta.len(),
            viewport: request.viewport,
            cwd: request.cwd.clone(),
            search_path: request.search_path.clone(),
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}

const CACHE_BUDGET: usize = 16 * 1024 * 1024;

struct CacheEntry {
    key: Key,
    document: Arc<Document>,
    weight: usize,
    expires: Option<Instant>,
}

struct Cache {
    items: VecDeque<CacheEntry>,
    bytes: usize,
    limit: usize,
}

impl Cache {
    fn new(limit: usize) -> Self {
        Self { items: VecDeque::new(), bytes: 0, limit }
    }

    fn get(&mut self, key: &Key) -> Option<Arc<Document>> {
        let index = self.items.iter().position(|entry| &entry.key == key)?;
        let entry = self.items.remove(index).unwrap();
        if entry.expires.is_some_and(|expires| expires <= Instant::now()) {
            self.bytes -= entry.weight;
            return None;
        }
        let document = entry.document.clone();
        self.items.push_front(entry);
        Some(document)
    }

    fn insert(&mut self, key: Key, document: Arc<Document>, expires: Option<Instant>) {
        let weight = document.content.weight() + 512;
        if self.limit == 0 || weight > CACHE_BUDGET {
            return;
        }
        while self.items.len() >= self.limit || self.bytes + weight > CACHE_BUDGET {
            self.bytes -= self.items.pop_back().unwrap().weight;
        }
        self.items.push_front(CacheEntry { key, document, weight, expires });
        self.bytes += weight;
    }
}

type Job = (u64, Request);

pub struct Worker {
    jobs: Sender<Job>,
    discard: Receiver<Job>,
    generation: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn start(config: Config, ready: impl Fn(u64, Arc<Document>) + Send + 'static) -> std::io::Result<Self> {
        let (jobs, rx) = crossbeam_channel::bounded::<Job>(1);
        let discard = rx.clone();
        let generation = Arc::new(AtomicU64::new(0));
        let current = generation.clone();
        let thread = std::thread::Builder::new().name("lig-preview".into()).spawn(move || {
            let mut cache = Cache::new(config.cache_entries);
            while let Ok((id, request)) = rx.recv() {
                let cancelled = || current.load(Ordering::Acquire) != id;
                if cancelled() {
                    continue;
                }
                let document = load(&request, &config, &mut cache, &cancelled);
                if !cancelled() {
                    ready(id, document);
                }
            }
        })?;
        Ok(Self { jobs, discard, generation, thread: Some(thread) })
    }

    pub fn request(&self, request: Request) -> u64 {
        let id = self.cancel();
        // Only the latest job waits; the currently running one observes the generation change.
        let _ = self.jobs.try_send((id, request));
        id
    }

    pub fn cancel(&self) -> u64 {
        let id = self.generation.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let _ = self.discard.try_recv();
        id
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel();
        let (closed, _) = crossbeam_channel::bounded(0);
        drop(std::mem::replace(&mut self.jobs, closed));
        // Give an external child time to be reaped. A stuck filesystem must not hold up shell exit.
        let deadline = Instant::now() + Duration::from_millis(100);
        if let Some(thread) = self.thread.take() {
            while !thread.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
    }
}

fn load(request: &Request, config: &Config, cache: &mut Cache, cancelled: &dyn Fn() -> bool) -> Arc<Document> {
    let plain = |text| Arc::new(Document::new(Content::Text(content::Text::plain(text, config.text.max_lines))));
    let git = request.git_mode.is_some();
    let (meta, key) = if git {
        // A staged deletion may have no file on disk. A diff depends on more than file metadata.
        (None, None)
    } else {
        let Ok(meta) = request.path.metadata() else {
            return plain("Preview unavailable");
        };
        if !(meta.is_file() || meta.is_dir()) {
            return plain("External preview unavailable");
        }
        let key = Key::new(request, &meta);
        (Some(meta), key)
    };
    if let Some(cached) = key.as_ref().and_then(|key| cache.get(key)) {
        return cached;
    }

    let directory = meta.is_some_and(|meta| meta.is_dir());
    let ext = if directory { String::new() } else { routing::extension(&request.path) };
    let category = routing::category(&ext, directory);
    let engine = if git { &config.git } else { routing::engine(config, &ext, category) };
    let file_text = (git || category == routing::Category::Text) && engine.output != Output::Graphics;
    if request.classify_only {
        let mut document = Document::new(Content::Text(content::Text::plain("", 1)));
        document.file_text = file_text;
        return Arc::new(document);
    }
    if cancelled() {
        return plain("");
    }

    let result = if engine.backend == Backend::Native {
        Err(anyhow::anyhow!("no external preview provider configured"))
    } else {
        let (width, height) = if engine.output == Output::Graphics {
            (request.viewport.0.saturating_sub(1).max(1), request.viewport.1.saturating_sub(1).max(1))
        } else {
            request.viewport
        };
        let args = external::Arguments {
            file: &request.path,
            cwd: &request.cwd,
            search_path: request.search_path.as_deref(),
            width,
            height,
            extension: &ext,
            git_mode: request.git_mode,
            max_lines: engine.max_lines,
            force_symbols: false,
        };
        let run = |arguments: &external::Arguments<'_>| {
            external::command(engine, arguments).and_then(|command| {
                let limit = if engine.output == Output::Graphics && !arguments.force_symbols {
                    config.graphics_max_bytes
                } else {
                    config.max_bytes
                };
                let timeout = Duration::from_millis(config.timeout_ms);
                let raw = external::run(command, None, limit, timeout, cancelled)?;
                if raw.is_empty() || engine.formatter.is_empty() {
                    return Ok(raw);
                }
                let formatted = external::command_from_argv(&engine.formatter, arguments)
                    .and_then(|command| external::run(command, Some(&raw), limit, timeout, cancelled));
                Ok(formatted.ok().filter(|bytes| !bytes.is_empty()).unwrap_or(raw))
            })
        };
        let decode = |bytes: Vec<u8>| {
            if git && bytes.is_empty() {
                return Ok(Content::Text(content::Text::plain("No changes to preview", engine.max_lines)));
            }
            let content = match engine.output {
                Output::Plain | Output::Ansi => {
                    content::external(&bytes, engine.max_lines, engine.output == Output::Ansi).map(Content::Text)
                }
                Output::Graphics => graphics::extract(&bytes, width, height)
                    .map(Content::Graphics)
                    .or_else(|| content::external(&bytes, engine.max_lines, true).map(Content::Text)),
            };
            content.ok_or_else(|| anyhow::anyhow!("no usable preview output"))
        };
        let run_and_decode = |arguments: &external::Arguments<'_>| run(arguments).and_then(decode);
        run_and_decode(&args).or_else(|first| {
            if engine.output != Output::Graphics || cancelled() {
                Err(first)
            } else {
                run_and_decode(&external::Arguments { force_symbols: true, ..args })
            }
        })
    };

    let document = match result {
        Ok(content) => {
            let mut document = Document::new(content);
            document.file_text = file_text;
            document.height_zoom = !file_text;
            Arc::new(document)
        }
        Err(error) if !cancelled() => {
            crate::log(&format!("external preview unavailable: {error}"));
            plain("External preview unavailable")
        }
        Err(_) => plain(""),
    };
    if !cancelled()
        && let Some(key) = key
    {
        let expires = if directory {
            Some(Instant::now() + Duration::from_secs(2))
        } else {
            Some(Instant::now() + Duration::from_secs(5))
        };
        cache.insert(key, document.clone(), expires);
    }
    document
}

#[cfg(test)]
mod tests;
