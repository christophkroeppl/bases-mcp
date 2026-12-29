//! What a write, a draft commit and a query cost, and that paying less for them
//! changes no answer.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bases_mcp::base::QueryOptions;
use bases_mcp::drafts::{AddNoteOptions, AddNoteToBaseResult};
use bases_mcp::error::BasesError;
use bases_mcp::service::Resolver;
use bases_mcp::value::BasesValue;
use bases_mcp::vault::{
    FileStat, FsVaultSource, SourceKind, Vault, VaultSource, WebdavVaultOptions, WebdavVaultSource,
};
use tempfile::TempDir;

use common::VaultFile;
use common::fake_dav::{BASE_URL, FakeDav, SharedTransport};
use common::futures_block_on;

fn note_text(index: usize) -> String {
    let folder = index / 100;
    let prose = "lorem ipsum dolor sit amet consectetur adipiscing elit sed do eiusmod \
tempor incididunt ut labore et dolore magna aliqua enim ad minim veniam "
        .repeat(12);
    format!(
        "---\ntitle: Note {index}\nstatus: active\npriority: {}\ntags:\n  - ticket\nproject: \"[[Note {}]]\"\ndue: 2026-01-05\n---\n\n# Note {index}\n\n{prose}\n\n[[Note {}]] [[folder-{folder}/Note {}]] [[note {}]] [[Missing Note]] [[Note {}#Section|alias]]\n",
        index % 5,
        (index + 1) % 3000,
        (index + 2) % 3000,
        (index + 3) % 3000,
        (index + 4) % 3000,
        (index + 5) % 3000,
    )
}

fn seed(dir: &std::path::Path) {
    for folder in 0..30 {
        std::fs::create_dir_all(dir.join(format!("folder-{folder}"))).unwrap();
    }
    for index in 0..3000 {
        let path = dir
            .join(format!("folder-{}", index / 100))
            .join(format!("Note {index}.md"));
        std::fs::write(path, note_text(index)).unwrap();
    }
    std::fs::write(
        dir.join("Timing.base"),
        r#"filters:
  and:
    - '/^Note /.matches(title)'
    - '/^act/.matches(status)'
formulas:
  doubled: priority * 2
  has_digit: "/[0-9]/.matches(title)"
  linked: if(formula.has_digit, file.backlinks.length, formula.doubled)
views:
  - type: table
    name: All
    order:
      - file.name
      - title
      - status
      - formula.has_digit
      - formula.linked
    sort:
      - property: status
        direction: ASC
      - property: file.name
        direction: DESC
    groupBy:
      property: status
      direction: ASC
"#,
    )
    .unwrap();
}

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

#[test]
#[ignore = "timing harness; run explicitly with --ignored --nocapture"]
fn timings_on_a_synthetic_vault() {
    let dir = TempDir::new().unwrap();
    seed(dir.path());

    let mut opens = Vec::new();
    for _ in 0..3 {
        let started = Instant::now();
        let resolver = futures_block_on(Resolver::open_dir(dir.path())).unwrap();
        opens.push(started.elapsed());
        drop(resolver);
    }

    let resolver = futures_block_on(Resolver::open_dir(dir.path())).unwrap();

    let mut writes = Vec::new();
    for round in 0..5 {
        let path = format!("folder-0/Note {}.md", round);
        let mut text = note_text(round);
        text.push_str(&format!("\nedit {round}\n"));
        let started = Instant::now();
        futures_block_on(resolver.write_note(&path, &text, None)).unwrap();
        writes.push(started.elapsed());
    }

    let mut creates = Vec::new();
    for round in 0..5 {
        let started = Instant::now();
        futures_block_on(resolver.create_note(
            &format!("folder-1/Created {round}.md"),
            &note_text(4000 + round),
        ))
        .unwrap();
        creates.push(started.elapsed());
    }

    let mut drafts = Vec::new();
    for round in 0..3 {
        let path = format!("folder-2/Draft {round}.md");
        let started = Instant::now();
        let options = AddNoteOptions {
            base: Some("Timing.base".to_string()),
            path: Some(path.clone()),
            ..Default::default()
        };
        let proposal = match futures_block_on(resolver.add_note_to_base(&options)).unwrap() {
            bases_mcp::drafts::AddNoteToBaseResult::Proposal(p) => p,
            other => panic!("expected a proposal, got {other:?}"),
        };
        let commit = AddNoteOptions {
            draft_id: Some(proposal.draft_id),
            content: Some(note_text(5000 + round)),
            ..Default::default()
        };
        futures_block_on(resolver.add_note_to_base(&commit)).unwrap();
        drafts.push(started.elapsed());
    }

    let mut queries = Vec::new();
    for _ in 0..5 {
        let started = Instant::now();
        let result = futures_block_on(
            resolver.query("Timing.base", &bases_mcp::base::QueryOptions::default()),
        )
        .unwrap();
        assert!(!result.rows.is_empty());
        queries.push(started.elapsed());
    }

    println!("open:        {:?} median", median(opens));
    println!("write_note:  {:?} median", median(writes));
    println!("create_note: {:?} median", median(creates));
    println!("draft commit:{:?} median", median(drafts));
    println!("query:       {:?} median", median(queries));
}

