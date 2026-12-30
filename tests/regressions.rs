//! Defects found reviewing `develop`, each pinned end to end.
//!
//! These run a real `.base` over a real directory rather than calling one
//! module, because most of them lived BETWEEN modules: a parser that was right
//! about a tree the lexer had cut wrongly, an index that was right about a file
//! that had since changed. Expected values marked "measured" were read off
//! Obsidian 1.16.2; `docs/divergences.md` has the table.

mod common;

use std::fs;
use std::sync::Arc;

use bases_mcp::base::{QueryOptions, QueryResult};
use bases_mcp::drafts::{AddNoteOptions, AddNoteToBaseResult};
use bases_mcp::error::Result;
use bases_mcp::note::parse_note_with_embeds;
use bases_mcp::render::markdown::{RenderStyle, render_markdown};
use bases_mcp::render::project::{FenceProvenance, project, wrap_in_fence};
use bases_mcp::service::{NoteOptions, Resolver};
use common::futures_block_on as run;
use tempfile::TempDir;

/// A vault holding exactly these files.
fn vault(files: &[(&str, &str)]) -> (TempDir, Arc<Resolver>) {
    let dir = TempDir::new().expect("a temp dir is writable");
    for (path, text) in files {
        put(&dir, path, text);
    }
    let resolver = run(Resolver::open_dir(dir.path())).expect("the vault opens");
    (dir, Arc::new(resolver))
}

fn put(dir: &TempDir, path: &str, text: &str) {
    let at = dir.path().join(path);
    fs::create_dir_all(at.parent().expect("a file has a parent")).expect("a directory");
    fs::write(at, text).expect("a file");
}

fn on_disk(dir: &TempDir, path: &str) -> String {
    fs::read_to_string(dir.path().join(path)).expect("the file is there")
}

fn query(resolver: &Resolver, context: Option<&str>) -> Result<QueryResult> {
    let options = QueryOptions {
        context: context.map(str::to_string),
        view: None,
    };
    run(resolver.query("T.base", &options))
}

fn names(result: &QueryResult) -> Vec<&str> {
    result.rows.iter().map(|row| row.path.as_str()).collect()
}

/// One expression's value over an empty note, as text; `None` is null.
fn value(expression: &str) -> Result<Option<String>> {
    let quoted = expression.replace('\'', "''");
    let base = format!(
        "formulas:\n  x: '{quoted}'\nviews:\n  - type: table\n    name: V\n    order: [formula.x]\n"
    );
    let (_dir, resolver) = vault(&[("T.base", &base), ("N.md", "")]);
    let result = query(&resolver, None)?;
    Ok(bases_mcp::service::stringified(
        result.rows[0].values.get("formula.x"),
    ))
}

fn text(expression: &str) -> Option<String> {
    value(expression).unwrap_or_else(|error| panic!("{expression}: {}", error.message()))
}

