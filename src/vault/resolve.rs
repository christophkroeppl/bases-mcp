//! Link resolution, as Obsidian does it.
//!
//! A link names a file, and the note it stands in decides between two files of one
//! name: those below that note's folder come first, and the shortest path wins.
//! The rule is `getLinkpathDest` in the shipped bundle, measured on 1.16.2.

use std::collections::HashMap;

use unicode_normalization::UnicodeNormalization;

use crate::value::strip_note_extension;

/// ASCII-fold and lowercase, so `Página` matches `Pagina`.
///
/// NFKD first, then only the combining marks in `U+0300..=U+036F` are dropped.
/// Dropping *every* combining mark would also erase marks a decomposed
/// character legitimately carries, and `to_lowercase()` alone would leave `é`
/// as `é` where JavaScript's `String.prototype.normalize` has already taken it
/// apart — which is why `to_lowercase()` by itself does not match the original.
pub fn fold_key(s: &str) -> String {
    s.nfkd()
        .filter(|c| !is_combining_diacritic(*c))
        .collect::<String>()
        .to_lowercase()
}

/// Whether a character is in the `U+0300..=U+036F` block the original strips.
///
/// The block, and not `is_combining_mark`, because the original's regex is
/// explicit about its range and a Greek `U+1FBD` should survive the fold.
fn is_combining_diacritic(c: char) -> bool {
    matches!(c, '\u{0300}'..='\u{036F}')
}

/// The files a link can reach, by file name.
#[derive(Debug, Default)]
pub struct PathIndex {
    files: Vec<IndexedPath>,
    /// Lower-case file name, extension included -> positions in `files`.
    by_name: HashMap<String, Vec<usize>>,
    /// The same by [`fold_key`] of the name without `.md`, for [`match_name`].
    by_folded_name: HashMap<String, Vec<usize>>,
}

#[derive(Debug)]
struct IndexedPath {
    path: String,
    /// What a link is compared with: see [`link_key`].
    key: String,
}

impl PathIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a file. Files of equal rank win in the order they were added, so add
    /// them in path order.
    pub fn insert(&mut self, path: &str) {
        let key = link_key(path);
        let name = file_name(&key).to_string();
        if name.is_empty() {
            return;
        }
        let at = self.files.len();
        self.by_folded_name
            .entry(fold_key(strip_note_extension(&name)))
            .or_default()
            .push(at);
        self.by_name.entry(name).or_default().push(at);
        self.files.push(IndexedPath {
            path: path.to_string(),
            key,
        });
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    fn named(&self, name: &str) -> Option<&[usize]> {
        self.by_name.get(name).map(Vec::as_slice)
    }
}

/// Case does not count in a link, and neither does how an accent is encoded.
fn link_key(text: &str) -> String {
    text.nfc().collect::<String>().to_lowercase()
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The folder of a path, `""` at the root.
fn folder(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

/// The file `target` leads to from the note at `source`; `""` is the vault root,
/// which is where `link()` and `file()` stand.
///
/// `Note`, `Note.md`, `folder/Note`, `./Note`, `../Note` and `/Note` all work, and
/// no extension but `.md` is optional. An alias does not resolve: a bare `[[Alias]]`
/// does not in Obsidian either.
pub fn match_path(target: &str, source: &str, index: &PathIndex) -> Option<String> {
    let mut wanted = link_key(target);
    if wanted.is_empty() {
        return None;
    }
    // `v1.2` has a dot and no extension, so the name as written comes first.
    let found = file_name(&wanted)
        .contains('.')
        .then(|| index.named(file_name(&wanted)))
        .flatten();
    let candidates = match found {
        Some(candidates) => candidates,
        None => {
            wanted.push_str(".md");
            index.named(file_name(&wanted))?
        }
    };
    if let [only] = candidates
        && !wanted.contains('/')
    {
        return Some(index.files[*only].path.clone());
    }

    let source = link_key(source);
    let mut here = folder(&source).to_string();
    let exactly = |path: &str| {
        candidates
            .iter()
            .map(|&at| &index.files[at])
            .find(|file| file.key == path)
            .map(|file| file.path.clone())
    };
    // A relative path that names no file is not given up: what it came to is then
    // looked for like any other, so `./Note` can still reach `else/where/Note.md`.
    if let Some((base, rest)) = relative_to(&wanted, &here) {
        here = base;
        wanted = format!("{here}{rest}");
    }
    let absolute = wanted.strip_prefix('/');
    if let Some(hit) = exactly(absolute.unwrap_or(&wanted)) {
        return Some(hit);
    }
    if absolute.is_some() {
        return None;
    }
    // Obsidian asks how the path ENDS, so `b/Note` reaches `ab/Note.md`, and how it
    // starts, so `ab` counts as below `a`.
    candidates
        .iter()
        .map(|&at| &index.files[at])
        .filter(|file| file.key.ends_with(&wanted))
        .min_by_key(|file| (!file.key.starts_with(&here), utf16_length(&file.path)))
        .map(|file| file.path.clone())
}

/// The folder `./x` or `../x` starts from, with its slash, and the `x`; `None` for a
/// target that is not relative.
fn relative_to<'a>(target: &'a str, here: &str) -> Option<(String, &'a str)> {
    let mut here = here;
    let mut rest = target;
    if let Some(below) = target.strip_prefix("./") {
        rest = below;
    } else if !target.starts_with("../") {
        return None;
    }
    while let Some(above) = rest.strip_prefix("../") {
        rest = above;
        here = folder(here);
    }
    let base = if here.is_empty() {
        String::new()
    } else {
        format!("{here}/")
    };
    Some((base, rest))
}

/// The file an agent means by `name`: a whole path, or a file name alone, with case,
/// accents and `.md` not counting. Of several, the one spelt alike, then the
/// shortest path.
///
/// Stricter than a link about folders, because a note is WRITTEN by this name:
/// `s/Note` ends `Projects/Note` and reaches it as a link, and must not overwrite it.
/// Looser about accents, which `[[Pagina]]` is not, or it would be a backlink of
/// `Página.md` that Obsidian does not show.
pub fn match_name(name: &str, index: &PathIndex) -> Option<String> {
    let spelt = link_key(name);
    let spelt = strip_note_extension(&spelt);
    let wanted = fold_key(spelt);
    index
        .by_folded_name
        // Split before folding, which turns the `／` a name may hold into a `/`.
        .get(&fold_key(file_name(spelt)))?
        .iter()
        .map(|&at| &index.files[at])
        .filter(|file| !spelt.contains('/') || fold_key(strip_note_extension(&file.key)) == wanted)
        .min_by_key(|file| {
            let key = strip_note_extension(&file.key);
            let alike = key == spelt || file_name(key) == spelt;
            (!alike, utf16_length(&file.path))
        })
        .map(|file| file.path.clone())
}

/// Obsidian ranks by `String.length`, a count of UTF-16 code units, and an emoji in
/// a folder name is where that parts from characters and from bytes.
fn utf16_length(path: &str) -> usize {
    path.chars().map(char::len_utf16).sum()
}