const CHECK_BASE: &str = r#"filters:
  and:
    - 'status == "active"'
views:
  - type: table
    name: All
    order:
      - file.name
"#;

fn requests_of(server: &FakeDav) -> Vec<(String, String)> {
    server
        .requests()
        .iter()
        .map(|request| {
            let rest = request.url.strip_prefix(BASE_URL).unwrap_or(&request.url);
            let decoded = rest
                .split('/')
                .map(|segment| {
                    percent_encoding::percent_decode_str(segment)
                        .decode_utf8_lossy()
                        .into_owned()
                })
                .collect::<Vec<_>>()
                .join("/");
            (
                request.method.clone(),
                decoded.trim_matches('/').to_string(),
            )
        })
        .collect()
}

fn clear_requests(server: &FakeDav) {
    server.requests.write().unwrap().clear();
}

fn dav_resolver(files: Vec<VaultFile>) -> (Arc<FakeDav>, Resolver) {
    let server = Arc::new(FakeDav::new(files));
    let source = WebdavVaultSource::new(
        WebdavVaultOptions::new(BASE_URL)
            .with_transport(Box::new(SharedTransport(Arc::clone(&server)))),
    )
    .expect("the fake's base URL is a valid one");
    let resolver = futures_block_on(Resolver::open(Box::new(source))).expect("the vault opens");
    (server, resolver)
}

fn dav_files(count: usize) -> Vec<VaultFile> {
    let mut files: Vec<VaultFile> = (0..count)
        .map(|index| VaultFile {
            path: format!("Notes/Note{index}.md"),
            content: format!("---\nstatus: active\n---\n\n# Note{index}\n"),
        })
        .collect();
    files.push(VaultFile {
        path: "Check.base".to_string(),
        content: CHECK_BASE.to_string(),
    });
    files
}

