//! The vault layer: the one place vault content is read from and written to, and
//! the index over it.
//!
//! Two backends live in the submodules — the local filesystem and a WebDAV
//! client — plus an in-memory fake in `tests/` used as the equivalence oracle.
//! Everything above [`source::VaultSource`] is pure, so the backends are
//! interchangeable by construction, and `tests/vault_equivalence.rs` is what
//! makes that a claim rather than a hope.
//!
//! Two behaviours deliberately differ between backends, and both are commented
//! where they happen rather than papered over here: an unreadable directory is
//! skipped by the filesystem source and refused by the WebDAV one, and a
//! `delete` of a file that was never there is tolerated by both for different
//! reasons. `docs/divergences.md` is where such a difference is recorded.
//!
//! # The index
//!
//! Link resolution follows Obsidian rather than intuition, and there are two
//! rules behind it, neither of which is what you would guess:
//!
//!  - A bare `[[Alias]]` does NOT resolve. `aliases` feeds the link *suggester*,
//!    which emits the piped form `[[Real Name|Alias]]`. Verified on 1.13.7.
//!  - Of two notes with one name, a link reaches the one below its own note's
//!    folder first, and then the one with the shortest path. See [`resolve`].
//!
//! The index is immutable once built and lives behind one `RwLock<Arc<_>>`: a
//! reload builds a whole new one and swaps the pointer. The vault is handed out
//! as an `Arc<Vault>`, because every `file.*` accessor is a closure that has to
//! reach back into the index from inside the evaluator.

pub mod fs;
pub mod resolve;
pub mod source;
pub mod webdav;

pub use fs::{FsVaultSource, content_hash};
pub use resolve::{PathIndex, fold_key, match_name, match_path};
pub use source::{
    FileStat, SourceKind, VaultSource, is_base_path, is_indexable, is_note_path,
    normalise_line_endings,
};
pub use webdav::{
    DavOperation, DavRequest, DavRequestOptions, DavResource, DavResponse, Depth, WebdavError,
    WebdavMethod, WebdavTransport, WebdavVaultOptions, WebdavVaultSource, dav_refusal,
    parse_dav_date, parse_multistatus, vault_path_from_href, vault_relative_path,
};

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::RwLock;
use std::time::Instant;

use chrono::{DateTime, FixedOffset};
use futures_util::stream::{self, StreamExt, TryStreamExt};
use regex::Regex;

use crate::error::{BasesError, Result};
use crate::note::{ParsedNote, TaskItem, WikiLink, parse_note_with_embeds};
use crate::value::{BasesDate, BasesValue, FileAccessors, FileValue, strip_extension};

/// One indexed note, with its frontmatter already coerced.
#[derive(Debug, Clone)]
pub struct NoteRecord {
    pub path: String,
    pub parsed: ParsedNote,
    /// The frontmatter with link-shaped values turned into links.
    ///
    /// `Rc` because every `file.properties` access hands the evaluator a whole
    /// map and the index holds the same one for every row of a query.
    pub frontmatter: Arc<BTreeMap<String, BasesValue>>,
    pub size: u64,
    pub mtime: DateTime<FixedOffset>,
}

/// One consistent reading of the vault.
///
/// Built whole and swapped in behind one pointer, so no reader can pair the new
/// notes with the old backlinks.
#[derive(Default)]
struct Index {
    /// `Arc` per record so `note()` can hand one out without holding the map
    /// borrowed. The map is a `BTreeMap` rather than an insertion-ordered one
    /// because path order, whatever order a backend lists in, is what breaks a link
    /// tie between paths of one length.
    notes: BTreeMap<String, Arc<NoteRecord>>,
    bases: Vec<String>,
    by_path: Arc<PathIndex>,
    /// Bases under their full path and their file name. Apart from `by_path`,
    /// so a `[[Tickets]]` link can never resolve to a Base.
    bases_by_path: Arc<PathIndex>,
    /// The path a link resolved to -> the notes that link to it.
    backlinks: HashMap<String, Vec<Arc<str>>>,
    /// Whether this index was ever built. Distinct from `built_at`, which a
    /// write clears to mark the vault stale while the index itself stands.
    loaded: bool,
}

/// How many notes a (re)load fetches at once. Over WebDAV each is a round trip,
/// so one at a time is slow; small, because the server is often a home machine.
const MAX_FETCHES: usize = 8;

/// The vault: a backend, and the index over it.
pub struct Vault {
    /// `Arc` so a snapshot can share the backend with the vault it came from.
    source: Arc<dyn VaultSource>,
    index: RwLock<Arc<Index>>,
    /// When the current index was built; `None` when there is none, or when it is
    /// known not to describe the storage any more.
    built_at: RwLock<Option<Instant>>,
    /// Held across a rebuild, so callers that find the index stale together do
    /// not each list the vault.
    rebuilding: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for Vault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let index = self.index();
        f.debug_struct("Vault")
            .field("source", &self.source.kind())
            .field("notes", &index.notes.len())
            .field("bases", &index.bases.len())
            .finish()
    }
}

