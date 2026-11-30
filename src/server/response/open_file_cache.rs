use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::OpenFileCacheConfig;

thread_local! {
    static CACHES: RefCell<HashMap<usize, OpenFileCache>> = RefCell::new(HashMap::new());
}

const MAX_CACHED_FILE_SIZE: u64 = 64 * 1024;
const MAX_CACHE_CONFIGS: usize = 32;

pub(super) enum CachedOpenFile {
    Memory(Vec<u8>),
    File(File),
}

pub(super) fn open_cached(
    path: &Path,
    config: &Arc<OpenFileCacheConfig>,
) -> io::Result<(CachedOpenFile, Metadata)> {
    if !config.enabled {
        return open_uncached(path);
    }
    CACHES.with(|caches| {
        let mut caches = caches.borrow_mut();
        let key = Arc::as_ptr(config) as usize;
        if !caches.contains_key(&key) && caches.len() >= MAX_CACHE_CONFIGS {
            let oldest = caches
                .iter()
                .min_by_key(|(_, cache)| cache.last_used)
                .map(|(key, _)| *key);
            if let Some(oldest) = oldest {
                caches.remove(&oldest);
            }
        }
        let cache = caches
            .entry(key)
            .or_insert_with(|| OpenFileCache::new(config));
        if !cache.matches(config) {
            *cache = OpenFileCache::new(config);
        }
        cache.open(path)
    })
}

fn open_uncached(path: &Path) -> io::Result<(CachedOpenFile, Metadata)> {
    Ok(open_file(path)?.into_response())
}

fn open_file(path: &Path) -> io::Result<OpenedFile> {
    let file = open_static_file(path)?;
    let metadata = file.metadata()?;
    if metadata.is_file() && metadata.len() <= MAX_CACHED_FILE_SIZE {
        return Ok(OpenedFile {
            body: Some(read_small_file(file, metadata.len())?),
            file: None,
            metadata,
        });
    }
    Ok(OpenedFile {
        body: None,
        file: Some(file),
        metadata,
    })
}

fn open_static_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    options.open(path)
}

struct OpenedFile {
    body: Option<Vec<u8>>,
    file: Option<File>,
    metadata: Metadata,
}

impl OpenedFile {
    fn into_response(self) -> (CachedOpenFile, Metadata) {
        let response = match (self.body, self.file) {
            (Some(body), _) => CachedOpenFile::Memory(body),
            (None, Some(file)) => CachedOpenFile::File(file),
            (None, None) => CachedOpenFile::Memory(Vec::new()),
        };
        (response, self.metadata)
    }
}

struct OpenFileCache {
    last_used: Instant,
    max: usize,
    inactive: Duration,
    min_uses: usize,
    valid: Duration,
    errors: bool,
    events: bool,
    files: HashMap<PathBuf, CachedFile>,
}

impl OpenFileCache {
    fn new(config: &OpenFileCacheConfig) -> Self {
        Self {
            last_used: Instant::now(),
            max: config.max,
            inactive: config.inactive,
            min_uses: config.min_uses,
            valid: config.valid,
            errors: config.errors,
            events: config.events,
            files: HashMap::new(),
        }
    }

    fn matches(&self, config: &OpenFileCacheConfig) -> bool {
        self.max == config.max
            && self.inactive == config.inactive
            && self.min_uses == config.min_uses
            && self.valid == config.valid
            && self.errors == config.errors
            && self.events == config.events
    }

    fn open(&mut self, path: &Path) -> io::Result<(CachedOpenFile, Metadata)> {
        let now = Instant::now();
        self.last_used = now;
        self.expire_inactive(now);

        if let Some(mut cached) = self.files.remove(path) {
            cached.uses = cached.uses.saturating_add(1);
            cached.last_used = now;
            return self.open_existing(path, cached, now);
        }

        let opened = match open_file(path) {
            Ok(opened) => opened,
            Err(error) => {
                self.cache_error(path, &error, now);
                return Err(error);
            }
        };
        let cached = self.cached_from_opened(&opened, now, 1);
        let response = opened.into_response();
        self.insert(path.to_path_buf(), cached, now);
        Ok(response)
    }