#[test]
fn one_write_costs_the_same_requests_whatever_the_vault_holds() {
    let mut writes: Vec<Vec<(String, String)>> = Vec::new();
    let mut drafts: Vec<Vec<(String, String)>> = Vec::new();
    for count in [5_usize, 60] {
        let (server, resolver) = dav_resolver(dav_files(count));
        futures_block_on(resolver.load_base("Check.base")).expect("the base loads");

        clear_requests(&server);
        futures_block_on(resolver.write_note(
            "Notes/Note0.md",
            "---\nstatus: active\n---\n\n# Note0\n\nedited prose here\n",
            None,
        ))
        .expect("the write lands");
        writes.push(requests_of(&server));

        clear_requests(&server);
        let propose = AddNoteOptions {
            base: Some("Check.base".to_string()),
            path: Some("Notes/Drafted.md".to_string()),
            ..Default::default()
        };
        let proposal = match futures_block_on(resolver.add_note_to_base(&propose))
            .expect("the draft proposes")
        {
            AddNoteToBaseResult::Proposal(proposal) => proposal,
            other => panic!("expected a proposal, got {other:?}"),
        };
        let commit = AddNoteOptions {
            draft_id: Some(proposal.draft_id),
            content: Some(proposal.content),
            ..Default::default()
        };
        futures_block_on(resolver.add_note_to_base(&commit)).expect("the draft commits");
        drafts.push(requests_of(&server));
    }

    assert_eq!(writes[0], writes[1], "a write's requests ignore vault size");
    assert_eq!(
        drafts[0], drafts[1],
        "a draft commit's requests ignore vault size"
    );
    assert_eq!(
        writes[0],
        vec![
            ("GET".to_string(), "Notes/Note0.md".to_string()),
            ("PUT".to_string(), "Notes/Note0.md".to_string()),
            ("GET".to_string(), "Notes/Note0.md".to_string()),
            ("PROPFIND".to_string(), "Notes/Note0.md".to_string()),
        ],
        "one write touches only the note it wrote"
    );
    assert_eq!(
        drafts[0],
        vec![
            ("PROPFIND".to_string(), "Notes/Drafted.md".to_string()),
            ("MKCOL".to_string(), "Notes".to_string()),
            ("PROPFIND".to_string(), "Notes/Drafted.md".to_string()),
            ("PUT".to_string(), "Notes/Drafted.md".to_string()),
            ("GET".to_string(), "Notes/Drafted.md".to_string()),
            ("PROPFIND".to_string(), "Notes/Drafted.md".to_string()),
        ],
        "one draft commit touches only the note it creates"
    );

    for (method, path) in writes[0].iter().chain(drafts[0].iter()) {
        if method == "GET" {
            assert!(
                ["Notes/Note0.md", "Notes/Drafted.md", "Check.base"].contains(&path.as_str()),
                "no other note is fetched: {path}"
            );
        }
    }
}

#[test]
fn the_next_freshen_after_a_write_lists_but_gets_only_what_changed() {
    let files = vec![
        VaultFile {
            path: "Notes/A.md".to_string(),
            content: "---\nstatus: active\n---\n\n# A\n".to_string(),
        },
        VaultFile {
            path: "Notes/B.md".to_string(),
            content: "---\nstatus: active\n---\n\n# B\n".to_string(),
        },
        VaultFile {
            path: "Notes/C.md".to_string(),
            content: "---\nstatus: active\n---\n\n# C\n".to_string(),
        },
    ];
    let (server, resolver) = dav_resolver(files);
    futures_block_on(resolver.write_note(
        "Notes/A.md",
        "---\nstatus: active\n---\n\n# A\n\nour edit\n",
        None,
    ))
    .expect("the write lands");
    server.put_outside(
        "Notes/B.md",
        "---\nstatus: outside\n---\n\n# B\n\nan outside edit, longer than before\n",
    );

    clear_requests(&server);
    futures_block_on(resolver.freshen()).expect("the vault freshens");
    let requests = requests_of(&server);
    assert!(
        requests.iter().any(|(method, _)| method == "PROPFIND"),
        "the freshen lists the vault: {requests:?}"
    );
    let gets: BTreeSet<&str> = requests
        .iter()
        .filter(|(method, _)| method == "GET")
        .map(|(_, path)| path.as_str())
        .collect();
    assert_eq!(
        gets,
        BTreeSet::from(["Notes/A.md", "Notes/B.md"]),
        "only the notes that changed are fetched again"
    );

    let record = resolver
        .vault()
        .note("Notes/B.md")
        .expect("the outside edit is indexed");
    assert_eq!(
        record.frontmatter["status"],
        BasesValue::String("outside".to_string()),
        "the outside edit between the write and the freshen is seen"
    );
}

#[test]
fn a_note_that_could_not_be_reindexed_still_forces_the_next_listing() {
    let dir = TempDir::new().expect("a temp dir is writable");
    let resolver = fs_resolver(dir.path(), &[("A.md", "# A\n")]);
    std::fs::write(dir.path().join("B.md"), "# B\n").expect("an outside edit");
    futures_block_on(resolver.vault().refresh_note("Gone.md")).expect_err("nothing to read");
    assert!(!resolver.vault().has_note("B.md"));

    // An index this young would otherwise answer for another hour.
    futures_block_on(resolver.vault().freshen(Duration::from_secs(3600))).expect("lists again");
    assert!(resolver.vault().has_note("B.md"));
}

