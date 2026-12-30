//! Parity against the live Obsidian CLI.
//!
//! This is the only test that can catch a divergence from Obsidian, and it is
//! the reason the port exists. It needs the testing vault registered in Obsidian,
//! so it SKIPS — visibly, never vacuously — when the CLI cannot answer.
//!
//! # Why "visibly" matters so much here
//!
//! Obsidian's CLI exits 0 even when its bridge is dead and prints nothing. An
//! availability check that trusts the exit code therefore reports "available",
//! every query returns an empty string, and a suite that treats an empty result
//! as a pass reports GREEN while having compared nothing. That is the exact
//! failure mode this suite exists to catch, so [`available`] requires non-empty
//! stdout, and [`available`] is asserted to be false for a dead bridge.
//!
//! Only `AllNotes.base` is a genuine oracle: it never references `this`, so the
//! CLI can answer it. `Tickets.base` scopes itself with `this`, which the CLI
//! cannot bind — it returns `[]` — and is asserted as the known divergence.

use bases_mcp::base::QueryOptions;
use bases_mcp::parity::{Cli, compare_rows};
use bases_mcp::render::markdown::RenderStyle;
use bases_mcp::service::Resolver;

// Every integration test is its own crate, and no suite needs every helper here.
// The module carries its own `dead_code` allow, so this declaration needs
// nothing beside it.
mod common;

use common::{futures_block_on, vault_dir};

/// The name Obsidian knows the testing vault by. It is `vault`, after the
/// directory name, not the path.
const CLI_VAULT: &str = "vault";

/// Whether the CLI can answer a real query.
///
/// `obsidian version` is not enough. The bridge reports a version and then
/// returns empty for every query while it is still handing the vault over to
/// a newly started app, and an exit code is not a signal in either case —
/// Obsidian exits 0 even when the bridge is down. So the probe is an actual
/// `base:query`, and it must produce PARSEABLE, NON-EMPTY ROWS: a half-started
/// bridge answers `version` and then returns "" for every query, so a
/// non-empty check on raw stdout would pass while nothing can be compared.
fn available(cli: &Cli) -> bool {
    matches!(
        cli.query_json("AllNotes.base", Some("All")),
        Ok(rows) if !rows.is_empty()
    )
}

/// Held by every test that reads the registered vault.
///
/// `temporary_bases_answer_as_the_cli_answers` adds notes to it, and
/// `AllNotes.base` would list them.
fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // A failed test poisons the lock, and must not fail the others with it.
    ALONE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn cli() -> Cli {
    Cli::new(
        std::env::var("OBSIDIAN_BIN").unwrap_or_else(|_| "obsidian".into()),
        CLI_VAULT,
    )
}

/// Require a live CLI, or say clearly that this run compared nothing.
///
/// Rust's test harness has no skip: a test that returns early reports `ok`. That
/// is the vacuous-green failure this project already had once, so instead of
/// returning early this PANICS unless `BASES_MCP_ALLOW_SKIP=1`. That makes an
/// unverified parity run loud by default and deliberate to opt into, which is
/// the opposite of the original bug.
///
/// Returns true when the CLI answered and the caller should compare, and false
/// when the run is deliberately unverified — reached only through the same
/// opt-in, so "compared nothing" is never a silent pass.
fn require_cli(cli: &Cli) -> bool {
    if available(cli) {
        return true;
    }
    if std::env::var("BASES_MCP_ALLOW_SKIP").as_deref() == Ok("1") {
        eprintln!("[parity] Obsidian CLI unavailable — COMPARING NOTHING this run.");
        return false;
    }
    panic!(
        "the Obsidian CLI is unavailable, so this run compared nothing and would otherwise \
report a vacuous pass. Open Obsidian with the testing vault registered, or set \
BASES_MCP_ALLOW_SKIP=1 to accept an unverified run deliberately."
    );
}

