//! Local filesystem vault source.
//!
//! Reads are served from a snapshot so that a single query sees a consistent
//! view: `file.backlinks` and `file.links` would otherwise observe the vault
//! mid-write. There is no watcher: [`VaultSource::invalidate`] is explicit, and
//! [`crate::vault::Vault::freshen`] decides when to call it.
//!
//! The blocking calls are `tokio::fs`, which is `spawn_blocking` under a
//! hood — the right amount of ceremony for a stdio server whose vault lives on
//! a local disk and whose latency budget is milliseconds.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use async_trait::async_trait;
use chrono::{DateTime, Local};
use sha2::{Digest, Sha256};

use crate::error::{BasesError, Result};
use crate::vault::source::{
    FileStat, SourceKind, VaultSource, already_exists, is_indexable, normalise_line_endings,
};

/// The content hash every backend must compute identically.
///
/// Truncated to 32 hex characters (128 bits): long enough that a collision is
/// not a thing a vault will ever meet, and short enough to read in a log line.
/// Deliberately NOT a server ETag, which a WebDAV server is free to invent.
///
/// It lives here rather than beside the trait because it is a property of the
/// CONTENT, not of a backend: read-verify-write only ever compares two hashes
/// from one backend, so nothing upstream would notice a second backend hashing
/// differently — until two clients edited the same note through different
/// backends and the conflict check silently stopped firing.
/// `tests/vault_equivalence.rs` compares hashes across backends, and that
/// comparison is only meaningful while there is one definition of the function.
///
/// **It hashes exactly what it is given and normalises nothing.** That is a
/// deliberate limit, not an oversight: the WebDAV write verification hashes the
/// bytes it PUT against the bytes the server stored, and a hash that quietly
/// folded CRLF would stop being able to see a server that rewrites endings. So the
/// obligation to hash a NORMALISED note belongs to the callers, and every one of
/// them above the backend is handed text [`VaultSource::read_note`] has already
/// normalised. `the_two_spellings_of_a_note_get_the_same_base_hash` in
/// `tests/service.rs` is what holds that obligation to account.
pub fn content_hash(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    hex::encode(digest)[..32].to_string()
}

/// Modification time and size: what a changed file cannot keep.
type Stamp = (Option<SystemTime>, u64);

pub struct FsVaultSource {
    root: PathBuf,
    /// `root` with every symlink resolved, for the write guard's parent check.
    root_real: PathBuf,
    files: RwLock<Option<Vec<String>>>,
    /// Moves whenever `files` is dropped, so a listing that was already walking
    /// the tree can tell its snapshot went stale and must not be kept.
    generation: AtomicU64,
    /// What each file looked like at the last listing, so the next one can tell
    /// which cached texts it has outlived.
    stamps: RwLock<HashMap<String, Stamp>>,
    /// Note text, NORMALISED — the same string [`VaultSource::read_note`] returns.
    /// The cache is not a copy of the bytes on disk and never was meant to be; it
    /// is what the next read would produce, so a cache hit and a fresh read cannot
    /// disagree about a note's line endings.
    text_cache: RwLock<HashMap<String, String>>,
    hash_cache: RwLock<HashMap<String, String>>,
}

impl std::fmt::Debug for FsVaultSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FsVaultSource")
            .field("root", &self.root)
            .finish()
    }
}