#[test]
fn a_reindexed_note_is_measured_afresh_even_when_a_listing_is_in_hand() {
    let (server, resolver) = dav_resolver(dav_files(2));
    let longer = "---\nstatus: active\n---\n\nlonger than it was when it was listed\n";
    // The listing predates this text, as one that raced the write does.
    server.put_outside("Notes/Note0.md", longer);
    futures_block_on(resolver.backend().read_fresh("Notes/Note0.md")).expect("reads");
    futures_block_on(resolver.vault().refresh_note("Notes/Note0.md")).expect("reindexes");
    let record = resolver.vault().note("Notes/Note0.md").expect("indexed");
    assert_eq!(record.size, longer.len() as u64);
}

#[test]
fn a_note_touched_without_an_edit_reports_its_new_time() {
    let dir = TempDir::new().expect("a temp dir is writable");
    let resolver = fs_resolver(dir.path(), &[("A.md", "see [[A]]\n")]);
    let before = resolver.vault().note("A.md").expect("indexed").mtime;
    let file = std::fs::File::options()
        .write(true)
        .open(dir.path().join("A.md"))
        .expect("opens");
    file.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(86_400))
        .expect("touches");
    futures_block_on(resolver.reload()).expect("reindexes");
    let after = resolver.vault().note("A.md").expect("indexed").mtime;
    assert_ne!(before, after);
    assert_eq!(after.timestamp(), 86_400);
}

struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

const SEED: u64 = 0x9E37_79B9_7F4A_7C15;

fn generated_content(rng: &mut XorShift, path: &str, targets: &[String]) -> String {
    let pick = |rng: &mut XorShift| targets[rng.below(targets.len())].clone();
    let stem = path
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .trim_end_matches(".md");
    format!(
        "---\nstatus: s{}\nlink: \"[[{}]]\"\ntags:\n  - ticket\ndue: 2026-01-05\n---\n\n# {stem}\n\n- [ ] a task\n\ntext #inline{} [[{}]] [[{}#Head]] [[{}|alias]] ![[{}]] [[{stem}.md]] [[{stem}]]\n",
        rng.below(5),
        pick(rng),
        rng.below(3),
        pick(rng),
        pick(rng),
        pick(rng),
        pick(rng),
    )
}

fn divergence(live: &Vault, fresh: &Vault, spellings: &[String]) -> Option<String> {
    if live.note_paths() != fresh.note_paths() {
        return Some(format!(
            "note paths differ: live {:?} fresh {:?}",
            live.note_paths(),
            fresh.note_paths()
        ));
    }
    if live.base_paths() != fresh.base_paths()
        || live.resolve_base("T.base") != fresh.resolve_base("T.base")
    {
        return Some("bases differ".to_string());
    }
    for path in live.note_paths() {
        let (a, b) = (
            live.note(&path).expect("live note"),
            fresh.note(&path).expect("fresh note"),
        );
        let checks: Vec<(&str, String, String)> = vec![
            (
                "frontmatter",
                format!("{:?}", a.frontmatter),
                format!("{:?}", b.frontmatter),
            ),
            ("size", a.size.to_string(), b.size.to_string()),
            ("mtime", a.mtime.to_string(), b.mtime.to_string()),
            (
                "links",
                format!("{:?}", live.links_for(&path)),
                format!("{:?}", fresh.links_for(&path)),
            ),
            (
                "embeds",
                format!("{:?}", live.embeds_for(&path)),
                format!("{:?}", fresh.embeds_for(&path)),
            ),
            (
                "backlinks",
                format!("{:?}", live.backlinks_for(&path)),
                format!("{:?}", fresh.backlinks_for(&path)),
            ),
            (
                "tags",
                format!("{:?}", live.tags_for(&path)),
                format!("{:?}", fresh.tags_for(&path)),
            ),
            (
                "tasks",
                format!("{:?}", live.tasks_for(&path)),
                format!("{:?}", fresh.tasks_for(&path)),
            ),
        ];
        for (what, live_value, fresh_value) in checks {
            if live_value != fresh_value {
                return Some(format!(
                    "{path} {what}: live {live_value} fresh {fresh_value}"
                ));
            }
        }
    }
    for spelling in spellings {
        if live.backlinks_for(spelling) != fresh.backlinks_for(spelling) {
            return Some(format!("backlinks of {spelling} differ"));
        }
        if live.resolve(spelling) != fresh.resolve(spelling) {
            return Some(format!(
                "resolve({spelling}): live {:?} fresh {:?}",
                live.resolve(spelling),
                fresh.resolve(spelling)
            ));
        }
    }
    None
}