fn resolver() -> Resolver {
    futures_block_on(Resolver::open_dir(vault_dir())).expect("the testing vault is readable")
}

/// Compare two JSON row sets, naming the row and column that disagreed.
///
/// The comparison lives in [`bases_mcp::parity`] so the live suite and the
/// recorded-corpus comparison cannot drift. This wrapper keeps the suite's
/// failure a panic, which is what the harness reports as a failed test.
fn assert_rows_match(ours: &[serde_json::Value], theirs: &[serde_json::Value], label: &str) {
    if let Err(difference) = compare_rows(ours, theirs, label) {
        panic!("{difference}");
    }
}

#[test]
fn the_cli_is_detected_as_unavailable_when_its_bridge_is_dead() {
    // Guards the guard. A binary that exits 0 with empty stdout must NOT read as
    // available, because that turns every parity assertion into a no-op.
    let cli = Cli::new("true", CLI_VAULT); // `true` exits 0 and prints nothing.
    assert!(
        !available(&cli),
        "an empty response must not count as an available CLI"
    );
}

#[test]
fn our_json_matches_the_cli() {
    let _alone = one_at_a_time();
    let cli = cli();
    if !require_cli(&cli) {
        return;
    }
    let resolver = resolver();

    for view in ["All", "ByPriority", "AsList"] {
        let base = futures_block_on(resolver.load_base("AllNotes.base")).expect("parses");
        let result = futures_block_on(resolver.query(
            "AllNotes.base",
            &QueryOptions {
                view: Some(view.into()),
                context: None,
            },
        ))
        .expect("queries");
        let ours = bases_mcp::service::json_rows(&base, &result, &[]);
        let theirs = cli
            .query_json("AllNotes.base", Some(view))
            .expect("the CLI answers");
        assert_rows_match(&ours, &theirs, &format!("AllNotes.base [{view}]"));
    }
}

#[test]
fn our_markdown_matches_the_cli_byte_for_byte() {
    let _alone = one_at_a_time();
    let cli = cli();
    if !require_cli(&cli) {
        return;
    }
    let resolver = resolver();
    for view in ["All", "ByPriority", "AsList"] {
        let ours = futures_block_on(resolver.render(
            "AllNotes.base",
            &QueryOptions {
                view: Some(view.into()),
                context: None,
            },
        ))
        .expect("renders");
        let theirs = cli
            .query_markdown("AllNotes.base", Some(view))
            .expect("the CLI answers");
        assert_eq!(
            ours,
            theirs.strip_suffix('\n').unwrap_or(&theirs),
            "AllNotes.base [{view}] markdown"
        );
    }
}

#[test]
fn the_cli_cannot_bind_this_and_returns_an_empty_result() {
    let _alone = one_at_a_time();
    let cli = cli();
    if !require_cli(&cli) {
        return;
    }
    // Asserted as the DIVERGENCE. If a future Obsidian teaches the CLI to bind
    // `this`, this fails and the registry needs updating — which is the intended
    // signal, not a flake.
    let theirs = cli
        .query_json("Tickets.base", Some("All"))
        .expect("the CLI answers");
    assert!(
        theirs.is_empty(),
        "the CLI returned rows for a `this`-scoped base: {theirs:?}"
    );
}

#[test]
fn we_scope_to_the_host_note_where_the_cli_returns_nothing() {
    let _alone = one_at_a_time();
    let resolver = resolver();
    let some = futures_block_on(resolver.query(
        "Tickets.base",
        &QueryOptions {
            view: Some("All".into()),
            context: Some("Projects/SomeProject.md".into()),
        },
    ))
    .expect("queries");
    assert_eq!(some.rows.len(), 2);

    let other = futures_block_on(resolver.query(
        "Tickets.base",
        &QueryOptions {
            view: Some("All".into()),
            context: Some("Projects/OtherProject.md".into()),
        },
    ))
    .expect("queries");
    assert_eq!(other.rows.len(), 1);
}