    fn open_existing(
        &mut self,
        path: &Path,
        mut cached: CachedFile,
        now: Instant,
    ) -> io::Result<(CachedOpenFile, Metadata)> {
        if let Some(error) = cached.error {
            if !self.valid.is_zero() && now.duration_since(cached.last_validated) < self.valid {
                self.files.insert(path.to_path_buf(), cached);
                return Err(error.to_io_error());
            }
            return self.open_after_error(path, cached, now);
        }

        let should_revalidate =
            self.valid.is_zero() || now.duration_since(cached.last_validated) >= self.valid;
        if should_revalidate {
            match std::fs::metadata(path) {
                Ok(metadata) => {
                    let identity = FileIdentity::from_metadata(&metadata);
                    cached.last_validated = now;
                    if cached.identity.as_ref() != Some(&identity) {
                        return self.open_changed(path, cached, now);
                    }
                    cached.metadata = Some(metadata);
                }
                Err(error) => return self.handle_open_error(path, cached, error, now),
            }
        }

        if let Some(body) = &cached.body {
            let metadata = cached
                .metadata
                .clone()
                .expect("body-backed open file cache entries retain metadata");
            let response = CachedOpenFile::Memory(body.clone());
            self.files.insert(path.to_path_buf(), cached);
            return Ok((response, metadata));
        }

        let opened = match open_file(path) {
            Ok(opened) => opened,
            Err(error) => return self.handle_open_error(path, cached, error, now),
        };
        self.finish_opened(path, cached, opened, now)
    }

    fn open_after_error(
        &mut self,
        path: &Path,
        cached: CachedFile,
        now: Instant,
    ) -> io::Result<(CachedOpenFile, Metadata)> {
        match open_file(path) {
            Ok(opened) => self.finish_opened(path, cached, opened, now),
            Err(error) => {
                let cached = CachedFile::from_error(&error, now, cached.uses);
                self.files.insert(path.to_path_buf(), cached);
                Err(error)
            }
        }
    }

    fn open_changed(
        &mut self,
        path: &Path,
        cached: CachedFile,
        now: Instant,
    ) -> io::Result<(CachedOpenFile, Metadata)> {
        match open_file(path) {
            Ok(opened) => self.finish_opened(path, cached, opened, now),
            Err(error) => self.handle_open_error(path, cached, error, now),
        }
    }

    fn finish_opened(
        &mut self,
        path: &Path,
        mut cached: CachedFile,
        opened: OpenedFile,
        now: Instant,
    ) -> io::Result<(CachedOpenFile, Metadata)> {
        let retained = self.cached_from_opened(&opened, now, cached.uses);
        cached.metadata = retained.metadata;
        cached.identity = retained.identity;
        cached.body = retained.body;
        cached.error = None;
        cached.last_validated = now;
        let response = opened.into_response();
        self.files.insert(path.to_path_buf(), cached);
        Ok(response)
    }

    fn handle_open_error(
        &mut self,
        path: &Path,
        cached: CachedFile,
        error: io::Error,
        now: Instant,
    ) -> io::Result<(CachedOpenFile, Metadata)> {
        if self.errors {
            let cached = CachedFile::from_error(&error, now, cached.uses);
            self.files.insert(path.to_path_buf(), cached);
        }
        Err(error)
    }

    fn cached_from_opened(&self, opened: &OpenedFile, now: Instant, uses: u64) -> CachedFile {
        let retain_body = uses >= self.min_uses as u64;
        CachedFile {
            body: opened.body.clone().filter(|_| retain_body),
            identity: Some(FileIdentity::from_metadata(&opened.metadata)),
            metadata: Some(opened.metadata.clone()),
            error: None,
            last_used: now,
            last_validated: now,
            uses,
        }
    }

    fn cache_error(&mut self, path: &Path, error: &io::Error, now: Instant) {
        if !self.errors {
            return;
        }
        self.insert(
            path.to_path_buf(),
            CachedFile::from_error(error, now, 1),
            now,
        );
    }

    fn insert(&mut self, path: PathBuf, file: CachedFile, now: Instant) {
        self.make_room(now);
        self.files.insert(path, file);
    }

    fn expire_inactive(&mut self, now: Instant) {
        let inactive = self.inactive;
        self.files
            .retain(|_, file| now.duration_since(file.last_used) <= inactive);
    }

    fn make_room(&mut self, now: Instant) {
        while self.files.len() >= self.max {
            let oldest = self
                .files
                .iter()
                .min_by_key(|(_, file)| file.last_used)
                .map(|(path, _)| path.clone());
            let Some(oldest) = oldest else {
                break;
            };
            self.files.remove(&oldest);
        }
        self.last_used = now;
    }
}