impl Vault {
    pub fn new(source: Box<dyn VaultSource>) -> Self {
        Self::with_source(Arc::from(source))
    }

    /// Index a vault whose backend is already shared.
    pub fn with_source(source: Arc<dyn VaultSource>) -> Self {
        Self {
            source,
            index: RwLock::new(Arc::default()),
            built_at: RwLock::new(None),
            rebuilding: tokio::sync::Mutex::new(()),
        }
    }

    fn index(&self) -> Arc<Index> {
        Arc::clone(&self.index.read().unwrap())
    }

    /// This vault as it stands now, unaffected by any later reload.
    ///
    /// What a query runs against. The accessors on every `FileValue` reach back
    /// into the vault long after the row was picked, and a reload landing in
    /// between would answer half of one query from each reading.
    pub fn snapshot(&self) -> Arc<Self> {
        Arc::new(Self {
            source: Arc::clone(&self.source),
            index: RwLock::new(self.index()),
            built_at: RwLock::new(*self.built_at.read().unwrap()),
            rebuilding: tokio::sync::Mutex::new(()),
        })
    }

    pub fn source_kind(&self) -> SourceKind {
        self.source.kind()
    }

    /// The underlying backend, for writes that must bypass the snapshot.
    pub fn backend(&self) -> &dyn VaultSource {
        self.source.as_ref()
    }

    pub fn has_note(&self, path: &str) -> bool {
        self.index().notes.contains_key(path)
    }

    pub fn has_base(&self, path: &str) -> bool {
        self.index().bases.iter().any(|base| base == path)
    }

    /// Build the index. Safe to call repeatedly; use [`Vault::reload`] to force a
    /// rebuild after writes.
    pub async fn load(&self) -> Result<()> {
        if self.built_at.read().unwrap().is_some() {
            return Ok(());
        }
        let _building = self.rebuilding.lock().await;
        if self.built_at.read().unwrap().is_some() {
            return Ok(());
        }
        self.rebuild().await
    }

    /// Re-list the storage and rebuild from what is there now.
    pub async fn reload(&self) -> Result<()> {
        let _building = self.rebuilding.lock().await;
        self.relist().await
    }

    /// Reload if the index is older than `max_age` or marked stale.
    ///
    /// The vault is edited by Obsidian and by sync clients, none of which tell
    /// this process, so an index that only moved on our own writes would answer
    /// from the day the server started. Age is what bounds that without paying
    /// for a listing on every call.
    pub async fn freshen(&self, max_age: std::time::Duration) -> Result<()> {
        let is_fresh = || {
            self.built_at
                .read()
                .unwrap()
                .is_some_and(|built| built.elapsed() < max_age)
        };
        if is_fresh() {
            return Ok(());
        }
        let _building = self.rebuilding.lock().await;
        // Whoever held the lock may have just done this.
        if is_fresh() {
            return Ok(());
        }
        self.relist().await
    }

    /// Record that the storage has moved on, so the next [`Self::freshen`]
    /// reloads however recent the index is.
    pub fn mark_stale(&self) {
        *self.built_at.write().unwrap() = None;
    }

    /// Rebuild from the source's current listing.
    async fn rebuild(&self) -> Result<()> {
        // Taken before the listing: a change that lands while this runs is then
        // at most one `max_age` away from being seen.
        let started = Instant::now();
        let previous = self.index();
        let paths = self.source.list().await?;

        let mut bases: Vec<String> = Vec::new();
        let mut note_paths: Vec<String> = Vec::new();
        for path in paths {
            if is_base_path(&path) {
                bases.push(path);
            } else if is_note_path(&path) {
                note_paths.push(path);
            }
        }
        bases.sort();
        note_paths.sort();

        // `buffered` yields in PATH order, so which error a failing load reports
        // does not depend on which request finished first, and `try_collect`
        // starts no further fetch once it has reached that error.
        let source = &self.source;
        let fetched: Vec<(String, String, FileStat)> = stream::iter(note_paths)
            .map(|path| async move {
                let text = source.read_note(&path).await?;
                let stat = source.stat(&path).await?;
                Ok::<_, BasesError>((path, text, stat))
            })
            .buffered(MAX_FETCHES)
            .try_collect()
            .await?;

        let mut notes: BTreeMap<String, Arc<NoteRecord>> = BTreeMap::new();
        for (path, text, stat) in fetched {
            let record = record_for(&path, &text, stat, previous.notes.get(&path));
            notes.insert(path, record);
        }

        let index = build_index(&previous, notes, bases);
        *self.index.write().unwrap() = Arc::new(index);
        *self.built_at.write().unwrap() = Some(started);
        Ok(())
    }