#[test]
fn the_index_after_many_writes_answers_like_a_fresh_one() {
    let dir = TempDir::new().expect("a temp dir is writable");
    let mut paths: Vec<String> = Vec::new();
    for folder in ["a", "B", "Café", "deep/nested"] {
        for stem in ["Note", "note", "NOTÉ", "Readme", "X", "Longer Name"] {
            paths.push(format!("{folder}/{stem}.md"));
        }
    }
    paths.push("Note.md".to_string());
    paths.push("Readme.md".to_string());

    let spellings: Vec<String> = [
        "Note",
        "note",
        "NOTE",
        "a/Note",
        "a/Note.md",
        "B/note",
        "café/NOTÉ",
        "Café/Note",
        "deep/nested/X",
        "X.md",
        "Longer Name",
        "Missing",
        "Readme",
        "a/Readme#Head",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let targets: Vec<String> = paths
        .iter()
        .map(|path| path.trim_end_matches(".md").to_string())
        .chain([
            "Missing".to_string(),
            "note".to_string(),
            "NOTÉ".to_string(),
        ])
        .collect();

    let mut rng = XorShift(SEED);
    for path in &paths[..paths.len() / 2] {
        let abs = dir.path().join(path);
        std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
        std::fs::write(&abs, generated_content(&mut rng, path, &targets)).unwrap();
    }
    let resolver = futures_block_on(Resolver::open_dir(dir.path())).expect("the vault opens");

    for op in 0..150 {
        let path = paths[rng.below(paths.len())].clone();
        match rng.below(4) {
            0 | 1 => {
                let content = generated_content(&mut rng, &path, &targets);
                if resolver.vault().has_note(&path) {
                    futures_block_on(resolver.write_note(&path, &content, None))
                        .unwrap_or_else(|e| panic!("seed {SEED} op {op}: write {path}: {e}"));
                } else {
                    futures_block_on(resolver.create_note(&path, &content))
                        .unwrap_or_else(|e| panic!("seed {SEED} op {op}: create {path}: {e}"));
                }
            }
            2 => {
                let bases = ["a/T.base", "B/T.base"];
                let path = if rng.below(4) == 0 {
                    bases[rng.below(2)].to_string()
                } else {
                    path
                };
                let abs = dir.path().join(&path);
                if let Some(parent) = abs.parent() {
                    std::fs::create_dir_all(parent).unwrap();
                }
                std::fs::write(&abs, generated_content(&mut rng, &path, &targets)).unwrap();
                resolver.vault().mark_stale();
                futures_block_on(resolver.freshen())
                    .unwrap_or_else(|e| panic!("seed {SEED} op {op}: freshen: {e}"));
            }
            _ => {
                let path = if rng.below(4) == 0 {
                    "a/T.base".to_string()
                } else {
                    path
                };
                let abs = dir.path().join(&path);
                let _ = std::fs::remove_file(&abs);
                resolver.vault().mark_stale();
                futures_block_on(resolver.freshen())
                    .unwrap_or_else(|e| panic!("seed {SEED} op {op}: freshen: {e}"));
            }
        }

        let fresh_source = FsVaultSource::new(dir.path()).expect("a vault root");
        let fresh = Vault::new(Box::new(fresh_source));
        futures_block_on(fresh.load()).expect("the fresh vault loads");
        if let Some(diff) = divergence(resolver.vault(), &fresh, &spellings) {
            panic!("seed {SEED} diverged at op {op}: {diff}");
        }
    }
}

fn fs_resolver(dir: &std::path::Path, files: &[(&str, &str)]) -> Resolver {
    for (path, content) in files {
        let abs = dir.join(path);
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&abs, content).unwrap();
    }
    futures_block_on(Resolver::open_dir(dir)).expect("the vault opens")
}