fn read_small_file(mut file: File, length: u64) -> io::Result<Vec<u8>> {
    let target = length as usize;
    let mut body = vec![0_u8; target];
    let mut filled = 0;
    while filled < target {
        match file.read(&mut body[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    body.truncate(filled);
    Ok(body)
}

struct CachedFile {
    body: Option<Vec<u8>>,
    identity: Option<FileIdentity>,
    metadata: Option<Metadata>,
    error: Option<CachedError>,
    last_used: Instant,
    last_validated: Instant,
    uses: u64,
}

impl CachedFile {
    fn from_error(error: &io::Error, now: Instant, uses: u64) -> Self {
        Self {
            body: None,
            identity: None,
            metadata: None,
            error: Some(CachedError::new(error)),
            last_used: now,
            last_validated: now,
            uses,
        }
    }
}

#[derive(Clone, Copy)]
struct CachedError {
    kind: io::ErrorKind,
    raw_os_error: Option<i32>,
}

impl CachedError {
    fn new(error: &io::Error) -> Self {
        Self {
            kind: error.kind(),
            raw_os_error: error.raw_os_error(),
        }
    }

    fn to_io_error(self) -> io::Error {
        self.raw_os_error.map_or_else(
            || io::Error::new(self.kind, "cached file open failure"),
            io::Error::from_raw_os_error,
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
    size: u64,
    modified_seconds: u64,
    modified_nanos: u32,
}

impl FileIdentity {
    #[cfg(unix)]
    fn from_metadata(metadata: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;

        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            modified_seconds: metadata.mtime() as u64,
            modified_nanos: metadata.mtime_nsec() as u32,
        }
    }

    #[cfg(not(unix))]
    fn from_metadata(metadata: &Metadata) -> Self {
        let (modified_seconds, modified_nanos) = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| (duration.as_secs(), duration.subsec_nanos()))
            .unwrap_or_default();
        Self {
            device: 0,
            inode: 0,
            size: metadata.len(),
            modified_seconds,
            modified_nanos,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_file(contents: &str) -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "starling-open-file-cache-{}-{id}.txt",
            std::process::id()
        ));
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn config(valid: Duration) -> Arc<OpenFileCacheConfig> {
        Arc::new(OpenFileCacheConfig {
            enabled: true,
            max: 4,
            inactive: Duration::from_secs(60),
            min_uses: 1,
            valid,
            errors: false,
            events: false,
        })
    }

    fn read_body(file: CachedOpenFile) -> Vec<u8> {
        match file {
            CachedOpenFile::Memory(body) => body,
            CachedOpenFile::File(mut file) => {
                let mut body = Vec::new();
                file.read_to_end(&mut body).unwrap();
                body
            }
        }
    }

    #[test]
    fn serves_the_cached_file_until_the_valid_interval_expires() {
        let path = temp_file("first");
        let config = config(Duration::from_secs(60));
        let (first, _) = open_cached(&path, &config).unwrap();
        assert_eq!(read_body(first), b"first");

        std::fs::write(&path, "second").unwrap();
        let (second, metadata) = open_cached(&path, &config).unwrap();
        assert_eq!(read_body(second), b"first");
        assert_eq!(metadata.len(), 5);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn zero_valid_reopens_a_replaced_file() {
        let path = temp_file("first");
        let config = config(Duration::ZERO);
        let _ = open_cached(&path, &config).unwrap();
        std::fs::write(&path, "second").unwrap();

        let (file, metadata) = open_cached(&path, &config).unwrap();
        assert_eq!(read_body(file), b"second");
        assert_eq!(metadata.len(), 6);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn min_uses_delays_retaining_the_file_contents() {
        let path = temp_file("first");
        let mut config = (*config(Duration::from_secs(60))).clone();
        config.min_uses = 2;
        let config = Arc::new(config);

        let (first, _) = open_cached(&path, &config).unwrap();
        assert_eq!(read_body(first), b"first");
        std::fs::write(&path, "second").unwrap();

        let (second, _) = open_cached(&path, &config).unwrap();
        assert_eq!(read_body(second), b"second");
        std::fs::write(&path, "third").unwrap();

        let (third, _) = open_cached(&path, &config).unwrap();
        assert_eq!(read_body(third), b"second");

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn caches_open_errors_only_when_enabled() {
        let path = temp_file("first");
        std::fs::remove_file(&path).unwrap();

        let mut caching = (*config(Duration::from_secs(60))).clone();
        caching.errors = true;
        let caching = Arc::new(caching);
        assert!(open_cached(&path, &caching).is_err());
        std::fs::write(&path, "second").unwrap();
        assert!(open_cached(&path, &caching).is_err());

        let uncached = config(Duration::from_secs(60));
        let (file, _) = open_cached(&path, &uncached).unwrap();
        assert_eq!(read_body(file), b"second");

        let _ = std::fs::remove_file(path);
    }
}