    /// Swap in an index with one note refreshed from the backend, instead of
    /// re-listing and re-reading the whole vault after a write of our own.
    ///
    /// The vault is marked stale, under the lock and whether or not this
    /// succeeds, so the NEXT `freshen()` re-lists. The full reload a write used to
    /// do also picked up outside edits, and without that they would now be seen
    /// later than before.
    pub async fn refresh_note(&self, path: &str) -> Result<()> {
        let _building = self.rebuilding.lock().await;
        self.mark_stale();
        let previous = self.index();
        if !previous.loaded || is_base_path(path) || !is_indexable(path) {
            return self.relist().await;
        }
        // A listing already under way when the write landed may have been kept since,
        // and it would answer `stat` with the size the note had before.
        self.source.invalidate();
        let text = self.source.read_note(path).await?;
        let stat = self.source.stat(path).await?;
        let record = record_for(path, &text, stat, previous.notes.get(path));
        let mut notes = previous.notes.clone();
        notes.insert(path.to_string(), record);
        let index = build_index(&previous, notes, previous.bases.clone());
        *self.index.write().unwrap() = Arc::new(index);
        Ok(())
    }

    /// Ask the storage again and rebuild. The caller holds `rebuilding`.
    async fn relist(&self) -> Result<()> {
        self.source.invalidate();
        self.rebuild().await
    }

    /// This vault with one unsaved note overlaid, for draft verification.
    ///
    /// No I/O: the index is built from the current one plus the draft, so
    /// verification exercises the real link resolution without touching the
    /// backend at all.
    pub(crate) fn with_unsaved_note(
        &self,
        path: &str,
        text: &str,
        mtime: DateTime<FixedOffset>,
    ) -> Arc<Self> {
        let previous = self.index();
        // As `create_note` will write it, so the verdict and the size are about the
        // note that lands and not about the CRLF an agent's editor may have sent.
        let text = normalise_line_endings(text);
        let stat = FileStat {
            size: text.len() as u64,
            mtime,
        };
        let record = record_for(path, &text, stat, None);
        let mut notes = previous.notes.clone();
        notes.insert(path.to_string(), record);
        let index = build_index(&previous, notes, previous.bases.clone());
        Arc::new(Self {
            source: Arc::clone(&self.source),
            index: RwLock::new(Arc::new(index)),
            built_at: RwLock::new(*self.built_at.read().unwrap()),
            rebuilding: tokio::sync::Mutex::new(()),
        })
    }

    /// Every indexed note, in path order.
    pub fn note_paths(&self) -> Vec<String> {
        self.index().notes.keys().cloned().collect()
    }

    pub fn base_paths(&self) -> Vec<String> {
        self.index().bases.clone()
    }

    pub fn note(&self, path: &str) -> Option<Arc<NoteRecord>> {
        self.index().notes.get(path).cloned()
    }

    /// A note's text with CRLF normalised to LF — see [`VaultSource::read_note`].
    pub async fn read_note(&self, path: &str) -> Result<String> {
        self.source.read_note(path).await
    }

    /// Resolve a link target to a vault path, or `None` when unresolved.
    ///
    /// For a name an agent gives. A link inside a note goes through
    /// [`match_path`], which also asks where the link stands.
    pub fn resolve(&self, target: &str) -> Option<String> {
        match_name(target, &self.index().by_path)
    }

    /// Where a link leads that stands in no note: `link()`, `file()` and text.
    pub fn resolve_from_root(&self, target: &str) -> Option<String> {
        self.index().resolve(target, "")
    }

    /// Resolve what a caller or an embed calls a Base to its vault path.
    ///
    /// A full path, or a bare file name for a Base in any folder. The `.base` is
    /// required, because without it the name is a note's.
    pub fn resolve_base(&self, target: &str) -> Option<String> {
        self.resolve_base_from(target, "")
    }

    /// The same for an embed in the note at `source`, which prefers the Bases near it.
    pub fn resolve_base_from(&self, target: &str, source: &str) -> Option<String> {
        if !target.to_lowercase().ends_with(source::BASE_EXT) {
            return None;
        }
        match_path(target, source, &self.index().bases_by_path)
    }