#[test]
fn a_draft_that_changes_another_notes_resolution_is_seen_in_verification() {
    const BACKLINK_BASE: &str = r#"filters:
  and:
    - "file.backlinks.length > 0"
views:
  - type: table
    name: All
    order:
      - file.name
"#;
    let dir = TempDir::new().expect("a temp dir is writable");
    let resolver = fs_resolver(
        dir.path(),
        &[
            ("Backlinky.base", BACKLINK_BASE),
            ("a/Note.md", "# A\n"),
            ("Other.md", "see [[note]]\n"),
        ],
    );

    let propose = AddNoteOptions {
        base: Some("Backlinky.base".to_string()),
        path: Some("Note.md".to_string()),
        ..Default::default()
    };
    let proposal =
        match futures_block_on(resolver.add_note_to_base(&propose)).expect("the draft proposes") {
            AddNoteToBaseResult::Proposal(proposal) => proposal,
            other => panic!("expected a proposal, got {other:?}"),
        };
    let commit = AddNoteOptions {
        draft_id: Some(proposal.draft_id),
        content: Some("# Draft\n".to_string()),
        ..Default::default()
    };
    let result = futures_block_on(resolver.add_note_to_base(&commit))
        .expect("the draft verifies through the overlay");
    assert!(result.is_commit(), "the draft commits: {result:?}");
    assert!(
        resolver
            .vault()
            .backlinks_for("Note.md")
            .iter()
            .any(|value| *value == BasesValue::String("Other.md".to_string())),
        "the other note now links to the drafted note"
    );

    let before = resolver.vault().note_paths();
    let propose = AddNoteOptions {
        base: Some("Backlinky.base".to_string()),
        path: Some("Lonely.md".to_string()),
        ..Default::default()
    };
    let proposal = match futures_block_on(resolver.add_note_to_base(&propose))
        .expect("the second draft proposes")
    {
        AddNoteToBaseResult::Proposal(proposal) => proposal,
        other => panic!("expected a proposal, got {other:?}"),
    };
    let commit = AddNoteOptions {
        draft_id: Some(proposal.draft_id),
        content: Some("# Lonely\n".to_string()),
        ..Default::default()
    };
    let failed = futures_block_on(resolver.add_note_to_base(&commit));
    assert!(failed.is_err(), "an unlinked draft is refused: {failed:?}");
    assert_eq!(
        resolver.vault().note_paths(),
        before,
        "a failed verification leaves the live index untouched"
    );
    assert!(resolver.vault().note("Lonely.md").is_none());
}

struct GateSource {
    files: BTreeMap<String, String>,
    list_calls: Arc<AtomicUsize>,
    inflight: Arc<AtomicUsize>,
    max_inflight: Arc<AtomicUsize>,
    delays: BTreeMap<String, usize>,
    failures: BTreeMap<String, String>,
}

#[async_trait::async_trait]
impl VaultSource for GateSource {
    fn kind(&self) -> SourceKind {
        SourceKind::Fs
    }

    async fn list(&self) -> Result<Vec<String>, BasesError> {
        self.list_calls.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        // Backwards, because the trait promises no order.
        Ok(self.files.keys().rev().cloned().collect())
    }

    async fn read_note(&self, path: &str) -> Result<String, BasesError> {
        let now = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_inflight.fetch_max(now, Ordering::SeqCst);
        tokio::task::yield_now().await;
        for _ in 0..self.delays.get(path).copied().unwrap_or(0) {
            tokio::task::yield_now().await;
        }
        self.inflight.fetch_sub(1, Ordering::SeqCst);
        if let Some(message) = self.failures.get(path) {
            return Err(BasesError::new(message.clone()));
        }
        Ok(self.files[path].clone())
    }

    async fn read_fresh(&self, path: &str) -> Result<String, BasesError> {
        self.read_note(path).await
    }

    async fn exists(&self, path: &str) -> Result<bool, BasesError> {
        Ok(self.files.contains_key(path))
    }

    async fn write_text(&self, _path: &str, _data: &str) -> Result<(), BasesError> {
        unreachable!("the gate source does not write")
    }