impl FsVaultSource {
    /// `root` is resolved to an absolute path, so every later comparison against
    /// it is a comparison between two absolute paths.
    ///
    /// A root of `/` is refused. The escape guard below compares path COMPONENTS,
    /// and every absolute path starts with the root component, so against `/` the
    /// guard would be inert and `read_note("/etc/passwd")` would succeed. No
    /// vault is the filesystem root, so the configuration is a mistake and saying
    /// so is cheaper than a guard that quietly stops working.
    pub fn new(root: impl AsRef<Path>) -> std::result::Result<Self, BasesError> {
        let root = absolute(root.as_ref());
        if root.parent().is_none() {
            return Err(BasesError::new(format!(
                "Refusing to open the filesystem root as a vault: {}. Every absolute path is \
                 inside it, so a vault can contain nothing and no path can be refused.",
                root.display()
            )));
        }
        Ok(Self {
            root_real: std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone()),
            root,
            files: RwLock::new(None),
            generation: AtomicU64::new(0),
            stamps: RwLock::new(HashMap::new()),
            text_cache: RwLock::new(HashMap::new()),
            hash_cache: RwLock::new(HashMap::new()),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Drop the snapshot so the next read observes the current vault.
    ///
    /// Synchronous because there is nothing to await: the TypeScript is `async`
    /// only because every method in that interface was.
    pub fn refresh(&self) {
        self.drop_listing();
        self.text_cache.write().unwrap().clear();
        self.hash_cache.write().unwrap().clear();
    }

    fn drop_listing(&self) {
        let mut files = self.files.write().unwrap();
        self.generation.fetch_add(1, Ordering::Relaxed);
        *files = None;
    }

    /// Depth-first over the tree, collecting indexable paths.
    ///
    /// Boxed at the recursive call because an `async fn` that calls itself has an
    /// infinitely sized future. The box is a `Pin`, not an allocation per level
    /// of intent: a vault is a handful of directories deep and this is once per
    /// `list()`.
    ///
    /// A directory that cannot be read is SKIPPED and the walk continues, which
    /// is how this backend hands back a partial vault. That is a deliberate
    /// disagreement with [`crate::vault::webdav`], which refuses a listing it
    /// could not get: over HTTP there is no directory to stat first, and the
    /// result of swallowing is a vault that answers every query with zero rows
    /// and no reason. `src/main.rs` compensates here by stat-ing the directory
    /// before opening it, and `tests/vault_equivalence.rs` pins both halves.
    async fn walk(&self, rel: &str, out: &mut Vec<(String, Stamp)>) {
        let abs = if rel.is_empty() {
            self.root.clone()
        } else {
            self.root.join(rel)
        };
        let mut entries = match tokio::fs::read_dir(&abs).await {
            Ok(entries) => entries,
            Err(_) => return,
        };
        loop {
            let entry = match entries.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) | Err(_) => return,
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let child_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let file_type = match entry.file_type().await {
                Ok(file_type) => file_type,
                // Node's `Dirent.isDirectory()` reads a type cached at `readdir`
                // time and answers `false` rather than throwing; an entry whose
                // type cannot be read is therefore not a directory and not a
                // file, and is skipped.
                Err(_) => continue,
            };
            if file_type.is_dir() {
                if name.starts_with('.') {
                    continue;
                }
                Box::pin(self.walk(&child_rel, out)).await;
            } else if file_type.is_file() && is_indexable(&child_rel) {
                // An unreadable stamp matches nothing, so the text is re-read.
                let stamp = match entry.metadata().await {
                    Ok(meta) => (meta.modified().ok(), meta.len()),
                    Err(_) => (None, 0),
                };
                out.push((child_rel, stamp));
            }
        }
    }

    /// Guard against a path escaping the vault root.
    ///
    /// Both refusals run before any I/O, and both are about the path's TEXT rather
    /// than about the tree: a path this backend cannot interpret the same way on
    /// every platform it might run on is refused rather than resolved on one of
    /// them and discovered on another.
    fn abs(&self, rel: &str) -> Result<PathBuf> {
        // A leading `/` names an absolute path, and the resolution below would
        // otherwise fold it onto the root as though it were relative — which is
        // how `/etc/passwd` becomes a note in this vault. It is refused here,
        // before any I/O.
        if rel.starts_with('/') {
            return Err(escapes_root(rel));
        }
        // `\` is the same class of mistake and the more dangerous of the two:
        // the root check is COMPONENT-based, and `Path::components` splits on
        // either separator on Windows. Unconditional, not `#[cfg(windows)]`.
        if rel.contains('\\') {
            return Err(backslash_in_path(rel));
        }
        let mut out = self.root.clone();
        for segment in rel.split('/') {
            match segment {
                "" | "." => {}
                // Popping past the root is what `path.resolve` does, and it is
                // what makes `../outside.md` a refusal rather than a path: the
                // resolved result simply no longer starts with the root.
                ".." => {
                    out.pop();
                }
                other => out.push(other),
            }
        }
        if !out.starts_with(&self.root) {
            return Err(escapes_root(rel));
        }
        Ok(out)
    }
}

impl FsVaultSource {
    /// Everything a write checks before it touches the note: the path is inside
    /// the vault, is not a symlink, and has a directory to live in.
    async fn prepare_write(&self, rel: &str) -> Result<PathBuf> {
        let abs = self.abs(rel)?;
        // `abs` is lexical, so a link entry passes its root check; following it
        // would write wherever it points.
        match tokio::fs::symlink_metadata(&abs).await {
            Ok(meta) if meta.file_type().is_symlink() => return Err(symlink_in_path(rel)),
            Ok(meta) if meta.is_dir() => {
                return Err(BasesError::new(format!(
                    "Refusing to write {rel}: it is a directory."
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io("stat", &abs, error)),
        }
        if let Some(parent) = abs.parent() {
            self.create_dir_inside(parent, rel).await?;
        }
        Ok(abs)
    }

    /// `mkdir -p`, refused when the directory is reached through a symlink that
    /// leaves the vault.
    ///
    /// Checked on the nearest ancestor that EXISTS and before anything is made:
    /// a check that ran afterwards would refuse the write having already created
    /// directories outside the vault.
    async fn create_dir_inside(&self, dir: &Path, rel: &str) -> Result<()> {
        let mut existing = dir;
        loop {
            match tokio::fs::symlink_metadata(existing).await {
                Ok(_) => break,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    match existing.parent() {
                        Some(parent) => existing = parent,
                        None => break,
                    }
                }
                Err(error) => return Err(io("stat", existing, error)),
            }
        }
        // A dangling link exists and does not resolve. It cannot be shown to stay
        // inside the vault, so it is refused like one that leaves.
        // The root itself may be missing, and then there is no link to follow.
        if existing.starts_with(&self.root) {
            match tokio::fs::canonicalize(existing).await {
                Ok(real) if real.starts_with(&self.root_real) => {}
                // Anything else, a denied directory above all, is not about links
                // and must not be reported as one.
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(io("resolve", existing, error));
                }
                _ => return Err(symlink_in_path(rel)),
            }
        }
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|e| io("create directory", dir, e))
    }