    /// A `FileValue` with accessors bound to this vault.
    ///
    /// Takes `&Arc<Self>` because every accessor is a closure that has to reach
    /// the index, and a closure cannot borrow from a plain `&self` that does not
    /// outlive it. That is why the vault is shared rather than owned.
    pub fn file_value(self: &Arc<Self>, path: &str) -> FileValue {
        // One allocation for the closures below: this runs once per row.
        let shared: Arc<str> = Arc::from(path);
        // Every accessor is spelled out rather than built by a helper, because each
        // one has a different return type and a helper would have to be generic over
        // a type it cannot name.
        let tags = {
            let vault = Arc::clone(self);
            let path = Arc::clone(&shared);
            Arc::new(move || vault.tags_for(&path)) as _
        };
        let links = {
            let vault = Arc::clone(self);
            let path = Arc::clone(&shared);
            Arc::new(move || vault.links_for(&path)) as _
        };
        let embeds = {
            let vault = Arc::clone(self);
            let path = Arc::clone(&shared);
            Arc::new(move || vault.embeds_for(&path)) as _
        };
        let backlinks = {
            let vault = Arc::clone(self);
            let path = Arc::clone(&shared);
            Arc::new(move || vault.backlinks_for(&path)) as _
        };
        let properties = {
            let vault = Arc::clone(self);
            let path = Arc::clone(&shared);
            Arc::new(move || vault.properties_for(&path)) as _
        };
        // `file.ctime` and `file.mtime` read the SAME value, deliberately: a note's
        // creation time is recorded by neither backend, and a `FileStat` carries one
        // instant. Wired to one accessor rather than two so the coupling is visible
        // here rather than implied by two identical bodies.
        let mtime = {
            let vault = Arc::clone(self);
            let path = Arc::clone(&shared);
            Arc::new(move || vault.instant_for(&path)) as _
        };
        let ctime = Arc::clone(&mtime);
        let size = {
            let vault = Arc::clone(self);
            let path = Arc::clone(&shared);
            Arc::new(move || vault.size_for(&path)) as _
        };
        let tasks = {
            let vault = Arc::clone(self);
            let path = Arc::clone(&shared);
            Arc::new(move || vault.tasks_for(&path)) as _
        };
        let vault = Arc::clone(self);
        let resolve = Arc::new(move |target: &str| {
            vault
                .resolve_from_root(target)
                .map(|resolved| vault.file_value(&resolved))
        });

        let accessors = FileAccessors {
            tags,
            links,
            embeds,
            backlinks,
            properties,
            ctime,
            mtime,
            size,
            tasks,
            resolve,
            // Obsidian's `file.linksTo` asks whether the OTHER file links here,
            // which is the question `file.backlinks` already answers. The resolver
            // reaches for backlinks, so this stays false rather than paying for a
            // second pass over the index.
            links_to: Arc::new(|_| false),
        };
        FileValue::new(path.to_string(), accessors)
    }

    /// A `FileValue` for `path`, or `None` when the note does not exist.
    pub fn file_for(self: &Arc<Self>, path: &str) -> Option<FileValue> {
        self.note(path).map(|_| self.file_value(path))
    }

    /// `file.tags` covers frontmatter and body, and every element keeps its `#`
    /// prefix -- confirmed against `base:query format=json` on Obsidian 1.13.7,
    /// which emits `"Tags": "#Contacts, #Kontakte"`.
    ///
    /// The elements are TAGS, not plain strings. Obsidian's `file.tags` is a
    /// `TagListValue`, and the class is load-bearing: `file.tags == "project"`
    /// is false because a tag list is never loose-equal to a bare string,
    /// while `file.tags.contains("project")` is true because `contains` on a tag
    /// list is a tag match rather than an equality. Measured against Obsidian
    /// 1.14.4.
    pub fn tags_for(&self, path: &str) -> Vec<BasesValue> {
        let Some(note) = self.note(path) else {
            return Vec::new();
        };
        // The body's come first. Measured on 1.16.2.
        let mut out: Vec<BasesValue> = note
            .parsed
            .inline_tags
            .iter()
            .map(|tag| BasesValue::Tag(format!("#{tag}")))
            .collect();
        out.extend(frontmatter_tags(&note.parsed.frontmatter));
        dedupe(out)
    }

    /// `file.links`: every link in the frontmatter, then the body's links and
    /// embeds.
    pub fn links_for(&self, path: &str) -> Vec<BasesValue> {
        self.index().links_for(path)
    }

    pub fn embeds_for(&self, path: &str) -> Vec<BasesValue> {
        let index = self.index();
        let Some(note) = index.notes.get(path) else {
            return Vec::new();
        };
        note.parsed
            .embeds
            .iter()
            .map(|embed: &WikiLink| {
                index.link_value_for(path, &full_target(embed), embed.display.as_deref())
            })
            .collect()
    }