    async fn stat(&self, path: &str) -> Result<FileStat, BasesError> {
        Ok(FileStat {
            size: self.files[path].len() as u64,
            mtime: chrono::DateTime::from_timestamp_millis(0)
                .expect("the epoch is representable")
                .fixed_offset(),
        })
    }

    async fn hash(&self, _path: &str) -> Result<String, BasesError> {
        unreachable!("the gate source does not hash")
    }

    async fn ensure_dir(&self, _path: &str) -> Result<(), BasesError> {
        unreachable!("the gate source does not write")
    }

    async fn delete(&self, _path: &str) -> Result<(), BasesError> {
        unreachable!("the gate source does not write")
    }
}

fn gate_source(files: &[(&str, &str)]) -> (Arc<GateSource>, Vault) {
    let source = Arc::new(GateSource {
        files: files
            .iter()
            .map(|(path, content)| (path.to_string(), content.to_string()))
            .collect(),
        list_calls: Arc::new(AtomicUsize::new(0)),
        inflight: Arc::new(AtomicUsize::new(0)),
        max_inflight: Arc::new(AtomicUsize::new(0)),
        delays: BTreeMap::new(),
        failures: BTreeMap::new(),
    });
    let vault = Vault::with_source(source.clone() as Arc<dyn VaultSource>);
    (source, vault)
}

#[test]
fn fetches_overlap_but_never_more_than_eight_at_once() {
    let owned: Vec<(String, String)> = (0..20)
        .map(|index| (format!("Note{index:02}.md"), "# note\n".to_string()))
        .collect();
    let refs: Vec<(&str, &str)> = owned
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    let (source, vault) = gate_source(&refs);
    futures_block_on(vault.load()).expect("the vault loads");
    let peak = source.max_inflight.load(Ordering::SeqCst);
    assert!(peak <= 8, "at most eight fetches in flight, saw {peak}");
    assert!(peak > 1, "fetches overlap, saw a peak of {peak}");
    assert_eq!(source.list_calls.load(Ordering::SeqCst), 1, "one listing");
}

#[test]
fn two_concurrent_loads_list_the_vault_once() {
    let (source, vault) = gate_source(&[("Note.md", "# note\n")]);
    let vault = Arc::new(vault);
    let (first, second) = futures_block_on(async { futures::join!(vault.load(), vault.load()) });
    first.expect("the first load");
    second.expect("the second load");
    assert_eq!(
        source.list_calls.load(Ordering::SeqCst),
        1,
        "the second caller reuses the first caller's listing"
    );
}

#[test]
fn the_first_fetch_error_in_path_order_wins() {
    let mut delays = BTreeMap::new();
    delays.insert("A.md".to_string(), 40);
    let mut failures = BTreeMap::new();
    failures.insert(
        "A.md".to_string(),
        "AAAA failed first in path order".to_string(),
    );
    failures.insert(
        "B.md".to_string(),
        "BBBB failed second in path order".to_string(),
    );
    let source = Arc::new(GateSource {
        files: [
            ("A.md".to_string(), "# a\n".to_string()),
            ("B.md".to_string(), "# b\n".to_string()),
            ("C.md".to_string(), "# c\n".to_string()),
        ]
        .into_iter()
        .collect(),
        list_calls: Arc::new(AtomicUsize::new(0)),
        inflight: Arc::new(AtomicUsize::new(0)),
        max_inflight: Arc::new(AtomicUsize::new(0)),
        delays,
        failures,
    });
    let vault = Vault::with_source(source as Arc<dyn VaultSource>);
    let error = futures_block_on(vault.load()).expect_err("the load fails");
    assert!(
        error.message().contains("AAAA"),
        "the earliest path's error wins: {}",
        error.message()
    );
    assert!(
        !error.message().contains("BBBB"),
        "the later path's error loses: {}",
        error.message()
    );
}

#[test]
fn a_filter_error_in_a_later_note_beats_a_column_error_in_an_earlier_one() {
    const BASE: &str = r#"filters:
  and:
    - "priority * 2 > 0"
views:
  - type: table
    name: All
    order:
      - file.name
      - "file.["
"#;
    let dir = TempDir::new().expect("a temp dir is writable");
    let resolver = fs_resolver(
        dir.path(),
        &[
            ("FilterFirst.base", BASE),
            ("A.md", "---\npriority: 1\n---\n\n# A\n"),
            ("B.md", "---\npriority: abc\n---\n\n# B\n"),
        ],
    );
    let error = futures_block_on(resolver.query("FilterFirst.base", &QueryOptions::default()))
        .expect_err("the query fails");
    assert!(
        error.message().to_lowercase().contains("number"),
        "the filter error from the later note wins: {}",
        error.message()
    );
}

