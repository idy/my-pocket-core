//! Online catalogue sync and verified downloads for `pocketlibrary.cc`.
//!
//! The catalogue (`pocket-dir.json`, version 1) describes a tree of folders
//! and downloadable collections (textbooks in MPV, albums in MPL), whose
//! children are episodes/units. Syncing writes each folder's `.pocket-dir.json`
//! and cover image into the app's writable library under [`crate::content_dir`].
//! On brokered Gizlet OS, [`Downloads`] hands shared downloads to the system.
//! Sync and private downloads always run in the local worker.
//!
//! Episodes download either file-by-file into a hidden `.part` staging folder
//! or from the collection's `.tar.gz` pack unpacked on the fly; each file's
//! byte length and SHA-256 are verified before an atomic rename into place.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

pub const POCKETLIBRARY_HOST: &str = "https://pocketlibrary.cc";
pub const DESCRIPTOR: &str = ".pocket-dir.json";
/// In the library root: the catalogue URL and edition last synced, and when.
pub const SYNCED: &str = ".pocket-sync.json";
/// In an installed episode folder: hash of the files put there.
pub const INSTALLED: &str = ".pocket-installed";
/// Free space kept beyond what a download needs (32 MiB).
pub const SPARE: u64 = 32 << 20;
/// Maximum catalogue JSON size (16 MiB).
pub const CATALOG_LIMIT: u64 = 16 << 20;

/// Returns the default `pocketlibrary.cc` catalogue URL for `project`
/// (e.g. `my-pocket-vocabulary` or `my-pocket-library`).
pub fn default_catalog_url(project: &str) -> String {
    format!("{POCKETLIBRARY_HOST}/{project}/pocket-dir.json")
}

/// Resolves the catalogue URL to sync: `env_var` if non-empty, else
/// `configured` if non-empty, else [`default_catalog_url`].
pub fn catalog_url(project: &str, env_var: &str, configured: Option<&str>) -> String {
    std::env::var(env_var)
        .ok()
        .filter(|u| !u.is_empty())
        .or_else(|| configured.filter(|u| !u.is_empty()).map(str::to_string))
        .unwrap_or_else(|| default_catalog_url(project))
}

/// Returns true when `url` is a well-formed `https://` URL with a host and no
/// embedded userinfo (`@`).
pub fn is_valid_https_url(url: &str) -> bool {
    let Ok(uri) = url.parse::<ureq::http::Uri>() else {
        return false;
    };
    let Some(authority) = uri.authority() else {
        return false;
    };
    uri.scheme_str() == Some("https") && !authority.host().is_empty() && !authority.as_str().contains('@')
}

/// Empty extra-metadata struct for `#[serde(flatten)]` (unlike unit `()`, an
/// empty struct serializes and deserializes cleanly with `serde_json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Empty {}

/// Per-app catalogue behavior knobs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    /// Hidden filenames allowed inside an episode directory (e.g.
    /// `[".material.json", ".subtitles.srt"]` in MPL; `&[]` in MPV).
    pub allow_hidden_files: &'static [&'static str],
    /// When true, only stream the collection's `.tar.gz` pack if none of its
    /// episodes are installed yet; otherwise fetch missing episodes one by one.
    pub pack_only_when_empty: bool,
    /// When true, after a successful `Task::Sync`, automatically queue
    /// `Task::Episode` for already-installed episodes whose catalogue files
    /// changed.
    pub auto_queue_outdated: bool,
    /// When `Some(kind)` (e.g. `Some("album")`), only directories with
    /// `dir.kind == kind` count as downloadable collections. When `None`, any
    /// directory with non-empty `episodes` counts.
    pub required_kind: Option<&'static str>,
}

impl Policy {
    pub fn is_collection<D, E>(&self, dir: &Dir<D, E>) -> bool {
        match self.required_kind {
            Some(kind) => dir.kind == kind,
            None => !dir.episodes.is_empty(),
        }
    }

    pub fn allows_file(&self, name: &str) -> bool {
        plain_name(name) && (!name.starts_with('.') || self.allow_hidden_files.contains(&name))
    }
}

/// A folder entry as stored in `.pocket-dir.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(bound(deserialize = "D: Deserialize<'de>, E: Deserialize<'de>"))]
pub struct Dir<D = Empty, E = Empty> {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub title: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub episodes: Vec<Episode<E>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack: Option<Pack>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edition: Option<String>,
    #[serde(flatten)]
    pub extra: D,
}

/// One downloadable unit/episode inside a collection folder.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Episode<E = Empty> {
    pub dir: String,
    #[serde(default)]
    pub title: String,
    pub files: Vec<RemoteFile>,
    #[serde(flatten)]
    pub extra: E,
}

impl<E> Episode<E> {
    pub fn size(&self) -> u64 {
        self.files.iter().fold(0u64, |total, file| total.saturating_add(file.size))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteFile {
    pub name: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

/// A collection's episodes packed in one `.tar.gz`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pack {
    pub url: String,
    pub sha256: String,
    pub size: u64,
    #[serde(default)]
    pub installed_size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The server could not be reached or the connection broke off.
    Network(String),
    /// The storage lacks this many bytes.
    NoSpace(u64),
    /// A file did not match the catalogue, or could not be written.
    Broken(String),
}

pub type Result<T> = std::result::Result<T, Failure>;

/// Progress updates emitted by a running download.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// This many more bytes have been transferred.
    Bytes(u64),
    /// One episode has been settled into place.
    Settled,
}

fn broken(e: impl std::fmt::Display) -> Failure {
    Failure::Broken(e.to_string())
}

#[derive(Deserialize)]
struct Catalog<D, E> {
    version: u32,
    #[serde(default)]
    catalog: String,
    nodes: Vec<Node<D, E>>,
}

#[derive(Deserialize)]
struct Node<D, E> {
    path: String,
    #[serde(default)]
    cover: Option<Cover>,
    #[serde(flatten)]
    dir: Dir<D, E>,
}

#[derive(Deserialize)]
struct Cover {
    url: String,
    sha256: String,
    size: u64,
}

#[derive(Serialize)]
struct Synced<'a> {
    url: &'a str,
    catalog: &'a str,
    synced: i64,
}