#[test]
fn no_host_is_a_hard_error_never_a_silent_empty_array() {
    let _alone = one_at_a_time();
    let resolver = resolver();
    let error = futures_block_on(resolver.query("Tickets.base", &QueryOptions::default()))
        .expect_err("must refuse");
    assert_eq!(error.construct(), Some("this"));
}

#[test]
fn the_flat_surface_is_the_one_we_compare() {
    let _alone = one_at_a_time();
    // Asserts the wiring rather than the output: `render` is the FLAT surface,
    // which is what format=md parity is about. If someone changed it to
    // structured, the markdown parity test above would start failing against
    // the CLI, and this says why it matters.
    let resolver = resolver();
    let result = futures_block_on(resolver.query(
        "AllNotes.base",
        &QueryOptions {
            view: Some("AsList".into()),
            context: None,
        },
    ))
    .expect("queries");
    let base = futures_block_on(resolver.load_base("AllNotes.base")).expect("parses");
    let flat = bases_mcp::render::markdown::render_markdown(&base, &result, RenderStyle::Flat)
        .expect("renders");
    let structured =
        bases_mcp::render::markdown::render_markdown(&base, &result, RenderStyle::Structured)
            .expect("renders");
    assert!(flat.starts_with('|'), "flat must be a table");
    assert_ne!(
        flat, structured,
        "the two surfaces must not be the same function"
    );
}

/// The base is loaded and its views read, so a parse regression surfaces here
/// rather than as an empty result deep in a tool call.
#[test]
fn the_oracle_base_parses_and_exposes_the_views_the_parity_tests_use() {
    let _alone = one_at_a_time();
    let base = futures_block_on(resolver().load_base("AllNotes.base")).expect("parses");
    let names: Vec<&str> = base.views.iter().map(|v| v.name.as_str()).collect();
    assert_eq!(names, ["All", "ByPriority", "AsList"]);
    assert_eq!(base.views[0].view_type, "table");
}

// ---------------------------------------------------------------------------
// Temporary Bases: the constructs the registered vault does not hold
// ---------------------------------------------------------------------------

/// Notes that carry the shapes under test. The `ZzParity` prefix is what every
/// case filters on, so the corpus notes never enter a result.
const PROBE_NOTES: &[(&str, &str)] = &[
    (
        "ZzParityA.md",
        "---\nn: 1\ng: b\nd: 2024-12-20\ntags: [x, 42, \"a,b\", \"sp ace\", null]\nmy-prop: hy\n\
         fl: \"[[ZzParityB#Sec]]\"\n---\n#body #x [[ZzParityA]] [[ZzParityB]] [[ZzParityB]] \
         [[ZzParityB#Sec|al]] [[#Own]] [[Nope/ZzParityB]]\n",
    ),
    (
        "ZzParityB.md",
        "---\nn: 10\ng: 2\nd: 2024-01-03\ntags: \"one, two three\"\n---\n[[#Only]] [md](ZzParityA.md)\n",
    ),
    (
        "ZzParityC.md",
        "---\nn: 2\ng: 10\ntags: [deep/Er/z]\npipes: \"[[ZzParityB|b|c]]\"\nmixed: [42, \"2024-01-01\"]\n---\n",
    ),
    (
        "ZzParityD.md",
        "---\ng: a\ntags: [[nest]]\ndeep: {k: {k: 'a\"b'}, n: 1}\n---\n[[ZzParityB.base]] [[ZzParityB.pdf]] [[zzparityc.MD]]\n",
    ),
    (
        "ZzParityE.md",
        "---\ng: \"\"\ntags: 7\nzeta: \"[[ZzParityB]]\"\nalpha: {y: \"[[ZzParityC]]\", b: \"[[ZzParityA]]\"}\n\
         2: \"[[ZzParityF]]\"\n---\n",
    ),
    ("ZzParityF.md", "---\ng: [b]\n---\n"),
    // Two notes of one name, which a link chooses between by where it stands. They
    // are outside the `ZzParity` filter, since rows of one name have no set order.
    ("ZzParityNear/ZzTwin.md", ""),
    ("ZzParityO/ZzTwin.md", ""),
    (
        "ZzParityNear/ZzParityG.md",
        "---\ntwin: \"[[ZzTwin]]\"\ntags: [\"[[ZzParityC]]\"]\nmd: \"[m](../ZzParityB.md)\"\ntwo: \"[[ZzParityA]] and [[ZzParityC]]\"\n---\n\
         [[./ZzTwin]] [[/ZzParityB]] [x](#Own) [y](foo:bar)\n",
    ),
    (
        "ZzParityH.md",
        "---\ntwin: \"[[ZzTwin]]\"\n---\n[[O/ZzTwin]] [[./ZzTwin]] [[../ZzTwin]]\n",
    ),
    (
        "ZzParityI.md",
        "---\nesc: '[[ZzParityH\\|al]]'\nhref: '[x](ZzParityH%23B.md)'\nodd: '[x](50%.md)'\n---\n| h |\n\
         | --- |\n| [[ZzParityH\\|al]] |\n\n[x](ZzParityH.md%23Sec) [x](50%.md) [x](ZzParityH%2Emd)\n",
    ),
];