    /// `file.backlinks` is indexed, not read live -- see `docs/divergences.md` D18.
    pub fn backlinks_for(&self, path: &str) -> Vec<BasesValue> {
        self.index()
            .backlinks
            .get(path)
            .map(|sources| {
                sources
                    .iter()
                    .map(|source| BasesValue::Link {
                        target: source.to_string(),
                        display: Some(strip_extension(source.rsplit('/').next().unwrap_or(source))),
                        resolved: Some(source.to_string()),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `file.tasks` is a documented extension, not part of the official surface.
    pub fn tasks_for(&self, path: &str) -> Vec<BasesValue> {
        let Some(note) = self.note(path) else {
            return Vec::new();
        };
        note.parsed.tasks.iter().map(task_value).collect()
    }

    /// `file.properties` for a note, or an empty map for one that is not indexed.
    fn properties_for(&self, path: &str) -> BTreeMap<String, BasesValue> {
        self.note(path)
            .map(|note| (*note.frontmatter).clone())
            .unwrap_or_default()
    }

    /// The instant `file.mtime` and `file.ctime` both report, or the epoch for a
    /// note that is not indexed.
    fn instant_for(&self, path: &str) -> BasesDate {
        let mtime = self.note(path).map(|note| note.mtime).unwrap_or_else(epoch);
        BasesDate::new(mtime, false)
    }

    fn size_for(&self, path: &str) -> u64 {
        self.note(path).map(|note| note.size).unwrap_or(0)
    }
}

impl Index {
    fn resolve(&self, target: &str, source: &str) -> Option<String> {
        match_path(target, source, &self.by_path)
    }

    /// A link as an element of `source`'s `file.links` or `file.embeds`.
    ///
    /// `[[#Heading]]` has no target of its own: it leads back into `source`,
    /// which makes the note its own backlink.
    fn link_value_for(&self, source: &str, target: &str, alias: Option<&str>) -> BasesValue {
        BasesValue::Link {
            target: target.to_string(),
            display: link_display(target, alias),
            resolved: self.destination(source, target),
        }
    }

    /// The note a link in `source` leads to. The `#subpath` names a place inside it.
    fn destination(&self, source: &str, target: &str) -> Option<String> {
        let before = target.split('#').next().unwrap_or(target);
        if before.is_empty() {
            Some(source.to_string())
        } else {
            self.resolve(before, source)
        }
    }

    /// `value` with its links resolved from `source`, or `None` when it holds none.
    ///
    /// A property keeps where its links lead, because the note that wrote them
    /// decides that and an expression reading them has forgotten which it was.
    fn with_destinations(&self, source: &str, value: &BasesValue) -> Option<BasesValue> {
        match value {
            BasesValue::Link {
                target, display, ..
            } => Some(BasesValue::Link {
                target: target.clone(),
                display: display.clone(),
                resolved: self.destination(source, target),
            }),
            BasesValue::List(items) => {
                let linked: Vec<Option<BasesValue>> = items
                    .iter()
                    .map(|item| self.with_destinations(source, item))
                    .collect();
                linked.iter().any(Option::is_some).then(|| {
                    BasesValue::List(
                        linked
                            .into_iter()
                            .zip(items)
                            .map(|(linked, item)| linked.unwrap_or_else(|| item.clone()))
                            .collect(),
                    )
                })
            }
            BasesValue::Namespace(map) => self
                .properties_with_destinations(source, map)
                .map(|map| BasesValue::Namespace(Arc::new(map))),
            _ => None,
        }
    }

    fn properties_with_destinations(
        &self,
        source: &str,
        properties: &BTreeMap<String, BasesValue>,
    ) -> Option<BTreeMap<String, BasesValue>> {
        let linked: Vec<(&String, BasesValue)> = properties
            .iter()
            .filter_map(|(key, value)| Some((key, self.with_destinations(source, value)?)))
            .collect();
        if linked.is_empty() {
            return None;
        }
        let mut out = properties.clone();
        for (key, value) in linked {
            out.insert(key.clone(), value);
        }
        Some(out)
    }

    /// Repeats are kept: a note that links somewhere twice holds two links.
    ///
    /// Measured on 1.16.2 with one note holding each shape: a wikilink under ANY
    /// frontmatter key counts, at any depth and in a list; plain text naming a
    /// note does not; and an embed is a link.
    fn links_for(&self, path: &str) -> Vec<BasesValue> {
        let Some(note) = self.notes.get(path) else {
            return Vec::new();
        };
        let mut out: Vec<BasesValue> = Vec::new();
        for (target, display) in &note.parsed.frontmatter_links {
            out.push(self.link_value_for(path, target, display.as_deref()));
        }
        let (embeds, links): (Vec<_>, Vec<_>) =
            note.parsed.links.iter().partition(|link| link.embedded);
        for link in links.into_iter().chain(embeds) {
            out.push(self.link_value_for(path, &full_target(link), link.display.as_deref()));
        }
        out
    }
}

/// The target as written, `#subpath` included, which is the link's data.
fn full_target(link: &WikiLink) -> String {
    match &link.subpath {
        Some(subpath) => format!("{}#{subpath}", link.target),
        None => link.target.clone(),
    }
}

/// The text Obsidian gives a link it found in a note: the alias, or the target
/// with its subpath spelled `Note > Heading`. An empty alias is no text at all.
///
/// Only elements of `file.links` have it. The same link read as a PROPERTY keeps
/// no display of its own.
fn link_display(target: &str, alias: Option<&str>) -> Option<String> {
    if let Some(alias) = alias {
        let alias = alias.trim();
        return if alias.is_empty() {
            None
        } else {
            Some(alias.to_string())
        };
    }
    let parts: Vec<&str> = target.split('#').filter(|part| !part.is_empty()).collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" > "))
    }
}

/// The frontmatter half of `file.tags`.
///
/// Looser than the property itself: a list that holds a number is not a tag
/// list, but its STRINGS are still tags of the note. A comma is not a separator,
/// and an element with a space in it is not a tag. Measured on 1.16.2.
///
/// Reads the frontmatter BEFORE coercion, which would have made a date of a tag
/// that spells one.
fn frontmatter_tags(frontmatter: &BTreeMap<String, BasesValue>) -> Vec<BasesValue> {
    let Some((_, value)) = frontmatter
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("tags"))
    else {
        return Vec::new();
    };
    value
        .to_list()
        .iter()
        .filter_map(|item| match item {
            // An all-string list was typed already, which put the `#` in front
            // of whatever spacing the author left.
            BasesValue::Tag(text) => Some(text.strip_prefix('#').unwrap_or(text)),
            BasesValue::String(text) => Some(text.as_str()),
            _ => None,
        })
        .map(str::trim)
        .filter(|text| !text.is_empty() && !text.contains(' '))
        .map(|text| BasesValue::tag(text.to_string()))
        .collect()
}

/// Whether a note's segments, end to end, are exactly `text`.
fn text_matches_segments(text: &str, segments: &[crate::note::Segment]) -> bool {
    let mut rest = text;
    for segment in segments {
        let Some(next) = rest.strip_prefix(segment.raw()) else {
            return false;
        };
        rest = next;
    }
    rest.is_empty()
}

/// A note's record, reusing what `previous` already worked out from equal text.
///
/// The text decides and not the stat: a server's clock ticks in whole seconds, so
/// an equal stat does not prove an equal note.
fn record_for(
    path: &str,
    text: &str,
    stat: FileStat,
    previous: Option<&Arc<NoteRecord>>,
) -> Arc<NoteRecord> {
    if let Some(previous) = previous
        && text_matches_segments(text, &previous.parsed.segments)
    {
        if previous.size == stat.size && previous.mtime == stat.mtime {
            return Arc::clone(previous);
        }
        return Arc::new(NoteRecord {
            size: stat.size,
            mtime: stat.mtime,
            ..(**previous).clone()
        });
    }
    let parsed = parse_note_with_embeds(path, text);
    let frontmatter = coerce_frontmatter(&parsed.frontmatter);
    Arc::new(NoteRecord {
        path: path.to_string(),
        parsed,
        frontmatter: Arc::new(frontmatter),
        size: stat.size,
        mtime: stat.mtime,
    })
}

/// In path order, which breaks a tie between paths of one length.
fn path_index<'a>(paths: impl IntoIterator<Item = &'a String>) -> PathIndex {
    let mut index = PathIndex::new();
    for path in paths {
        index.insert(path);
    }
    index
}