#[test]
fn a_broken_file_column_errors_only_when_a_row_exists() {
    const NO_MATCH: &str = r#"filters:
  and:
    - 'status == "never"'
views:
  - type: table
    name: All
    order:
      - "file.["
"#;
    const MATCH: &str = r#"filters:
  and:
    - 'status == "active"'
views:
  - type: table
    name: All
    order:
      - "file.["
"#;
    let dir = TempDir::new().expect("a temp dir is writable");
    let resolver = fs_resolver(
        dir.path(),
        &[
            ("NoMatch.base", NO_MATCH),
            ("Match.base", MATCH),
            ("A.md", "---\nstatus: active\n---\n\n# A\n"),
        ],
    );
    let empty = futures_block_on(resolver.query("NoMatch.base", &QueryOptions::default()))
        .expect("no row, no column error");
    assert!(empty.rows.is_empty());
    let error = futures_block_on(resolver.query("Match.base", &QueryOptions::default()))
        .expect_err("a row reaches the broken column");
    let refusal = bases_mcp::parser::parse("file.[").expect_err("not an expression");
    assert_eq!(error.message(), refusal.message());
}

#[test]
fn a_formula_capturing_the_formula_namespace_is_not_changed_by_later_formulas() {
    const BASE: &str = r#"formulas:
  aaa: formula
  zzz: '"later"'
views:
  - type: table
    name: All
    order:
      - file.name
      - formula.aaa
      - formula.zzz
"#;
    let dir = TempDir::new().expect("a temp dir is writable");
    let resolver = fs_resolver(dir.path(), &[("Capture.base", BASE), ("A.md", "# A\n")]);
    let result = futures_block_on(resolver.query("Capture.base", &QueryOptions::default()))
        .expect("the query resolves");
    assert_eq!(result.rows.len(), 1);
    let row = &result.rows[0];
    match &row.formula["aaa"] {
        BasesValue::Namespace(map) => assert!(
            map.is_empty(),
            "the capture is the namespace as it stood: {map:?}"
        ),
        other => panic!("expected the captured namespace, got {other:?}"),
    }
    assert_eq!(row.formula["zzz"], BasesValue::String("later".to_string()));
    assert!(matches!(
        row.values["formula.aaa"],
        BasesValue::Namespace(ref map) if map.is_empty()
    ));
}

#[test]
fn two_alternating_regex_literals_stay_correct() {
    const BASE: &str = r#"formulas:
  has_a: "/a/.matches(title)"
  has_b: "/b/.matches(title)"
views:
  - type: table
    name: All
    order:
      - file.name
      - formula.has_a
      - formula.has_b
"#;
    let dir = TempDir::new().expect("a temp dir is writable");
    let resolver = fs_resolver(
        dir.path(),
        &[
            ("Regexes.base", BASE),
            ("A.md", "---\ntitle: apple\n---\n\n# A\n"),
            ("B.md", "---\ntitle: berry\n---\n\n# B\n"),
            ("C.md", "---\ntitle: cherry\n---\n\n# C\n"),
        ],
    );
    let result = futures_block_on(resolver.query("Regexes.base", &QueryOptions::default()))
        .expect("the query resolves");
    let by_path: BTreeMap<&str, (&BasesValue, &BasesValue)> = result
        .rows
        .iter()
        .map(|row| {
            (
                row.path.as_str(),
                (&row.formula["has_a"], &row.formula["has_b"]),
            )
        })
        .collect();
    let truthy = BasesValue::Bool(true);
    let falsy = BasesValue::Bool(false);
    assert_eq!(by_path["A.md"], (&truthy, &falsy));
    assert_eq!(by_path["B.md"], (&falsy, &truthy));
    assert_eq!(by_path["C.md"], (&falsy, &falsy));
}