const ONLY_PROBES: &str = "filters: 'file.name.startsWith(\"ZzParity\")'\n";

/// A Base over the probe notes: extra top-level YAML, the ordered columns after
/// `file.name`, and extra view-level lines.
fn probe_base(top: &str, columns: &str, view: &str) -> String {
    format!(
        "{ONLY_PROBES}{top}views:\n  - type: table\n    name: T\n    order: [file.name{columns}]\n{view}"
    )
}

/// The same, showing one formula column per expression.
fn probe_formulas(expressions: &[&str]) -> String {
    let mut top = String::from("formulas:\n");
    let mut columns = String::new();
    for (index, expression) in expressions.iter().enumerate() {
        top.push_str(&format!(
            "  f{index}: '{}'\n",
            expression.replace('\'', "''")
        ));
        columns.push_str(&format!(", formula.f{index}"));
    }
    probe_base(&top, &columns, "")
}

/// Files written into the registered vault, removed however the test ends.
#[derive(Default)]
struct Temporary {
    files: Vec<std::path::PathBuf>,
    folders: Vec<std::path::PathBuf>,
}

impl Temporary {
    fn write(&mut self, dir: &std::path::Path, name: &str, text: &str) {
        let path = dir.join(name);
        let folder = path.parent().expect("a probe is in the vault");
        if folder != dir && !self.folders.iter().any(|made| made == folder) {
            std::fs::create_dir(folder).expect("a probe folder is not taken");
            self.folders.push(folder.to_path_buf());
        }
        // `create_new`, so a real file of that name is never overwritten and
        // then deleted.
        let mut file = std::fs::File::create_new(&path).expect("a probe name is not taken");
        self.files.push(path);
        std::io::Write::write_all(&mut file, text.as_bytes()).expect("the vault is writable");
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        for path in &self.files {
            let _ = std::fs::remove_file(path);
        }
        // Not `remove_dir_all`: a folder that holds anything else is left alone.
        for path in &self.folders {
            let _ = std::fs::remove_dir(path);
        }
    }
}

/// The directory Obsidian itself has registered under [`CLI_VAULT`].
///
/// Asked for rather than assumed: from a linked worktree it is another
/// checkout's `test/vault`, and a Base written into ours would not be seen.
fn registered_vault(cli: &Cli) -> std::path::PathBuf {
    let out = cli
        .run(&[
            format!("vault={CLI_VAULT}"),
            "vault".into(),
            "info=path".into(),
        ])
        .expect("the CLI answers");
    let dir = out
        .lines()
        .map(std::path::PathBuf::from)
        .find(|path| path.is_absolute() && path.is_dir())
        .unwrap_or_else(|| panic!("the CLI named no vault directory: {out:?}"));
    assert!(
        dir.ends_with("test/vault"),
        "not the testing vault: {dir:?}"
    );
    dir
}