/// Whether `root` has never completed a catalogue sync.
pub fn never_synced(root: &Path) -> bool {
    !root.join(SYNCED).is_file()
}

/// Resolves `url` relative to the catalogue URL `base`.
pub fn resolve(base: &str, url: &str) -> String {
    if url.contains("://") {
        return url.to_string();
    }
    match base.rfind('/') {
        Some(i) => format!("{}{}", &base[..=i], url.trim_start_matches('/')),
        None => url.to_string(),
    }
}

/// Validates a catalogue-relative path: plain, non-hidden path components only.
pub fn inside(path: &str) -> Option<PathBuf> {
    path.split('/').all(|part| plain_name(part) && !part.starts_with('.')).then(|| path.split('/').collect())
}

/// Validates a single filename or directory name from the catalogue.
pub fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && matches!(Path::new(name).components().next(), Some(Component::Normal(_)))
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
}

pub fn valid_episode<E>(episode: &Episode<E>, policy: Policy) -> bool {
    let mut names = HashSet::new();
    plain_name(&episode.dir)
        && !episode.dir.starts_with('.')
        && !episode.files.is_empty()
        && episode.files.iter().all(|file| policy.allows_file(&file.name) && names.insert(file.name.to_lowercase()))
}

/// Resolves `rel` beneath `root`, verifying that every existing component is a
/// real directory (rejecting regular files and symlinks).
pub fn managed_path(root: &Path, rel: &Path) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    for part in rel {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(broken(format!("{} is not a library directory", path.display()))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(broken(error)),
        }
    }
    Ok(path)
}

fn open(url: &str) -> Result<Box<dyn Read + Send>> {
    #[cfg(any(test, feature = "test-file-urls"))]
    if let Some(path) = url.strip_prefix("file://") {
        #[cfg(windows)]
        let path = path.strip_prefix('/').filter(|p| p.as_bytes().get(1) == Some(&b':')).unwrap_or(path);
        return std::fs::File::open(path)
            .map(|f| Box::new(f) as Box<dyn Read + Send>)
            .map_err(|e| Failure::Network(e.to_string()));
    }
    // Keep `ring` instead of `aws-lc-rs` so cross-compilation to Gizlet OS
    // (`aarch64-unknown-linux-gnu` via zig) and Windows static MSVC builds stay
    // free of CMake/NASM crypto build dependencies.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(provider)
        .build();
    let config = ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_recv_body(Some(Duration::from_secs(30)))
        .build();
    let agent: ureq::Agent = config.into();
    match agent.get(url).call() {
        Ok(response) => Ok(Box::new(response.into_body().into_reader())),
        Err(e) => Err(Failure::Network(e.to_string())),
    }
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn file_sha(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher).ok()?;
    Some(hex(&hasher.finalize()))
}

/// Copies `from` into `to`, reporting bytes read and verifying size + SHA-256.
fn copy_checked(from: &mut dyn Read, to: &Path, size: u64, sha256: &str, progress: &dyn Fn(Step)) -> Result<()> {
    let mut out = fs::File::create_new(to).map_err(broken)?;
    let mut hasher = Sha256::new();
    let mut remaining = size;
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Failure::Network(e.to_string())),
        };
        remaining = remaining.checked_sub(n as u64).ok_or_else(|| broken("download exceeds its declared size"))?;
        out.write_all(&buf[..n]).map_err(broken)?;
        hasher.update(&buf[..n]);
        progress(Step::Bytes(n as u64));
    }
    out.flush().map_err(broken)?;
    let got = hex(&hasher.finalize());
    if remaining != 0 || !got.eq_ignore_ascii_case(sha256) {
        return Err(Failure::Broken(format!("{} does not match the catalogue", to.display())));
    }
    Ok(())
}

/// Downloads `url` to `dest` via an atomic hidden `.part` file beside it.
pub fn download(url: &str, size: u64, sha256: &str, dest: &Path, progress: &dyn Fn(Step)) -> Result<()> {
    let name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = dest.with_file_name(format!(".{name}.part"));
    let mut from = open(url)?;
    let _ = fs::remove_file(&tmp);
    let result = copy_checked(&mut from, &tmp, size, sha256, progress)
        .and_then(|()| crate::replace_file(&tmp, dest).map_err(broken));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn write_if_changed(path: &Path, text: &str) -> Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|old| old == text) {
        return Ok(());
    }
    let tmp = path.with_extension("json.part");
    let _ = fs::remove_file(&tmp);
    fs::File::create_new(&tmp).and_then(|mut file| file.write_all(text.as_bytes())).map_err(broken)?;
    crate::replace_file(&tmp, path).map_err(broken)
}