/// The notes `path` links to, each once however often it is linked.
///
/// By the path the link resolved to. A link that reaches no note is nobody's
/// backlink, and its text may spell the name of one, as `[[Foo.pdf]]` does.
///
/// From the same `links_for` the query path reads, so a backlink and a
/// `file.links` entry are the same fact. It resolves against `by_path`, which
/// therefore has to be in place first.
fn backlink_targets(index: &Index, path: &str) -> BTreeSet<String> {
    index
        .links_for(path)
        .into_iter()
        .filter_map(|link| match link {
            BasesValue::Link { resolved, .. } => resolved,
            _ => None,
        })
        .collect()
}

/// The next index from the previous one, the new notes and the bases list.
///
/// An unchanged note path set shares the path index and adjusts backlinks by
/// the notes whose links changed; a changed set rebuilds both, since any
/// note's link may now resolve elsewhere. Unchanged bases share their index.
fn build_index(
    previous: &Index,
    notes: BTreeMap<String, Arc<NoteRecord>>,
    bases: Vec<String>,
) -> Index {
    let same_paths = previous.notes.len() == notes.len() && previous.notes.keys().eq(notes.keys());
    let same_bases = previous.bases == bases;
    let by_path = if same_paths {
        Arc::clone(&previous.by_path)
    } else {
        Arc::new(path_index(notes.keys()))
    };
    let bases_by_path = if same_bases {
        Arc::clone(&previous.bases_by_path)
    } else {
        Arc::new(path_index(&bases))
    };

    let mut next = Index {
        notes,
        bases,
        by_path,
        bases_by_path,
        backlinks: HashMap::new(),
        loaded: true,
    };

    let relinked: Vec<(String, BTreeMap<String, BasesValue>)> = next
        .notes
        .iter()
        .filter(|(path, record)| {
            // Untouched, among the same paths: its links lead where they did.
            !same_paths
                || !previous
                    .notes
                    .get(*path)
                    .is_some_and(|old| Arc::ptr_eq(old, record))
        })
        .filter_map(|(path, record)| {
            let linked = next.properties_with_destinations(path, &record.frontmatter)?;
            (linked != *record.frontmatter).then(|| (path.clone(), linked))
        })
        .collect();
    for (path, frontmatter) in relinked {
        if let Some(record) = next.notes.get_mut(&path) {
            Arc::make_mut(record).frontmatter = Arc::new(frontmatter);
        }
    }

    if same_paths {
        next.backlinks = previous.backlinks.clone();
        // Both maps hold the same keys in the same order.
        let pairs = previous.notes.iter().zip(next.notes.values());
        for ((path, old), new) in pairs {
            if Arc::ptr_eq(old, new) || old.parsed == new.parsed {
                continue;
            }
            let before = backlink_targets(previous, path);
            let after = backlink_targets(&next, path);
            for target in before.difference(&after) {
                remove_backlink(&mut next.backlinks, target, path);
            }
            for target in after.difference(&before) {
                add_backlink(&mut next.backlinks, target, path);
            }
        }
    } else {
        for path in next.notes.keys() {
            for target in backlink_targets(&next, path) {
                add_backlink(&mut next.backlinks, &target, path);
            }
        }
    }
    next
}