#[test]
fn expressions_answer_what_obsidian_answers() {
    // Every row measured.
    for (expression, expected) in [
        ("10 - 3 - 2", Some("5")),
        (r#"date("2026-01-05") + "1d""#, Some("2026-01-06")),
        (r#"date("2026-01-05") + "0h""#, Some("2026-01-05")),
        (r#"date("2026-01-05") + "12h""#, Some("2026-01-05T12:00:00")),
        (r#"date("2026-01-05") + "24h""#, Some("2026-01-06T00:00:00")),
        (r#"date("2026-01-05") - "12h""#, Some("2026-01-04T12:00:00")),
        (
            r#"date("2026-01-05") + (date("2026-01-07") - date("2026-01-05"))"#,
            Some("2026-01-07T00:00:00"),
        ),
        (
            r#"date("2026-03-29 01:30") + "2h""#,
            Some("2026-03-29T03:30:00"),
        ),
        (
            r#"date("2026-10-25 01:30") + "2h""#,
            Some("2026-10-25T03:30:00"),
        ),
        (r#"duration("24h") == duration("1d")"#, Some("true")),
        (r#"number(" 12abc")"#, Some("12")),
        (r#"number("1,000")"#, Some("1")),
        (r#"number("-.5e1x")"#, Some("-5")),
        (r#"number("1e")"#, Some("1")),
        (r#"number("0x10")"#, Some("0")),
        ("100 / 10 / 5", Some("2")),
        ("!null", None),
        ("-null", None),
        ("null + 1", None),
        (r#""x" + null"#, Some("x")),
        (r#"null || "b""#, Some("true")),
        (r#""abc"[-1]"#, None),
        (r#""abc"[1.5]"#, Some("b")),
        ("[1] == [\"a\"]", Some("false")),
        ("[1, [2]] == [1, [2]]", Some("true")),
        (r#""abc".replace("", "-")"#, Some("abc")),
        (r#""aXbX".replace("X", "-")"#, Some("a-b-")),
        (r#""aXbX".replace(/X/, "-")"#, Some("a-bX")),
        (r#""aXbX".replace(/(X)/g, "<$1>")"#, Some("a<X>b<X>")),
        (r#"/a\|b/.matches("a")"#, Some("false")),
        (r#"/a|b/.matches("a")"#, Some("true")),
        ("(-2.5).round()", Some("-2")),
        (
            r#"(date("2026-03-31") - "1M").format("YYYY-MM-DD")"#,
            Some("2026-03-03"),
        ),
        (
            r#"(date("2024-02-29") + "1y").format("YYYY-MM-DD")"#,
            Some("2025-03-01"),
        ),
        (
            r#"[3, "b", 1, null, "a"].sort().map(value + "").join(",")"#,
            Some("1,3,a,b,"),
        ),
    ] {
        assert_eq!(text(expression).as_deref(), expected, "{expression}");
    }
}

#[test]
fn no_expression_can_end_the_process() {
    // Each of these panicked, overflowed the stack, or never returned. An answer
    // and a refusal are both fine; the assertion is that there is one.
    let deep = format!("{}1", "1 + ".repeat(20_000));
    let calls = format!("\"a\"{}", ".trim()".repeat(20_000));
    let nested = format!("{}1{}", "(".repeat(20_000), ")".repeat(20_000));
    let doubling = format!(
        "[1,2,3,4,5,6,7,8,9,10,1,2,3,4,5,6,7,8,9,10,1,2,3,4,5,6,7,8,9,10,1,2].reduce(acc + acc, \"{}\")",
        "x".repeat(64)
    );
    for expression in [
        r#""\é""#,
        r#""\日""#,
        "/\\é/",
        "(1).toFixed(1000)",
        "(1).toFixed(-1)",
        r#""a".repeat(1e18)"#,
        r#"duration("99999999999999999999d")"#,
        r#"date("2026-01-01") + "999999999y""#,
        r#"date("2026-01-01é10:00")"#,
        r#"date("9999999999999-01-01")"#,
        "date(1e300)",
        r#""a".repeat(60000).split("").reduce([acc], 0)"#,
        r#""a".repeat(16000000).split("")"#,
        r#""a".repeat(60000).split("").join("b".repeat(1000000))"#,
        r#""a".repeat(8000000).replace(/a+/, "$&$&$&$&$&$&$&$&")"#,
        &deep,
        &calls,
        &nested,
        &doubling,
    ] {
        let shown: String = expression.chars().take(40).collect();
        if let Err(error) = value(expression) {
            assert!(!error.message().is_empty(), "{shown}");
        }
    }
}

#[test]
fn a_result_too_large_or_too_deep_is_refused_by_name() {
    for (expression, named) in [
        (r#""a".repeat(200).split("").reduce([acc], 0)"#, "levels"),
        (r#""a".repeat(70000).split("")"#, "`split`"),
        (
            r#""a".repeat(60000).split("").join("b".repeat(1000))"#,
            "`join`",
        ),
        (
            r#""a".repeat(8000000).replace(/a+/, "$&$&$&")"#,
            "`replace`",
        ),
    ] {
        let error = value(expression).expect_err(expression);
        assert!(error.message().contains(named), "{}", error.message());
    }
    // The limit argument is applied before the cap, not after.
    assert_eq!(
        text(r#""a".repeat(70000).split("", 2).join("-")"#).as_deref(),
        Some("a-a")
    );
}

/// `formula` on its own is every formula before it, so each such line doubled the one above.
#[test]
fn formulas_that_hold_each_other_are_refused_before_they_grow() {
    let formulas: String = (0..22).map(|n| format!("  f{n:02}: formula\n")).collect();
    let base = format!(
        "formulas:\n{formulas}views:\n  - type: table\n    name: V\n    order: [formula.f21]\n"
    );
    let (_dir, resolver) = vault(&[("T.base", &base), ("N.md", "")]);
    let error = query(&resolver, None)
        .map(|result| result.total)
        .expect_err("the formulas double 22 times");
    assert!(
        error.message().contains("`formulas` built"),
        "{}",
        error.message()
    );
}

#[test]
fn the_rows_of_one_query_are_weighed_together() {
    let base = |filter: &str| {
        format!(
            "filters: '{filter}'\nformulas:\n  x: '\"a\".repeat(15000000)'\nviews:\n  - type: table\n    name: V\n    order: [file.name]\n"
        )
    };
    let notes: Vec<String> = (0..20).map(|n| format!("N{n}.md")).collect();
    let open = |filter: &str| {
        let base = base(filter);
        let mut files = vec![("T.base", base.as_str())];
        files.extend(notes.iter().map(|path| (path.as_str(), "")));
        vault(&files)
    };

    let (_dir, resolver) = open(r#"file.ext == "md""#);
    let error = query(&resolver, None)
        .map(|result| result.total)
        .expect_err("twenty rows of 15 MB");
    assert!(
        error.message().contains("`resolve_base` built"),
        "{}",
        error.message()
    );

    let (_dir, resolver) = open(r#"file.name == "N1""#);
    let kept = query(&resolver, None).expect("a row that is filtered out weighs nothing");
    assert_eq!(names(&kept), ["N1.md"]);
}

#[test]
fn a_record_is_weighed_when_it_is_rendered() {
    // A record sits behind a pointer, so a list of thousands of references to one
    // cost nothing to build and gigabytes to turn into text.
    let note = format!("---\nrec:\n  k: {}\n---\n", "x".repeat(100_000));
    for formula in [
        r#""a".repeat(5000).split("").map(note.rec).join(",")"#,
        r#""a".repeat(5000).split("").map(note.rec) + "x""#,
        r#""a".repeat(5000).split("").map(note.rec).toString()"#,
    ] {
        let base = format!(
            "filters: 'file.ext == \"md\"'\nformulas:\n  x: '{formula}'\nviews:\n  - type: table\n    name: V\n    order: [formula.x]\n"
        );
        let (_dir, resolver) = vault(&[("T.base", &base), ("N.md", &note)]);
        let error = query(&resolver, None).expect_err(formula);
        assert!(
            error.message().contains("larger than"),
            "{}",
            error.message()
        );
    }
}

#[test]
fn a_sort_over_mixed_values_is_total_and_keeps_nulls_last() {
    // The old comparator contradicted itself across kinds, and `sort_by` panics
    // on an order that is not total once there are enough rows to notice.
    let kinds = [
        "1",
        "true",
        "abc",
        "2024-01-01",
        "[1, 2]",
        "",
        "'[[N]]'",
        "-3.5",
    ];
    let mut files = vec![(
        "T.base".to_string(),
        "views:\n  - type: table\n    name: V\n    order: [file.name, k]\n    sort:\n      - property: k\n        direction: DESC\n"
            .to_string(),
    )];
    for n in 0..200 {
        let kind = kinds[(n * 7) % kinds.len()];
        files.push((format!("n{n:03}.md"), format!("---\nk: {kind}\n---\n")));
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let (_dir, resolver) = vault(&files);
    let result = query(&resolver, None).expect("a mixed column sorts");
    let null: Vec<bool> = result
        .rows
        .iter()
        .map(|row| {
            matches!(
                row.values.get("note.k"),
                None | Some(bases_mcp::value::BasesValue::Null)
            )
        })
        .collect();
    let first = null.iter().position(|&is| is).unwrap_or(null.len());
    // The Base is not a row's worth of null, and every null sits after every value
    // in either direction. Measured.
    assert!(
        null[first..].iter().filter(|&&is| !is).count() == 0,
        "{null:?}"
    );
    assert_eq!(null.iter().filter(|&&is| is).count(), null.len() - first);
}

#[test]
fn a_group_keeps_the_order_the_view_sorted_into() {
    let base = "filters: 'file.ext == \"md\"'\nviews:\n  - type: table\n    name: V\n    order: [file.name]\n    groupBy: {property: g, direction: ASC}\n    sort:\n      - {property: n, direction: DESC}\n";
    let (_dir, resolver) = vault(&[
        ("T.base", base),
        ("a.md", "---\ng: x\nn: 1\n---\n"),
        ("b.md", "---\ng: x\nn: 3\n---\n"),
        ("c.md", "---\ng: x\nn: 2\n---\n"),
    ]);
    let result = query(&resolver, None).expect("resolves");
    let group = &result.groups.as_ref().expect("grouped")[0];
    let paths: Vec<&str> = group.rows.iter().map(|row| row.path.as_str()).collect();
    assert_eq!(paths, ["b.md", "c.md", "a.md"]);
}

#[test]
fn a_property_id_is_a_key_and_not_an_expression() {
    // `due-date` was parsed as a subtraction and rendered blank.
    let base = "filters: 'file.ext == \"md\"'\nviews:\n  - type: table\n    name: V\n    order: [due-date, note.two words]\n    sort:\n      - {property: due-date, direction: DESC}\n";
    let (_dir, resolver) = vault(&[
        ("T.base", base),
        ("a.md", "---\ndue-date: 1\ntwo words: yes!\n---\n"),
        ("b.md", "---\ndue-date: 2\n---\n"),
    ]);
    let result = query(&resolver, None).expect("resolves");
    assert_eq!(names(&result), ["b.md", "a.md"]);
    assert_eq!(
        result.rows[1].values["note.two words"].to_display_string(),
        "yes!"
    );
}

#[test]
fn a_formula_named_in_a_string_or_a_property_is_not_a_dependency() {
    // Both were read as references, so two harmless formulas were a cycle.
    let base = "formulas:\n  status: 'note.status + \"formula.other\"'\n  other: 'formula.status + \"!\"'\nfilters: 'file.ext == \"md\"'\nviews:\n  - type: table\n    name: V\n    order: [formula.other]\n";
    let (_dir, resolver) = vault(&[("T.base", base), ("a.md", "---\nstatus: ok\n---\n")]);
    let result = query(&resolver, None).expect("there is no cycle here");
    assert_eq!(
        result.rows[0].values["formula.other"].to_display_string(),
        "okformula.other!"
    );
}

#[test]
fn a_real_formula_cycle_is_refused_however_it_is_spelled() {
    let base = "formulas:\n  a: 'formula[\"b\"]'\n  b: '[1].map(formula.a)'\nviews:\n  - type: table\n    name: V\n    order: [formula.a]\n";
    let (_dir, resolver) = vault(&[("T.base", base), ("a.md", "")]);
    assert!(query(&resolver, None).is_err());
}

#[test]
fn this_is_refused_without_a_host_even_where_no_row_would_reach_it() {
    // Evaluated lazily, the refusal depended on the data: a vault where the left
    // side was always false answered with no rows and no complaint.
    let base =
        "filters: 'false && this.file.name == \"x\"'\nviews:\n  - type: table\n    name: V\n";
    let (_dir, resolver) = vault(&[("T.base", base), ("a.md", "")]);
    let error = query(&resolver, None).expect_err("`this` has nothing to bind to");
    assert!(error.message().contains("this"), "{}", error.message());
    assert!(query(&resolver, Some("a.md")).is_ok());
}

#[test]
fn a_note_edited_or_added_behind_the_server_is_seen() {
    let base = "filters: 'status == \"open\"'\nviews:\n  - type: table\n    name: V\n";
    let (dir, resolver) = vault(&[("T.base", base), ("a.md", "---\nstatus: shut\n---\n")]);
    assert!(names(&query(&resolver, None).expect("resolves")).is_empty());

    put(&dir, "a.md", "---\nstatus: open\n---\n");
    put(&dir, "sub/b.md", "---\nstatus: open\n---\n");
    resolver.vault().mark_stale();
    run(resolver.freshen()).expect("the index refreshes");
    assert_eq!(
        names(&query(&resolver, None).expect("resolves")),
        ["a.md", "sub/b.md"]
    );
}

#[test]
fn an_embedded_base_in_a_folder_is_found_by_its_name() {
    let base = "filters: 'file.name == \"Host\"'\nviews:\n  - type: list\n    name: V\n";
    let (_dir, resolver) = vault(&[
        ("Bases/T.base", base),
        ("Host.md", "before\n\n![[T.base]]\n\nafter\n"),
    ]);
    let note = run(resolver.read_note("Host.md", NoteOptions::projection())).expect("reads");
    assert!(note.content.contains("- Host"), "{}", note.content);
}

#[test]
fn one_broken_region_does_not_hide_the_note_around_it() {
    let good = "views:\n  - type: list\n    name: V\n";
    let host = "before\n\n![[Gone.base]]\n\nbetween\n\n![[T.base]]\n\nafter\n";
    let (dir, resolver) = vault(&[("T.base", good), ("Host.md", host)]);
    let note = run(resolver.read_note("Host.md", NoteOptions::projection())).expect("reads");
    for expected in ["before", "Gone.base", "between", "- Host", "after"] {
        assert!(
            note.content.contains(expected),
            "{expected}: {}",
            note.content
        );
    }
    assert!(note.regions[0].error.is_some());
    assert!(note.regions[1].error.is_none());

    // And the Projection still goes home byte for byte.
    let written = run(resolver.write_note("Host.md", &note.content, Some(&note.base_hash)))
        .expect("a Projection round-trips");
    assert!(written.refused.is_empty());
    assert_eq!(on_disk(&dir, "Host.md"), host);
}

#[test]
fn a_projection_and_its_hash_describe_the_same_bytes() {
    // The Projection came from the index and the hash from the disk, so an edit
    // of the stale text passed the check that exists to stop it.
    let (dir, resolver) = vault(&[("N.md", "old\n")]);
    put(&dir, "N.md", "newer prose\n");
    let note = run(resolver.read_note("N.md", NoteOptions::projection())).expect("reads");
    assert_eq!(note.content, "newer prose\n");
}

#[test]
fn a_crlf_edit_is_stored_as_lf() {
    let (dir, resolver) = vault(&[("N.md", "a\nb\n")]);
    run(resolver.write_note("N.md", "a\r\nb\r\nc\r\n", None)).expect("writes");
    assert_eq!(on_disk(&dir, "N.md"), "a\nb\nc\n");
}

#[test]
fn creating_a_note_never_replaces_one_the_index_has_not_seen() {
    let (dir, resolver) = vault(&[("N.md", "")]);
    put(&dir, "New.md", "written by a person\n");
    assert!(run(resolver.create_note("New.md", "ours\n")).is_err());
    assert_eq!(on_disk(&dir, "New.md"), "written by a person\n");
}

#[test]
fn a_write_leaves_no_temporary_file_and_keeps_the_mode() {
    let (dir, resolver) = vault(&[("N.md", "a\n")]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.path().join("N.md"), fs::Permissions::from_mode(0o640))
            .expect("a mode");
    }
    run(resolver.write_note("N.md", "b\n", None)).expect("writes");
    run(resolver.create_note("sub/M.md", "c\n")).expect("creates");
    let mut left: Vec<String> = fs::read_dir(dir.path())
        .expect("a directory")
        .chain(fs::read_dir(dir.path().join("sub")).expect("a directory"))
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    left.sort();
    assert_eq!(left, ["M.md", "N.md", "sub"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir.path().join("N.md"))
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o640);
    }
}

#[cfg(unix)]
#[test]
fn a_refused_write_through_a_symlink_creates_nothing_outside_the_vault() {
    // The directories were made before the containment check that refused them.
    let outside = TempDir::new().expect("a temp dir");
    let (dir, resolver) = vault(&[("N.md", "")]);
    std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).expect("a symlink");
    assert!(run(resolver.create_note("link/deep/New.md", "x\n")).is_err());
    assert_eq!(
        fs::read_dir(outside.path()).expect("a directory").count(),
        0
    );
}

#[test]
fn of_two_writes_from_one_read_exactly_one_lands() {
    // Both passed the hash check before either wrote, and the first was lost with
    // both reported as a success.
    for _ in 0..20 {
        let (dir, resolver) = vault(&[("N.md", "start\n")]);
        let hash = run(resolver.read_note("N.md", NoteOptions::raw()))
            .expect("reads")
            .base_hash;
        let landed: Vec<&str> = std::thread::scope(|scope| {
            let writers: Vec<_> = ["one\n", "two\n"]
                .into_iter()
                .map(|text| {
                    let (resolver, hash) = (&resolver, &hash);
                    scope.spawn(move || {
                        run(resolver.write_note("N.md", text, Some(hash)))
                            .is_ok()
                            .then_some(text)
                    })
                })
                .collect();
            writers
                .into_iter()
                .filter_map(|writer| writer.join().expect("no writer panics"))
                .collect()
        });
        assert_eq!(landed.len(), 1);
        assert_eq!(on_disk(&dir, "N.md"), landed[0]);
    }
}

#[test]
fn a_created_note_is_stored_as_lf_too() {
    let (dir, resolver) = vault(&[("N.md", "")]);
    run(resolver.create_note("New.md", "a\r\nb\r\n")).expect("creates");
    assert_eq!(on_disk(&dir, "New.md"), "a\nb\n");
}

#[cfg(unix)]
#[test]
fn an_unreadable_directory_is_not_reported_as_a_symlink() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, resolver) = vault(&[("a/b/N.md", "")]);
    let locked = dir.path().join("a");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("a mode");
    let refused = run(resolver.create_note("a/b/New.md", "x\n"));
    // Root reads through any mode, and then there is nothing to report.
    let is_root = fs::read_dir(&locked).is_ok();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("a mode");
    if !is_root {
        let message = refused.expect_err("the directory is locked").to_string();
        assert!(!message.contains("symlink"), "{message}");
    }
}

#[test]
fn a_draft_does_not_seed_a_column_that_reaches_into_a_value() {
    let base = "views:\n  - type: table\n    name: V\n    order: [note.tags.length, status]\n";
    let (_dir, resolver) = vault(&[("T.base", base)]);
    let options = AddNoteOptions {
        base: Some("T.base".to_string()),
        path: Some("New.md".to_string()),
        ..Default::default()
    };
    let proposed = format!(
        "{:?}",
        run(resolver.add_note_to_base(&options)).expect("a draft")
    );
    assert!(proposed.contains("status:"), "{proposed}");
    assert!(!proposed.contains("tags.length"), "{proposed}");
}

#[test]
fn text_with_no_leading_number_is_refused_rather_than_read_as_one() {
    // Rust's own parser reads the first three as numbers.
    for text in ["NaN", "inf", "infinity", "", "--1", ".", "x1"] {
        assert!(value(&format!("number(\"{text}\")")).is_err(), "{text}");
    }
}

#[test]
fn a_number_outside_the_plain_range_is_spelled_as_obsidian_spells_it() {
    // Measured.
    for (text, spelled) in [
        ("Infinity", "Infinity"),
        ("-Infinity", "-Infinity"),
        ("1e20", "100000000000000000000"),
        ("123456789012345680000", "123456789012345680000"),
        ("1e21", "1e+21"),
        ("1.5e300", "1.5e+300"),
        ("0.000001", "0.000001"),
        ("0.0000001", "1e-7"),
        ("-1.25e-9", "-1.25e-9"),
        ("-0", "0"),
    ] {
        let answer = value(&format!("number(\"{text}\")")).expect("a number");
        assert_eq!(answer.as_deref(), Some(spelled), "{text}");
    }
}

#[test]
fn to_fixed_rounds_an_exact_half_away_from_zero() {
    // Measured.
    for (expression, fixed) in [
        ("(2.5).toFixed(0)", "3"),
        ("(0.5).toFixed(0)", "1"),
        ("(-2.5).toFixed(0)", "-3"),
        ("(1.25).toFixed(1)", "1.3"),
        ("(-1.25).toFixed(1)", "-1.3"),
        ("(1.005).toFixed(2)", "1.00"),
        ("(1.45).toFixed(1)", "1.4"),
        ("(8.345).toFixed(2)", "8.35"),
        ("(-0.4).toFixed(0)", "-0"),
        ("(0 * -1).toFixed(1)", "0.0"),
        ("number(\"1e20\").toFixed(1)", "100000000000000000000.0"),
        ("number(\"1e21\").toFixed(2)", "1e+21"),
    ] {
        let answer = value(expression).expect("a string");
        assert_eq!(answer.as_deref(), Some(fixed), "{expression}");
    }
}

#[test]
fn a_draft_is_refused_when_a_filter_group_throws_as_the_query_does() {
    for group in ["not", "or"] {
        let base = format!(
            "filters:\n  {group}:\n    - number(\"bad\")\nviews:\n  - type: table\n    name: V\n"
        );
        let (dir, resolver) = vault(&[("T.base", &base), ("N.md", "")]);
        let propose = AddNoteOptions {
            base: Some("T.base".to_string()),
            path: Some("Draft.md".to_string()),
            ..Default::default()
        };
        let AddNoteToBaseResult::Proposal(proposal) =
            run(resolver.add_note_to_base(&propose)).expect("a draft")
        else {
            panic!("the first call proposes");
        };
        let commit = AddNoteOptions {
            draft_id: Some(proposal.draft_id),
            content: Some(proposal.content),
            ..Default::default()
        };
        let refusal = run(resolver.add_note_to_base(&commit)).expect_err("the filter throws");
        assert!(refusal.to_string().contains("threw:"), "{refusal}");
        assert!(!dir.path().join("Draft.md").exists());
        assert!(query(&resolver, None).is_err(), "{group}");
    }
}

#[test]
fn a_summary_reads_the_clock_its_rows_were_evaluated_at() {
    let base = "formulas:\n  t: now()\nsummaries:\n  Same: now() == values[0]\nviews:\n  - type: table\n    name: V\n    order: [formula.t]\n    summaries:\n      formula.t: Same\n";
    let (_dir, resolver) = vault(&[("T.base", base), ("N.md", "")]);
    let result = query(&resolver, None).expect("queries");
    std::thread::sleep(std::time::Duration::from_millis(20));
    let base = run(resolver.load_base("T.base")).expect("the base");
    let table = render_markdown(&base, &result, RenderStyle::Structured).expect("renders");
    assert!(table.contains("true"), "{table}");
}

#[test]
fn unique_resolves_each_link_once() {
    let links: String = (0..20_000)
        .map(|index| format!("  - \"[[Missing {index}]]\"\n"))
        .collect();
    let note = format!("---\nlinks:\n{links}  - \"[[N]]\"\n  - \"[[N.md]]\"\n---\n");
    let base = "formulas:\n  x: links.unique().length\nviews:\n  - type: table\n    name: V\n    order: [formula.x]\n";
    let (_dir, resolver) = vault(&[("T.base", base), ("N.md", &note)]);
    let started = std::time::Instant::now();
    let result = query(&resolver, None).expect("queries");
    let count = bases_mcp::service::stringified(result.rows[0].values.get("formula.x"));
    assert_eq!(count.as_deref(), Some("20001"));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_projection_goes_back_unchanged_when_the_note_quotes_an_embed_in_code() {
    let base = "views:\n  - type: table\n    name: V\n";
    for text in [
        "# How to\n\n```md\n![[T.base]]\n```\n\nend\n",
        "````md\n![[T.base]]\n````\n\n![[T.base]]\n",
        "  ```\ncode\n```\n\n![[T.base]]\n",
    ] {
        let (dir, resolver) = vault(&[("T.base", base), ("N.md", text)]);
        let read = run(resolver.read_note("N.md", NoteOptions::projection())).expect("reads");
        let written =
            run(resolver.write_note("N.md", &read.content, Some(&read.base_hash))).expect("writes");
        assert!(written.refused.is_empty(), "{text}: {:?}", written.refused);
        assert_eq!(on_disk(&dir, "N.md"), text);
    }
}

#[test]
fn rendered_rows_that_belong_to_no_region_are_refused_before_the_write() {
    let (dir, resolver) = vault(&[("N.md", "text\n")]);
    let text = "text\n\n````md\n```base-rendered path=\"T.base\"\n| a |\n```\n````\n";
    let refusal = run(resolver.write_note("N.md", text, None)).expect_err("refused");
    assert_eq!(refusal.construct(), Some("base-rendered"));
    assert_eq!(on_disk(&dir, "N.md"), "text\n");
}

#[test]
fn a_host_note_is_the_one_whose_path_was_given() {
    let base = "filters: 'file.path == this.file.path'\nviews:\n  - type: table\n    name: V\n";
    let (_dir, resolver) = vault(&[
        ("T.base", base),
        ("P/A／B.md", "![[T.base]]\n"),
        ("Note.md", ""),
        ("note.md", ""),
    ]);
    for host in ["P/A／B.md", "Note.md", "note.md"] {
        assert_eq!(
            names(&query(&resolver, Some(host)).expect("queries")),
            [host]
        );
    }
    assert_eq!(
        resolver.resolve_note_path("A／B").expect("a bare name"),
        "P/A／B.md"
    );
}

#[cfg(unix)]
#[test]
fn a_base_that_cannot_be_read_is_listed_with_its_error() {
    use std::os::unix::fs::PermissionsExt;
    let base = "views:\n  - type: table\n    name: V\n";
    let (dir, resolver) = vault(&[("Good.base", base), ("Shut.base", base)]);
    let shut = dir.path().join("Shut.base");
    fs::set_permissions(&shut, fs::Permissions::from_mode(0o000)).expect("a mode");
    // Root reads through any mode, and then there is nothing to report.
    if fs::read(&shut).is_ok() {
        return;
    }
    let listed = run(resolver.list_bases()).expect("lists");
    let failed: Vec<(&str, bool)> = listed
        .iter()
        .map(|base| (base.path.as_str(), base.error.is_some()))
        .collect();
    assert_eq!(failed, [("Good.base", false), ("Shut.base", true)]);
}

const TABLE: &str = "views:\n  - type: table\n    name: V\n";

/// Write `edit` of the Projection of `text`, and say what came of it and what is on disk.
fn write_edited(text: &str, edit: impl Fn(&str) -> String) -> (Option<String>, String) {
    let (dir, resolver) = vault(&[("T.base", TABLE), ("N.md", text)]);
    let read = run(resolver.read_note("N.md", NoteOptions::projection())).expect("reads");
    let edited = edit(&read.content);
    let refused = run(resolver.write_note("N.md", &edited, Some(&read.base_hash))).err();
    let construct = refused.and_then(|error| error.construct().map(str::to_string));
    (construct, on_disk(&dir, "N.md"))
}

#[test]
fn a_rendered_fence_that_lost_its_closing_line_takes_no_text_with_it() {
    let lose_first_closer = |content: &str| {
        let run = content.bytes().take_while(|&byte| byte == b'`').count();
        let run = if run == 0 { 3 } else { run };
        content.replacen(&format!("\n{}\n", "`".repeat(run)), "\n", 1)
    };
    for text in [
        "Intro\n\n![[T.base]]\n\nImportant\n\n## More\nlast\n",
        "![[T.base]]\n\nmiddle\n\n![[T.base]]\n\nend\n",
        "![[T.base]]\n\nmiddle\n\n```js\ncode\n```\n\nend\n",
        "![[T.base]]\n\nmiddle\n\n```\ncode\n```\n\nend\n",
        "![[T.base]]\n\n| x |\n| - |\n| y |\n\n```\ncode\n```\n",
    ] {
        let (refused, disk) = write_edited(text, lose_first_closer);
        assert_eq!(refused.as_deref(), Some("base-rendered"), "{text}");
        assert_eq!(disk, text);
    }
}

#[test]
fn a_note_that_quotes_a_rendered_fence_keeps_it_and_gains_no_rows() {
    let quoted = "````md\n```base-rendered path=\"T.base\"\n| old |\n```\n````\n";
    let text = format!("{quoted}\n![[T.base]]\n");
    let (refused, disk) = write_edited(&text, str::to_string);
    assert_eq!((refused, disk.as_str()), (None, text.as_str()));

    let (refused, disk) = write_edited(&text, |content| {
        let rendered = content.strip_prefix(quoted).expect("the quote comes first");
        rendered.lines().map(|line| format!("> {line}\n")).collect()
    });
    assert_eq!(refused.as_deref(), Some("base-rendered"));
    assert_eq!(disk, text);
}

#[test]
fn a_lost_closing_line_is_refused_whatever_else_was_edited() {
    let table = "| my | data |\n| - | - |\n| 1 | 2 |\n";
    let block = format!("![[T.base]]\n\n{table}\nmiddle\n\n```\ncode\n```\n\nend\n");
    let quote = "````md\n```base-rendered path=\"T.base\" view=\"V\"\nold\n```\n````\n";
    let quoting = format!("{quote}\n![[T.base#V]]\n\n{table}\nend\n");
    for (text, from, to) in [
        (&block, "middle", "middle, revised"),
        (&block, "| 1 | 2 |\n", "| 1 | 2 |\n| 3 | 4 |\n"),
        (&quoting, "\nend", "\nthe end"),
    ] {
        let (refused, disk) = write_edited(text, |content| {
            let start = content.rfind("base-rendered").expect("a rendered fence");
            let fence = content[..start].len() - content[..start].trim_end_matches('`').len();
            let closer = format!("\n{}\n", "`".repeat(fence));
            let (before, after) = content.split_at(start);
            let after = after.replacen(&closer, "\n", 1);
            format!("{before}{}", after.replacen(from, to, 1))
        });
        assert_eq!(refused.as_deref(), Some("base-rendered"), "{text}");
        assert_eq!(&disk, text);
    }
}

const END: &str = "<!-- end of rows -->\n";

#[test]
fn a_lost_closing_line_is_refused_when_another_fence_could_stand_in_for_it() {
    let one = "![[T.base]]\n\nImportant\n\nend\n";
    let own_block = "![[T.base]]\n\nImportant\n\n```\nx\n```\n\nend\n";
    let two = "![[T.base]]\n\nmiddle\n\n![[T.base]]\n\nend\n";
    let closer = |ticks: &str| format!("{END}{ticks}\n");
    let added = |ticks: &str| format!("\n{ticks}\ncode\n{ticks}\n");
    type Edit<'a> = &'a dyn Fn(&str) -> String;
    let cases: [(&str, Edit<'_>); 4] = [
        (one, &|content| {
            content.replacen(&closer("```"), END, 1) + &added("```")
        }),
        (own_block, &|content| {
            content.replacen(&closer("````"), END, 1) + &added("````")
        }),
        (own_block, &|content| {
            content
                .replacen(&closer("````"), END, 1)
                .replacen("````base", "```base", 1)
        }),
        (two, &|content| {
            let second = content.rfind("```base-rendered").expect("a second fence");
            let (first, rest) = content.split_at(second);
            let rows = rest.split_once('\n').expect("rows").1;
            first.replacen(&closer("```"), END, 1) + rows
        }),
    ];
    for (text, edit) in cases {
        let (refused, disk) = write_edited(text, |content| {
            let edited = edit(content);
            assert_ne!(edited, content);
            edited
        });
        assert_eq!(refused.as_deref(), Some("base-rendered"), "{text}");
        assert_eq!(disk, text);
    }
}

#[test]
fn rendered_rows_reach_the_note_in_no_other_shape() {
    let text = "- item\n\n![[T.base]]\n\nend\n";
    let fence_of = |content: &str| {
        let start = content.find("```base-rendered").expect("a fence");
        let end = content.find(END).expect("an end marker") + END.len() + "```".len();
        content[start..end].to_string()
    };
    type Reshape<'a> = &'a dyn Fn(&str) -> String;
    let shapes: [Reshape<'_>; 7] = [
        &|fence| format!("- {}", fence.replace(END, "").replace('\n', "\n  ")),
        &|fence| fence.replace(END, "").replace("```", "~~~"),
        &|fence| format!("- {}", fence.replace('\n', "\n  ")),
        &|fence| format!("1. {}", fence.replace('\n', "\n   ")),
        &|fence| format!("> {}", fence.replace('\n', "\n> ")),
        &|fence| fence.replace("```", "~~~"),
        &|fence| fence.lines().skip(1).collect::<Vec<_>>().join("\n"),
    ];
    for reshape in shapes {
        for keep in [true, false] {
            let (refused, disk) = write_edited(text, |content| {
                let fence = fence_of(content);
                let reshaped = reshape(&fence);
                match keep {
                    true => format!("{content}\n{reshaped}\n"),
                    false => content.replacen(&fence, &reshaped, 1),
                }
            });
            assert_eq!(refused.as_deref(), Some("base-rendered"));
            assert_eq!(disk, text);
        }
    }
}

#[test]
fn a_row_that_holds_the_end_marker_does_not_get_in_the_way_of_an_edit() {
    let marker = END.trim_end();
    let base = "views:\n  - type: table\n    name: V\n    order: [file.name, note.x]\n";
    let row = format!("---\nx: \"a\\n{marker}\\nb {marker}\"\n---\n");
    let text = "![[T.base]]\n\nend\n";
    let (dir, resolver) = vault(&[("T.base", base), ("Z.md", &row), ("N.md", text)]);
    let read = run(resolver.read_note("N.md", NoteOptions::projection())).expect("reads");
    assert_eq!(
        read.content.matches("end of rows").count(),
        3,
        "{}",
        read.content
    );
    let edited = read.content.replace("\nend\n", "\nthe end\n");
    run(resolver.write_note("N.md", &edited, Some(&read.base_hash))).expect("writes");
    assert_eq!(on_disk(&dir, "N.md"), text.replace("end", "the end"));
}

#[test]
fn a_changed_inline_base_takes_no_text_with_it() {
    let inline =
        "Intro\n\n```base\nviews:\n  - type: table\n    name: V\n```\n\nImportant\n\nend\n";
    let plain = "Intro\n\nImportant\n\nend\n";
    let block = "\n```\ncode\n```\n";
    let open_quote = "~~~\n```base-rendered path=\"T.base\"\n~~~\n\nImportant\n\nend\n";
    for (text, edited) in [
        (inline, inline.replace("V\n```\n", "V\n")),
        (inline, inline.replace("V\n```\n", "V\n") + block),
        (inline, inline.replace("name: V", "name: W")),
        (open_quote, open_quote.replacen("~~~\n", "", 1)),
        (
            plain,
            plain.replace("Intro\n", "Intro\n\n```base\nviews: []\n"),
        ),
    ] {
        let (dir, resolver) = vault(&[("N.md", text)]);
        let error = run(resolver.write_note("N.md", &edited, None)).expect_err("refuses");
        assert_eq!(error.construct(), Some("base-rendered"));
        assert_eq!(on_disk(&dir, "N.md"), text);
    }
}

#[test]
fn text_after_an_inline_base_without_a_closing_line_is_refused_with_the_reason() {
    let text = "Intro\n\n```base\nviews:\n  - type: table\n    name: V\n";
    let (dir, resolver) = vault(&[("N.md", text)]);
    for options in [NoteOptions::projection(), NoteOptions::raw()] {
        let read = run(resolver.read_note("N.md", options)).expect("reads");
        let edited = format!("{}\nMore\n", read.content);
        let error = run(resolver.write_note("N.md", &edited, None)).expect_err("refuses");
        assert!(error.to_string().contains("Close the fence"), "{error}");
        assert_eq!(on_disk(&dir, "N.md"), text);
    }
}

#[test]
fn a_changed_line_that_equals_a_row_is_not_reported_as_lost() {
    let own = "| file name |\n| --------- |\n| N         |\n";
    let text = format!("![[T.base]]\n\n{own}\nend\n");
    let (dir, resolver) = vault(&[("T.base", TABLE), ("N.md", &text)]);
    let read = run(resolver.read_note("N.md", NoteOptions::projection())).expect("reads");
    let edited = read.content.replacen(&format!("\n{own}\nend"), "\nend", 1);
    let written = run(resolver.write_note("N.md", &edited, None)).expect("writes");
    assert_eq!(on_disk(&dir, "N.md"), "![[T.base]]\n\nend\n");
    assert_eq!(written.refused, Vec::new());
}

#[test]
fn an_edit_that_would_turn_a_region_into_code_is_refused() {
    let block = "Intro\n\n```sh\nls\n```\n\n![[T.base]]\n\nend\n";
    let plain = "Intro\n\n![[T.base]]\n\nend\n";
    let inline = "Intro\n\n```base\nviews: []\n```\n\nend\n";
    for text in [block, plain, inline] {
        for options in [NoteOptions::projection(), NoteOptions::raw()] {
            let (dir, resolver) = vault(&[("T.base", TABLE), ("N.md", text)]);
            let read = run(resolver.read_note("N.md", options))
                .expect("reads")
                .content;
            let edited = match text.contains("ls") {
                true => read.replacen("ls\n```\n", "ls\n", 1),
                false => read.replacen("Intro\n", "Intro\n\n~~~\nopen\n", 1),
            };
            assert_ne!(edited, read);
            let error = run(resolver.write_note("N.md", &edited, None)).expect_err("refuses");
            assert_eq!(error.construct(), Some("base-rendered"));
            assert_eq!(on_disk(&dir, "N.md"), text);
        }
    }
}

#[test]
fn text_moved_in_between_rendered_rows_is_reported() {
    let text = "Important\n\n![[T.base]]\n\nend\n";
    let (dir, resolver) = vault(&[("T.base", TABLE), ("N.md", text)]);
    let read = run(resolver.read_note("N.md", NoteOptions::projection())).expect("reads");
    let opener = "```base-rendered path=\"T.base\"\n";
    assert!(read.content.contains(opener), "{}", read.content);
    let edited = format!("{opener}{}", read.content.replacen(opener, "", 1));
    let written = run(resolver.write_note("N.md", &edited, None)).expect("writes");
    assert_eq!(on_disk(&dir, "N.md"), "![[T.base]]\n\nend\n");
    assert_eq!(written.refused.len(), 1, "{:?}", written.refused);
    assert!(written.refused[0].guidance.ends_with("\nImportant"));
}

#[test]
fn a_code_block_can_be_added_next_to_a_rendered_fence() {
    let text = "![[T.base]]\n\nend\n";
    let (refused, disk) = write_edited(text, |content| format!("{content}\n````\ncode\n````\n"));
    assert_eq!(refused, None);
    assert_eq!(disk, format!("{text}\n````\ncode\n````\n"));
}

#[test]
fn a_note_that_quotes_an_open_or_a_whole_projection_can_be_edited() {
    for (text, from, to) in [
        (
            "~~~\n```base-rendered path=\"T.base\"\n~~~\n\n![[T.base]]\n\nend\n",
            "path=\"T.base\"\n~~~",
            "path=\"U.base\"\n~~~",
        ),
        (
            "~~~\n```base-rendered path=\"T.base\"\n~~~\n\ntext\n\n```\ncode\n```\n\nend\n",
            "```\ncode\n```\n\n",
            "",
        ),
        (
            "```base-rendered path=\"x\"``` is a fence\n\nprose\n",
            "is a",
            "was a",
        ),
        (
            "````\n```base-rendered\nold\n<!-- end of rows -->\n```\n````\n\n![[T.base]]\n\nend\n",
            "old",
            "older",
        ),
    ] {
        let (refused, disk) = write_edited(text, |content| content.replacen(from, to, 1));
        assert_eq!(refused, None, "{text}");
        assert_eq!(disk, text.replacen(from, to, 1));
    }
}

#[test]
fn a_long_line_of_backticks_does_not_multiply_the_projection() {
    let ticks = "`".repeat(20_000);
    let note = format!("{ticks}\ncode\n{ticks}\n{}", "![[T.base]]\n".repeat(100));
    let projection = project(&parse_note_with_embeds("N.md", &note), |_| {
        wrap_in_fence("row", &FenceProvenance::new()).text
    });
    assert!(
        projection.len() < note.len() + 100 * 200,
        "{}",
        projection.len()
    );
}

#[test]
fn a_line_like_a_rendered_row_can_be_edited() {
    let text = "![[T.base]]\n\n| file name |\n| --------- |\n| N         |\n\nend\n";
    let own = "\n\n| file name |\n| --------- |\n| N         |\n\nend";
    let (refused, disk) = write_edited(text, |content| {
        assert_eq!(content.matches("| N         |").count(), 2, "{content}");
        content.replacen(own, "\n\nend", 1)
    });
    assert_eq!((refused, disk.as_str()), (None, "![[T.base]]\n\nend\n"));
}

#[test]
fn a_quoted_rendered_fence_of_the_notes_own_can_be_edited() {
    for (text, from, to) in [
        (
            "````md\n```base-rendered path=\"T.base\"\nold\n```\n````\n",
            "old",
            "new",
        ),
        (
            "> ```base-rendered path=\"T.base\"\n> old\n\nprose\n",
            "prose",
            "revised",
        ),
    ] {
        let (refused, disk) = write_edited(text, |content| content.replacen(from, to, 1));
        assert_eq!((refused, disk), (None, text.replacen(from, to, 1)));
    }
}