/// Syncs the catalogue at `url` into `root`, creating missing folders and
/// updating `.pocket-dir.json` and folder covers. Returns the folder count.
pub fn sync<D, E>(url: &str, root: &Path, now: i64, policy: Policy) -> Result<usize>
where
    D: Serialize + DeserializeOwned,
    E: Serialize + DeserializeOwned,
{
    let mut text = String::new();
    open(url)?.take(CATALOG_LIMIT + 1).read_to_string(&mut text).map_err(|e| Failure::Network(e.to_string()))?;
    if text.len() as u64 > CATALOG_LIMIT {
        return Err(broken("catalogue exceeds its size limit"));
    }
    let catalog: Catalog<D, E> = serde_json::from_str(&text).map_err(broken)?;
    if catalog.version != 1 {
        return Err(broken("unsupported catalogue version"));
    }
    std::fs::create_dir_all(root).map_err(broken)?;
    let mut count = 0;
    for node in catalog.nodes {
        let Some(rel) = inside(&node.path) else { continue };
        let dir = managed_path(root, &rel)?;
        std::fs::create_dir_all(&dir).map_err(broken)?;
        let mut info = node.dir;
        let mut names = HashSet::new();
        info.episodes.retain(|episode| valid_episode(episode, policy) && names.insert(episode.dir.to_lowercase()));
        for file in info.episodes.iter_mut().flat_map(|e| e.files.iter_mut()) {
            file.url = resolve(url, &file.url);
        }
        if let Some(pack) = &mut info.pack {
            pack.url = resolve(url, &pack.url);
        }
        let text = serde_json::to_string_pretty(&info).map_err(broken)? + "\n";
        write_if_changed(&dir.join(DESCRIPTOR), &text)?;
        if let Some(cover) = node.cover {
            let ext = if cover.url.to_ascii_lowercase().ends_with(".png") { "png" } else { "jpg" };
            let dest = dir.join(format!("cover.{ext}"));
            if file_sha(&dest).is_none_or(|sha| !sha.eq_ignore_ascii_case(&cover.sha256)) {
                download(&resolve(url, &cover.url), cover.size, &cover.sha256, &dest, &|_| {})?;
            }
        }
        count += 1;
    }
    let synced = Synced { url, catalog: &catalog.catalog, synced: now };
    write_if_changed(&root.join(SYNCED), &(serde_json::to_string(&synced).map_err(broken)? + "\n"))?;
    Ok(count)
}

pub fn episode_stamp<E>(episode: &Episode<E>) -> String {
    let mut hash = Sha256::new();
    for file in &episode.files {
        hash.update(file.sha256.as_bytes());
    }
    hex(&hash.finalize())
}

/// Whether this exact edition of `episode` is already installed in `container`.
pub fn installed<E>(container: &Path, episode: &Episode<E>, policy: Policy) -> bool {
    if !valid_episode(episode, policy) {
        return false;
    }
    let dir = container.join(&episode.dir);
    if !fs::symlink_metadata(&dir).is_ok_and(|metadata| metadata.is_dir()) {
        return false;
    }
    let verified = fs::read_to_string(dir.join(INSTALLED)).is_ok_and(|stamp| stamp == episode_stamp(episode));
    episode.files.iter().all(|file| {
        let path = dir.join(&file.name);
        fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file() && metadata.len() == file.size)
            && (verified || file_sha(&path).is_some_and(|digest| digest.eq_ignore_ascii_case(&file.sha256)))
    })
}

/// Whether some installed edition of `episode` is present on disk (usable even
/// if the online catalogue now advertises a newer edition).
pub fn present<E>(container: &Path, episode: &Episode<E>) -> bool {
    plain_name(&episode.dir) && container.join(&episode.dir).join(INSTALLED).is_file()
}

/// Atomically moves a staged episode directory `from` into `container/<dir>`.
/// Because the writable library is app-managed, any existing real
/// directory at `dest` (even one lacking `.pocket-installed`) is backed up to
/// `.pocket-previous` and replaced atomically. Non-directories and symlinks
/// are rejected.
fn settle<E>(from: &Path, container: &Path, episode: &Episode<E>) -> Result<()> {
    let dest = container.join(&episode.dir);
    fs::write(from.join(INSTALLED), episode_stamp(episode)).map_err(broken)?;
    let previous = container.join(format!(".{}.pocket-previous", episode.dir));
    let _ = fs::remove_dir_all(&previous);
    let mut backed_up = false;
    if let Ok(meta) = fs::symlink_metadata(&dest) {
        if !meta.is_dir() {
            return Err(broken(format!("{} is not a library directory", dest.display())));
        }
        fs::rename(&dest, &previous).map_err(broken)?;
        backed_up = true;
    }
    if let Err(error) = fs::rename(from, &dest) {
        if backed_up {
            let _ = fs::rename(&previous, &dest);
        }
        return Err(broken(error));
    }
    if backed_up {
        let _ = fs::remove_dir_all(previous);
    }
    Ok(())
}

/// Downloads and verifies one episode file-by-file into `container`.
pub fn install_episode<E>(
    container: &Path,
    episode: &Episode<E>,
    policy: Policy,
    progress: &dyn Fn(Step),
) -> Result<()> {
    if !valid_episode(episode, policy) {
        return Err(broken("invalid episode files"));
    }
    if installed(container, episode, policy) {
        return Ok(());
    }
    let tmp = container.join(format!(".{}.part", episode.dir));
    let _ = std::fs::remove_dir_all(&tmp);
    fs::create_dir(&tmp).map_err(broken)?;
    let result = (|| {
        for file in &episode.files {
            download(&file.url, file.size, &file.sha256, &tmp.join(&file.name), progress)?;
        }
        settle(&tmp, container, episode)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(tmp);
    }
    result?;
    progress(Step::Settled);
    Ok(())
}

struct Counting<'a> {
    inner: Box<dyn Read + Send>,
    progress: &'a dyn Fn(Step),
}