/// Each list stays in note path order, which is the order a fresh build gives.
fn add_backlink(backlinks: &mut HashMap<String, Vec<Arc<str>>>, target: &str, path: &str) {
    let entry = backlinks.entry(target.to_string()).or_default();
    match entry.binary_search_by(|source| source.as_ref().cmp(path)) {
        Ok(_) => {}
        Err(at) => entry.insert(at, Arc::from(path)),
    }
}

fn remove_backlink(backlinks: &mut HashMap<String, Vec<Arc<str>>>, target: &str, path: &str) {
    let emptied = match backlinks.get_mut(target) {
        Some(entry) => match entry.binary_search_by(|source| source.as_ref().cmp(path)) {
            Ok(at) => {
                entry.remove(at);
                entry.is_empty()
            }
            Err(_) => false,
        },
        None => false,
    };
    if emptied {
        backlinks.remove(target);
    }
}

fn epoch() -> DateTime<FixedOffset> {
    DateTime::from_timestamp_millis(0)
        .expect("the epoch is representable")
        .fixed_offset()
}

/// A note's tags without repeats, keeping the first of each. Spelling counts:
/// `#body` and `#Body` both stay. Measured on 1.16.2.
fn dedupe(values: Vec<BasesValue>) -> Vec<BasesValue> {
    let mut seen: BTreeMap<String, ()> = BTreeMap::new();
    let mut out: Vec<BasesValue> = Vec::new();
    for value in values {
        if seen.insert(value.to_display_string(), ()).is_none() {
            out.push(value);
        }
    }
    out
}

/// Convert frontmatter values into the types Obsidian's Bases reads them as.
///
/// Obsidian coerces a frontmatter STRING before it types anything, and the
/// order is **Link → URL → Date**. Measured against Obsidian 1.14.4 (the
/// installer reports 1.12.4) with a live `base:query` probe; the observations
/// are recorded in `docs/divergences.md`.
///
/// - `[[Some Note]]` is a **Link**, compared by resolved target rather than by
///   text. Without this `project.contains(link(this.file.name))` silently fails,
///   because one side would be a link and the other a plain string.
/// - `https://example.com` is a **URL**, a distinct type whose `isType` answers
///   "url".
/// - `2026-01-05` is a **Date**, at LOCAL midnight. A date-only string and a
///   datetime on the same day compare equal.
///
/// Two things Obsidian does NOT coerce, and neither does this:
///
/// - A **markdown link** (`[Business](Projects/Business)`) stays a String.
///   Only the `[[...]]` form is a Link.
/// - The `tags` key is typed **before** this runs: the YAML reader builds a
///   tag list (`BasesValue::Tag`, `#` forced on) for a `tags` property that is
///   a string or a list of strings, at any depth and case-insensitively. A tag
///   is therefore never a Link, a URL or a Date, and a mixed list is left
///   exactly as written. See `note::tag_list`.
///
/// A Link made here is left UNRESOLVED, and `file.links` resolves the same target
/// at query time. The parity suite was calibrated against that, and it has to be
/// the same on every build: resolving against whatever index happened to exist
/// would give a property one value on the first load and another after a reload.
pub fn coerce_frontmatter(data: &BTreeMap<String, BasesValue>) -> BTreeMap<String, BasesValue> {
    data.iter()
        .map(|(key, value)| (key.clone(), coerce_value(value)))
        .collect()
}