#[test]
fn temporary_bases_answer_as_the_cli_answers() {
    let _alone = one_at_a_time();
    let cli = cli();
    if !require_cli(&cli) {
        return;
    }
    let group = "    groupBy: {property: g, direction: ASC}\n";
    let answered: Vec<(&str, String)> = vec![
        (
            "HyphenatedIds",
            probe_base(
                "",
                ", my-prop, note.my-prop",
                "    sort:\n      - {property: my-prop, direction: DESC}\n",
            ),
        ),
        (
            "FormulaPrefix",
            probe_base(
                "formulas: {a: formula.b, b: formula.ab, ab: '1'}\n",
                ", formula.a, formula.b",
                "",
            ),
        ),
        (
            "Tags",
            probe_formulas(&[
                "file.tags",
                "file.tags.length",
                "file.hasTag(\"DEEP\")",
                "file.hasTag(\"dee\")",
                "file.hasTag(\"deep/\")",
                "file.hasTag(\"one\", \"x\")",
            ]),
        ),
        (
            "Links",
            probe_formulas(&[
                "file.links",
                "file.backlinks",
                "file.hasLink(file)",
                "note.fl",
                "file.links.contains(link(\"ZzParityB\"))",
                "file.hasLink(\"Nope/ZzParityB\")",
                "link(\"ZzParityB#Sec\") == link(\"ZzParityB\")",
                "link(\"ZzParityB#Sec\") == file",
                "link(\"Nope/X\") == link(\"X\")",
            ]),
        ),
        (
            "Aggregates",
            probe_formulas(&[
                "[1,2,4,null].mean()",
                "[1,\"2\",true,null].sum()",
                "[3,\"1\",null,2].min()",
                "[4,1,2,null,\"9\"].median()",
                "[1,2,4].stddev()",
                "[date(\"2024-12-20\"),date(\"2024-01-03\")].earliest()",
                "[null,null,1,\"1\"].unique().length",
                "(1.255).round(2)",
            ]),
        ),
        (
            "Durations",
            probe_formulas(&[
                "duration(\"1y\").months",
                "duration(\"12M\").years",
                "duration(\"1d\").weeks",
                "duration(\"36h\").days",
            ]),
        ),
        (
            "NestedText",
            probe_formulas(&[
                "note.deep",
                "note.deep.toString()",
                "[1, null]",
                "[]",
                "note.pipes == \"[[ZzParityB|b|c]]\"",
                "note.pipes == link(\"ZzParityB\")",
                "note.mixed[1].isType(\"date\")",
            ]),
        ),
        (
            "Twins",
            probe_formulas(&[
                "note.twin.asFile().path",
                "note.twin == link(\"ZzTwin\")",
                "file.links[0] == note.twin",
                "note.twin == \"ZzTwin\"",
                "file.hasLink(\"ZzTwin\")",
                "link(\"ZzTwin\").asFile().path",
            ]),
        ),
        (
            "GroupOrderBlank",
            probe_base(
                "",
                ", g",
                &format!("{group}    groupOrder: [\"\", \"null\"]\n"),
            ),
        ),
        ("EmptyAnd", probe_base("", "", "    filters: {and: []}\n")),
        (
            "EmptyExpression",
            probe_base("formulas: {a: ''}\n", ", formula.a", ""),
        ),
        ("LimitZero", probe_base("", "", "    limit: 0\n")),
        ("LimitNegative", probe_base("", "", "    limit: -2\n")),
        ("LimitFraction", probe_base("", "", "    limit: 2.5\n")),
        (
            "LimitGrouped",
            probe_base("", ", g", &format!("    limit: 2\n{group}")),
        ),
        (
            "GroupOrder",
            probe_base("", ", g", &format!("{group}    groupOrder: [b, 10]\n")),
        ),
        (
            "GroupOrderNull",
            probe_base("", ", g", &format!("{group}    groupOrder: [null, a]\n")),
        ),
        (
            "GroupOrderLimit",
            probe_base(
                "",
                ", g",
                &format!("    limit: 1\n{group}    groupOrder: [10, b]\n"),
            ),
        ),
        (
            "SortCase",
            probe_base(
                "",
                ", n",
                "    sort:\n      - {property: n, direction: desc}\n",
            ),
        ),
        (
            "SortColumn",
            probe_base(
                "",
                ", n, d",
                "    sort:\n      - {column: d, property: n, direction: ASC}\n",
            ),
        ),
        (
            "UnknownSummary",
            probe_base("", ", n", "    summaries: {n: Nope}\n"),
        ),
        ("NoViews", ONLY_PROBES.to_string()),
    ];
    // Obsidian prints an error and no rows for each; ours refuses the file.
    let refused: Vec<(&str, String)> = vec![
        (
            "NullFilter",
            "filters: {and: [null]}\nviews: [{type: table, name: T}]\n".into(),
        ),
        (
            "NumberFilter",
            "filters: {and: [5]}\nviews: [{type: table, name: T}]\n".into(),
        ),
        (
            "ScalarNot",
            "filters: {not: 'true'}\nviews: [{type: table, name: T}]\n".into(),
        ),
        ("NullOrder", probe_base("", ", null", "")),
        ("NumberOrder", probe_base("", ", 5", "")),
        (
            "NoDirection",
            probe_base("", "", "    groupBy: {property: g}\n"),
        ),
        ("NoName", "views: [{type: table}]\n".into()),
        ("NumberFormula", probe_base("formulas: {a: 5}\n", "", "")),
    ];

    let dir = registered_vault(&cli);
    let mut files = Temporary::default();
    for (name, text) in PROBE_NOTES {
        files.write(&dir, name, text);
    }
    for (name, text) in answered.iter().chain(&refused) {
        files.write(&dir, &format!("ZzParity{name}.base"), text);
    }
    // Obsidian indexes a new note from a file watcher; nothing announces it.
    std::thread::sleep(std::time::Duration::from_secs(4));

    let resolver = futures_block_on(Resolver::open_dir(&dir)).expect("the vault is readable");
    let mut failures = Vec::new();
    for (name, _) in &answered {
        let path = format!("ZzParity{name}.base");
        let theirs = match cli.query_json(&path, None) {
            Ok(rows) => rows,
            Err(error) => {
                failures.push(format!("{name}: the CLI did not answer: {error}"));
                continue;
            }
        };
        let ours = futures_block_on(async {
            let base = resolver.load_base(&path).await?;
            let result = resolver.query(&path, &QueryOptions::default()).await?;
            Ok::<_, bases_mcp::error::BasesError>(bases_mcp::service::json_rows(
                &base,
                &result,
                &[],
            ))
        });
        match ours {
            Ok(rows) => failures.extend(compare_rows(&rows, &theirs, name).err()),
            Err(error) => failures.push(format!("{name}: ours refused: {error}")),
        }
    }
    for (name, _) in &refused {
        let path = format!("ZzParity{name}.base");
        let answer = cli
            .query_markdown(&path, None)
            .unwrap_or_else(|error| format!("no answer: {error}"));
        let is_error = |line: &str| {
            line.split_once(": ")
                .is_some_and(|(kind, _)| kind.ends_with("Error"))
        };
        if !answer.lines().any(is_error) {
            failures.push(format!("{name}: the CLI did not refuse it: {answer:?}"));
        }
        if futures_block_on(resolver.load_base(&path)).is_ok() {
            failures.push(format!("{name}: ours accepted it"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
