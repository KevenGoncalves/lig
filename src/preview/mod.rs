//! Asynchronous file previews. Only the session adapter knows about completion state.
pub(crate) mod config;
mod content;
mod external;
pub(crate) mod layout;
pub(crate) mod menu;
pub(crate) mod mouse;
mod plain;
pub(crate) mod render;
pub(crate) mod target;

use std::collections::VecDeque;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, Sender};

pub use config::Config;
use config::{Output, Provider};
use content::Text;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub(crate) path: PathBuf,
    pub(crate) cwd: PathBuf,
    pub(crate) search_path: Option<String>,
    pub(crate) viewport: (u16, u16),
}

impl Request {
    pub(crate) fn same_source(&self, other: &Self) -> bool {
        self.path == other.path && self.cwd == other.cwd && self.search_path == other.search_path
    }
}

#[derive(Debug)]
pub struct Document {
    pub(crate) text: Text,
    text_width: u16,
}

impl Document {
    fn new(mut text: Text) -> Self {
        text.trim_blank_tail();
        Self { text_width: render::text_width(&text), text }
    }

    pub(crate) fn width(&self) -> u16 {
        self.text_width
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
        let weight = document.text.weight() + 512;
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

/// The rule for the longest matching extension: `tar.gz` before `gz`.
fn rule<'a>(config: &'a Config, path: &Path) -> Option<(&'a str, &'a Provider)> {
    let name = path.file_name()?.to_str()?.to_lowercase();
    name.match_indices('.')
        .find_map(|(dot, _)| config.rules.get_key_value(&name[dot + 1..]))
        .map(|(extension, provider)| (extension.as_str(), provider))
}

fn load(request: &Request, config: &Config, cache: &mut Cache, cancelled: &dyn Fn() -> bool) -> Arc<Document> {
    let document = |text| Arc::new(Document::new(text));
    let path = &request.path;
    let meta = match path.metadata() {
        Ok(meta) => meta,
        Err(e) => return document(plain::error(&e)),
    };
    let directory = meta.is_dir();
    if !directory && !meta.is_file() {
        return document(plain::message("Not a regular file"));
    }
    let key = Key::new(request, &meta);
    if let Some(cached) = key.as_ref().and_then(|key| cache.get(key)) {
        return cached;
    }

    let rule = if directory { None } else { rule(config, path) };
    let note = if directory || rule.is_some() { None } else { plain::binary(path, meta.len()) };
    let text = note.unwrap_or_else(|| {
        let extension = path.extension().filter(|_| !directory).and_then(|ext| ext.to_str());
        let extension = extension.unwrap_or_default().to_lowercase();
        let (extension, provider) = match rule {
            Some(rule) => rule,
            None => (extension.as_str(), if directory { &config.directory } else { &config.text }),
        };
        run(request, provider, extension, config, cancelled).unwrap_or_else(|e| {
            if cancelled() {
                return plain::message("");
            }
            crate::log(&format!("preview: {e}; showing it without a tool"));
            let text = if directory {
                plain::folder(path, provider.max_lines)
            } else {
                plain::binary(path, meta.len())
                    .map_or_else(|| plain::file(path, provider.max_lines, config.max_bytes), Ok)
            };
            text.unwrap_or_else(|e| plain::error(&e))
        })
    });
    let document = document(text);
    if !cancelled()
        && let Some(key) = key
    {
        // A tool can show more than the file: a folder's subfolders, what Git says about it.
        let expires = Instant::now() + Duration::from_secs(if directory { 2 } else { 5 });
        cache.insert(key, document.clone(), Some(expires));
    }
    document
}

fn run(
    request: &Request,
    provider: &Provider,
    extension: &str,
    config: &Config,
    cancelled: &dyn Fn() -> bool,
) -> anyhow::Result<Text> {
    let args = external::Arguments {
        file: &request.path,
        cwd: &request.cwd,
        search_path: request.search_path.as_deref(),
        width: request.viewport.0,
        height: request.viewport.1,
        extension,
        max_lines: provider.max_lines,
    };
    let command = external::command(provider, &args)?;
    let bytes = external::run(command, None, config.max_bytes, Duration::from_millis(config.timeout_ms), cancelled)?;
    content::external(&bytes, provider.max_lines, provider.output == Output::Ansi)
        .ok_or_else(|| anyhow::anyhow!("no output"))
}

#[cfg(test)]
mod tests;