/// Coerce one value, and the values inside it.
fn coerce_value(value: &BasesValue) -> BasesValue {
    match value {
        BasesValue::List(items) => BasesValue::List(items.iter().map(coerce_value).collect()),
        BasesValue::Namespace(map) => BasesValue::Namespace(std::sync::Arc::new(
            map.iter()
                .map(|(k, v)| (k.clone(), coerce_value(v)))
                .collect(),
        )),
        BasesValue::String(text) => coerce_string(text),
        other => other.clone(),
    }
}

/// Coerce a string into a Link, a URL or a Date, in that order.
///
/// Nothing is trimmed: Obsidian's own matchers run against the string as
/// written, so `" [[Some Note]] "` and `" 2026-01-05 "` are plain strings.
fn coerce_string(text: &str) -> BasesValue {
    if let Some((target, display)) = wikilink(text) {
        return BasesValue::Link {
            target,
            display,
            resolved: None,
        };
    }
    if is_url(text) {
        return BasesValue::Url {
            text: text.to_string(),
        };
    }
    if let Some(date) = crate::stdlib::parse_date_loose(text) {
        return BasesValue::Date(date);
    }
    BasesValue::String(text.to_string())
}

/// `[[Target]]`, `[[Target|Display]]` and `[[Target#Subpath]]`.
///
/// The LAST `|` ends the target of a link that is a property VALUE: `[[a|b|c]]`
/// has the target `a|b`. The entry it makes in `file.links` ends at the first one,
/// and [`crate::note`] reads that. Measured on 1.16.2.
///
/// The `#Subpath` stays **in the target**: `[[Some Note#Section]]` has a target
/// of `Some Note#Section`, a length of 17, and `contains("#")` is true. The link
/// still resolves, because resolution takes the part before the `#`.
fn wikilink(text: &str) -> Option<(String, Option<String>)> {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let inner = PATTERN
        .get_or_init(|| Regex::new(r"^\[\[([^\]]*)\]\]$").expect("the wikilink pattern is valid"))
        .captures(text)?
        .get(1)?
        .as_str();
    Some(match inner.rsplit_once('|') {
        Some((target, display)) => (target.to_string(), Some(display.to_string())),
        None => (inner.to_string(), None),
    })
}

/// Whether a string is a URL, and so a URL rather than a plain string.
///
/// Obsidian's rule, measured against 1.14.4: the string must contain no space
/// and must parse as an absolute URL. The consequences are all measured:
///
/// | string | URL? | why |
/// |---|---|---|
/// | `https://example.com` | yes | |
/// | `ftp://example.com` | yes | any scheme parses |
/// | `mailto:a@b.com` | yes | |
/// | `foo:bar`, `a:b` | yes | a scheme with an opaque body |
/// | `HTTPS://EXAMPLE.COM` | yes | the scheme is case-insensitive |
/// | `example.com` | no | no scheme |
/// | `//example.com` | no | no scheme |
/// | `https://` | no | no host |
/// | `https://example.com/a b` | no | a space disqualifies it |
///
/// A URL with no host is rejected because the parser demands one, and a URL
/// with a space is rejected before the parser is even reached.
fn is_url(text: &str) -> bool {
    if text.is_empty() || text.contains(' ') {
        return false;
    }
    // The WHATWG parser decides the rest. See `docs/divergences.md` D11.
    url::Url::parse(text).is_ok()
}

/// A task's shape follows the Obsidian CLI's `tasks format=json` output:
/// `{ status, text, file, line }`.
///
/// `file` and `line` are dropped by the original, which is why a task round-trips
/// through a query as three fields rather than four.
pub fn task_value(task: &TaskItem) -> BasesValue {
    let mut out = BTreeMap::new();
    out.insert(
        "status".to_string(),
        BasesValue::String(if task.checked {
            "x".to_string()
        } else {
            " ".to_string()
        }),
    );
    out.insert("text".to_string(), BasesValue::String(task.text.clone()));
    out.insert("completed".to_string(), BasesValue::Bool(task.checked));
    BasesValue::Namespace(Arc::new(out))
}