impl Read for Counting<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            (self.progress)(Step::Bytes(n as u64));
        }
        Ok(n)
    }
}

/// Streams a collection's `.tar.gz` pack, settling each episode as soon as all
/// its files arrive and match their declared SHA-256. Returns the directory
/// names of episodes settled from the pack.
fn unpack<D, E>(
    container: &Path,
    info: &Dir<D, E>,
    missing: &[&Episode<E>],
    policy: Policy,
    progress: &dyn Fn(Step),
) -> (HashSet<String>, Result<()>) {
    let mut settled = HashSet::new();
    let Some(pack) = info.pack.as_ref() else {
        return (settled, Err(broken("the collection has no pack")));
    };
    let wanted: HashMap<&str, &Episode<E>> =
        missing.iter().copied().filter(|e| valid_episode(e, policy)).map(|e| (e.dir.as_str(), e)).collect();
    let staging = container.join(".pack.part");
    let _ = std::fs::remove_dir_all(&staging);
    let mut done = HashMap::<String, HashSet<String>>::new();
    if let Err(e) = fs::create_dir(&staging).map_err(broken) {
        return (settled, Err(e));
    }
    let result = (|| -> Result<()> {
        let reader = BufReader::with_capacity(64 << 10, Counting { inner: open(&pack.url)?, progress });
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(reader));
        let network = |e: std::io::Error| Failure::Network(e.to_string());
        for entry in archive.entries().map_err(network)? {
            let mut entry = entry.map_err(network)?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let path = entry.path().map_err(broken)?.into_owned();
            let parts: Vec<String> = path.iter().map(|p| p.to_string_lossy().into_owned()).collect();
            let [dir, name] = parts.as_slice() else { continue };
            let Some(episode) = wanted.get(dir.as_str()) else { continue };
            let Some(file) = episode.files.iter().find(|f| &f.name == name) else { continue };
            let files = done.entry(dir.clone()).or_default();
            if files.contains(name) || entry.size() != file.size {
                continue;
            }
            let into = staging.join(dir);
            std::fs::create_dir_all(&into).map_err(broken)?;
            copy_checked(&mut entry, &into.join(name), file.size, &file.sha256, &|_| {})?;
            files.insert(name.clone());
            if files.len() == episode.files.len() {
                settle(&into, container, episode)?;
                settled.insert(episode.dir.clone());
                progress(Step::Settled);
            }
        }
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&staging);
    (settled, result)
}

/// Installs every missing episode of a collection, using its `.tar.gz` pack
/// when eligible and falling back to individual episode downloads for any
/// remaining items.
pub fn install_collection<D, E>(
    container: &Path,
    info: &Dir<D, E>,
    policy: Policy,
    progress: &dyn Fn(Step),
) -> Result<()> {
    let missing: Vec<&Episode<E>> = info.episodes.iter().filter(|e| !installed(container, e, policy)).collect();
    if missing.is_empty() {
        return Ok(());
    }
    let need = missing.iter().fold(0u64, |total, episode| total.saturating_add(episode.size())).saturating_add(SPARE);
    if let Some(free) = free_space(container) {
        if free < need {
            return Err(Failure::NoSpace(need - free));
        }
    }
    let whole = missing.len() > 1
        && (!policy.pack_only_when_empty || missing.len() == info.episodes.len())
        && info.pack.is_some();
    let (settled_in_pack, packed) =
        if whole { unpack(container, info, &missing, policy, progress) } else { (HashSet::new(), Ok(())) };
    let mut first = packed.err();
    for episode in missing.iter().copied().filter(|e| !settled_in_pack.contains(&e.dir)) {
        if let Err(e) = install_episode(container, episode, policy, progress) {
            first.get_or_insert(e);
        }
    }
    match first {
        Some(e) if missing.iter().any(|ep| !installed(container, ep, policy)) => Err(e),
        _ => Ok(()),
    }
}

/// Reads a folder's `.pocket-dir.json`, when present and valid.
pub fn read_dir_info<D: DeserializeOwned, E: DeserializeOwned>(dir: &Path) -> Option<Dir<D, E>> {
    serde_json::from_str(&fs::read_to_string(dir.join(DESCRIPTOR)).ok()?).ok()
}

/// Already-installed episodes under `root` whose `.pocket-installed` stamp no
/// longer matches the latest `.pocket-dir.json`, as `(collection_path, dir)`.
pub fn outdated<D: DeserializeOwned, E: DeserializeOwned>(root: &Path, policy: Policy) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Some(info) = read_dir_info::<D, E>(&dir) {
            if policy.is_collection(&info) && !info.episodes.is_empty() {
                let rel = dir.strip_prefix(root).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default();
                for episode in &info.episodes {
                    let stamp = fs::read_to_string(dir.join(&episode.dir).join(INSTALLED)).ok();
                    if stamp.is_some_and(|s| s != episode_stamp(episode)) {
                        out.push((rel.clone(), episode.dir.clone()));
                    }
                }
                continue;
            }
        }
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with('.') && entry.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(entry.path());
                }
            }
        }
    }
    out.sort();
    out
}

/// Available bytes on the filesystem containing `path`.
#[cfg(unix)]
pub fn free_space(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0).then(|| s.f_bavail as u64 * s.f_frsize as u64)
}

#[cfg(windows)]
pub fn free_space(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    extern "system" {
        fn GetDiskFreeSpaceExW(dir: *const u16, free_avail: *mut u64, total: *mut u64, total_free: *mut u64) -> i32;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut avail = 0u64;
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, std::ptr::null_mut(), std::ptr::null_mut()) };
    (ok != 0).then_some(avail)
}