    /// Bring the caches in line with a write that landed.
    fn wrote(&self, rel: &str, data: &str) {
        // What goes to disk is exactly what the caller asked for — a verbatim write
        // that second-guessed its bytes would be a different tool. What goes in
        // the cache is what a READ of that file will return, which is the
        // normalised form; caching the raw bytes here would hand the next
        // `read_note` line endings no read of this file could ever produce.
        self.text_cache
            .write()
            .unwrap()
            .insert(rel.to_string(), normalise_line_endings(data));
        self.hash_cache.write().unwrap().remove(rel);
        self.drop_listing();
    }
}

/// Write `data` to a new file beside `target`, durably, and return its path.
///
/// Beside it because a rename is only atomic within one filesystem, and
/// dot-prefixed because neither Obsidian nor [`is_indexable`] looks at those.
async fn stage(target: &Path, data: &str) -> Result<PathBuf> {
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    // Bounded, so a note whose name is near the filesystem's limit still writes.
    let stem: String = name.chars().take(32).collect();
    let temp = target.with_file_name(format!(".{stem}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let staged = async {
        // The replacement keeps the mode the note had.
        let mode = tokio::fs::metadata(target).await.ok();
        write_exclusive(&temp, data, mode.map(|meta| meta.permissions())).await
    };
    if let Err(error) = staged.await {
        return Err(io("write", target, error));
    }
    Ok(temp)
}

/// Create `path`, failing if it exists, and flush it to the disk.
///
/// A file it created and could not finish is removed: left behind, half a note
/// would answer to the name and refuse the retry.
///
/// `permissions` are in force before the first byte is written. Applied
/// afterwards, a note only its owner may read sat beside itself under the
/// process's default mode for as long as the write took.
async fn write_exclusive(
    path: &Path,
    data: &str,
    permissions: Option<std::fs::Permissions>,
) -> std::io::Result<()> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if permissions.is_some() {
        options.mode(0o600);
    }
    // Outside the cleanup: a file that was already there is not ours to remove.
    let mut file = options.open(path).await?;
    let written = async {
        if let Some(permissions) = permissions {
            file.set_permissions(permissions).await?;
        }
        tokio::io::AsyncWriteExt::write_all(&mut file, data.as_bytes()).await?;
        file.sync_all().await
    };
    let written = written.await;
    if written.is_err() {
        let _ = tokio::fs::remove_file(path).await;
    }
    written
}

/// Flush the folder entry of a file just put in place, without which a power cut can
/// still undo the rename. The note is written either way, so a filesystem that
/// cannot flush a folder is no failure.
async fn sync_folder_of(path: &Path) {
    if let Some(folder) = path.parent()
        && let Ok(folder) = tokio::fs::File::open(folder).await
    {
        let _ = folder.sync_all().await;
    }
}

fn escapes_root(rel: &str) -> BasesError {
    BasesError::new(format!("Path escapes the vault root: {rel}"))
}

fn backslash_in_path(rel: &str) -> BasesError {
    BasesError::new(format!(
        "Path contains a backslash, which this backend will not resolve: {rel}. A vault path is \
         POSIX-relative and uses `/`; a backslash is a path separator on Windows, where the same \
         argument would name a different file or walk out of the root."
    ))
}

/// A write whose destination is, or is reached through, a symlink. Refused
/// rather than resolved: a vault whose notes are links is not a shape this
/// backend supports, and following one writes outside the vault.
fn symlink_in_path(rel: &str) -> BasesError {
    BasesError::new(format!(
        "Refusing to write {rel}: the destination is, or is reached through, a symlink. A vault \
         path must name a real file inside the vault, because following a link would write \
         wherever it points."
    ))
}

/// `path.resolve(root)`: absolute, with `.` and `..` folded out.
///
/// Folding happens lexically rather than through the filesystem, exactly as
/// `path.resolve` does. A symlink that leaves the vault would pass this guard;
/// the same is true of the original, and neither backend is the place to
/// resolve symlinks behind the caller's back.
fn absolute(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn io(context: &str, path: &Path, error: std::io::Error) -> BasesError {
    BasesError::new(format!("{context} {}: {error}", path.display()))
}

#[async_trait]
impl VaultSource for FsVaultSource {
    fn kind(&self) -> SourceKind {
        SourceKind::Fs
    }

    async fn list(&self) -> Result<Vec<String>> {
        if let Some(files) = self.files.read().unwrap().clone() {
            return Ok(files);
        }
        let generation = self.generation.load(Ordering::Relaxed);
        let mut found: Vec<(String, Stamp)> = Vec::new();
        self.walk("", &mut found).await;
        found.sort_by(|(a, _), (b, _)| a.cmp(b));
        let out: Vec<String> = found.iter().map(|(path, _)| path.clone()).collect();
        let stamps: HashMap<String, Stamp> = found.into_iter().collect();

        let before = std::mem::replace(&mut *self.stamps.write().unwrap(), stamps.clone());
        let unchanged = |path: &String| match (before.get(path), stamps.get(path)) {
            (Some(old), Some(new)) => old.0.is_some() && old == new,
            _ => false,
        };
        self.text_cache
            .write()
            .unwrap()
            .retain(|path, _| unchanged(path));
        self.hash_cache
            .write()
            .unwrap()
            .retain(|path, _| unchanged(path));
        // A write that landed during the walk may be missing from it. The caller
        // gets what was found; the next one lists again.
        let mut files = self.files.write().unwrap();
        if self.generation.load(Ordering::Relaxed) == generation {
            *files = Some(out.clone());
        }
        drop(files);
        Ok(out)
    }

    fn invalidate(&self) {
        self.drop_listing();
    }

    async fn read_note(&self, rel: &str) -> Result<String> {
        if let Some(text) = self.text_cache.read().unwrap().get(rel) {
            return Ok(text.clone());
        }
        let abs = self.abs(rel)?;
        // Lossy, because Node's `readFile(path, "utf8")` is: invalid bytes
        // become U+FFFD there rather than raising, and the WebDAV backend's
        // `Buffer.toString("utf8")` behaves the same way. A note that is not
        // valid UTF-8 has to read the same on both backends or the equivalence
        // suite is comparing a decoding policy rather than a backend.
        let bytes = tokio::fs::read(&abs)
            .await
            .map_err(|e| io("read", &abs, e))?;
        let text = normalise_line_endings(&String::from_utf8_lossy(&bytes));
        self.text_cache
            .write()
            .unwrap()
            .insert(rel.to_string(), text.clone());
        Ok(text)
    }

    async fn read_fresh(&self, rel: &str) -> Result<String> {
        // The cache is deliberately bypassed rather than invalidated first: the
        // write path calls this to see the note as it is now, and dropping the
        // whole cache to do it would make every write a full re-listing.
        let abs = self.abs(rel)?;
        let bytes = tokio::fs::read(&abs)
            .await
            .map_err(|e| io("read", &abs, e))?;
        let text = normalise_line_endings(&String::from_utf8_lossy(&bytes));
        // Keep the cache consistent with disk, so a later `read_note` cannot
        // hand back the pre-write copy we just superseded.
        self.text_cache
            .write()
            .unwrap()
            .insert(rel.to_string(), text.clone());
        self.hash_cache.write().unwrap().remove(rel);
        Ok(text)
    }

    /// Ask the filesystem, never the listing snapshot.
    ///
    /// The snapshot is dropped by `refresh` and by every write, and the caller
    /// here is a commit that is about to overwrite: a `refresh` landing between
    /// the check and the write would not prevent the clobber, it would just make
    /// it happen over fresher bytes. `metadata` rather than `read_note` because
    /// the question is whether the path is taken, not what it says.
    ///
    /// Only `NotFound` is absence. The TypeScript tree answers `false` for EVERY
    /// throw here, because `fs.stat` does not hand back a code the `catch` can
    /// read -- so a permissions error there reports the note as absent, and the
    /// commit that asked goes ahead and overwrites. This backend can tell the
    /// codes apart and does, because `false` here is permission to destroy
    /// something rather than an absence of information.
    async fn exists(&self, rel: &str) -> Result<bool> {
        let abs = self.abs(rel)?;
        match tokio::fs::metadata(&abs).await {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(io("stat", &abs, error)),
        }
    }

    async fn write_text(&self, rel: &str, data: &str) -> Result<()> {
        let abs = self.prepare_write(rel).await?;
        let temp = stage(&abs, data).await?;
        // `rename` replaces the entry itself, so a reader sees the old note or
        // the new one and never a truncated file, and a crash leaves the old one.
        if let Err(error) = tokio::fs::rename(&temp, &abs).await {
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(io("write", &abs, error));
        }
        sync_folder_of(&abs).await;
        self.wrote(rel, data);
        Ok(())
    }

    /// `link` rather than `rename`, because it fails when the name is taken: the
    /// filesystem decides, so nothing can appear between a check and the write.
    async fn write_new(&self, rel: &str, data: &str) -> Result<()> {
        let abs = self.prepare_write(rel).await?;
        let temp = stage(&abs, data).await?;
        let mut linked = tokio::fs::hard_link(&temp, &abs).await;
        let _ = tokio::fs::remove_file(&temp).await;
        if let Err(error) = &linked
            && error.kind() != std::io::ErrorKind::AlreadyExists
        {
            // Not every filesystem has hard links. `O_EXCL` keeps the guarantee
            // that matters here and gives up only the atomic content.
            linked = write_exclusive(&abs, data, None).await;
        }
        match linked {
            Ok(()) => {
                sync_folder_of(&abs).await;
                self.wrote(rel, data);
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(already_exists(rel))
            }
            Err(error) => Err(io("write", &abs, error)),
        }
    }

    async fn stat(&self, rel: &str) -> Result<FileStat> {
        let abs = self.abs(rel)?;
        let meta = tokio::fs::metadata(&abs)
            .await
            .map_err(|e| io("stat", &abs, e))?;
        let mtime = meta
            .modified()
            .map(DateTime::<Local>::from)
            .map_err(|e| io("read mtime of", &abs, e))?;
        Ok(FileStat {
            size: meta.len(),
            mtime: mtime.fixed_offset(),
        })
    }

    async fn hash(&self, rel: &str) -> Result<String> {
        if let Some(hash) = self.hash_cache.read().unwrap().get(rel) {
            return Ok(hash.clone());
        }
        let hash = content_hash(&self.read_note(rel).await?);
        self.hash_cache
            .write()
            .unwrap()
            .insert(rel.to_string(), hash.clone());
        Ok(hash)
    }

    async fn ensure_dir(&self, rel: &str) -> Result<()> {
        let abs = self.abs(rel)?;
        self.create_dir_inside(&abs, rel).await
    }

    /// Remove a file, reporting success for one that was never there.
    ///
    /// This is `rm --force`, and it is a deliberate divergence from WebDAV: a
    /// `DELETE` of a missing resource answers `404` there, and a delete that did
    /// not happen must not be reported as having happened. It is preserved
    /// because the filesystem backend is the reference every other backend is
    /// pinned to, and `VaultSource::delete` has no caller in `src/` yet for the
    /// difference to bite.
    async fn delete(&self, rel: &str) -> Result<()> {
        let abs = self.abs(rel)?;
        match tokio::fs::remove_file(&abs).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io("delete", &abs, error)),
        }
        self.text_cache.write().unwrap().remove(rel);
        self.hash_cache.write().unwrap().remove(rel);
        self.drop_listing();
        Ok(())
    }
}