#[cfg(all(not(unix), not(windows)))]
pub fn free_space(_path: &Path) -> Option<u64> {
    None
}

/// Background work items processed by [`Downloads`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Task {
    Sync {
        url: String,
        root: PathBuf,
    },
    Collection {
        root: PathBuf,
        path: String,
    },
    Episode {
        root: PathBuf,
        path: String,
        dir: String,
    },
    /// Verified single-file fetch under `root/rel_dir/name` (e.g. cached cover).
    File {
        root: PathBuf,
        rel_dir: PathBuf,
        name: String,
        url: String,
        size: u64,
        sha256: String,
    },
}

impl Task {
    /// Whether this task brings `episode` of `collection`.
    pub fn brings(&self, collection: &str, episode: &str) -> bool {
        match self {
            Task::Collection { path, .. } => path == collection,
            Task::Episode { path, dir, .. } => path == collection && dir == episode,
            Task::Sync { .. } | Task::File { .. } => false,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    /// Active task, bytes moved so far, and total bytes expected.
    pub current: Option<(Task, u64, u64)>,
    pub queued: Vec<Task>,
    /// Number of finished tasks (signals the UI to reload).
    pub finished: u64,
    /// Number of settled episodes.
    pub settled: u64,
    /// Number of successful syncs.
    pub synced: u64,
    /// Failures since the previous [`Downloads::status`] call.
    pub failures: Vec<(Task, Failure)>,
}

impl Status {
    pub fn syncing(&self) -> bool {
        self.current.as_ref().is_some_and(|(t, _, _)| matches!(t, Task::Sync { .. }))
            || self.queued.iter().any(|t| matches!(t, Task::Sync { .. }))
    }

    /// Whether `episode` of `collection` is queued (`Some(None)`) or actively
    /// downloading (`Some(Some(fraction))`).
    pub fn wanted(&self, collection: &str, episode: &str) -> Option<Option<f32>> {
        if let Some((task, done, total)) = &self.current {
            if task.brings(collection, episode) {
                return Some((*total > 0).then(|| (*done as f32 / *total as f32).min(1.0)));
            }
        }
        self.queued.iter().any(|t| t.brings(collection, episode)).then_some(None)
    }

    /// Download progress for `collection` (both whole-collection and single
    /// episode tasks count).
    pub fn collection(&self, collection: &str) -> Option<Option<f32>> {
        let mine =
            |t: &Task| matches!(t, Task::Collection { path, .. } | Task::Episode { path, .. } if path == collection);
        if let Some((task, done, total)) = &self.current {
            if mine(task) {
                return Some((*total > 0).then(|| (*done as f32 / *total as f32).min(1.0)));
            }
        }
        self.queued.iter().any(mine).then_some(None)
    }

    /// Download progress for a whole-collection task only (single episodes do
    /// not count).
    pub fn whole(&self, collection: &str) -> Option<Option<f32>> {
        let mine = |t: &Task| matches!(t, Task::Collection { path, .. } if path == collection);
        if let Some((task, done, total)) = &self.current {
            if mine(task) {
                return Some((*total > 0).then(|| (*done as f32 / *total as f32).min(1.0)));
            }
        }
        self.queued.iter().any(mine).then_some(None)
    }
}

mod service;

enum Event {
    Started(Task, u64),
    Finished(Task, Result<()>, Vec<Task>),
    Submitted(Task),
    Snapshot(Status),
}

// Only callers touch the inbox. Neither the worker nor the watch thread can
// hold its lock while the UI reads progress.
struct Inbox {
    events: mpsc::Receiver<Event>,
    local: Status,
    remote: Status,
}

impl Inbox {
    fn enqueue(&mut self, tx: &mpsc::Sender<Task>, task: Task) {
        if [&self.local, &self.remote]
            .iter()
            .any(|s| s.queued.iter().chain(s.current.iter().map(|(t, _, _)| t)).any(|t| same_task(t, &task)))
        {
            return;
        }
        self.local.queued.push(task.clone());
        let _ = tx.send(task);
    }

    fn drain(&mut self, tx: &mpsc::Sender<Task>) {
        while let Ok(event) = self.events.try_recv() {
            let s = &mut self.local;
            match event {
                Event::Started(task, total) => {
                    s.queued.retain(|t| t != &task);
                    s.current = Some((task, 0, total));
                }
                Event::Finished(task, result, updates) => {
                    s.queued.retain(|t| t != &task);
                    s.current = None;
                    s.finished += 1;
                    if let Err(e) = result {
                        s.failures.push((task, e));
                    } else if matches!(task, Task::Sync { .. }) {
                        s.synced += 1;
                        for update in updates {
                            self.enqueue(tx, update);
                        }
                    }
                }
                Event::Submitted(task) => s.queued.retain(|t| t != &task),
                Event::Snapshot(mut status) => {
                    s.failures.append(&mut status.failures);
                    self.remote = status;
                }
            }
        }
    }
}

// The service deliberately omits remote URLs and digests from its snapshots.
fn same_task(a: &Task, b: &Task) -> bool {
    match (a, b) {
        (Task::File { root, rel_dir, name, .. }, Task::File { root: r, rel_dir: d, name: n, .. }) => {
            root == r && rel_dir == d && name == n
        }
        _ => a == b,
    }
}

/// Background download worker queue.
pub struct Downloads {
    tx: mpsc::Sender<Task>,
    inbox: Mutex<Inbox>,
    active_done: Arc<AtomicU64>,
    settled: Arc<AtomicU64>,
}

impl Downloads {
    pub fn start<D, E>(policy: Policy) -> Downloads
    where
        D: Serialize + DeserializeOwned + Send + 'static,
        E: Serialize + DeserializeOwned + Send + 'static,
    {
        Self::worker::<D, E>(policy, service::Config::detect(None))
    }

    /// Reattach to the system queue only for the selected shared library.
    /// `root` is the full path returned by [`crate::library_root`].
    pub fn start_for_root<D, E>(policy: Policy, root: &Path) -> Downloads
    where
        D: Serialize + DeserializeOwned + Send + 'static,
        E: Serialize + DeserializeOwned + Send + 'static,
    {
        Self::worker::<D, E>(policy, service::Config::detect(Some(root)))
    }

    fn worker<D, E>(policy: Policy, config: Option<service::Config>) -> Downloads
    where
        D: Serialize + DeserializeOwned + Send + 'static,
        E: Serialize + DeserializeOwned + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<Task>();
        let (events, inbox) = mpsc::channel();
        let active_done = Arc::new(AtomicU64::new(0));
        let settled = Arc::new(AtomicU64::new(0));
        let worker_done = active_done.clone();
        let worker_settled = settled.clone();
        std::thread::spawn(move || {
            let service = config.and_then(|c| c.connect(events.clone()));
            for task in rx {
                if let Some(client) = service.as_ref().filter(|c| c.handles(&task)) {
                    // A lost response may mean the system already owns the job.
                    // Never start a second, in-process writer on submit errors.
                    let event = match client.submit::<D, E>(&task, policy) {
                        Ok(true) => Event::Submitted(task),
                        result => Event::Finished(task, result.map(|_| ()), vec![]),
                    };
                    let _ = events.send(event);
                    continue;
                }
                worker_done.store(0, Ordering::Relaxed);
                let total = expected::<D, E>(&task, policy);
                let _ = events.send(Event::Started(task.clone(), total));
                let progress = |step: Step| match step {
                    Step::Bytes(n) => {
                        worker_done.fetch_add(n, Ordering::Relaxed);
                    }
                    Step::Settled => {
                        worker_settled.fetch_add(1, Ordering::Relaxed);
                    }
                };
                let result = run::<D, E>(&task, policy, &progress);
                let updates = match (&result, &task) {
                    (Ok(()), Task::Sync { root, .. }) if policy.auto_queue_outdated => outdated::<D, E>(root, policy)
                        .into_iter()
                        .map(|(path, dir)| Task::Episode { root: root.clone(), path, dir })
                        .collect(),
                    _ => Vec::new(),
                };
                let _ = events.send(Event::Finished(task, result, updates));
            }
        });
        let inbox = Mutex::new(Inbox { events: inbox, local: Status::default(), remote: Status::default() });
        Downloads { tx, inbox, active_done, settled }
    }

    /// Enqueues `task` unless an identical task is already queued or running.
    pub fn push(&self, task: Task) {
        let mut inbox = self.inbox.lock().unwrap();
        inbox.drain(&self.tx);
        inbox.enqueue(&self.tx, task);
    }

    /// Returns a snapshot of current progress and drains unreported failures.
    pub fn status(&self) -> Status {
        let mut inbox = self.inbox.lock().unwrap();
        inbox.drain(&self.tx);
        let mut copy = inbox.local.clone();
        inbox.local.failures.clear();
        if let Some((_, done, _)) = &mut copy.current {
            *done = self.active_done.load(Ordering::Relaxed);
        }
        let remote = &inbox.remote;
        if let Some(current) = &remote.current {
            if let Some((local, _, _)) = copy.current.replace(current.clone()) {
                copy.queued.push(local);
            }
        }
        copy.queued
            .retain(|t| !remote.queued.iter().chain(remote.current.iter().map(|c| &c.0)).any(|r| same_task(t, r)));
        copy.queued.extend(remote.queued.iter().cloned());
        copy.finished += remote.finished;
        copy.settled = self.settled.load(Ordering::Relaxed) + remote.settled;
        copy
    }
}

fn collection_info<D: DeserializeOwned, E: DeserializeOwned>(
    root: &Path,
    collection: &str,
    policy: Policy,
) -> Result<(PathBuf, Dir<D, E>)> {
    let dir = managed_path(root, &inside(collection).ok_or_else(|| broken("invalid collection path"))?)?;
    let info = read_dir_info::<D, E>(&dir).ok_or_else(|| broken("the collection has no catalogue entry"))?;
    if !policy.is_collection(&info) || !info.episodes.iter().all(|e| valid_episode(e, policy)) {
        return Err(broken("invalid collection"));
    }
    Ok((dir, info))
}

fn expected<D: DeserializeOwned, E: DeserializeOwned>(task: &Task, policy: Policy) -> u64 {
    match task {
        Task::Sync { .. } => 0,
        Task::File { size, .. } => *size,
        Task::Collection { root, path } => collection_info::<D, E>(root, path, policy)
            .map(|(dir, info)| {
                let mut missing_count = 0usize;
                let mut missing_bytes = 0u64;
                for ep in &info.episodes {
                    if !installed(&dir, ep, policy) {
                        missing_count += 1;
                        missing_bytes = missing_bytes.saturating_add(ep.size());
                    }
                }
                let use_pack =
                    missing_count > 1 && (!policy.pack_only_when_empty || missing_count == info.episodes.len());
                match &info.pack {
                    Some(p) if use_pack => p.size,
                    _ => missing_bytes,
                }
            })
            .unwrap_or(0),
        Task::Episode { root, path, dir } => collection_info::<D, E>(root, path, policy)
            .ok()
            .and_then(|(_, info)| info.episodes.iter().find(|e| &e.dir == dir).map(Episode::size))
            .unwrap_or(0),
    }
}

fn run<D, E>(task: &Task, policy: Policy, progress: &dyn Fn(Step)) -> Result<()>
where
    D: Serialize + DeserializeOwned,
    E: Serialize + DeserializeOwned,
{
    match task {
        Task::Sync { url, root } => sync::<D, E>(url, root, crate::now(), policy).map(|_| ()),
        Task::File { root, rel_dir, name, url, size, sha256 } => {
            if !plain_name(name) {
                return Err(broken("invalid filename"));
            }
            let dir = managed_path(root, rel_dir)?;
            fs::create_dir_all(&dir).map_err(broken)?;
            let dest = dir.join(name);
            if file_sha(&dest).is_some_and(|s| s.eq_ignore_ascii_case(sha256)) {
                return Ok(());
            }
            download(url, *size, sha256, &dest, progress)
        }
        Task::Collection { root, path } => {
            let (dir, info) = collection_info::<D, E>(root, path, policy)?;
            install_collection(&dir, &info, policy, progress)
        }
        Task::Episode { root, path, dir } => {
            let (container, info) = collection_info::<D, E>(root, path, policy)?;
            let episode = info.episodes.iter().find(|e| &e.dir == dir).ok_or_else(|| broken("no such episode"))?;
            if let Some(free) = free_space(&container) {
                let need = episode.size().saturating_add(SPARE);
                if free < need {
                    return Err(Failure::NoSpace(need - free));
                }
            }
            install_episode(&container, episode, policy, progress)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MPL_POLICY: Policy = Policy {
        allow_hidden_files: &[".material.json", ".subtitles.srt"],
        pack_only_when_empty: false,
        auto_queue_outdated: false,
        required_kind: Some("album"),
    };

    pub(super) const MPV_POLICY: Policy =
        Policy { allow_hidden_files: &[], pack_only_when_empty: true, auto_queue_outdated: true, required_kind: None };

    fn sha(bytes: &[u8]) -> String {
        hex(&Sha256::digest(bytes))
    }

    pub(super) fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("my-pocket-core-catalog-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_site(dir: &Path, pack_episodes: &[&str], payload_suffix: &str) -> String {
        std::fs::create_dir_all(dir.join("files")).unwrap();
        let mut episodes = Vec::new();
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
        for (k, name) in ["001 One", "002 Two"].iter().enumerate() {
            let audio = format!("audio {k}{payload_suffix}").repeat(500).into_bytes();
            let srt = format!("1\n00:00:00,000 --> 00:00:01,000\nLine {k}\n").into_bytes();
            let mut files = Vec::new();
            for (file, bytes) in [(format!("{name}.mp3"), &audio), (".subtitles.srt".to_string(), &srt)] {
                let digest = sha(bytes);
                std::fs::write(dir.join("files").join(&digest), bytes).unwrap();
                files.push(RemoteFile {
                    name: file.clone(),
                    url: format!("files/{digest}"),
                    sha256: digest,
                    size: bytes.len() as u64,
                });
                if pack_episodes.contains(name) {
                    let mut header = tar::Header::new_gnu();
                    header.set_size(bytes.len() as u64);
                    header.set_mode(0o644);
                    header.set_cksum();
                    tar.append_data(&mut header, format!("{name}/{file}"), bytes.as_slice()).unwrap();
                }
            }
            episodes.push(Episode { dir: (*name).to_string(), title: (*name).to_string(), files, extra: Empty {} });
        }
        let packed = tar.into_inner().unwrap().finish().unwrap();
        std::fs::write(dir.join("pack.tar.gz"), &packed).unwrap();
        let pack =
            Pack { url: "pack.tar.gz".into(), sha256: sha(&packed), size: packed.len() as u64, installed_size: 0 };
        let cover = b"fake png bytes";
        std::fs::write(dir.join("files/cover.png"), cover).unwrap();
        let catalog = serde_json::json!({
            "version": 1,
            "catalog": "c1",
            "nodes": [
                {"path": "en", "kind": "section", "order": 2, "title": {"en": "English"},
                 "cover": {"url": "files/cover.png", "sha256": sha(cover), "size": cover.len()}},
                {"path": "en/../escape", "kind": "section"},
                {"path": "en/book", "kind": "album", "title": {"en": "Book"}, "episodes": episodes, "pack": pack},
            ]
        });
        std::fs::write(dir.join("pocket-dir.json"), catalog.to_string()).unwrap();
        format!("file://{}", dir.join("pocket-dir.json").to_string_lossy().replace('\\', "/"))
    }

    #[test]
    fn syncs_pack_and_replaces_unmanaged_directories() {
        let base = temp("sync-pack");
        let url = make_site(&base.join("site"), &["001 One"], "");
        let root = base.join("library");
        assert!(never_synced(&root));
        assert_eq!(sync::<Empty, Empty>(&url, &root, 7, MPL_POLICY), Ok(2));
        assert!(!never_synced(&root));
        assert!(root.join("en/cover.png").is_file());
        assert!(!base.join("escape").exists() && !root.join("escape").exists());

        let (album, info) = collection_info::<Empty, Empty>(&root, "en/book", MPL_POLICY).unwrap();
        assert_eq!(info.episodes.len(), 2);

        // Pre-create a leftover unmanaged directory (no .pocket-installed) at episode 0.
        let leftover = album.join(&info.episodes[0].dir);
        fs::create_dir(&leftover).unwrap();
        fs::write(leftover.join("stale.mp3"), b"old").unwrap();

        let (moved, settled) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
        let step = |s: Step| match s {
            Step::Bytes(n) => moved.set(moved.get() + n),
            Step::Settled => settled.set(settled.get() + 1),
        };
        install_collection(&album, &info, MPL_POLICY, &step).unwrap();
        assert!(info.episodes.iter().all(|e| installed(&album, e, MPL_POLICY)));
        assert!(moved.get() > 0);
        assert_eq!(settled.get(), 2);
        assert!(!leftover.join("stale.mp3").exists(), "leftover unmanaged dir was replaced atomically");
        assert!(leftover.join(INSTALLED).is_file());

        // Non-directory at destination must still be rejected.
        let ep = &info.episodes[1];
        fs::remove_dir_all(album.join(&ep.dir)).unwrap();
        fs::write(album.join(&ep.dir), b"not a dir").unwrap();
        assert!(matches!(install_episode(&album, ep, MPL_POLICY, &|_| {}), Err(Failure::Broken(_))));

        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn enforces_hidden_file_policy_and_detects_outdated() {
        let base = temp("policy-outdated");
        let url = make_site(&base.join("site"), &[], "");
        let root_mpv = base.join("mpv");
        // MPV policy rejects hidden `.subtitles.srt`, so episodes are filtered out.
        assert_eq!(sync::<Empty, Empty>(&url, &root_mpv, 1, MPV_POLICY), Ok(2));
        let info_mpv = read_dir_info::<Empty, Empty>(&root_mpv.join("en/book")).unwrap();
        assert!(info_mpv.episodes.is_empty());

        // MPL policy accepts `.subtitles.srt`; verify outdated detection when catalog updates.
        let root_mpl = base.join("mpl");
        assert_eq!(sync::<Empty, Empty>(&url, &root_mpl, 1, MPL_POLICY), Ok(2));
        let (album, info) = collection_info::<Empty, Empty>(&root_mpl, "en/book", MPL_POLICY).unwrap();
        install_episode(&album, &info.episodes[0], MPL_POLICY, &|_| {}).unwrap();
        assert!(outdated::<Empty, Empty>(&root_mpl, MPL_POLICY).is_empty());

        let url2 = make_site(&base.join("site2"), &[], "-v2");
        assert_eq!(sync::<Empty, Empty>(&url2, &root_mpl, 2, MPL_POLICY), Ok(2));
        assert_eq!(outdated::<Empty, Empty>(&root_mpl, MPL_POLICY), vec![("en/book".into(), "001 One".into())]);

        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn validates_urls_and_paths() {
        assert_eq!(
            default_catalog_url("my-pocket-library"),
            "https://pocketlibrary.cc/my-pocket-library/pocket-dir.json"
        );
        assert_eq!(
            default_catalog_url("my-pocket-vocabulary"),
            "https://pocketlibrary.cc/my-pocket-vocabulary/pocket-dir.json"
        );
        assert!(is_valid_https_url("https://pocketlibrary.cc/a.jpg"));
        assert!(!is_valid_https_url("http://pocketlibrary.cc/a.jpg"));
        assert!(!is_valid_https_url("file:///etc/passwd"));
        assert!(!is_valid_https_url("https://user@pocketlibrary.cc/a.jpg"));
        assert_eq!(resolve("https://x.dev/lib/pocket-dir.json", "files/a.mp3"), "https://x.dev/lib/files/a.mp3");
        assert_eq!(inside("zh/haivivi"), Some(PathBuf::from("zh/haivivi")));
        for bad in ["", "/etc", "a/../b", "a/.hidden", "./a"] {
            assert_eq!(inside(bad), None, "{bad}");
        }
    }

    #[test]
    fn downloads_worker_runs_file_and_sync_tasks() {
        let base = temp("worker");
        let url = make_site(&base.join("site"), &["001 One", "002 Two"], "");
        let root = base.join("library");
        let dl = Downloads::start::<Empty, Empty>(MPL_POLICY);
        dl.push(Task::Sync { url, root: root.clone() });
        for _ in 0..200 {
            let st = dl.status();
            assert!(st.failures.is_empty(), "{:?}", st.failures);
            if st.synced == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!never_synced(&root));

        let cover_src = base.join("site/files/cover.png");
        let cover_bytes = fs::read(&cover_src).unwrap();
        let cover_url = format!("file://{}", cover_src.to_string_lossy().replace('\\', "/"));
        dl.push(Task::File {
            root: root.clone(),
            rel_dir: PathBuf::from(".book-covers"),
            name: "cover.png".into(),
            url: cover_url,
            size: cover_bytes.len() as u64,
            sha256: sha(&cover_bytes),
        });
        for _ in 0..200 {
            let st = dl.status();
            assert!(st.failures.is_empty(), "{:?}", st.failures);
            if st.finished >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fs::read(root.join(".book-covers/cover.png")).unwrap(), cover_bytes);

        dl.push(Task::Collection { root: root.clone(), path: "en/book".into() });
        for _ in 0..200 {
            let st = dl.status();
            assert!(st.failures.is_empty(), "{:?}", st.failures);
            if st.finished >= 3 {
                assert_eq!(st.settled, 2);
                assert!(st.current.is_none());
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(dl.status().finished >= 3);
        let (album, info) = collection_info::<Empty, Empty>(&root, "en/book", MPL_POLICY).unwrap();
        assert!(info.episodes.iter().all(|e| installed(&album, e, MPL_POLICY)));

        std::fs::remove_dir_all(base).unwrap();
    }
}
